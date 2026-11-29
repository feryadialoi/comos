//! `comos events` (DESIGN.md section 9.8): one feed of every worker's events. A real daemon and
//! a shell script that speaks claude's stream-json protocol, no mocks.

mod common;

use std::io::{BufRead, BufReader};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use comos_daemon::{Client, Paths};
use serde_json::{Value, json};
use time::format_description::well_known::Rfc3339;
use time::{OffsetDateTime, UtcOffset};

struct ChildGuard(Child);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// A worker that plays four turns: three permission requests (the last one a push, which the
/// worktree policy holds), one that waits to be cancelled, one that just ends, and one in
/// which the process dies.
const SCRIPT: &str = r#"#!/bin/sh
say() { printf '%s\n' "$1"; }
ask() {
    say "{\"type\":\"control_request\",\"request_id\":\"$1\",\"request\":{\"subtype\":\"can_use_tool\",\"tool_name\":\"$2\",\"input\":$3}}"
    read -r answer
}
read -r init
say '{"type":"control_response","response":{"subtype":"success","request_id":"comos-init"}}'

read -r prompt || exit 0
say '{"type":"system","subtype":"init","session_id":"c1","model":"claude-haiku-5-5-20991231"}'
ask a1 Bash '{"command":"echo \"hello there\""}'
ask a2 Write '{"file_path":"@CWD@/src/lib.rs","content":"x"}'
ask a3 Bash '{"command":"git push origin main"}'
say '{"type":"result","is_error":false,"result":"All done.\nSecond line"}'

read -r prompt
read -r interrupt
say '{"type":"result","is_error":true,"result":"Stopped early"}'

read -r prompt
say '{"type":"result","is_error":false,"result":"Claims success"}'

read -r prompt
echo "boom went the worker" >&2
exit 3
"#;

fn comos(home: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_comos"));
    cmd.env("COMOS_HOME", home)
        // A zone with no daylight saving and an odd offset, to see that times are local.
        .env("TZ", "Asia/Kolkata")
        .env_remove("COLUMNS");
    cmd
}

fn stdout_of(cmd: &mut Command) -> String {
    let out = cmd.output().expect("run comos");
    assert!(out.status.success(), "{out:?}");
    String::from_utf8(out.stdout).expect("utf8")
}

fn json_lines(text: &str) -> Vec<Value> {
    text.lines()
        .map(|l| serde_json::from_str(l).expect("one JSON object per line"))
        .collect()
}

/// Read the follower's lines into `seen` until one event passes `want`.
fn follow_until(
    lines: &mpsc::Receiver<String>,
    seen: &mut Vec<Value>,
    want: impl Fn(&Value) -> bool,
) -> Value {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        let line = lines
            .recv_timeout(left)
            .unwrap_or_else(|e| panic!("event not followed ({e}); seen: {seen:#?}"));
        let event: Value = serde_json::from_str(&line).expect("JSON line");
        seen.push(event.clone());
        if want(&event) {
            return event;
        }
    }
}

