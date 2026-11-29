//! Approval policy tests (DESIGN.md section 9.7): `policy: "worktree"` lets the daemon answer
//! safe edits and shell commands inside the worker's cwd and records `approval_auto` events.
//!
//!     cargo test -p comos --test policy -- --ignored --nocapture

mod common;

use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

use common::{DaemonGuard, Mcp};
use serde_json::{Value, json};

fn comos_output(home: &Path, args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_comos"))
        .args(args)
        .env("COMOS_HOME", home)
        // These act as the human, even when the tests run in a worker's shell.
        .env_remove("COMOS_WORKER")
        .output()
        .expect("run comos")
}

#[test]
fn cli_dispatch_validates_policy_flag() {
    let dir = tempfile::tempdir().expect("tempdir");
    let home = dir.path().join("h");
    let work = dir.path().join("work");
    std::fs::create_dir_all(&home).expect("home");
    std::fs::create_dir_all(&work).expect("work");
    let sleeper = dir.path().join("stay.sh");
    std::fs::write(&sleeper, "#!/bin/sh\nexec cat\n").expect("stay.sh");
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&sleeper, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    }
    std::fs::write(
        home.join("config.toml"),
        format!(
            "[wake]\nenabled = false\n[programs]\nclaude = \"{}\"\n",
            sleeper.display()
        ),
    )
    .expect("config");
    let _guard = DaemonGuard::new(&home);

    let hosts = comos_output(&home, &["hosts"]);
    assert!(hosts.status.success(), "{hosts:?}");

    let spawn = comos_output(
        &home,
        &[
            "spawn",
            "--kind",
            "claude",
            "--cwd",
            work.to_str().expect("utf8"),
        ],
    );
    assert!(spawn.status.success(), "{spawn:?}");
    let worker = serde_json::from_slice::<Value>(&spawn.stdout).expect("json")["name"]
        .as_str()
        .expect("name")
        .to_owned();

    // Unknown policy is rejected.
    let bad = comos_output(
        &home,
        &["dispatch", &worker, "hi", "--policy", "allow-all"],
    );
    assert!(!bad.status.success());
    assert!(
        String::from_utf8_lossy(&bad.stderr).contains("policy must be worktree"),
        "{bad:?}"
    );

    // Valid policy is accepted and stored on the task.
    let ok = comos_output(&home, &["dispatch", &worker, "hi", "--policy", "worktree"]);
    assert!(ok.status.success(), "{ok:?}");
    let task_id = serde_json::from_slice::<Value>(&ok.stdout).expect("json")["task"]
        .as_str()
        .expect("task")
        .to_owned();

    let tasks = comos_output(&home, &["tasks"]);
    assert!(tasks.status.success(), "{tasks:?}");
    let list: Vec<Value> = serde_json::from_slice(&tasks.stdout).expect("tasks json");
    let row = list
        .iter()
        .find(|t| t["id"].as_str() == Some(task_id.as_str()))
        .expect("task row");
    assert_eq!(row["policy"], json!("worktree"), "{row}");

    let _ = comos_output(&home, &["kill", &worker]);
}

#[test]
#[ignore = "runs a real claude worker on the fast tier and spends tokens"]
fn worktree_policy_auto_approves_safe_shell_command_and_records_event() {
    let dir = tempfile::tempdir().expect("tempdir");
    let home = dir.path().join("h");
    let work = dir.path().join("work");
    std::fs::create_dir_all(&home).expect("home");
    std::fs::create_dir_all(&work).expect("work");
    std::fs::write(home.join("config.toml"), "[wake]\nenabled = false\n").expect("config");
    let _guard = DaemonGuard::new(&home);

    let mut sup = Mcp::start(&home, "claude", "policy-test", &work);
    let worker = sup.tool(
        "comos_spawn",
        json!({ "kind": "claude", "tier": "fast", "cwd": work }),
    )["name"]
        .clone();
    let task = sup.tool(
        "comos_dispatch",
        json!({
            "worker": worker,
            "policy": "worktree",
            "prompt": "Use your Bash tool to run exactly this command: touch policy-auto ; then reply DONE.",
        }),
    )["task"]
        .clone();

    let mut since = json!(0);
    let mut events = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(180);
    let final_task = loop {
        assert!(Instant::now() < deadline, "task did not finish: {events:?}");
        let r = sup.tool(
            "comos_watch",
            json!({ "task": task, "since": since, "timeout_s": 50 }),
        );
        for ev in r["events"].as_array().expect("events") {
            eprintln!("event: {ev}");
            events.push(ev.clone());
        }
        since = r["cursor"].clone();
        let state = r["task"]["state"].as_str().unwrap_or("");
        if matches!(state, "done" | "cancelled" | "failed")
            && events.iter().any(|e| e["kind"] == json!("turn_ended"))
        {
            break r["task"].clone();
        }
    };

    assert_eq!(final_task["state"], json!("done"), "{final_task}");
    assert_eq!(final_task["policy"], json!("worktree"), "{final_task}");
    assert!(work.join("policy-auto").exists(), "touch should have run");

    let auto = events
        .iter()
        .find(|e| e["kind"] == json!("approval_auto"))
        .expect("expected an approval_auto event");
    assert_eq!(auto["data"]["tool"], json!("Bash"), "{auto}");
    assert_eq!(auto["data"]["rule"], json!("shell_in_cwd"), "{auto}");
    assert!(
        !events.iter().any(|e| e["kind"] == json!("approval_needed")),
        "no manual approval_needed expected: {events:?}"
    );

    // No approval mail should have been sent to the supervisor; only the turn_ended mail.
    let inbox = sup.tool("comos_inbox", json!({}));
    let msgs = inbox["messages"].as_array().expect("messages");
    assert!(
        !msgs.iter().any(|m| {
            m["text"]
                .as_str()
                .is_some_and(|t| t.contains("needs approval"))
        }),
        "supervisor should not get approval mail: {inbox}"
    );

    sup.tool("comos_kill", json!({ "worker": worker }));
    drop(sup);
}
