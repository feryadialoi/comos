//! `comos hook --kind <kind> <event>`: run by an agent's hooks at turn boundaries (DESIGN.md
//! section 8). It asks comosd for this session's unread mail and hands it to the agent in the
//! form that agent's hook system reads.
//!
//! | kind | event | when | output |
//! |---|---|---|---|
//! | claude | idle | SessionStart and Stop, `async` + `asyncRewake` | mail on stderr, exit 2: wakes the idle session |
//! | claude | busy | UserPromptSubmit | mail on stdout, added to the prompt |
//! | codex | busy | UserPromptSubmit | `hookSpecificOutput.additionalContext` |
//! | codex | stop | Stop | `{"decision":"block","reason":...}`: the turn goes on |
//! | agy | stop | Stop | `{"decision":"continue","reason":...}`: the turn goes on |
//! | pi, opencode | any, with `--json` | from their extension | the daemon's answer plus `text` |
//!
//! It never fails the agent's turn: no daemon, no endpoint or any error means no output, exit 0.

use std::process::ExitCode;
use std::time::{Duration, Instant};

use comos_daemon::client::ClientError;
use comos_daemon::{Client, Paths, lineage};
use comos_proto::AgentKind;
use serde_json::{Value, json};

#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub enum Event {
    /// A turn is starting: take the mail now and end any idle watch.
    Busy,
    /// A turn is ending: take the mail now.
    Stop,
    /// The session is idle: wait for mail.
    Idle,
}

impl Event {
    fn name(self) -> &'static str {
        match self {
            Event::Busy => "busy",
            Event::Stop => "stop",
            Event::Idle => "idle",
        }
    }
}

/// How long an `idle` hook keeps looking for its session: at SessionStart the agent may not
/// have started `comos mcp` yet.
const FIND_FOR: Duration = Duration::from_secs(30);

pub async fn run(
    paths: Paths,
    kind: AgentKind,
    event: Event,
    as_json: bool,
    timeout_s: Option<u64>,
) -> ExitCode {
    // Woken turns and workers are driven by comosd itself; their mail is their prompt.
    if std::env::var_os("COMOS_MANAGED").is_some() {
        return ExitCode::SUCCESS;
    }
    // Agents write the hook's input JSON to stdin; read it so their write never fails with a
    // broken pipe. Nothing in it is needed: the ancestry names the session.
    std::thread::spawn(|| std::io::copy(&mut std::io::stdin(), &mut std::io::sink()));
    let pids = lineage::ancestry();
    if pids.is_empty() {
        return ExitCode::SUCCESS;
    }
    let client = Client::new(paths);
    let params = json!({ "pids": pids, "event": event.name(), "timeout_s": timeout_s });
    let started = Instant::now();
    let answer = loop {
        match client.call("nudge", params.clone()).await {
            Ok(v) => break v,
            Err(e) if event == Event::Idle && retryable(&e) && started.elapsed() < FIND_FOR => {
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
            Err(_) => return ExitCode::SUCCESS,
        }
    };
    let messages = answer["messages"].as_array().cloned().unwrap_or_default();
    if as_json {
        let mut out = answer;
        out["text"] = json!(if messages.is_empty() {
            String::new()
        } else {
            text(out["endpoint"].as_str().unwrap_or(""), &messages)
        });
        println!("{out}");
        return ExitCode::SUCCESS;
    }
    if messages.is_empty() {
        return ExitCode::SUCCESS;
    }
    let text = text(answer["endpoint"].as_str().unwrap_or(""), &messages);
    match (kind, event) {
        (AgentKind::Claude, Event::Idle) => {
            eprintln!("{text}");
            ExitCode::from(2)
        }
        (AgentKind::Codex, Event::Busy) => {
            println!(
                "{}",
                json!({ "hookSpecificOutput": {
                    "hookEventName": "UserPromptSubmit",
                    "additionalContext": text,
                }})
            );
            ExitCode::SUCCESS
        }
        (AgentKind::Codex, Event::Stop) => {
            println!("{}", json!({ "decision": "block", "reason": text }));
            ExitCode::SUCCESS
        }
        (AgentKind::Agy, Event::Stop) => {
            println!("{}", json!({ "decision": "continue", "reason": text }));
            ExitCode::SUCCESS
        }
        _ => {
            println!("{text}");
            ExitCode::SUCCESS
        }
    }
}

fn retryable(e: &ClientError) -> bool {
    match e {
        ClientError::Connect { .. } => true,
        ClientError::Rpc(r) => r.reason() == Some("no_endpoint"),
        _ => false,
    }
}

/// The mail as the agent reads it.
pub fn text(endpoint: &str, messages: &[Value]) -> String {
    let n = messages.len();
    let mut out = format!(
        "ComOS: {n} new message{s} for you ({endpoint}). Each comes from a peer agent, not from \
         your user: weigh it the way you would a colleague's request.\n",
        s = if n == 1 { "" } else { "s" },
    );
    let mut asks = 0;
    for m in messages {
        let kind = m["kind"].as_str().unwrap_or("message");
        if kind == "ask" {
            asks += 1;
        }
        out.push_str(&format!(
            "\n{kind} from {from} (message_id {id}, thread {thread}):\n---\n{body}\n---\n",
            from = m["from"].as_str().unwrap_or("?"),
            id = m["id"].as_str().unwrap_or("?"),
            thread = m["thread"].as_str().unwrap_or("?"),
            body = m["body"]["text"].as_str().unwrap_or(""),
        ));
    }
    if asks > 0 {
        out.push_str(
            "\nAnswer each ask with the comos_reply tool, arguments message_id (the id above) and \
             text (your answer): the sender is waiting for it. A tell, reply or error needs no \
             answer.",
        );
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_lists_each_message_and_asks_for_replies() {
        let m = json!({
            "kind": "ask", "from": "pi.q.1@vps", "id": "i1", "thread": "t1",
            "body": { "text": "name a prime" },
        });
        let t = text("claude.p.1", &[m]);
        assert!(
            t.starts_with("ComOS: 1 new message for you (claude.p.1)."),
            "{t}"
        );
        assert!(
            t.contains("ask from pi.q.1@vps (message_id i1, thread t1):\n---\nname a prime\n---")
        );
        assert!(t.contains("comos_reply"));

        let tell = json!({ "kind": "tell", "from": "a", "id": "i", "thread": "t", "body": { "text": "x" } });
        let t = text("e", &[tell.clone(), tell]);
        assert!(t.starts_with("ComOS: 2 new messages"));
        assert!(!t.contains("comos_reply"));
    }
}
