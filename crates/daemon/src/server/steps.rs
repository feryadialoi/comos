//! Decides when a worker has researched too long.
//!
//! The daemon sees one `tool` event per worker tool call: the tool `name` and a compact JSON
//! `detail` of its input (possibly cut with "..."). A [`StepGuard`] counts the calls since the
//! last one that changed a file, and says when to steer the worker and when to mail the
//! supervisor.
//!
//! A call changes a file (see [`changes_files`]) when it is
//! - an edit tool, by name, case-insensitive, on the whole name or its first word: `edit`,
//!   `write`, `multiedit`, `notebookedit`, `apply_patch`, `str_replace`, `create`, `patch`,
//!   `file_change` (codex), `Edit src/lib.rs` (ACP titles);
//! - any tool whose input carries a content field: `content`, `new_string`, `new_str`,
//!   `replacement`, `patch`, `file_text`;
//! - a shell call (tool `bash`, `shell`, `execute`, `exec`, `command`, `run_shell_command`, or
//!   any input with a `command` field) whose command contains `git commit`, `git apply`,
//!   `git am`, `git mv`, `git rm`, `sed -i`, `perl -i`, `tee`, `patch`, `touch`, `mkdir`, `cp`,
//!   `mv`, `rm`, `cargo fmt`, `rustfmt`, or an output redirect `>` or `>>`. `2>`, `>&` and
//!   `> /dev/null` are not output redirects. Reads (`cat`, `grep`, `git log`, `git diff`,
//!   `ls`) are not changes.
//!
//! The input is parsed as JSON to get the command; text that does not parse is scanned as is.

use serde_json::Value;

/// Tool names (normalised: lowercase, `-` and space as `_`) that edit a file.
const EDIT_TOOLS: &[&str] = &[
    "edit",
    "write",
    "multiedit",
    "multi_edit",
    "notebookedit",
    "notebook_edit",
    "apply_patch",
    "str_replace",
    "str_replace_editor",
    "str_replace_based_edit_tool",
    "create",
    "create_file",
    "write_file",
    "patch",
    "file_change",
    "replace",
];

/// Tool names that run a shell command.
const SHELL_TOOLS: &[&str] = &[
    "bash",
    "shell",
    "execute",
    "exec",
    "command",
    "run_shell_command",
    "run_command",
    "terminal",
];

/// Input fields that only an edit carries.
const CONTENT_FIELDS: &[&str] = &[
    "content",
    "new_string",
    "new_str",
    "replacement",
    "patch",
    "file_text",
];

/// Commands that write, matched where a command can start.
const WRITE_COMMANDS: &[&str] = &[
    "git commit",
    "git apply",
    "git am",
    "git mv",
    "git rm",
    "sed -i",
    "perl -i",
    "tee ",
    "patch ",
    "touch ",
    "mkdir ",
    "cp ",
    "mv ",
    "rm ",
    "cargo fmt",
    "rustfmt",
];

/// Whether a tool call changes a file: an edit tool, or a shell command that commits or writes.
pub(super) fn changes_files(tool: &str, detail: &str) -> bool {
    let name = tool.trim().to_lowercase().replace(['-', ' '], "_");
    let first = tool
        .split_whitespace()
        .next()
        .unwrap_or("")
        .to_lowercase()
        .replace('-', "_");
    if EDIT_TOOLS.contains(&name.as_str()) || EDIT_TOOLS.contains(&first.as_str()) {
        return true;
    }
    let parsed: Option<Value> = serde_json::from_str(detail).ok();
    let has_content = match &parsed {
        Some(Value::Object(fields)) => CONTENT_FIELDS.iter().any(|f| fields.contains_key(*f)),
        // Cut and no longer JSON: look for the quoted field name.
        None => CONTENT_FIELDS
            .iter()
            .any(|f| detail.contains(&format!("\"{f}\""))),
        _ => false,
    };
    if has_content {
        return true;
    }
    let command = match &parsed {
        Some(Value::String(s)) => Some(s.clone()),
        Some(Value::Object(fields)) => match fields.get("command").or_else(|| fields.get("cmd")) {
            Some(Value::String(s)) => Some(s.clone()),
            Some(Value::Array(a)) => Some(
                a.iter()
                    .filter_map(Value::as_str)
                    .collect::<Vec<_>>()
                    .join(" "),
            ),
            _ => None,
        },
        _ => None,
    };
    let shell = SHELL_TOOLS.contains(&name.as_str())
        || SHELL_TOOLS.contains(&first.as_str())
        || command.is_some();
    if !shell {
        return false;
    }
    writes(command.as_deref().unwrap_or(detail))
}

