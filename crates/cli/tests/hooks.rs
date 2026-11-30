//! `comos hook` against a real daemon and real `comos mcp` processes (DESIGN.md section 8).
//!
//! This test process plays the agent: `claude` is its direct child, like the MCP server an
//! agent starts, and every `comos hook` it runs is too. `pi` runs under a shell, so it shares
//! only a farther ancestor with those hooks and must never be the endpoint they find.

mod common;

use std::path::Path;
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

use common::{DaemonGuard, Mcp};
use serde_json::{Value, json};

fn hook_cmd(home: &Path, args: &[&str]) -> Command {
    let mut c = Command::new(env!("CARGO_BIN_EXE_comos"));
    c.arg("hook")
        .args(args)
        .env("COMOS_HOME", home)
        .env_remove("COMOS_MANAGED")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    c
}

fn hook(home: &Path, args: &[&str]) -> Output {
    hook_cmd(home, args).output().expect("run comos hook")
}

/// Start an idle watch and give it time to arm.
fn arm(home: &Path, args: &[&str]) -> Child {
    let child = hook_cmd(home, args).spawn().expect("spawn comos hook");
    std::thread::sleep(Duration::from_millis(1500));
    child
}

/// Wait for a background hook to exit.
fn finish(mut child: Child, secs: u64) -> Output {
    let end = Instant::now() + Duration::from_secs(secs);
    while child.try_wait().expect("try_wait").is_none() {
        assert!(Instant::now() < end, "hook still running after {secs}s");
        std::thread::sleep(Duration::from_millis(100));
    }
    child.wait_with_output().expect("hook output")
}

fn out(o: &Output) -> (Option<i32>, String, String) {
    (
        o.status.code(),
        String::from_utf8_lossy(&o.stdout).into_owned(),
        String::from_utf8_lossy(&o.stderr).into_owned(),
    )
}

fn ask(from: &mut Mcp, to: &str, text: &str) -> Value {
    from.tool("comos_ask", json!({ "to": to, "text": text }))
}

#[test]
fn hooks_hand_each_session_its_mail() {
    let dir = tempfile::tempdir().expect("tempdir");
    let home = dir.path().join("home");
    std::fs::create_dir_all(&home).expect("home");
    std::fs::write(home.join("config.toml"), "[wake]\nenabled = false\n").expect("config");
    let _guard = DaemonGuard::new(&home);

    let mut a = Mcp::start(&home, "claude", "p", dir.path());
    let mut b = Mcp::start_under_shell(&home, "pi", "q", dir.path());
    assert_eq!(
        a.tool("comos_whoami", json!({}))["name"],
        json!("claude.p.1")
    );
    assert_eq!(b.tool("comos_whoami", json!({}))["name"], json!("pi.q.1"));

    // No mail: a hook prints nothing and lets the turn go on.
    assert_eq!(
        out(&hook(&home, &["--kind", "claude", "busy"])),
        (Some(0), String::new(), String::new())
    );

    // busy: the mail comes on stdout for Claude to add to the prompt, and is read once.
    let t = ask(&mut b, "claude.p.1", "name a prime");
    let (code, stdout, _) = out(&hook(&home, &["--kind", "claude", "busy"]));
    assert_eq!(code, Some(0));
    assert!(
        stdout.starts_with("ComOS: 1 new message for you (claude.p.1)."),
        "{stdout}"
    );
    assert!(stdout.contains("ask from pi.q.1"), "{stdout}");
    assert!(stdout.contains("name a prime"), "{stdout}");
    let inbox = a.tool("comos_inbox", json!({}));
    assert_eq!(inbox, json!({ "pending": true }), "{inbox}");

    // The ask the hook handed over is answered with comos_reply, as the text says.
    let id = stdout
        .split("message_id ")
        .nth(1)
        .and_then(|s| s.split(',').next())
        .expect("message id in the text");
    a.tool("comos_reply", json!({ "message_id": id, "text": "7" }));
    let back = b.tool(
        "comos_wait",
        json!({ "thread": t["thread"], "timeout_s": 10 }),
    );
    assert_eq!(back["messages"][0]["text"], json!("7"), "{back}");

    // idle: Claude's asyncRewake hook waits, then wakes the session with exit 2 and stderr.
    let watch = arm(&home, &["--kind", "claude", "idle"]);
    ask(&mut b, "claude@p", "still there?");
    let (code, stdout, stderr) = out(&finish(watch, 10));
    assert_eq!(code, Some(2), "stderr: {stderr}");
    assert_eq!(stdout, "");
    assert!(stderr.contains("still there?"), "{stderr}");

    // A newer idle watch supersedes an older one, and busy ends the newest. Neither takes the
    // mail that arrives after.
    let old = arm(&home, &["--kind", "claude", "idle"]);
    let new = arm(&home, &["--kind", "claude", "idle"]);
    assert_eq!(
        out(&finish(old, 5)),
        (Some(0), String::new(), String::new())
    );
    assert_eq!(out(&hook(&home, &["--kind", "claude", "busy"])).0, Some(0));
    assert_eq!(
        out(&finish(new, 5)),
        (Some(0), String::new(), String::new())
    );
    ask(&mut b, "claude.p.1", "after busy");
    let inbox = a.tool("comos_inbox", json!({}));
    assert_eq!(inbox["messages"][0]["text"], json!("after busy"), "{inbox}");

    // codex and agy read JSON that keeps the turn going.
    ask(&mut b, "claude.p.1", "x");
    let (_, stdout, _) = out(&hook(&home, &["--kind", "codex", "stop"]));
    let v: Value = serde_json::from_str(&stdout).expect("json");
    assert_eq!(v["decision"], json!("block"));
    assert!(
        v["reason"]
            .as_str()
            .is_some_and(|r| r.contains("ask from pi.q.1")),
        "{v}"
    );
    ask(&mut b, "claude.p.1", "x");
    let (_, stdout, _) = out(&hook(&home, &["--kind", "codex", "busy"]));
    let v: Value = serde_json::from_str(&stdout).expect("json");
    assert_eq!(
        v["hookSpecificOutput"]["hookEventName"],
        json!("UserPromptSubmit")
    );
    assert!(
        v["hookSpecificOutput"]["additionalContext"].is_string(),
        "{v}"
    );
    ask(&mut b, "claude.p.1", "x");
    let (_, stdout, _) = out(&hook(&home, &["--kind", "agy", "stop"]));
    let v: Value = serde_json::from_str(&stdout).expect("json");
    assert_eq!(v["decision"], json!("continue"));

    // --json, for the pi and opencode extensions: the daemon's answer plus the text.
    ask(&mut b, "claude.p.1", "for json");
    let (_, stdout, _) = out(&hook(&home, &["--kind", "pi", "busy", "--json"]));
    let v: Value = serde_json::from_str(&stdout).expect("json");
    assert_eq!(v["endpoint"], json!("claude.p.1"));
    assert_eq!(v["messages"][0]["body"]["text"], json!("for json"), "{v}");
    assert!(v["text"].as_str().is_some_and(|t| t.contains("for json")));

    // Inside a woken turn or worker (COMOS_MANAGED) the hook stays out of the way.
    ask(&mut b, "claude.p.1", "managed");
    let o = hook_cmd(&home, &["--kind", "claude", "busy"])
        .env("COMOS_MANAGED", "1")
        .output()
        .expect("hook");
    assert_eq!(out(&o), (Some(0), String::new(), String::new()));
    let inbox = a.tool("comos_inbox", json!({}));
    assert_eq!(inbox["messages"][0]["text"], json!("managed"), "{inbox}");

    // The session goes away: its watch ends.
    let watch = arm(&home, &["--kind", "claude", "idle"]);
    drop(a);
    assert_eq!(
        out(&finish(watch, 5)),
        (Some(0), String::new(), String::new())
    );

    drop(b);
}

