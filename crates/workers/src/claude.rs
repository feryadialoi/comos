//! Claude Code as a persistent worker: `claude -p` with stream-json in and out.
//!
//! Checked on 2026-11-27: an `initialize` control request answered by a `control_response`;
//! user messages start turns and each turn ends with one `result`; an `interrupt` control
//! request stops the running turn and the session takes the next message; with
//! `--permission-prompt-tool stdio` a gated tool call arrives as a `can_use_tool` control request
//! (`--permission-prompts host` alone denied it without asking). A user message sent mid-turn is
//! queued until the turn ends, so steering interrupts first.

use std::collections::HashMap;

use serde_json::{Value, json};

use crate::{Command, Event, Out, Outcome, Protocol, Spec, Turn, Usage, compact, count, str_at, text_of};

pub struct Claude {
    model: Option<String>,
    effort: Option<String>,
    mcp: Option<crate::Mcp>,
    resume: Option<String>,
    session: Option<String>,
    ready: bool,
    backlog: Vec<Command>,
    turn: Turn,
    next: u64,
    /// can_use_tool request id -> the tool input, echoed back on allow.
    perms: HashMap<String, Value>,
    /// `total_cost_usd` of the last `result`: it sums the whole session.
    session_cost: f64,
}

impl Claude {
    pub fn new(spec: &Spec) -> Self {
        Claude {
            model: spec.model.clone(),
            effort: spec.effort.clone(),
            mcp: spec.mcp.clone(),
            resume: spec.resume.clone(),
            session: None,
            ready: false,
            backlog: Vec::new(),
            turn: Turn::default(),
            next: 0,
            perms: HashMap::new(),
            session_cost: 0.0,
        }
    }

    fn user(&mut self, text: String, out: &mut Out) {
        self.turn.start();
        out.write(json!({
            "type": "user",
            "message": { "role": "user", "content": text },
            "parent_tool_use_id": null,
            "session_id": "",
        }));
    }

    /// The usage of the turn that this `result` ends. Its token counts are per turn.
    fn turn_usage(&mut self, result: &Value) -> Option<Usage> {
        let u = result.get("usage")?;
        let cost_usd = result
            .get("total_cost_usd")
            .and_then(Value::as_f64)
            .map(|total| {
                let turn = (total - self.session_cost).max(0.0);
                self.session_cost = self.session_cost.max(total);
                turn
            });
        Some(Usage {
            input_tokens: count(u, "input_tokens"),
            output_tokens: count(u, "output_tokens"),
            cached_tokens: count(u, "cache_read_input_tokens")
                + count(u, "cache_creation_input_tokens"),
            cost_usd,
        })
    }

    fn interrupt(&mut self, out: &mut Out) {
        if !self.turn.busy {
            return;
        }
        self.turn.cancelling = true;
        self.next += 1;
        out.write(json!({
            "type": "control_request",
            "request_id": format!("comos-int-{}", self.next),
            "request": { "subtype": "interrupt" },
        }));
        for (id, _) in self.perms.drain() {
            out.write(deny(&id, "the task was cancelled"));
        }
    }
}

fn deny(id: &str, why: &str) -> Value {
    json!({ "type": "control_response", "response": { "subtype": "success", "request_id": id,
        "response": { "behavior": "deny", "message": why } } })
}

fn approval_detail(input: &Value) -> String {
    let full = compact(input);
    if full.chars().count() <= 300 || !full.ends_with("...") {
        return full;
    }
    if let Some(obj) = input.as_object() {
        for key in ["file_path", "notebook_path"] {
            if let Some(p) = obj.get(key).and_then(Value::as_str) {
                return json!({ key: p }).to_string();
            }
        }
        if let Some(cmd) = obj.get("command").and_then(Value::as_str)
            && cmd.chars().count() <= 2000
        {
            return json!({ "command": cmd }).to_string();
        }
    }
    full
}

impl Protocol for Claude {
    fn is_busy(&self) -> bool {
        self.turn.busy
    }

