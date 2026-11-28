//! Codex as a persistent worker: `codex app-server` (JSON-RPC without the `jsonrpc` field).
//!
//! Checked on 2026-11-27 against codex-cli 0.172.0 and its `generate-json-schema` output:
//! `initialize` then the `initialized` notification, `thread/start`, `turn/start` returning the
//! turn id, `item/*` and `turn/completed` notifications, `turn/interrupt` and `turn/steer` taking
//! that turn id, and `item/commandExecution/requestApproval` answered with `{decision}`.
//! With `approvalPolicy: "untrusted"` a write such as `touch` asks for approval.

use std::collections::HashMap;

use serde_json::{Value, json};

use crate::{Command, Event, Out, Outcome, Protocol, Spec, Turn, Usage, compact, str_at};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Pending {
    Init,
    ThreadStart,
    TurnStart,
    Other,
}

pub struct Codex {
    cwd: String,
    model: Option<String>,
    effort: Option<String>,
    mcp: Option<crate::Mcp>,
    next_id: u64,
    pending: HashMap<u64, Pending>,
    thread: Option<String>,
    active_turn: Option<String>,
    /// Interrupt asked before turn/start answered with the turn id.
    interrupt_when_known: bool,
    ready: bool,
    backlog: Vec<Command>,
    turn: Turn,
    perms: HashMap<String, Value>,
    usage: Option<Usage>,
}

impl Codex {
    pub fn new(spec: &Spec) -> Self {
        Codex {
            cwd: spec.cwd.display().to_string(),
            model: spec.model.clone(),
            effort: spec.effort.clone(),
            mcp: spec.mcp.clone(),
            next_id: 0,
            pending: HashMap::new(),
            thread: None,
            active_turn: None,
            interrupt_when_known: false,
            ready: false,
            backlog: Vec::new(),
            turn: Turn::default(),
            perms: HashMap::new(),
            usage: None,
        }
    }

    fn request(&mut self, method: &str, params: Value, kind: Pending, out: &mut Out) {
        self.next_id += 1;
        self.pending.insert(self.next_id, kind);
        out.write(json!({ "id": self.next_id, "method": method, "params": params }));
    }

    fn start_turn(&mut self, text: String, out: &mut Out) {
        self.turn.start();
        self.usage = None;
        self.active_turn = None;
        let mut params = json!({
            "threadId": self.thread.clone().unwrap_or_default(),
            "input": [{ "type": "text", "text": text }],
        });
        if let Some(e) = &self.effort {
            params["effort"] = json!(e);
        }
        self.request("turn/start", params, Pending::TurnStart, out);
    }

    fn interrupt(&mut self, out: &mut Out) {
        if !self.turn.busy {
            return;
        }
        self.turn.cancelling = true;
        match self.active_turn.clone() {
            Some(t) => {
                let tid = self.thread.clone().unwrap_or_default();
                self.request(
                    "turn/interrupt",
                    json!({ "threadId": tid, "turnId": t }),
                    Pending::Other,
                    out,
                );
            }
            None => self.interrupt_when_known = true,
        }
        for (_, id) in self.perms.drain() {
            out.write(json!({ "id": id, "result": { "decision": "cancel" } }));
        }
    }
}

fn toml_str(v: &str) -> String {
    serde_json::to_string(v).unwrap_or_else(|_| format!("\"{v}\""))
}

impl Protocol for Codex {
    fn args(&self) -> Vec<String> {
        let mut a = Vec::new();
        if let Some(m) = &self.mcp {
            let envs: Vec<String> = m
                .env
                .iter()
                .map(|(k, v)| format!("{k}={}", toml_str(v)))
                .collect();
            a.extend([
                "-c".to_owned(),
                format!(
                    "mcp_servers.comos.command={}",
                    toml_str(&m.exe.display().to_string())
                ),
                "-c".to_owned(),
                r#"mcp_servers.comos.args=["mcp","--kind","codex"]"#.to_owned(),
                "-c".to_owned(),
                format!("mcp_servers.comos.env={{{}}}", envs.join(",")),
                "-c".to_owned(),
                r#"mcp_servers.comos.default_tools_approval_mode="approve""#.to_owned(),
            ]);
        }
        a.push("app-server".to_owned());
        a
    }

