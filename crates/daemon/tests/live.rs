//! comosd over its real unix socket and real SQLite file. No mocks.

use std::time::Duration;

use comos_daemon::client::ClientError;
use comos_daemon::{Client, Paths, Presence};
use serde_json::{Value, json};

struct Env {
    _dir: tempfile::TempDir,
    paths: Paths,
    client: Client,
    daemon: tokio::task::JoinHandle<()>,
}

impl Drop for Env {
    fn drop(&mut self) {
        self.daemon.abort();
    }
}

async fn start() -> Env {
    // Live delivery only; waking real agent CLIs is covered in crates/cli/tests/matrix.rs.
    start_with("[wake]\nenabled = false\n").await
}

async fn start_with(config: &str) -> Env {
    let dir = tempfile::tempdir().expect("tempdir");
    let paths = Paths::new(dir.path().join("c"));
    paths.ensure_home().expect("home");
    std::fs::write(paths.config(), config).expect("config");
    let p = paths.clone();
    let daemon = tokio::spawn(async move {
        comos_daemon::serve(p).await.expect("serve");
    });
    let client = Client::new(paths.clone());
    for _ in 0..100 {
        if client.call("ping", Value::Null).await.is_ok() {
            return Env {
                _dir: dir,
                paths,
                client,
                daemon,
            };
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("daemon did not start");
}

async fn register(env: &Env, kind: &str, project: &str) -> Presence {
    Presence::register(&env.paths, json!({ "kind": kind, "project": project }))
        .await
        .expect("register")
}

fn reason(e: ClientError) -> String {
    match e {
        ClientError::Rpc(r) => r.reason().unwrap_or("").to_owned(),
        other => panic!("expected rpc error, got {other}"),
    }
}

#[tokio::test]
async fn ask_and_reply_between_two_sessions() {
    let env = start().await;
    let a = register(&env, "claude", "comos").await;
    let b = register(&env, "claude", "comos").await;
    assert_eq!(a.name, "claude.comos.1");
    assert_eq!(b.name, "claude.comos.2");

    // `claude@comos` from A must reach B, never A itself.
    let sent = env
        .client
        .call("send", json!({ "as": a.name, "to": "claude@comos", "kind": "ask", "text": "2+2?", "tier": "fast" }))
        .await
        .expect("send");
    assert_eq!(sent["to_endpoint"], json!(b.name));
    let thread = sent["thread"].clone();

    let got = env
        .client
        .call("wait", json!({ "as": b.name, "timeout_s": 5 }))
        .await
        .expect("wait b");
    assert_eq!(got["pending"], json!(false));
    let ask = &got["messages"][0];
    assert_eq!(ask["body"]["text"], json!("2+2?"));
    assert_eq!(ask["model"]["tier"], json!("fast"));

    env.client
        .call(
            "reply",
            json!({ "as": b.name, "message_id": ask["id"], "text": "4" }),
        )
        .await
        .expect("reply");

    let back = env
        .client
        .call(
            "wait",
            json!({ "as": a.name, "thread": thread, "timeout_s": 5 }),
        )
        .await
        .expect("wait a");
    assert_eq!(back["messages"][0]["body"]["text"], json!("4"));
    assert_eq!(back["messages"][0]["kind"], json!("reply"));
    assert_eq!(back["messages"][0]["hops"], json!(1));

    let log = env
        .client
        .call("log", json!({ "thread": thread }))
        .await
        .expect("log");
    assert_eq!(log.as_array().map(Vec::len), Some(2));
}

#[tokio::test]
async fn wait_wakes_when_a_message_arrives() {
    let env = start().await;
    let a = register(&env, "pi", "x").await;
    let b = register(&env, "codex", "x").await;
    let client = env.client.clone();
    let b_name = b.name.clone();
    let waiter = tokio::spawn(async move {
        let t = std::time::Instant::now();
        let r = client
            .call("wait", json!({ "as": b_name, "timeout_s": 20 }))
            .await
            .expect("wait");
        (r, t.elapsed())
    });
    tokio::time::sleep(Duration::from_millis(300)).await;
    env.client
        .call(
            "send",
            json!({ "as": a.name, "to": "codex", "kind": "tell", "text": "hi" }),
        )
        .await
        .expect("send");
    let (r, took) = waiter.await.expect("join");
    assert_eq!(r["messages"][0]["body"]["text"], json!("hi"));
    assert!(took < Duration::from_secs(5), "wait took {took:?}");
}

#[tokio::test]
async fn wait_times_out_with_pending() {
    let env = start().await;
    let a = register(&env, "agy", "x").await;
    let r = env
        .client
        .call("wait", json!({ "as": a.name, "timeout_s": 1 }))
        .await
        .expect("wait");
    assert_eq!(r["pending"], json!(true));
    assert_eq!(r["messages"], json!([]));
}

#[tokio::test]
async fn disconnected_endpoint_is_not_live() {
    let env = start().await;
    let a = register(&env, "claude", "x").await;
    let b = register(&env, "opencode", "x").await;
    drop(b);
    // The daemon notices the closed connection asynchronously.
    let mut last = None;
    for _ in 0..50 {
        match env
            .client
            .call(
                "send",
                json!({ "as": a.name, "to": "opencode@x", "kind": "ask", "text": "?" }),
            )
            .await
        {
            Err(e) => {
                last = Some(reason(e));
                break;
            }
            Ok(_) => tokio::time::sleep(Duration::from_millis(20)).await,
        }
    }
    assert_eq!(last.as_deref(), Some("no_live_endpoint"));
    let peers = env
        .client
        .call("peers", json!({ "kind": "opencode" }))
        .await
        .expect("peers");
    assert_eq!(peers[0]["live"], json!(false));
}

#[tokio::test]
async fn reply_only_by_the_addressee_and_within_hop_limit() {
    let env = start().await;
    let a = register(&env, "claude", "x").await;
    let b = register(&env, "pi", "x").await;
    let c = register(&env, "codex", "x").await;
    let sent = env
        .client
        .call(
            "send",
            json!({ "as": a.name, "to": b.name, "kind": "ask", "text": "ping" }),
        )
        .await
        .expect("send");

    let err = env
        .client
        .call(
            "reply",
            json!({ "as": c.name, "message_id": sent["id"], "text": "no" }),
        )
        .await
        .expect_err("c is not the addressee");
    assert_eq!(reason(err), "not_addressed_to_you");

    // Ping-pong replies on one thread until the hop limit (6) stops it.
    let mut last_id = sent["id"].clone();
    let (mut me, mut other) = (b.name.clone(), a.name.clone());
    let mut hops = 0;
    let stopped = loop {
        match env
            .client
            .call(
                "reply",
                json!({ "as": me, "message_id": last_id, "text": "pong" }),
            )
            .await
        {
            Ok(r) => {
                hops += 1;
                last_id = r["id"].clone();
                std::mem::swap(&mut me, &mut other);
            }
            Err(e) => break reason(e),
        }
        assert!(hops < 20, "hop limit never hit");
    };
    assert_eq!(stopped, "hop_limit");
    assert_eq!(hops, 6);
}

#[tokio::test]
async fn second_daemon_refuses_the_same_home() {
    let env = start().await;
    let err = comos_daemon::serve(env.paths.clone())
        .await
        .expect_err("must refuse");
    assert!(err.to_string().contains("already holds"), "{err}");
    env.client
        .call("ping", Value::Null)
        .await
        .expect("first daemon still serves");
}

#[tokio::test]
async fn unknown_caller_and_bad_address_are_rejected() {
    let env = start().await;
    let a = register(&env, "claude", "x").await;
    let e = env
        .client
        .call(
            "send",
            json!({ "as": "ghost.x.1", "to": a.name, "kind": "tell", "text": "boo" }),
        )
        .await
        .expect_err("ghost");
    assert_eq!(reason(e), "unknown_caller");
    let e = env
        .client
        .call(
            "send",
            json!({ "as": a.name, "to": "a@b@c", "kind": "tell", "text": "x" }),
        )
        .await
        .expect_err("bad address");
    assert!(
        matches!(e, ClientError::Rpc(ref r) if r.code == -32602),
        "{e}"
    );
}

#[tokio::test]
async fn inherited_hops_are_enforced_on_send() {
    let env = start().await;
    let a = register(&env, "claude", "x").await;
    let b = register(&env, "pi", "x").await;
    let ok = env
        .client
        .call(
            "send",
            json!({ "as": a.name, "to": b.name, "kind": "tell", "text": "x", "hops": 6 }),
        )
        .await
        .expect("6 hops is the limit, still allowed");
    assert!(ok["id"].is_string());
    let e = env
        .client
        .call(
            "send",
            json!({ "as": a.name, "to": b.name, "kind": "tell", "text": "x", "hops": 7 }),
        )
        .await
        .expect_err("7 hops");
    assert_eq!(reason(e), "hop_limit");
}

#[tokio::test]
async fn tell_to_an_idle_agent_is_never_woken() {
    let env = start().await;
    let a = register(&env, "claude", "x").await;
    let e = env
        .client
        .call(
            "send",
            json!({ "as": a.name, "to": "codex@x", "kind": "tell", "text": "x" }),
        )
        .await
        .expect_err("no live codex");
    assert_eq!(reason(e), "no_live_endpoint");
}

#[tokio::test]
async fn a_failed_wake_answers_with_an_error() {
    // The agent CLI exists but fails: the sender must get an error on the thread, not silence.
    let env = start_with("[programs]\nclaude = \"/usr/bin/false\"\n").await;
    let cwd = env.paths.home.display().to_string();
    let a = Presence::register(
        &env.paths,
        json!({ "kind": "codex", "project": "x", "cwd": cwd }),
    )
    .await
    .expect("register");
    let sent = env
        .client
        .call(
            "send",
            json!({ "as": a.name, "to": "claude", "kind": "ask", "text": "hi" }),
        )
        .await
        .expect("send");
    assert_eq!(sent["woken"], json!(true));
    assert_eq!(sent["to_endpoint"], json!("claude.x.1"));
    let r = env
        .client
        .call(
            "wait",
            json!({ "as": a.name, "thread": sent["thread"], "timeout_s": 20 }),
        )
        .await
        .expect("wait");
    let m = &r["messages"][0];
    assert_eq!(m["kind"], json!("error"), "{r}");
    assert_eq!(m["from"], json!("claude.x.1"));
    assert!(
        m["body"]["text"]
            .as_str()
            .unwrap_or("")
            .starts_with("wake failed"),
        "{m}"
    );
    // The woken endpoint stays known (idle) so a later ask by name can try again.
    let peers = env
        .client
        .call("peers", json!({ "kind": "claude" }))
        .await
        .expect("peers");
    assert_eq!(peers[0]["live"], json!(false));
}

#[tokio::test]
async fn workers_belong_to_their_supervisor_and_an_exited_worker_takes_no_tasks() {
    // pi reports ready at once; /usr/bin/false then exits, like a CLI that cannot start.
    let env = start_with("[programs]\npi = \"/usr/bin/false\"\n").await;
    let cwd = env.paths.home.display().to_string();
    let a = Presence::register(
        &env.paths,
        json!({ "kind": "claude", "project": "x", "cwd": cwd }),
    )
    .await
    .expect("register a");
    let b = Presence::register(
        &env.paths,
        json!({ "kind": "codex", "project": "x", "cwd": cwd }),
    )
    .await
    .expect("register b");
    let w = env
        .client
        .call(
            "spawn",
            json!({ "as": a.name, "kind": "pi", "tier": "fast" }),
        )
        .await
        .expect("spawn");
    let name = w["name"].as_str().expect("name").to_owned();
    assert!(name.starts_with("pi.") && name.ends_with(".w1"), "{name}");
    assert_eq!(w["supervisor"], json!(a.name));

    let e = env
        .client
        .call(
            "dispatch",
            json!({ "as": b.name, "worker": name, "prompt": "hi" }),
        )
        .await
        .expect_err("b does not supervise it");
    assert_eq!(reason(e), "not_supervisor");

    let mut state = String::new();
    for _ in 0..100 {
        let s = env
            .client
            .call("status", json!({ "worker": name }))
            .await
            .expect("status");
        state = s[0]["state"].as_str().unwrap_or("").to_owned();
        if state == "exited" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(state, "exited");
    let e = env
        .client
        .call(
            "dispatch",
            json!({ "as": a.name, "worker": name, "prompt": "hi" }),
        )
        .await
        .expect_err("exited");
    assert_eq!(reason(e), "worker_exited");
    let e = env
        .client
        .call(
            "approve",
            json!({ "as": a.name, "request_id": "nope", "allow": true }),
        )
        .await
        .expect_err("no such approval");
    assert_eq!(reason(e), "unknown_request");
}

#[tokio::test]
#[ignore = "runs a real Claude CLI and spends tokens"]
async fn claude_done_check_passes_and_fails_with_usage() {
    let env = start_with("[wake]\nenabled = false\nattach_mcp = false\n").await;
    let cwd = env.paths.home.display().to_string();
    let worker = env
        .client
        .call(
            "spawn",
            json!({"as":"human","kind":"claude","cwd":cwd,"tier":"fast"}),
        )
        .await
        .expect("spawn");
    let name = worker["name"].as_str().expect("worker name");
    let pass = env
        .client
        .call(
            "dispatch",
            json!({"as":"human","worker":name,"prompt":"Reply with exactly OK.","check":"true"}),
        )
        .await
        .expect("dispatch pass");
    let pass_id = pass["task"].as_str().expect("pass id");
    let mut pass_state = String::new();
    for attempt in 0..120 {
        let tasks = env
            .client
            .call("tasks", json!({"limit":20}))
            .await
            .expect("tasks");
        pass_state = tasks
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["id"] == pass_id)
            .unwrap()["state"]
            .as_str()
            .unwrap_or("")
            .to_owned();
        if attempt % 20 == 0 {
            eprintln!("done-check pass state: {pass_state}");
        }
        if pass_state == "done" || pass_state == "failed" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    assert_eq!(pass_state, "done");
    let passed_events = env
        .client
        .call(
            "watch",
            json!({"as":"human","task":pass_id,"since":0,"timeout_s":0}),
        )
        .await
        .expect("pass events");
    assert!(
        passed_events["events"]
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["kind"] == "check" && e["data"]["passed"] == true)
    );
    let status = env
        .client
        .call("status", json!({"worker":name}))
        .await
        .expect("status");
    assert!(
        status[0]["usage"]["input_tokens"].as_u64().unwrap_or(0) > 0,
        "usage: {}",
        status[0]["usage"]
    );
    let fail = env.client.call("dispatch", json!({"as":"human","worker":name,"prompt":"Reply with exactly OK.","check":"printf check-output; exit 7"})).await.expect("dispatch fail");
    let fail_id = fail["task"].as_str().expect("fail id");
    let mut failed = Value::Null;
    for attempt in 0..120 {
        let tasks = env
            .client
            .call("tasks", json!({"limit":20}))
            .await
            .expect("tasks");
        failed = tasks
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["id"] == fail_id)
            .cloned()
            .unwrap_or(Value::Null);
        if attempt % 20 == 0 {
            eprintln!("done-check fail task: {failed}");
        }
        if failed["state"] == "failed" || failed["state"] == "done" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    assert_eq!(failed["state"], "failed");
    assert!(
        failed["result"]
            .as_str()
            .unwrap_or("")
            .contains("check failed")
    );
    assert!(
        failed["result"]
            .as_str()
            .unwrap_or("")
            .contains("check-output")
    );
    let failed_events = env
        .client
        .call(
            "watch",
            json!({"as":"human","task":fail_id,"since":0,"timeout_s":0}),
        )
        .await
        .expect("fail events");
    assert!(
        failed_events["events"]
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["kind"] == "check"
                && e["data"]["passed"] == false
                && e["data"]["code"] == 7)
    );
}