/// Whether a shell command text writes: a write command or an output redirect.
fn writes(command: &str) -> bool {
    let bytes = command.as_bytes();
    let starts = |i: usize| {
        i == 0
            || matches!(
                bytes[i - 1],
                b' ' | b'\t' | b'\n' | b';' | b'&' | b'|' | b'(' | b'"' | b'\'' | b'`'
            )
    };
    for word in WRITE_COMMANDS {
        let mut from = 0;
        while let Some(at) = command[from..].find(word) {
            let i = from + at;
            if starts(i) {
                return true;
            }
            from = i + word.len();
        }
    }
    redirects(command)
}

/// Whether a command redirects output to a file.
fn redirects(command: &str) -> bool {
    let b = command.as_bytes();
    let mut i = 0;
    while i < b.len() {
        if b[i] != b'>' {
            i += 1;
            continue;
        }
        let prev = if i > 0 { b[i - 1] } else { b' ' };
        // `2>` is stderr, `->` and `=>` are arrows, the second `>` of `>>` is already handled.
        if matches!(prev, b'2' | b'-' | b'=' | b'>') {
            i += 1;
            continue;
        }
        let mut j = i + 1;
        if j < b.len() && b[j] == b'>' {
            j += 1;
        }
        if j < b.len() && b[j] == b'&' {
            i = j;
            continue;
        }
        let rest = command[j..].trim_start();
        if rest.starts_with("/dev/null") || rest.is_empty() {
            i = j;
            continue;
        }
        return true;
    }
    false
}

/// What to do after a tool call.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum StepAlert {
    /// Tell the worker to make the change now, after this many steps.
    Steer(u32),
    /// Tell the supervisor, after this many steps.
    Mail(u32),
}

/// Counts a task's tool calls since its last file change.
#[derive(Debug, Default)]
pub(super) struct StepGuard {
    limit: u32,
    since_change: u32,
    steered: bool,
    mailed_double: bool,
}

impl StepGuard {
    /// A guard that alerts after `limit` steps without a change. 0 is off.
    pub(super) fn new(limit: u32) -> Self {
        Self {
            limit,
            ..Self::default()
        }
    }

    /// Count one tool call, and say what to do about it, if anything.
    pub(super) fn on_tool(&mut self, tool: &str, detail: &str) -> Option<StepAlert> {
        if self.limit == 0 {
            return None;
        }
        if changes_files(tool, detail) {
            self.since_change = 0;
            self.mailed_double = false;
            return None;
        }
        self.since_change = self.since_change.saturating_add(1);
        if self.since_change == self.limit {
            if self.steered {
                return Some(StepAlert::Mail(self.limit));
            }
            self.steered = true;
            return Some(StepAlert::Steer(self.limit));
        }
        let double = self.limit.saturating_mul(2);
        if self.since_change == double && !self.mailed_double {
            self.mailed_double = true;
            return Some(StepAlert::Mail(double));
        }
        None
    }

    /// The supervisor note for a `Mail(n)` alert of this guard: at twice the limit the worker
    /// may be stuck.
    pub(super) fn mail_note(&self, n: u32) -> String {
        let base = mail_text(n);
        if self.limit != 0 && n == self.limit.saturating_mul(2) {
            format!("{base}; it may be stuck; steer, cancel or let it go on")
        } else {
            base
        }
    }
}

/// The steer sent to a worker that has researched too long.
pub(super) fn steer_text(n: u32) -> String {
    format!(
        "You have taken {n} steps without changing a file. Stop researching and make the change now, or end your turn and report what blocks you."
    )
}

/// The note for the supervisor: how long the worker has gone without changing a file.
pub(super) fn mail_text(n: u32) -> String {
    format!("{n} steps without changing a file")
}

