//! Persistent workers, DESIGN.md section 9: a long-lived agent process driven over its own
//! control protocol, normalized to one [`Command`] in / [`Event`] out model.
//!
//! | Kind | Process | Protocol |
//! |---|---|---|
//! | agy, opencode | `agy acp`, `opencode acp` | ACP (JSON-RPC 2.0) |
//! | claude | `claude -p --input-format stream-json --output-format stream-json --permission-prompt-tool stdio` | stream-json + control requests |
//! | codex | `codex app-server` | codex app-server JSON-RPC |
//! | pi | `pi --mode rpc` | pi RPC (JSONL) |
//!
//! Every message shape here was checked against a real run of that CLI on 2026-11-27.
//! Each protocol is a pure state machine ([`Protocol`]): it takes parsed stdout lines and
//! commands, and returns lines to write plus events. [`spawn`] runs one over a child process.

mod acp;
mod claude;
mod codex;
mod pi;

use std::path::PathBuf;
use std::process::Stdio;

use comos_proto::AgentKind;
use serde::Serialize;
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::sync::mpsc;

/// The comos MCP server to attach to the worker, so it can talk to other agents.
#[derive(Debug, Clone)]
pub struct Mcp {
    pub exe: PathBuf,
    pub env: Vec<(String, String)>,
}

#[derive(Debug, Clone)]
pub struct Spec {
    pub kind: AgentKind,
    /// The CLI to run (absolute path or name on PATH).
    pub program: String,
    pub cwd: PathBuf,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub mcp: Option<Mcp>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    /// Start a turn.
    Prompt(String),
    /// Redirect the running turn. Native for codex and pi; for the others the running turn is
    /// interrupted and the text starts a new turn, as one continuous task.
    Steer(String),
    /// Abort the running turn; the session stays usable.
    Cancel,
    /// Answer a permission request from [`Event::ApprovalNeeded`].
    Answer {
        request: String,
        allow: bool,
        note: Option<String>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    Done,
    Cancelled,
    Failed,
}

/// Tokens and cost of one turn, as the CLI reported them.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Usage {
    /// Input tokens that did not come through the prompt cache.
    pub input_tokens: u64,
    /// Output tokens, reasoning included.
    pub output_tokens: u64,
    /// Input tokens read from or written to the prompt cache.
    pub cached_tokens: u64,
    pub cost_usd: Option<f64>,
}

impl Usage {
    /// Add `more` to a running sum that stays `None` until something was reported.
    pub fn merge(sum: &mut Option<Usage>, more: Option<Usage>) {
        let Some(more) = more else { return };
        match sum {
            None => *sum = Some(more),
            Some(s) => {
                s.input_tokens += more.input_tokens;
                s.output_tokens += more.output_tokens;
                s.cached_tokens += more.cached_tokens;
                s.cost_usd = match (s.cost_usd, more.cost_usd) {
                    (Some(a), Some(b)) => Some(a + b),
                    (a, b) => a.or(b),
                };
            }
        }
    }
}

