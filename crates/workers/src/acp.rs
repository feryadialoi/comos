//! ACP (Agent Client Protocol) client for `agy acp` and `opencode acp`.
//!
//! Checked against both on 2026-11-27: `initialize`, `session/new` (with `mcpServers`),
//! `session/prompt` returning `stopReason`, `session/update` notifications, the
//! `session/request_permission` request, and the `session/cancel` notification.
//! Model: agy takes `session/set_model`; opencode has no such method and takes
//! `session/set_config_option` with `configId: "model"`.

use std::collections::{HashMap, VecDeque};

use comos_proto::AgentKind;
use serde_json::{Value, json};

use crate::{Command, Event, Out, Outcome, Protocol, Spec, Turn, Usage, compact, count, str_at, text_of};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Pending {
    Init,
    NewSession,
    SetModel,
    Prompt,
    LoadSession,
}

pub struct Acp {
    kind: AgentKind,
    cwd: String,
    model: Option<String>,
    resume: Option<String>,
    can_load: bool,
    mcp: Option<crate::Mcp>,
    next_id: u64,
    pending: HashMap<u64, Pending>,
    session: Option<String>,
    ready: bool,
    backlog: VecDeque<Command>,
    turn: Turn,
    /// Permission request id (as text) -> (JSON-RPC id, options offered).
    perms: HashMap<String, (Value, Vec<Value>)>,
    /// Session cost in USD from `usage_update` (cumulative in ACP), and how much of it
    /// earlier turns already took.
    session_cost: Option<f64>,
    billed: f64,
}

impl Acp {
    pub fn new(spec: &Spec) -> Self {
        Acp {
            kind: spec.kind,
            cwd: spec.cwd.display().to_string(),
            model: spec.model.clone(),
            resume: spec.resume.clone(),
            can_load: false,
            mcp: spec.mcp.clone(),
            next_id: 0,
            pending: HashMap::new(),
            session: None,
            ready: false,
            backlog: VecDeque::new(),
            turn: Turn::default(),
            perms: HashMap::new(),
            session_cost: None,
            billed: 0.0,
        }
    }

    fn request(&mut self, method: &str, params: Value, kind: Pending, out: &mut Out) {
        self.next_id += 1;
        self.pending.insert(self.next_id, kind);
        out.write(
            json!({ "jsonrpc": "2.0", "id": self.next_id, "method": method, "params": params }),
        );
    }

    fn become_ready(&mut self, out: &mut Out) {
        self.ready = true;
        out.event(Event::Ready {
            session: self.session.clone(),
        });
        while let Some(c) = self.backlog.pop_front() {
            self.on_command(c, out);
        }
    }

    fn prompt(&mut self, text: String, out: &mut Out) {
        let sid = self.session.clone().unwrap_or_default();
        self.turn.start();
        self.request(
            "session/prompt",
            json!({ "sessionId": sid, "prompt": [{ "type": "text", "text": text }] }),
            Pending::Prompt,
            out,
        );
    }

    /// The usage in a `session/prompt` response: per turn, thoughts counted apart from output.
    fn turn_usage(&mut self, response: &Value) -> Option<Usage> {
        let u = response.pointer("/result/usage")?;
        let cost_usd = self.session_cost.map(|total| {
            let turn = (total - self.billed).max(0.0);
            self.billed = self.billed.max(total);
            turn
        });
        Some(Usage {
            input_tokens: count(u, "inputTokens"),
            output_tokens: count(u, "outputTokens") + count(u, "thoughtTokens"),
            cached_tokens: count(u, "cachedReadTokens") + count(u, "cachedWriteTokens"),
            cost_usd,
        })
    }

    fn cancel(&mut self, out: &mut Out) {
        if !self.turn.busy {
            return;
        }
        self.turn.cancelling = true;
        let sid = self.session.clone().unwrap_or_default();
        out.write(
            json!({ "jsonrpc": "2.0", "method": "session/cancel", "params": { "sessionId": sid } }),
        );
        // ACP: a cancelled turn's open permission requests are answered `cancelled`.
        for (_, (id, _)) in self.perms.drain() {
            out.write(json!({ "jsonrpc": "2.0", "id": id, "result": { "outcome": { "outcome": "cancelled" } } }));
        }
    }