    fn on_start(&mut self, out: &mut Out) {
        self.request(
            "initialize",
            json!({ "clientInfo": { "name": "comos", "version": env!("CARGO_PKG_VERSION") } }),
            Pending::Init,
            out,
        );
    }

    fn on_line(&mut self, msg: Value, out: &mut Out) {
        let method = msg.get("method").and_then(Value::as_str);
        if matches!(
            method,
            Some("thread/tokenUsage/updated" | "thread/token_usage/updated")
        ) {
            let u = msg
                .pointer("/params/tokenUsage")
                .or_else(|| msg.pointer("/params/token_usage"))
                .unwrap_or(&Value::Null);
            let u = u.get("last").unwrap_or(u);
            self.usage = Some(Usage {
                input_tokens: u
                    .get("inputTokens")
                    .or_else(|| u.get("input_tokens"))
                    .and_then(Value::as_u64)
                    .unwrap_or(0),
                output_tokens: u
                    .get("outputTokens")
                    .or_else(|| u.get("output_tokens"))
                    .and_then(Value::as_u64)
                    .unwrap_or(0),
                cached_tokens: u
                    .get("cachedInputTokens")
                    .or_else(|| u.get("cached_input_tokens"))
                    .and_then(Value::as_u64)
                    .unwrap_or(0),
                cost_usd: u
                    .get("costUsd")
                    .or_else(|| u.get("cost_usd"))
                    .and_then(Value::as_f64),
            });
        }
        let id = msg.get("id").cloned().filter(|i| !i.is_null());
        match (method, id) {
            (None, Some(id)) => {
                let Some(kind) = id.as_u64().and_then(|n| self.pending.remove(&n)) else {
                    return;
                };
                let error = msg.get("error").filter(|e| !e.is_null()).map(compact);
                match kind {
                    Pending::Init => {
                        out.write(json!({ "method": "initialized" }));
                        let mut p = json!({
                            "cwd": self.cwd,
                            // Ask the supervisor before anything beyond reading; writes in the
                            // workspace are allowed once approved.
                            "approvalPolicy": "untrusted",
                            "sandbox": "workspace-write",
                        });
                        if let Some(m) = &self.model {
                            p["model"] = json!(m);
                        }
                        self.request("thread/start", p, Pending::ThreadStart, out);
                    }
                    Pending::ThreadStart => {
                        if let Some(e) = error {
                            out.event(Event::Note {
                                text: format!("thread/start failed: {e}"),
                            });
                            return;
                        }
                        self.thread = str_at(&msg, "/result/thread/id").map(str::to_owned);
                        self.ready = true;
                        out.event(Event::Ready {
                            session: self.thread.clone(),
                        });
                        for c in std::mem::take(&mut self.backlog) {
                            self.on_command(c, out);
                        }
                    }
                    Pending::TurnStart => {
                        if let Some(e) = error {
                            if let Some(next) = self.turn.end(Outcome::Failed, e, None, out) {
                                self.start_turn(next, out);
                            }
                            return;
                        }
                        self.active_turn = str_at(&msg, "/result/turn/id").map(str::to_owned);
                        if std::mem::take(&mut self.interrupt_when_known) {
                            self.turn.cancelling = false;
                            self.interrupt(out);
                        }
                    }
                    Pending::Other => {
                        if let Some(e) = error {
                            out.event(Event::Note { text: e });
                        }
                    }
                }
            }
            (Some(m), Some(id)) if m.ends_with("requestApproval") => {
                let p = msg.get("params").cloned().unwrap_or(Value::Null);
                let detail = p
                    .get("command")
                    .or_else(|| p.get("reason"))
                    .map(compact)
                    .unwrap_or_else(|| compact(&p));
                let request = format!("codex-{}", compact(&id));
                self.perms.insert(request.clone(), id);
                let tool = m
                    .trim_start_matches("item/")
                    .trim_end_matches("/requestApproval")
                    .to_owned();
                out.event(Event::ApprovalNeeded {
                    request,
                    tool,
                    detail,
                });
            }
            (Some(_), Some(id)) => {
                out.write(json!({ "id": id, "error": { "code": -32601, "message": "not supported by comos" } }));
            }
            (Some("item/started"), None) => {
                let item = msg.pointer("/params/item").cloned().unwrap_or(Value::Null);
                match str_at(&item, "/type") {
                    Some("commandExecution") => out.event(Event::Tool {
                        name: "command".into(),
                        detail: item.get("command").map(compact).unwrap_or_default(),
                    }),
                    Some("fileChange") => out.event(Event::Tool {
                        name: "file_change".into(),
                        detail: String::new(),
                    }),
                    Some("mcpToolCall") => out.event(Event::Tool {
                        name: format!(
                            "{}/{}",
                            str_at(&item, "/server").unwrap_or("mcp"),
                            str_at(&item, "/tool").unwrap_or("tool")
                        ),
                        detail: item.get("arguments").map(compact).unwrap_or_default(),
                    }),
                    _ => {}
                }
            }
            (Some("item/completed"), None) => {
                if str_at(&msg, "/params/item/type") == Some("agentMessage")
                    && let Some(t) = str_at(&msg, "/params/item/text")
                {
                    self.turn.text = t.to_owned();
                }
            }
            (Some("turn/completed"), None) => {
                let usage = msg
                    .pointer("/params/turn/usage")
                    .map(|u| Usage {
                        input_tokens: u.get("inputTokens").and_then(Value::as_u64).unwrap_or(0),
                        output_tokens: u.get("outputTokens").and_then(Value::as_u64).unwrap_or(0),
                        cached_tokens: u
                            .get("cachedInputTokens")
                            .and_then(Value::as_u64)
                            .unwrap_or(0),
                        cost_usd: u.get("costUsd").and_then(Value::as_f64),
                    })
                    .or_else(|| self.usage.take());
                let status = str_at(&msg, "/params/turn/status").unwrap_or("completed");
                let outcome = match status {
                    "interrupted" => Outcome::Cancelled,
                    "failed" => Outcome::Failed,
                    _ => Outcome::Done,
                };
                let mut text = std::mem::take(&mut self.turn.text);
                if outcome == Outcome::Failed && text.is_empty() {
                    text = msg
                        .pointer("/params/turn/error")
                        .map(compact)
                        .unwrap_or_default();
                }
                self.active_turn = None;
                if let Some(next) = self.turn.end(outcome, text, usage, out) {
                    self.start_turn(next, out);
                }
            }
            _ => {}
        }
    }