    fn args(&self) -> Vec<String> {
        let mut a: Vec<String> = [
            "-p",
            "--input-format",
            "stream-json",
            "--output-format",
            "stream-json",
            "--verbose",
            "--permission-prompt-tool",
            "stdio",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        if let Some(m) = &self.model {
            a.extend(["--model".into(), m.clone()]);
        }
        if let Some(s) = &self.resume {
            a.extend(["--resume".into(), s.clone()]);
        }
        if let Some(e) = &self.effort {
            a.extend(["--effort".into(), e.clone()]);
        }
        if let Some(m) = &self.mcp {
            let env: serde_json::Map<String, Value> =
                m.env.iter().map(|(k, v)| (k.clone(), json!(v))).collect();
            let cfg = json!({ "mcpServers": { "comos": {
                "command": m.exe.display().to_string(),
                "args": ["mcp", "--kind", "claude"],
                "env": env,
            }}});
            a.extend(["--mcp-config".into(), cfg.to_string()]);
            a.extend(["--allowedTools".into(), "mcp__comos".into()]);
        }
        a
    }

    fn on_start(&mut self, out: &mut Out) {
        out.write(json!({
            "type": "control_request",
            "request_id": "comos-init",
            "request": { "subtype": "initialize", "hooks": null },
        }));
    }

    fn on_line(&mut self, msg: Value, out: &mut Out) {
        match str_at(&msg, "/type") {
            Some("control_response")
                if str_at(&msg, "/response/request_id") == Some("comos-init") =>
            {
                self.ready = true;
                // The model is only told by `system`/`init`, after the first prompt.
                out.event(Event::Ready {
                    session: self.session.clone(),
                    model: None,
                });
                for c in std::mem::take(&mut self.backlog) {
                    self.on_command(c, out);
                }
            }
            Some("control_request") => {
                let id = str_at(&msg, "/request_id").unwrap_or("").to_owned();
                let req = msg.get("request").cloned().unwrap_or(Value::Null);
                if str_at(&req, "/subtype") == Some("can_use_tool") {
                    let input = req.get("input").cloned().unwrap_or(json!({}));
                    out.event(Event::ApprovalNeeded {
                        request: id.clone(),
                        tool: str_at(&req, "/tool_name").unwrap_or("tool").to_owned(),
                        detail: approval_detail(&input),
                        full: text_of(&input),
                    });
                    self.perms.insert(id, input);
                } else {
                    out.write(
                        json!({ "type": "control_response", "response": { "subtype": "error",
                        "request_id": id, "error": "not supported by comos" } }),
                    );
                }
            }
            Some("assistant") => {
                let blocks = msg
                    .pointer("/message/content")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                for b in blocks {
                    if str_at(&b, "/type") == Some("tool_use") {
                        out.event(Event::Tool {
                            name: str_at(&b, "/name").unwrap_or("tool").to_owned(),
                            detail: b.get("input").map(compact).unwrap_or_default(),
                        });
                    }
                }
            }
            Some("system") if str_at(&msg, "/subtype") == Some("init") => {
                if let Some(sid) = str_at(&msg, "/session_id") {
                    self.session = Some(sid.to_owned());
                    out.event(Event::Ready {
                        session: self.session.clone(),
                        model: str_at(&msg, "/model").map(str::to_owned),
                    });
                    out.event(Event::Note {
                        text: format!("session {sid}"),
                    });
                }
            }
            Some("result") => {
                let failed = msg
                    .get("is_error")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let text = str_at(&msg, "/result").unwrap_or("").to_owned();
                let usage = self.turn_usage(&msg);
                // An interrupted turn ends with is_error: true; it was cancelled, not failed.
                let outcome = match (self.turn.cancelling, failed) {
                    (true, _) => Outcome::Cancelled,
                    (false, true) => Outcome::Failed,
                    (false, false) => Outcome::Done,
                };
                if let Some(next) = self.turn.end(outcome, text, usage, out) {
                    self.user(next, out);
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
            Command::Prompt(t) => self.user(t, out),
            Command::Cancel => {
                self.turn.after = None;
                self.interrupt(out);
            }
            Command::Steer(t) if self.turn.busy => {
                self.turn.after = Some(t);
                self.interrupt(out);
            }
            Command::Steer(t) => self.user(t, out),
            Command::Answer {
                request,
                allow,
                note,
            } => match self.perms.remove(&request) {
                Some(input) if allow => {
                    out.write(json!({ "type": "control_response", "response": {
                    "subtype": "success", "request_id": request,
                    "response": { "behavior": "allow", "updatedInput": input } } }))
                }
                Some(_) => out.write(deny(
                    &request,
                    note.as_deref().unwrap_or("denied by the supervisor"),
                )),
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
    use crate::tests::{Step, captured, run, spec, usage, usages};
    use comos_proto::AgentKind;

    #[test]
    fn uses_the_stdio_permission_tool() {
        let a = Claude::new(&spec(AgentKind::Claude)).args();
        assert!(
            a.windows(2)
                .any(|w| w == ["--permission-prompt-tool", "stdio"]),
            "{a:?}"
        );
        assert!(a.windows(2).any(|w| w == ["--model", "m1"]));
    }

    /// The policy needs all of a long request; only the display copy is cut.
    #[test]
    fn a_long_request_is_cut_for_display_but_kept_whole() {
        let mut p = Claude::new(&spec(AgentKind::Claude));
        let script = format!("cat > notes.txt <<'EOF'\n{}\nEOF", "x".repeat(3000));
        let (_, events) = run(
            &mut p,
            vec![
                Step::Cmd(Command::Prompt("write".into())),
                Step::Line(
                    json!({ "type": "control_response", "response": { "subtype": "success", "request_id": "comos-init", "response": {} } }),
                ),
                Step::Line(
                    json!({ "type": "control_request", "request_id": "r1", "request": { "subtype": "can_use_tool",
                "tool_name": "Bash", "input": { "command": script }, "tool_use_id": "t1" } }),
                ),
            ],
        );
        let (detail, full) = events
            .iter()
            .find_map(|e| match e {
                Event::ApprovalNeeded { detail, full, .. } => Some((detail, full)),
                _ => None,
            })
            .expect("approval");
        assert!(detail.chars().count() < 400, "{}", detail.len());
        let v: Value = serde_json::from_str(full).expect("whole json");
        assert_eq!(v["command"], json!(script));
    }

    #[test]
    fn approval_round_trip_and_interrupt() {
        let mut p = Claude::new(&spec(AgentKind::Claude));
        let (writes, events) = run(
            &mut p,
            vec![
                Step::Cmd(Command::Prompt("touch x".into())),
                Step::Line(
                    json!({ "type": "control_response", "response": { "subtype": "success", "request_id": "comos-init", "response": {} } }),
                ),
                // Shape from a real run with --permission-prompt-tool stdio.
                Step::Line(
                    json!({ "type": "control_request", "request_id": "r1", "request": { "subtype": "can_use_tool",
                "tool_name": "Bash", "input": { "command": "touch x" }, "tool_use_id": "t1" } }),
                ),
                Step::Cmd(Command::Answer {
                    request: "r1".into(),
                    allow: true,
                    note: None,
                }),
                Step::Line(
                    json!({ "type": "result", "subtype": "success", "is_error": false, "result": "DONE" }),
                ),
                Step::Cmd(Command::Prompt("count".into())),
                Step::Cmd(Command::Cancel),
                Step::Line(
                    json!({ "type": "result", "subtype": "error_during_execution", "is_error": true, "result": "" }),
                ),
            ],
        );
        assert_eq!(
            writes[1]["type"],
            json!("user"),
            "prompt waits for initialize"
        );
        assert!(writes.iter().any(|w| w["response"]["response"]
            == json!({ "behavior": "allow", "updatedInput": { "command": "touch x" } })));
        assert!(
            writes
                .iter()
                .any(|w| w["request"]["subtype"] == json!("interrupt"))
        );
        let ends: Vec<_> = events
            .iter()
            .filter_map(|e| match e {
                Event::TurnEnded { outcome, .. } => Some(*outcome),
                _ => None,
            })
            .collect();
        assert_eq!(ends, vec![Outcome::Done, Outcome::Cancelled]);
    }

    #[test]
    fn the_model_comes_from_the_captured_init_line() {
        let mut p = Claude::new(&spec(AgentKind::Claude));
        let line = captured(include_str!("../tests/fixtures/claude-model.jsonl")).remove(0);
        let (_, events) = run(&mut p, vec![Step::Line(line)]);
        assert!(events.contains(&Event::Ready {
            session: Some("9e0755f6-7b89-423a-81db-12ca7fc15651".into()),
            model: Some("claude-haiku-5-5".into()),
        }));
    }

    #[test]
    fn usage_from_captured_result_lines_with_the_cost_of_each_turn() {
        let mut p = Claude::new(&spec(AgentKind::Claude));
        let mut steps = vec![Step::Line(
            json!({ "type": "control_response", "response": { "subtype": "success", "request_id": "comos-init", "response": {} } }),
        )];
        for line in captured(include_str!("../tests/fixtures/claude-usage.jsonl")) {
            steps.extend([Step::Cmd(Command::Prompt("p".into())), Step::Line(line)]);
        }
        let got = usages(&run(&mut p, steps).1);
        // The second line reports total_cost_usd 0.01144701 for the session.
        let second = 0.01144701 - 0.01016265;
        assert_eq!(
            got,
            [
                Some(usage(4, 116, 115_054, Some(0.01016265))),
                Some(usage(2, 5, 63_262, Some(second))),
            ]
        );
    }
}