    fn on_response(&mut self, kind: Pending, msg: &Value, out: &mut Out) {
        let error = msg.get("error").filter(|e| !e.is_null()).map(compact);
        match kind {
            Pending::Init => {
                if let Some(e) = error {
                    out.event(Event::Note {
                        text: format!("initialize failed: {e}"),
                    });
                    return;
                }
                let servers = match &self.mcp {
                    Some(m) => json!([{
                        "name": "comos",
                        "command": m.exe.display().to_string(),
                        "args": ["mcp", "--kind", self.kind.as_str()],
                        "env": m.env.iter().map(|(k, v)| json!({ "name": k, "value": v })).collect::<Vec<_>>(),
                    }]),
                    None => json!([]),
                };
                let cwd = self.cwd.clone();
                self.can_load = msg
                    .pointer("/result/agentCapabilities/loadSession")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                if let Some(session) = self.resume.clone() {
                    if self.can_load {
                        self.request(
                            "session/load",
                            json!({"sessionId": session, "cwd": cwd, "mcpServers": servers}),
                            Pending::LoadSession,
                            out,
                        );
                    } else {
                        out.event(Event::Note {
                            text:
                                "ACP agent does not support loadSession; prior context was not kept"
                                    .into(),
                        });
                        self.request(
                            "session/new",
                            json!({"cwd": cwd, "mcpServers": servers}),
                            Pending::NewSession,
                            out,
                        );
                    }
                } else {
                    self.request(
                        "session/new",
                        json!({"cwd": cwd, "mcpServers": servers}),
                        Pending::NewSession,
                        out,
                    );
                }
            }
            Pending::NewSession => {
                if let Some(e) = error {
                    out.event(Event::Note {
                        text: format!("session/new failed: {e}"),
                    });
                    return;
                }
                self.session = str_at(msg, "/result/sessionId").map(str::to_owned);
                let sid = self.session.clone().unwrap_or_default();
                match self.model.clone() {
                    Some(m) if self.kind == AgentKind::Opencode => self.request(
                        "session/set_config_option",
                        json!({ "sessionId": sid, "configId": "model", "value": m }),
                        Pending::SetModel,
                        out,
                    ),
                    Some(m) => self.request(
                        "session/set_model",
                        json!({ "sessionId": sid, "modelId": m }),
                        Pending::SetModel,
                        out,
                    ),
                    None => self.become_ready(out),
                }
            }
            Pending::LoadSession => {
                if let Some(e) = error {
                    out.event(Event::Note {
                        text: format!("session/load failed: {e}"),
                    });
                    return;
                }
                self.session = self.resume.clone();
                let sid = self.session.clone().unwrap_or_default();
                if let Some(m) = self.model.clone() {
                    if self.kind == AgentKind::Opencode {
                        self.request(
                            "session/set_config_option",
                            json!({"sessionId": sid, "configId": "model", "value": m}),
                            Pending::SetModel,
                            out,
                        );
                    } else {
                        self.request(
                            "session/set_model",
                            json!({"sessionId": sid, "modelId": m}),
                            Pending::SetModel,
                            out,
                        );
                    }
                } else {
                    self.become_ready(out);
                }
            }
            Pending::SetModel => {
                if let Some(e) = error {
                    out.event(Event::Note {
                        text: format!("model not set, using the default: {e}"),
                    });
                }
                self.become_ready(out);
            }
            Pending::Prompt => {
                let text = std::mem::take(&mut self.turn.text);
                let outcome = match (&error, str_at(msg, "/result/stopReason")) {
                    (Some(_), _) => Outcome::Failed,
                    (None, Some("cancelled")) => Outcome::Cancelled,
                    (None, Some("refusal")) => Outcome::Failed,
                    _ => Outcome::Done,
                };
                let text = match error {
                    Some(e) if text.is_empty() => e,
                    _ => text,
                };
                let usage = self.turn_usage(msg);
                if let Some(next) = self.turn.end(outcome, text, usage, out) {
                    self.prompt(next, out);
                }
            }
        }
    }
}

