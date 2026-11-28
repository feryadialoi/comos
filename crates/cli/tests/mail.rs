//! Supervisor mail (DESIGN.md section 9.6): the daemon puts a `tell` in the supervisor's inbox
//! when a task ends, a worker asks for approval or a worker exits. The supervisor is a real
//! `comos mcp` process.
//!
//!     cargo test -p comos --test mail -- --ignored --nocapture

mod common;

use common::{DaemonGuard, Mcp, wait_reply};
use serde_json::{Value, json};

fn supervisor(dir: &std::path::Path, config: &str) -> (std::path::PathBuf, Mcp) {
    let home = dir.join("c");
    std::fs::create_dir_all(&home).expect("home");
    std::fs::write(home.join("config.toml"), config).expect("config");
    let sup = Mcp::start(&home, "claude", "demo", dir);
    (home, sup)
}

/// The next mail on `thread`, checked to be a tell from `worker`; returns its text.
fn mail(sup: &mut Mcp, thread: &Value, worker: &str) -> String {
    let m = wait_reply(sup, thread, 6).expect("supervisor mail");
    eprintln!("mail: {m}");
    assert_eq!(m["kind"], json!("tell"), "{m}");
    assert_eq!(m["from"], json!(worker), "{m}");
    assert_eq!(m["thread"], *thread, "{m}");
    m["text"].as_str().expect("text").to_owned()
}

#[test]
fn a_worker_exit_is_mailed_to_its_supervisor() {
    let dir = tempfile::tempdir().expect("tempdir");
    // `false` ignores its arguments and exits 1 at once: a worker that dies on start.
    let (home, mut sup) = supervisor(
        dir.path(),
        "[wake]\nenabled = false\n[programs]\nclaude = \"/usr/bin/false\"\n",
    );
    let _guard = DaemonGuard::new(&home);
    let worker = sup.tool("comos_spawn", json!({ "kind": "claude" }))["name"]
        .as_str()
        .expect("worker name")
        .to_owned();

    let got = sup.tool("comos_wait", json!({ "timeout_s": 20 }));
    let m = &got["messages"][0];
    assert_eq!(m["kind"], json!("tell"), "{got}");
    assert_eq!(m["from"], json!(worker), "{got}");
    let text = m["text"].as_str().expect("text");
    assert!(
        text.starts_with(&format!("worker {worker}: exited\nexit code 1")),
        "{text}"
    );
}

#[test]
#[ignore = "runs a real claude CLI on the fast tier and spends tokens"]
fn task_mail_arrives_on_the_task_thread() {
    let dir = tempfile::tempdir().expect("tempdir");
    let (home, mut sup) = supervisor(dir.path(), "[wake]\nenabled = false\n");
    let _guard = DaemonGuard::new(&home);
    let worker = sup.tool("comos_spawn", json!({ "kind": "claude", "tier": "fast" }))["name"]
        .as_str()
        .expect("worker name")
        .to_owned();
    let dispatch = |sup: &mut Mcp, prompt: &str| {
        sup.tool(
            "comos_dispatch",
            json!({ "worker": worker, "prompt": prompt }),
        )["task"]
            .clone()
    };
    let first_line = |task: &Value, state: &str| {
        format!("task {} on {worker}: {state}\n", task.as_str().expect("id"))
    };

    // A task that ends, with a second one cancelled while still queued behind it.
    let done = dispatch(
        &mut sup,
        "Do not use any tools. Reply with exactly: mail-ok",
    );
    let queued = dispatch(&mut sup, "Reply with exactly: never");
    sup.tool("comos_cancel", json!({ "task": queued }));
    let text = mail(&mut sup, &queued, &worker);
    assert!(
        text.starts_with(&first_line(&queued, "cancelled")),
        "{text}"
    );
    let text = mail(&mut sup, &done, &worker);
    assert!(text.starts_with(&first_line(&done, "done")), "{text}");
    assert!(text.contains("mail-ok"), "{text}");

    // An approval request, answered with the request_id from the mail.
    let gated = dispatch(
        &mut sup,
        "Use your Bash tool to run exactly this command: touch mail-approval ; then reply DONE.",
    );
    let text = mail(&mut sup, &gated, &worker);
    assert!(
        text.starts_with(&first_line(&gated, "needs approval")),
        "{text}"
    );
    assert!(
        text.contains("touch mail-approval") && text.contains("comos_approve"),
        "{text}"
    );
    let request_id = text
        .lines()
        .find_map(|l| l.strip_prefix("request_id: "))
        .expect("request_id line");
    sup.tool(
        "comos_approve",
        json!({ "request_id": request_id, "allow": true }),
    );
    let text = mail(&mut sup, &gated, &worker);
    assert!(text.starts_with(&first_line(&gated, "done")), "{text}");
    assert!(dir.path().join("mail-approval").exists());

    // A worker killed mid-task: the task fails on its thread and the exit is mailed too.
    let orphan = dispatch(
        &mut sup,
        "Do not use any tools. Write a 3000-word essay about the history of rivers.",
    );
    sup.tool("comos_kill", json!({ "worker": worker }));
    let text = mail(&mut sup, &orphan, &worker);
    assert!(text.starts_with(&first_line(&orphan, "failed")), "{text}");
    let got = sup.tool("comos_wait", json!({ "timeout_s": 20 }));
    let text = got["messages"][0]["text"].as_str().expect("exit mail");
    assert!(
        text.starts_with(&format!("worker {worker}: exited\n")),
        "{text}"
    );
}
