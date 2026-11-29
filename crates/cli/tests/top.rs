//! `comos top` (DESIGN.md section 9.8): one frame of the dashboard with `--once`. A real daemon
//! and two shell scripts that speak claude's and pi's protocols, no mocks.

mod common;

use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Command, Output};
use std::time::{Duration, Instant};

use comos_daemon::{Client, Paths, Presence};
use serde_json::{Value, json};

/// Runs a tool, asks to push, which the worktree policy holds, and waits.
const LEAD: &str = r#"#!/bin/sh
say() { printf '%s\n' "$1"; }
read -r init
say '{"type":"control_response","response":{"subtype":"success","request_id":"comos-init"}}'
read -r prompt || exit 0
say '{"type":"system","subtype":"init","session_id":"c1","model":"claude-opus-9-test"}'
say '{"type":"assistant","message":{"content":[{"type":"tool_use","name":"Bash","input":{"command":"cargo test"}}]}}'
say '{"type":"control_request","request_id":"a1","request":{"subtype":"can_use_tool","tool_name":"Bash","input":{"command":"git push origin main"}}}'
# Stays up, its stdout open, until the daemon ends it.
while read -r line; do :; done
"#;

/// Runs `make <its directory>`, then finishes one turn that used 1234 tokens.
const HELPER: &str = r#"#!/bin/sh
say() { printf '%s\n' "$1"; }
read -r state
say '{"type":"response","command":"get_state","success":true,"data":{"sessionId":"s1","model":{"id":"claude-haiku-5-5","provider":"opencode-go"}}}'
read -r prompt || exit 0
say '{"type":"tool_execution_start","toolCallId":"t1","toolName":"bash","args":{"command":"make '"${PWD##*/}"'"}}'
say '{"type":"message_end","message":{"role":"assistant","stopReason":"stop","content":[{"type":"text","text":"done"}],"usage":{"input":1000,"output":200,"cacheRead":30,"cacheWrite":4}}}'
say '{"type":"agent_settled","aborted":false}'
# Stays up, its stdout open, until the daemon ends it.
while read -r line; do :; done
"#;

const KEYS: &str = "g graph · w tree · t timeline · f focus  ←↑↓→ move · enter detail · c cancel · h handover · q";

fn top(home: &Path, columns: Option<&str>) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_comos"));
    cmd.env("COMOS_HOME", home)
        .env("TZ", "Asia/Kolkata")
        .env_remove("COLUMNS")
        .arg("top");
    if let Some(columns) = columns {
        cmd.env("COLUMNS", columns);
    }
    cmd
}

fn text(out: &Output) -> (String, String) {
    (
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

fn line_with<'a>(frame: &'a str, wanted: &str) -> &'a str {
    frame
        .lines()
        .find(|l| l.contains(wanted))
        .unwrap_or_else(|| panic!("no line with {wanted:?} in\n{frame}"))
}