impl Protocol for Acp {
    fn args(&self) -> Vec<String> {
        vec!["acp".into()]
    }

    fn is_busy(&self) -> bool {
        self.turn.busy
    }

    fn on_start(&mut self, out: &mut Out) {
        self.request(
            "initialize",
            json!({
                "protocolVersion": 1,
                // No fs or terminal: the agent uses its own tools, ComOS only relays.
                "clientCapabilities": { "fs": { "readTextFile": false, "writeTextFile": false }, "terminal": false },
                "clientInfo": { "name": "comos", "version": env!("CARGO_PKG_VERSION") },
            }),
            Pending::Init,
            out,
        );
    }

    fn on_line(&mut self, msg: Value, out: &mut Out) {
        let method = msg.get("method").and_then(Value::as_str);
        let id = msg.get("id").cloned().filter(|i| !i.is_null());
        match (method, id) {
            (None, Some(id)) => {
                if let Some(kind) = id.as_u64().and_then(|n| self.pending.remove(&n)) {
                    self.on_response(kind, &msg, out);
                }
            }
            (Some("session/request_permission"), Some(id)) => {
                let call = msg
                    .pointer("/params/toolCall")
                    .cloned()
                    .unwrap_or(Value::Null);
                let tool = str_at(&call, "/title")
                    .or_else(|| str_at(&call, "/name"))
                    .or_else(|| str_at(&call, "/kind"))
                    .unwrap_or("tool")
                    .to_owned();
                let asked = call.get("rawInput").or_else(|| call.get("args"));
                let detail = asked.map(compact).unwrap_or_default();
                let full = asked.map(text_of).unwrap_or_default();
                let options = msg
                    .pointer("/params/options")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                let request = format!("acp-{}", compact(&id));
                self.perms.insert(request.clone(), (id, options));
                out.event(Event::ApprovalNeeded {
                    request,
                    tool,
                    detail,
                    full,
                });
            }
            (Some(_), Some(id)) => {
                // fs/*, terminal/*: not offered in clientCapabilities.
                out.write(json!({ "jsonrpc": "2.0", "id": id, "error": { "code": -32601, "message": "not supported by comos" } }));
            }
            (Some("session/update"), None) => {
                let u = msg
                    .pointer("/params/update")
                    .cloned()
                    .unwrap_or(Value::Null);
                match str_at(&u, "/sessionUpdate") {
                    Some("agent_message_chunk") => {
                        if let Some(t) = str_at(&u, "/content/text") {
                            self.turn.text.push_str(t);
                        }
                    }
                    Some("usage_update") => {
                        if str_at(&u, "/cost/currency") == Some("USD") {
                            self.session_cost = u.pointer("/cost/amount").and_then(Value::as_f64);
                        }
                    }
                    Some("tool_call") => out.event(Event::Tool {
                        name: str_at(&u, "/title")
                            .or_else(|| str_at(&u, "/name"))
                            .unwrap_or("tool")
                            .to_owned(),
                        detail: u
                            .get("rawInput")
                            .or_else(|| u.get("args"))
                            .map(compact)
                            .unwrap_or_default(),
                    }),
                    _ => {}
                }
            }
            _ => {}
        }
    }