/// A token count at `key`, 0 when absent.
fn count(v: &Value, key: &str) -> u64 {
    v.get(key).and_then(Value::as_u64).unwrap_or(0)
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum Event {
    /// The worker accepted its setup and can take a prompt.
    Ready { session: Option<String> },
    /// The agent started a tool call.
    Tool { name: String, detail: String },
    /// The agent wants permission for a tool call; answer with [`Command::Answer`].
    ApprovalNeeded {
        request: String,
        tool: String,
        detail: String,
    },
    /// A turn ended. `text` is the agent's final message of the turn.
    TurnEnded {
        outcome: Outcome,
        text: String,
        usage: Option<Usage>,
    },
    /// Something worth showing that is not a state change (protocol error, steer, model not set).
    Note { text: String },
    /// The process ended.
    Exited { code: Option<i32>, stderr: String },
}

/// Lines to write and events to emit, produced by one protocol step.
#[derive(Debug, Default)]
pub struct Out {
    pub writes: Vec<Value>,
    pub events: Vec<Event>,
}

impl Out {
    fn write(&mut self, v: Value) {
        self.writes.push(v);
    }
    fn event(&mut self, e: Event) {
        self.events.push(e);
    }
}

pub trait Protocol: Send {
    /// argv after the program name.
    fn args(&self) -> Vec<String>;
    /// Extra env for the process.
    fn env(&self) -> Vec<(String, String)> {
        Vec::new()
    }
    fn on_start(&mut self, out: &mut Out);
    fn on_line(&mut self, line: Value, out: &mut Out);
    fn on_command(&mut self, cmd: Command, out: &mut Out);
}

/// Turn bookkeeping shared by every protocol.
#[derive(Debug, Default)]
struct Turn {
    busy: bool,
    text: String,
    cancelling: bool,
    /// Steer by interrupt: the prompt to start once the interrupted turn has ended.
    after: Option<String>,
    /// Usage so far; a steer by interrupt carries it into the follow-up turn.
    usage: Option<Usage>,
}

impl Turn {
    fn start(&mut self) {
        self.busy = true;
        self.text.clear();
        self.cancelling = false;
    }

    /// End the turn. Returns the follow-up prompt when this end was a steer, in which case the
    /// task continues and no `TurnEnded` is emitted.
    fn end(
        &mut self,
        outcome: Outcome,
        text: String,
        usage: Option<Usage>,
        out: &mut Out,
    ) -> Option<String> {
        self.busy = false;
        Usage::merge(&mut self.usage, usage);
        if let Some(next) = self.after.take() {
            out.event(Event::Note {
                text: "steered: interrupted the turn, continuing with the new instruction".into(),
            });
            return Some(next);
        }
        let outcome = if self.cancelling && outcome != Outcome::Failed {
            Outcome::Cancelled
        } else {
            outcome
        };
        self.cancelling = false;
        out.event(Event::TurnEnded {
            outcome,
            text,
            usage: self.usage.take(),
        });
        None
    }
}

pub fn protocol(spec: &Spec) -> Box<dyn Protocol> {
    match spec.kind {
        AgentKind::Agy | AgentKind::Opencode => Box::new(acp::Acp::new(spec)),
        AgentKind::Claude => Box::new(claude::Claude::new(spec)),
        AgentKind::Codex => Box::new(codex::Codex::new(spec)),
        AgentKind::Pi => Box::new(pi::Pi::new(spec)),
    }
}

/// Whether `Command::Steer` changes the running turn in place rather than interrupting it.
pub fn native_steer(kind: AgentKind) -> bool {
    matches!(kind, AgentKind::Codex | AgentKind::Pi)
}

/// Whether the agent asks its host before risky tool calls. opencode and pi run tools per
/// their own permission config without asking a host, so no approval reaches ComOS.
pub fn asks_approval(kind: AgentKind) -> bool {
    matches!(kind, AgentKind::Claude | AgentKind::Codex | AgentKind::Agy)
}

/// A running worker: send commands, receive events. Dropping `commands` or calling `kill`
/// ends the process.
pub struct Handle {
    pub commands: mpsc::UnboundedSender<Command>,
    pub events: mpsc::UnboundedReceiver<Event>,
    pub kill: tokio::sync::oneshot::Sender<()>,
}

pub fn spawn(spec: &Spec) -> std::io::Result<Handle> {
    let mut proto = protocol(spec);
    let mut child = tokio::process::Command::new(&spec.program)
        .args(proto.args())
        .envs(proto.env())
        .current_dir(&spec.cwd)
        .env("PWD", &spec.cwd)
        // Driven by comosd: `comos hook` stays quiet in it (DESIGN.md section 8).
        .env("COMOS_MANAGED", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()?;
    let mut stdin = child
        .stdin
        .take()
        .ok_or_else(|| std::io::Error::other("no stdin"))?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| std::io::Error::other("no stdout"))?;
    let mut stderr = child
        .stderr
        .take()
        .ok_or_else(|| std::io::Error::other("no stderr"))?;
    let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel::<Command>();
    let (ev_tx, ev_rx) = mpsc::unbounded_channel::<Event>();
    let (kill_tx, mut kill_rx) = tokio::sync::oneshot::channel::<()>();

    // Keep only the tail of stderr; read it all so the child never blocks on a full pipe.
    let stderr_task = tokio::spawn(async move {
        let mut buf = Vec::new();
        let _ = stderr.read_to_end(&mut buf).await;
        let s = String::from_utf8_lossy(&buf).into_owned();
        let tail: String = s
            .chars()
            .rev()
            .take(2000)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect();
        tail
    });

    tokio::spawn(async move {
        let mut lines = BufReader::new(stdout).lines();
        let mut out = Out::default();
        proto.on_start(&mut out);
        let mut commands_open = true;
        loop {
            for w in out.writes.drain(..) {
                let mut buf = serde_json::to_vec(&w).unwrap_or_default();
                buf.push(b'\n');
                if stdin.write_all(&buf).await.is_err() {
                    break;
                }
            }
            let _ = stdin.flush().await;
            for e in out.events.drain(..) {
                let _ = ev_tx.send(e);
            }
            tokio::select! {
                line = lines.next_line() => match line {
                    Ok(Some(l)) => {
                        if let Ok(v) = serde_json::from_str::<Value>(l.trim()) {
                            proto.on_line(v, &mut out);
                        }
                    }
                    _ => break,
                },
                cmd = cmd_rx.recv(), if commands_open => match cmd {
                    Some(c) => proto.on_command(c, &mut out),
                    None => commands_open = false,
                },
                _ = &mut kill_rx => break,
            }
        }
        let _ = child.start_kill();
        let status = child.wait().await.ok();
        let stderr = stderr_task.await.unwrap_or_default();
        let _ = ev_tx.send(Event::Exited {
            code: status.and_then(|s| s.code()),
            stderr,
        });
    });

    Ok(Handle {
        commands: cmd_tx,
        events: ev_rx,
        kill: kill_tx,
    })
}

fn compact(v: &Value) -> String {
    let s = match v {
        Value::String(s) => s.clone(),
        Value::Null => String::new(),
        other => other.to_string(),
    };
    if s.chars().count() > 300 {
        let cut: String = s.chars().take(300).collect();
        format!("{cut}...")
    } else {
        s
    }
}

fn str_at<'a>(v: &'a Value, ptr: &str) -> Option<&'a str> {
    v.pointer(ptr).and_then(Value::as_str)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Feed a protocol and collect everything it produced.
    pub(crate) fn run(p: &mut dyn Protocol, steps: Vec<Step>) -> (Vec<Value>, Vec<Event>) {
        let mut out = Out::default();
        p.on_start(&mut out);
        for s in steps {
            match s {
                Step::Line(v) => p.on_line(v, &mut out),
                Step::Cmd(c) => p.on_command(c, &mut out),
            }
        }
        (out.writes, out.events)
    }

    /// Real stdout lines of one CLI, captured on 2026-11-28 (tests/fixtures).
    pub(crate) fn captured(jsonl: &str) -> Vec<Value> {
        jsonl
            .lines()
            .map(|l| serde_json::from_str(l).expect("captured line"))
            .collect()
    }

    pub(crate) fn usages(events: &[Event]) -> Vec<Option<Usage>> {
        events
            .iter()
            .filter_map(|e| match e {
                Event::TurnEnded { usage, .. } => Some(usage.clone()),
                _ => None,
            })
            .collect()
    }

    pub(crate) fn usage(input: u64, output: u64, cached: u64, cost_usd: Option<f64>) -> Usage {
        Usage {
            input_tokens: input,
            output_tokens: output,
            cached_tokens: cached,
            cost_usd,
        }
    }

    #[test]
    fn a_steered_turn_keeps_the_usage_of_the_interrupted_one() {
        let mut t = Turn::default();
        let mut out = Out::default();
        t.start();
        t.after = Some("new".into());
        t.end(
            Outcome::Cancelled,
            String::new(),
            Some(usage(1, 2, 3, Some(0.5))),
            &mut out,
        );
        t.start();
        t.end(
            Outcome::Done,
            String::new(),
            Some(usage(10, 20, 30, Some(0.25))),
            &mut out,
        );
        assert_eq!(usages(&out.events), [Some(usage(11, 22, 33, Some(0.75)))]);
    }

    pub(crate) enum Step {
        Line(Value),
        Cmd(Command),
    }

    pub(crate) fn spec(kind: AgentKind) -> Spec {
        Spec {
            kind,
            program: kind.as_str().into(),
            cwd: "/w".into(),
            model: Some("m1".into()),
            effort: None,
            mcp: None,
        }
    }

    #[test]
    fn steer_by_interrupt_continues_the_task() {
        let mut t = Turn::default();
        let mut out = Out::default();
        t.start();
        t.after = Some("new".into());
        t.cancelling = true;
        assert_eq!(
            t.end(Outcome::Cancelled, "x".into(), None, &mut out),
            Some("new".into())
        );
        assert!(
            !out.events
                .iter()
                .any(|e| matches!(e, Event::TurnEnded { .. }))
        );
        t.start();
        assert_eq!(t.end(Outcome::Done, "y".into(), None, &mut out), None);
        assert_eq!(
            out.events.last(),
            Some(&Event::TurnEnded {
                outcome: Outcome::Done,
                text: "y".into(),
                usage: None,
            })
        );
    }

    #[test]
    fn a_cancel_marks_the_turn_cancelled() {
        let mut t = Turn::default();
        let mut out = Out::default();
        t.start();
        t.cancelling = true;
        t.end(Outcome::Done, String::new(), None, &mut out);
        assert_eq!(
            out.events.last(),
            Some(&Event::TurnEnded {
                outcome: Outcome::Cancelled,
                text: String::new(),
                usage: None,
            })
        );
    }
}