fn wait_for(what: &str, done: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(30);
    while !done() {
        assert!(Instant::now() < deadline, "{what} did not happen");
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn without_a_terminal_top_points_to_the_event_feed() {
    let dir = tempfile::tempdir().expect("tempdir");
    let out = top(&dir.path().join("h"), None).output().expect("run");
    assert!(!out.status.success());
    let (stdout, stderr) = text(&out);
    assert_eq!(stdout, "");
    assert!(stderr.contains("needs a terminal"), "{stderr}");
    assert!(stderr.contains("comos events"), "{stderr}");
}

#[test]
fn once_without_a_daemon_says_so_in_the_header_and_fails() {
    let dir = tempfile::tempdir().expect("tempdir");
    let home = dir.path().join("h");
    let out = top(&home, None).arg("--once").output().expect("run");
    assert!(!out.status.success(), "{out:?}");
    let (stdout, _) = text(&out);
    line_with(&stdout, "no daemon, retrying: cannot reach comosd");
    line_with(&stdout, KEYS);
    assert!(!home.join("comosd.lock").exists(), "top starts no daemon");
}

#[test]
fn once_draws_the_workers_and_what_waits() {
    let dir = tempfile::tempdir().expect("tempdir");
    let home = dir.path().join("h");
    let cwd = dir.path().join("proj");
    std::fs::create_dir_all(&home).expect("create home");
    std::fs::create_dir_all(&cwd).expect("create cwd");
    let _guard = common::DaemonGuard::new(&home);

    let script = |name: &str, body: &str| {
        let path = dir.path().join(name);
        std::fs::write(&path, body).expect("write script");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).expect("chmod");
        path.display().to_string()
    };
    std::fs::write(
        home.join("config.toml"),
        format!(
            "[wake]\nenabled = false\n\n[programs]\nclaude = \"{}\"\npi = \"{}\"\n",
            script("lead.sh", LEAD),
            script("helper.sh", HELPER),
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

    let spawn = |caller: &str, kind: &str| {
        call("spawn", json!({ "as": caller, "kind": kind, "cwd": cwd }))["name"]
            .as_str()
            .expect("worker name")
            .to_owned()
    };
    let lead = spawn("human", "claude");
    // A worker supervises another once its name is a live endpoint, which its own `comos mcp`
    // makes it. The script has none, so the test registers the name the same way.
    let presence = rt
        .block_on(Presence::register(
            &paths,
            json!({ "kind": "claude", "project": "proj", "name": lead }),
        ))
        .expect("register the lead");
    assert_eq!(presence.name, lead);
    let helper = spawn(&lead, "pi");

    let dispatch = |worker: &str, prompt: &str, policy: Option<&str>| {
        call(
            "dispatch",
            json!({ "as": "human", "worker": worker, "prompt": prompt, "policy": policy }),
        )["task"]
            .as_str()
            .expect("task id")
            .to_owned()
    };
    let task = dispatch(&lead, "Ship the release\nwith care", Some("worktree"));
    dispatch(&helper, "Write the notes", None);
    wait_for("the lead asking to push", || {
        call("approvals", json!({}))
            .as_array()
            .is_some_and(|a| !a.is_empty())
    });
    let asked = call("approvals", json!({}))[0]["full"].clone();
    assert!(
        asked
            .as_str()
            .is_some_and(|f| f.contains("git push origin main")),
        "the whole request comes with the approval: {asked}"
    );
    wait_for("the helper finishing", || {
        call("tasks", json!({}))
            .as_array()
            .into_iter()
            .flatten()
            .any(|t| t["worker"] == json!(helper) && t["state"] == "done")
    });

    let out = top(&home, None).arg("--once").output().expect("run");
    assert!(out.status.success(), "{out:?}");
    let (frame, _) = text(&out);
    println!("{frame}");
    assert!(!frame.contains('\x1b'), "no color: {frame}");
    assert!(frame.lines().all(|l| l.chars().count() <= 100), "{frame}");
    line_with(&frame, "╭─ ComOS ─ ");
    line_with(&frame, "2 workers live · 1 waiting on you · 1.2k tokens │");
    line_with(&frame, "• human");
    let above = line_with(&frame, &format!("› └─ ▾ ✻ {lead}"));
    assert!(above.contains("⏸ waiting on you"), "{above}");
    assert!(above.contains(" claude-opus-9-test "), "{above}");
    // The helper is nested under the lead.
    let below = line_with(&frame, &format!("   └─   π {helper}"));
    assert!(
        below.contains("✓ done") && below.contains("1.2k") && below.contains(" claude-haiku-"),
        "{below}"
    );
    assert!(frame.find(above) < frame.find(below), "{frame}");
    line_with(&frame, &format!("⏸ ✻ {lead} wants to run"));
    line_with(&frame, "held: matched hold rule:");
    let command = line_with(&frame, "a allow · d deny · n note");
    assert!(command.contains("│ git push origin main "), "{command}");
    line_with(
        &frame,
        &format!("╭─ task {task} · claude-opus-9-test · Ship the release"),
    );
    assert!(!frame.contains("opencode-go"), "{frame}");
    line_with(&frame, "tool          Bash cargo test");
    line_with(&frame, "ask           git push origin main");
    assert!(!frame.contains("with care"), "{frame}");
    assert_eq!(frame.lines().last(), Some(KEYS), "{frame}");

    let narrow = top(&home, Some("80")).arg("--once").output().expect("run");
    assert!(narrow.status.success(), "{narrow:?}");
    let (narrow, _) = text(&narrow);
    assert!(narrow.lines().all(|l| l.chars().count() <= 80), "{narrow}");
    line_with(&narrow, &lead);
    line_with(&narrow, &helper);
    line_with(&narrow, "c cancel · h handover · q");

    // A second supervisor, an agent session in another project, with a worker of its own.
    let site = dir.path().join("site");
    std::fs::create_dir_all(&site).expect("create site");
    let boss = rt
        .block_on(Presence::register(
            &paths,
            json!({ "kind": "claude", "project": "site" }),
        ))
        .expect("register the second supervisor");
    let spawned = call(
        "spawn",
        json!({ "as": boss.name, "kind": "pi", "cwd": site }),
    );
    let other = spawned["name"].as_str().expect("worker name").to_owned();
    let params = json!({ "as": "human", "worker": other, "prompt": "Build the site", "check": "echo site is fine" });
    let built = call("dispatch", params)["task"]
        .as_str()
        .expect("task id")
        .to_owned();
    wait_for("the site being built", || {
        call("tasks", json!({}))
            .as_array()
            .into_iter()
            .flatten()
            .any(|t| t["id"] == json!(built) && t["state"] == "done")
    });
    let focus = |name: &str| {
        let out = top(&home, None)
            .args(["--once", "--focus", name])
            .output()
            .expect("run");
        assert!(out.status.success(), "{name}: {out:?}");
        let (frame, _) = text(&out);
        assert!(!frame.contains('\x1b'), "no color: {frame}");
        assert!(frame.lines().all(|l| l.chars().count() <= 100), "{frame}");
        frame
    };

    // Only the second supervisor's card and activity, by its name, its worker or its project.
    for name in [boss.name.as_str(), other.as_str(), "site"] {
        let frame = focus(name);
        println!("{frame}");
        line_with(&frame, &format!("─ focus: ✻ {} · 2 of 2 ", boss.name));
        line_with(&frame, "[ ] switch · esc all ─╮");
        line_with(&frame, "1 workers live · 0 waiting on you · 1.2k tokens │");
        line_with(&frame, &format!("╭─ › π {other} · claude-haiku-5-5 "));
        let short = &built[built.len() - 8..];
        let state = line_with(&frame, &format!("task {short} Build the site"));
        assert!(state.contains("✓ done"), "{state}");
        line_with(&frame, "│ now bash make site ");
        line_with(&frame, "│ check echo site is fine · ok: site is fine ");
        line_with(&frame, "· no worktree ");
        let call = line_with(&frame, "  tool          π ");
        assert!(
            call.contains(&other) && call.contains("claude-haiku-5-5"),
            "{call}"
        );
        assert!(call.contains("bash make"), "{call}");
        line_with(&frame, "  check ok      π ");
        line_with(&frame, "[ ] switch · esc all · q");
        for hidden in [&lead, &helper, "cargo test", "make proj", "git push"] {
            assert!(!frame.contains(hidden), "{hidden} in {name}:\n{frame}");
        }
    }

    // The first one: the lead, which waits, and the worker it spawned.
    let frame = focus(&lead);
    println!("{frame}");
    line_with(&frame, "─ focus: • human · 1 of 2 ");
    line_with(&frame, "2 workers live · 1 waiting on you · 1.2k tokens │");
    line_with(&frame, &format!("╭─ › ✻ {lead} · claude-opus-9-test "));
    line_with(
        &frame,
        &format!("╭─ π {helper} · claude-haiku-5-5 · under {lead} "),
    );
    line_with(&frame, "│ git push origin main ");
    line_with(&frame, "│ held: matched hold rule:");
    line_with(&frame, "│ now bash make proj ");
    line_with(&frame, "  tool          ✻ ");
    line_with(&frame, "  ask           ✻ ");
    for hidden in [other.as_str(), &boss.name, "make site", "site is fine"] {
        assert!(!frame.contains(hidden), "{hidden} in\n{frame}");
    }

    let unknown = top(&home, None)
        .args(["--once", "--focus", "nobody"])
        .output()
        .expect("run");
    assert!(!unknown.status.success(), "{unknown:?}");
    let (stdout, stderr) = text(&unknown);
    assert_eq!(stdout, "");
    assert!(
        stderr.contains("no supervisor, worker or project named nobody"),
        "{stderr}"
    );
    call("kill", json!({ "as": "human", "worker": other }));
    drop(boss);

    // What the CLI reported is what the daemon names.
    let reported = |worker: &str| call("status", json!({ "worker": worker }))[0]["model"].clone();
    assert_eq!(reported(&lead), json!("claude-opus-9-test"));
    assert_eq!(reported(&helper), json!("opencode-go/claude-haiku-5-5"));
    // A restarted daemon starts both again; neither script has named a model this time.
    common::stop_daemon(&home);
    wait_for("the daemon stopping", || {
        rt.block_on(client.call("ping", json!(null))).is_err()
    });
    rt.block_on(comos_daemon::ensure_running(&paths, exe))
        .expect("restart daemon");
    assert_eq!(reported(&lead), json!("claude-opus-9-test"));
    assert_eq!(reported(&helper), json!("opencode-go/claude-haiku-5-5"));

    for name in [&helper, &lead] {
        call("kill", json!({ "as": "human", "worker": name }));
    }
    drop(presence);
}