    fn on_command(&mut self, cmd: Command, out: &mut Out) {
        if !self.ready {
            self.backlog.push_back(cmd);
            return;
        }
        match cmd {
            Command::Prompt(t) => self.prompt(t, out),
            Command::Cancel => {
                self.turn.after = None;
                self.cancel(out);
            }
            Command::Steer(t) if self.turn.busy => {
                self.turn.after = Some(t);
                self.cancel(out);
            }
            Command::Steer(t) => self.prompt(t, out),
            Command::Answer { request, allow, .. } => {
                let Some((id, options)) = self.perms.remove(&request) else {
                    out.event(Event::Note {
                        text: format!("no open permission request {request}"),
                    });
                    return;
                };
                let want = if allow { "allow" } else { "reject" };
                let pick = options
                    .iter()
                    .find(|o| str_at(o, "/kind").is_some_and(|k| k == format!("{want}_once")))
                    .or_else(|| {
                        options
                            .iter()
                            .find(|o| str_at(o, "/kind").is_some_and(|k| k.starts_with(want)))
                    });
                let result = match pick.and_then(|o| str_at(o, "/optionId")) {
                    Some(option) => {
                        json!({ "outcome": { "outcome": "selected", "optionId": option } })
                    }
                    None => json!({ "outcome": { "outcome": "cancelled" } }),
                };
                out.write(json!({ "jsonrpc": "2.0", "id": id, "result": result }));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::{Step, captured, run, spec, usage, usages};

    fn handshake(kind: AgentKind) -> Vec<Step> {
        vec![
            Step::Line(json!({ "jsonrpc": "2.0", "id": 1, "result": { "protocolVersion": 1 } })),
            Step::Line(json!({ "jsonrpc": "2.0", "id": 2, "result": { "sessionId": "S1" } })),
            Step::Line(
                json!({ "jsonrpc": "2.0", "id": 3, "result": if kind == AgentKind::Opencode { json!({ "configOptions": [] }) } else { json!(null) } }),
            ),
        ]
    }

    #[test]
    fn sets_the_model_the_way_each_agent_accepts() {
        for (kind, method) in [
            (AgentKind::Agy, "session/set_model"),
            (AgentKind::Opencode, "session/set_config_option"),
        ] {
            let mut p = Acp::new(&spec(kind));
            let (writes, events) = run(&mut p, handshake(kind));
            assert_eq!(writes[2]["method"], json!(method), "{kind}");
            assert_eq!(
                events,
                vec![Event::Ready {
                    session: Some("S1".into())
                }]
            );
        }
    }

    #[test]
    fn prompt_permission_and_cancel() {
        let mut p = Acp::new(&spec(AgentKind::Agy));
        let mut steps = handshake(AgentKind::Agy);
        steps.extend([
            Step::Cmd(Command::Prompt("touch x".into())),
            // Shapes from a real `agy acp` run.
            Step::Line(json!({ "jsonrpc": "2.0", "method": "session/update", "params": { "sessionId": "S1",
                "update": { "sessionUpdate": "tool_call", "toolCallId": "c1", "name": "run_command", "args": { "CommandLine": "touch x" } } } })),
            Step::Line(json!({ "jsonrpc": "2.0", "id": 7, "method": "session/request_permission", "params": { "sessionId": "S1",
                "toolCall": { "toolCallId": "c1", "name": "run_command", "args": { "CommandLine": "touch x" } },
                "options": [ { "optionId": "allow", "name": "Allow", "kind": "allow_once" }, { "optionId": "deny", "name": "Deny", "kind": "reject_once" } ] } })),
            Step::Cmd(Command::Answer { request: "acp-7".into(), allow: true, note: None }),
            Step::Line(json!({ "jsonrpc": "2.0", "method": "session/update", "params": { "sessionId": "S1",
                "update": { "sessionUpdate": "agent_message_chunk", "content": { "type": "text", "text": "done" } } } })),
            Step::Line(json!({ "jsonrpc": "2.0", "id": 4, "result": { "stopReason": "end_turn" } })),
            Step::Cmd(Command::Prompt("count".into())),
            Step::Cmd(Command::Cancel),
            Step::Line(json!({ "jsonrpc": "2.0", "id": 5, "result": { "stopReason": "cancelled" } })),
        ]);
        let (writes, events) = run(&mut p, steps);
        assert!(writes.contains(&json!({ "jsonrpc": "2.0", "id": 7, "result": { "outcome": { "outcome": "selected", "optionId": "allow" } } })));
        assert!(writes.iter().any(|w| w["method"] == "session/cancel"));
        assert!(events.contains(&Event::ApprovalNeeded {
            request: "acp-7".into(),
            tool: "run_command".into(),
            detail: r#"{"CommandLine":"touch x"}"#.into(),
            full: r#"{"CommandLine":"touch x"}"#.into(),
        }));
        let ends: Vec<_> = events
            .iter()
            .filter(|e| matches!(e, Event::TurnEnded { .. }))
            .collect();
        assert_eq!(
            ends,
            vec![
                &Event::TurnEnded {
                    outcome: Outcome::Done,
                    text: "done".into(),
                    usage: None,
                },
                &Event::TurnEnded {
                    outcome: Outcome::Cancelled,
                    text: String::new(),
                    usage: None,
                },
            ]
        );
    }

    #[test]
    fn commands_before_ready_wait_for_the_session() {
        let mut p = Acp::new(&spec(AgentKind::Agy));
        let mut steps = vec![Step::Cmd(Command::Prompt("early".into()))];
        steps.extend(handshake(AgentKind::Agy));
        let (writes, _) = run(&mut p, steps);
        assert_eq!(
            writes.last().map(|w| w["method"].clone()),
            Some(json!("session/prompt"))
        );
    }

    #[test]
    fn passes_comos_as_a_session_mcp_server() {
        let mut s = spec(AgentKind::Opencode);
        s.mcp = Some(crate::Mcp {
            exe: "/bin/comos".into(),
            env: vec![("COMOS_HOME".into(), "/h".into())],
        });
        let mut p = Acp::new(&s);
        let (writes, _) = run(
            &mut p,
            vec![Step::Line(
                json!({ "jsonrpc": "2.0", "id": 1, "result": {} }),
            )],
        );
        let servers = &writes[1]["params"]["mcpServers"][0];
        assert_eq!(servers["command"], json!("/bin/comos"));
        assert_eq!(servers["args"], json!(["mcp", "--kind", "opencode"]));
        assert_eq!(
            servers["env"],
            json!([{ "name": "COMOS_HOME", "value": "/h" }])
        );
    }

    fn two_captured_turns(kind: AgentKind, jsonl: &str) -> Vec<Option<Usage>> {
        let mut p = Acp::new(&spec(kind));
        let mut steps = handshake(kind);
        for line in captured(jsonl) {
            // The captured responses answer requests 4 and 5, the first two prompts.
            if line.get("id").is_some() {
                steps.push(Step::Line(line));
                steps.push(Step::Cmd(Command::Prompt("next".into())));
            } else {
                steps.push(Step::Line(line));
            }
        }
        steps.insert(3, Step::Cmd(Command::Prompt("first".into())));
        usages(&run(&mut p, steps).1)
    }

    #[test]
    fn usage_from_captured_agy_responses() {
        assert_eq!(
            two_captured_turns(
                AgentKind::Agy,
                include_str!("../tests/fixtures/agy-usage.jsonl")
            ),
            [
                Some(usage(14_015, 37, 9_814, None)),
                Some(usage(2_107, 1, 9_931, None)),
            ]
        );
    }

    #[test]
    fn usage_from_captured_opencode_responses_with_thoughts_and_cost() {
        assert_eq!(
            two_captured_turns(
                AgentKind::Opencode,
                include_str!("../tests/fixtures/opencode-usage.jsonl")
            ),
            [
                Some(usage(4, 61 + 109, 36_633, Some(0.0))),
                Some(usage(4, 5, 20_367, Some(0.0))),
            ]
        );
    }

    #[test]
    fn resumes_when_supported_and_notes_context_loss_when_not() {
        for (capabilities, expected) in [
            (json!({"loadSession": true}), "session/load"),
            (json!({}), "session/new"),
        ] {
            let mut s = spec(AgentKind::Agy);
            s.resume = Some("S-old".into());
            let mut p = Acp::new(&s);
            let (writes, events) = run(
                &mut p,
                vec![Step::Line(
                    json!({"jsonrpc":"2.0","id":1,"result":{"agentCapabilities":capabilities}}),
                )],
            );
            assert_eq!(writes[1]["method"], json!(expected));
            if expected == "session/new" {
                assert!(events.iter().any(
                    |e| matches!(e, Event::Note { text } if text.contains("context was not kept"))
                ));
            }
        }
    }
}