/// The supervisor note for the first stretch, where the worker was steered.
pub(super) fn steered_mail_text(n: u32) -> String {
    format!("{}; steered it to make the change or report", mail_text(n))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bash(cmd: &str) -> bool {
        changes_files(
            "Bash",
            &format!("{{\"command\":{}}}", serde_json::json!(cmd)),
        )
    }

    #[test]
    fn edit_tools_change_files() {
        assert!(changes_files(
            "Edit",
            r#"{"file_path":"a.rs","old_string":"x","new_string":"y"}"#
        ));
        assert!(changes_files(
            "Write",
            r#"{"file_path":"a.rs","content":"x"}"#
        ));
        assert!(changes_files("file_change", ""));
        assert!(changes_files("Edit src/lib.rs", "{}"));
        assert!(changes_files("tool", r#"{"path":"a","content":"x"}"#));
        assert!(!changes_files("Read", r#"{"file_path":"a.rs"}"#));
        assert!(!changes_files("Grep", r#"{"pattern":"x"}"#));
    }

    #[test]
    fn shell_reads_do_not_change() {
        assert!(!bash("git log --oneline -5"));
        assert!(!bash("rg foo crates/"));
        assert!(!bash("cat a.rs | head"));
        assert!(!bash("git diff"));
        assert!(!bash("cmd 2>&1"));
        assert!(!bash("cmd > /dev/null"));
        assert!(!bash("cmd >&2"));
        assert!(!changes_files("command", r#""ls -la""#));
    }

    #[test]
    fn shell_writes_change() {
        assert!(bash("git commit -m 'x'"));
        assert!(bash("cd a && git commit -m x"));
        assert!(bash("echo x > f"));
        assert!(bash("echo x >> f"));
        assert!(bash("sed -i '' s/a/b/ f"));
        assert!(bash("cargo fmt"));
        assert!(bash("ls | tee out"));
        assert!(changes_files("command", r#""git apply fix.patch""#));
        assert!(changes_files("execute", r#"{"command":"touch a"#));
    }

    #[test]
    fn guard_steers_then_mails_at_double() {
        let mut g = StepGuard::new(3);
        let got: Vec<_> = (1..=8).map(|_| g.on_tool("Read", "{}")).collect();
        assert_eq!(got[0], None);
        assert_eq!(got[1], None);
        assert_eq!(got[2], Some(StepAlert::Steer(3)));
        assert_eq!(got[3], None);
        assert_eq!(got[4], None);
        assert_eq!(got[5], Some(StepAlert::Mail(6)));
        assert_eq!(got[6], None);
        assert_eq!(got[7], None);
    }

    #[test]
    fn change_resets_and_later_stretch_mails_without_steer() {
        let mut g = StepGuard::new(3);
        assert_eq!(g.on_tool("Read", "{}"), None);
        assert_eq!(g.on_tool("Read", "{}"), None);
        assert_eq!(g.on_tool("Edit", "{}"), None);
        assert_eq!(g.on_tool("Read", "{}"), None);
        assert_eq!(g.on_tool("Read", "{}"), None);
        assert_eq!(g.on_tool("Read", "{}"), Some(StepAlert::Steer(3)));
        assert_eq!(g.on_tool("Write", "{}"), None);
        assert_eq!(g.on_tool("Read", "{}"), None);
        assert_eq!(g.on_tool("Read", "{}"), None);
        assert_eq!(g.on_tool("Read", "{}"), Some(StepAlert::Mail(3)));
        for _ in 0..2 {
            assert_eq!(g.on_tool("Read", "{}"), None);
        }
        assert_eq!(g.on_tool("Read", "{}"), Some(StepAlert::Mail(6)));
    }

    #[test]
    fn limit_zero_is_off() {
        let mut g = StepGuard::new(0);
        for _ in 0..50 {
            assert_eq!(g.on_tool("Read", "{}"), None);
        }
    }

    #[test]
    fn texts() {
        assert_eq!(
            steer_text(20),
            "You have taken 20 steps without changing a file. Stop researching and make the change now, or end your turn and report what blocks you."
        );
        assert!(mail_text(20).contains("20 steps without changing a file"));
        assert!(steered_mail_text(20).contains("steered it to make the change or report"));
        let g = StepGuard::new(20);
        assert!(g.mail_note(40).contains("may be stuck"));
        assert!(!g.mail_note(20).contains("stuck"));
    }
}