#[test]
fn events_shows_and_follows_what_workers_do() {
    let dir = tempfile::tempdir().expect("tempdir");
    let home = dir.path().join("h");
    let cwd = dir.path().join("proj");
    std::fs::create_dir_all(&home).expect("create home");
    std::fs::create_dir_all(&cwd).expect("create cwd");
    let _guard = common::DaemonGuard::new(&home);

    let script = dir.path().join("worker.sh");
    let body = SCRIPT.replace("@CWD@", cwd.to_str().expect("utf8"));
    std::fs::write(&script, body).expect("write script");
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    std::fs::write(
        home.join("config.toml"),
        format!(
            "[wake]\nenabled = false\n\n[programs]\nclaude = \"{}\"\n",
            script.display()
        ),
    )
    .expect("write config");

    let paths = Paths::new(&home);
    let rt = tokio::runtime::Runtime::new().expect("runtime");
    let exe = Path::new(env!("CARGO_BIN_EXE_comos"));
    rt.block_on(comos_daemon::ensure_running(&paths, exe))
        .expect("start daemon");
    let client = Client::new(paths.clone());
    let call = |method: &str, params: Value| {
        rt.block_on(client.call(method, params))
            .unwrap_or_else(|e| panic!("{method}: {e}"))
    };

    assert_eq!(stdout_of(comos(&home).arg("events")), "");

    // Started before anything happens, so everything it prints was followed.
    let mut follower = ChildGuard(
        comos(&home)
            .args(["events", "--follow", "--json"])
            .stdout(Stdio::piped())
            .spawn()
            .expect("start follower"),
    );
    let out = follower.0.stdout.take().expect("stdout");
    let (tx, lines) = mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(out).lines().map_while(Result::ok) {
            if tx.send(line).is_err() {
                break;
            }
        }
    });
    let mut seen = Vec::new();

    let spawn = json!({ "as": "human", "kind": "claude", "cwd": cwd });
    let worker = call("spawn", spawn.clone())["name"]
        .as_str()
        .expect("worker name")
        .to_owned();
    let dispatch = |prompt: &str, check: Option<&str>| {
        call(
            "dispatch",
            json!({ "as": "human", "worker": worker, "prompt": prompt, "policy": "worktree", "check": check }),
        )["task"]
            .clone()
    };
    let ended = |task: &Value| {
        let task = task.clone();
        move |e: &Value| e["kind"] == "turn_ended" && e["task"] == task
    };

    let first = dispatch("one", Some("echo all 3 tests passed"));
    let ask = follow_until(&lines, &mut seen, |e| e["kind"] == "approval_needed");
    let request = ask["data"]["request_id"].as_str().expect("request id");
    stdout_of(comos(&home).args(["approve", request, "--allow", "--note", "go on"]));
    follow_until(&lines, &mut seen, ended(&first));

    let second = dispatch("two", None);
    call("cancel", json!({ "as": "human", "task": second }));
    follow_until(&lines, &mut seen, ended(&second));

    let third = dispatch("three", Some("echo one test broke; exit 1"));
    follow_until(&lines, &mut seen, ended(&third));

    dispatch("four", None);
    follow_until(&lines, &mut seen, |e| e["kind"] == "exited");

    // The follower saw the model asked for, until the script's init line named the one it runs.
    let reported = json!("claude-haiku-5-5-20991231");
    assert_eq!(seen[0]["model"], json!("claude-sonnet-5-5"), "{}", seen[0]);
    assert_eq!(ask["model"], reported, "{ask}");
    for event in json_lines(&stdout_of(comos(&home).args(["events", "--json"]))) {
        assert_eq!(event["model"], reported, "{event}");
    }
    let feed = stdout_of(comos(&home).arg("events"));
    println!("{feed}");
    // Dim in its own column after the worker name, and a long id is cut.
    for line in feed.lines() {
        assert!(line.contains("  claude-haiku-5-5-…  "), "{line}");
    }

    // A second worker to filter out. The first spawn takes the exited worker's name again; both
    // new processes just wait for a prompt.
    let reused = call("spawn", spawn.clone())["name"].clone();
    assert_eq!(reused, json!(worker));
    let other = call("spawn", spawn)["name"]
        .as_str()
        .expect("worker name")
        .to_owned();
    follow_until(&lines, &mut seen, |e| e["worker"] == json!(other));
    drop(follower);

    let all = json_lines(&stdout_of(comos(&home).args(["events", "--json"])));
    // The new worker of the reused name never got a prompt, so its model is the asked one.
    let without_model = |events: &[Value]| -> Vec<Value> {
        let mut events = events.to_vec();
        for event in &mut events {
            event.as_object_mut().and_then(|e| e.remove("model"));
        }
        events
    };
    assert_eq!(
        without_model(&all),
        without_model(&seen),
        "the follower saw each event once, in order"
    );
    let seqs: Vec<i64> = all.iter().filter_map(|e| e["seq"].as_i64()).collect();
    assert!(seqs.windows(2).all(|w| w[0] < w[1]), "{seqs:?}");

    let only = json_lines(&stdout_of(
        comos(&home).args(["events", "--json", "--worker", &worker]),
    ));
    let expected: Vec<&Value> = all
        .iter()
        .filter(|e| e["worker"] == json!(worker))
        .collect();
    assert_eq!(only.iter().collect::<Vec<_>>(), expected);
    assert!(only.len() < all.len());

    let readable = stdout_of(comos(&home).args(["events", "--worker", &worker]));
    assert!(!readable.contains('\x1b'), "no color in a pipe: {readable}");

    // Each line is time, badge, the agent kind's mark, worker, detail.
    let india = UtcOffset::from_hms(5, 30, 0).expect("offset");
    for (line, event) in readable.lines().zip(&only) {
        let at = OffsetDateTime::parse(event["at"].as_str().expect("at"), &Rfc3339)
            .expect("rfc3339")
            .to_offset(india);
        let time = format!("{:02}:{:02}:{:02}  ", at.hour(), at.minute(), at.second());
        assert!(line.starts_with(&time), "{line} should start with {time}");
    }
    let shown: Vec<(&str, &str)> = readable
        .lines()
        .map(|line| {
            let (badge, rest) = line[10..].split_at(12);
            let rest = rest.trim_start();
            let rest = rest.strip_prefix("✻ ").expect("claude's mark");
            let rest = rest.strip_prefix(&worker).expect("worker name");
            let detail = rest
                .trim_start()
                .strip_prefix("claude-sonnet-5-5 ")
                .expect("model column");
            (badge.trim_end(), detail.trim_start())
        })
        .collect();
    // With no model asked for, the default tier's model is the one shown.
    let spawned = format!("claude-sonnet-5-5 in {}", cwd.display());
    assert_eq!(
        shown,
        [
            ("spawned", spawned.as_str()),
            ("auto", "echo \"hello there\""),
            ("auto", "src/lib.rs"),
            ("ask", "git push origin main"),
            ("allow", "git push origin main (by human: go on)"),
            ("check ok", "all 3 tests passed"),
            ("done", "All done."),
            ("cancel", "by human"),
            ("cancelled", "Stopped early"),
            ("check failed", "one test broke"),
            ("failed", "check failed: one test broke"),
            (
                "failed",
                format!("worker {worker} exited (code Some(3)): boom went the worker").as_str()
            ),
            ("exited", "code 3: boom went the worker"),
            ("spawned", spawned.as_str()),
        ],
        "{readable}"
    );

    let narrow = stdout_of(
        comos(&home)
            .args(["events", "--worker", &worker])
            .env("COLUMNS", "40"),
    );
    assert_eq!(narrow.lines().count(), only.len());
    assert!(narrow.lines().all(|l| l.chars().count() <= 40), "{narrow}");
    assert!(narrow.lines().any(|l| l.ends_with('…')), "{narrow}");

    for name in [&worker, &other] {
        call("kill", json!({ "as": "human", "worker": name }));
    }
    common::stop_daemon(&home);
    let deadline = Instant::now() + Duration::from_secs(10);
    while rt.block_on(client.call("ping", json!(null))).is_ok() {
        assert!(Instant::now() < deadline, "daemon did not stop");
        std::thread::sleep(Duration::from_millis(50));
    }
}