/// A nudge cuts a long message and points at `comos_inbox`, which then returns it whole, once.
#[test]
fn a_nudge_cuts_a_long_message_and_the_inbox_has_it_whole() {
    let dir = tempfile::tempdir().expect("tempdir");
    let home = dir.path().join("home");
    std::fs::create_dir_all(&home).expect("home");
    std::fs::write(home.join("config.toml"), "[wake]\nenabled = false\n").expect("config");
    let _guard = DaemonGuard::new(&home);
    let mut a = Mcp::start(&home, "claude", "p", dir.path());
    let mut b = Mcp::start_under_shell(&home, "pi", "q", dir.path());
    a.tool("comos_whoami", json!({}));

    let long = "#".repeat(5000);
    b.tool("comos_send", json!({ "to": "claude.p.1", "text": long }));
    b.tool("comos_send", json!({ "to": "claude.p.1", "text": "short one" }));
    let (code, stdout, _) = out(&hook(&home, &["--kind", "claude", "busy"]));
    assert_eq!(code, Some(0));
    assert!(stdout.starts_with("ComOS: 2 new messages"), "{stdout}");
    let kept = stdout.matches('#').count();
    assert!(kept > 1900 && kept < 2000, "{kept}");
    let note = format!("#\n(cut, {} more characters: comos_inbox)\n---", 5000 - kept);
    assert!(stdout.contains(&note), "{stdout}");
    assert!(stdout.contains("---\nshort one\n---"), "{stdout}");

    // The pointer holds: the cut message is in the inbox whole, the short one is not repeated.
    let inbox = a.tool("comos_inbox", json!({}));
    let msgs = inbox["messages"].as_array().expect("messages");
    assert_eq!(msgs.len(), 1, "{inbox}");
    assert_eq!(msgs[0]["text"], json!(long));
    assert_eq!(a.tool("comos_inbox", json!({})), json!({ "pending": true }));
    // And a later nudge has nothing to say about it.
    assert_eq!(
        out(&hook(&home, &["--kind", "claude", "busy"])),
        (Some(0), String::new(), String::new())
    );
}

#[test]
fn hook_without_a_daemon_is_silent() {
    let dir = tempfile::tempdir().expect("tempdir");
    let started = Instant::now();
    let o = hook(dir.path(), &["--kind", "codex", "stop"]);
    assert_eq!(out(&o), (Some(0), String::new(), String::new()));
    assert!(started.elapsed() < Duration::from_secs(5));
}