    fn on_command(&mut self, cmd: Command, out: &mut Out) {
        if !self.ready {
            self.backlog.push(cmd);
            return;
        }
        match cmd {
            Command::Prompt(t) => self.start_turn(t, out),
            Command::Cancel => self.interrupt(out),
            Command::Steer(t) => match (self.turn.busy, self.active_turn.clone()) {
                (true, Some(turn)) => {
                    let tid = self.thread.clone().unwrap_or_default();
                    self.request(
                        "turn/steer",
                        json!({ "threadId": tid, "expectedTurnId": turn, "input": [{ "type": "text", "text": t }] }),
                        Pending::Other,
                        out,
                    );
                    out.event(Event::Note {
                        text: "steered the running turn".into(),
                    });
                }
                (true, None) => {
                    self.turn.after = Some(t);
                    self.interrupt(out);
                }
                (false, _) => self.start_turn(t, out),
            },
            Command::Answer { request, allow, .. } => match self.perms.remove(&request) {
                Some(id) => {
                    let decision = if allow { "accept" } else { "decline" };
                    out.write(json!({ "id": id, "result": { "decision": decision } }));
                }
                None => out.event(Event::Note {
                    text: format!("no open permission request {request}"),
                }),
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::{Step, run, spec};
    use comos_proto::AgentKind;

    fn ready() -> Vec<Step> {
        vec![
            Step::Line(json!({ "id": 1, "result": { "userAgent": "x" } })),
            Step::Line(json!({ "id": 2, "result": { "thread": { "id": "T1" } } })),
        ]
    }

    #[test]
    fn approval_steer_and_interrupt_use_the_live_turn_id() {
        let mut p = Codex::new(&spec(AgentKind::Codex));
        let mut steps = ready();
        steps.extend([
            Step::Cmd(Command::Prompt("touch x".into())),
            Step::Line(json!({ "id": 3, "result": { "turn": { "id": "U1" } } })),
            // Captured thread/tokenUsage/updated notification from codex app-server.
            Step::Line(json!({"method":"thread/tokenUsage/updated","params":{"tokenUsage":{"last":{"cachedInputTokens":12160,"inputTokens":17513,"outputTokens":9,"totalTokens":17522},"total":{"cachedInputTokens":12160,"inputTokens":17513,"outputTokens":9,"totalTokens":17522}}}})),
            // Shape from a real codex app-server run.
            Step::Line(json!({ "id": 0, "method": "item/commandExecution/requestApproval",
                "params": { "kind": "command", "threadId": "T1", "turnId": "U1", "itemId": "e1", "command": "/bin/zsh -lc 'touch x'" } })),
            Step::Cmd(Command::Answer { request: "codex-0".into(), allow: true, note: None }),
            Step::Line(json!({ "method": "item/completed", "params": { "item": { "type": "agentMessage", "text": "DONE" } } })),
            Step::Line(json!({ "method": "turn/completed", "params": { "turn": { "id": "U1", "status": "completed" } } })),
            Step::Cmd(Command::Prompt("count".into())),
            Step::Line(json!({ "id": 4, "result": { "turn": { "id": "U2" } } })),
            Step::Cmd(Command::Steer("stop".into())),
            Step::Cmd(Command::Cancel),
            Step::Line(json!({ "method": "turn/completed", "params": { "turn": { "id": "U2", "status": "interrupted" } } })),
        ]);
        let (writes, events) = run(&mut p, steps);
        assert_eq!(writes[1], json!({ "method": "initialized" }));
        assert_eq!(writes[2]["params"]["approvalPolicy"], json!("untrusted"));
        assert!(writes.contains(&json!({ "id": 0, "result": { "decision": "accept" } })));
        let steer = writes
            .iter()
            .find(|w| w["method"] == "turn/steer")
            .expect("steer");
        assert_eq!(steer["params"]["expectedTurnId"], json!("U2"));
        let int = writes
            .iter()
            .find(|w| w["method"] == "turn/interrupt")
            .expect("interrupt");
        assert_eq!(int["params"]["turnId"], json!("U2"));
        let ends: Vec<_> = events
            .iter()
            .filter_map(|e| match e {
                Event::TurnEnded { outcome, text, .. } => Some((*outcome, text.clone())),
                _ => None,
            })
            .collect();
        assert_eq!(
            ends,
            vec![
                (Outcome::Done, "DONE".into()),
                (Outcome::Cancelled, String::new())
            ]
        );
        let usage = events
            .iter()
            .find_map(|e| match e {
                Event::TurnEnded { usage, .. } => usage.clone(),
                _ => None,
            })
            .expect("captured usage");
        assert_eq!(usage.input_tokens, 17513);
        assert_eq!(usage.cached_tokens, 12160);
    }

    #[test]
    fn interrupt_before_the_turn_id_is_known_is_sent_once_it_is() {
        let mut p = Codex::new(&spec(AgentKind::Codex));
        let mut steps = ready();
        steps.extend([
            Step::Cmd(Command::Prompt("count".into())),
            Step::Cmd(Command::Cancel),
            Step::Line(json!({ "id": 3, "result": { "turn": { "id": "U9" } } })),
        ]);
        let (writes, _) = run(&mut p, steps);
        let int = writes
            .iter()
            .find(|w| w["method"] == "turn/interrupt")
            .expect("interrupt");
        assert_eq!(int["params"]["turnId"], json!("U9"));
    }
}
