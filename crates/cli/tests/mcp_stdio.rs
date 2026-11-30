//! Two real `comos mcp` processes talk MCP over stdio; the first one starts the real daemon.

mod common;

use common::{DaemonGuard, Mcp};
use serde_json::json;

#[test]
fn two_mcp_servers_ask_and_reply() {
    let dir = tempfile::tempdir().expect("tempdir");
    let home = dir.path().join("c");
    // Live delivery only: never wake a real agent from this test.
    std::fs::create_dir_all(&home).expect("home");
    std::fs::write(home.join("config.toml"), "[wake]\nenabled = false\n").expect("config");
    let _guard = DaemonGuard::new(&home);
    let mut a = Mcp::start(&home, "claude", "demo", dir.path());
    let mut b = Mcp::start(&home, "codex", "demo", dir.path());

    let tools = a.request("tools/list", json!({}));
    let names: Vec<&str> = tools["tools"]
        .as_array()
        .expect("tools")
        .iter()
        .filter_map(|t| t["name"].as_str())
        .collect();
    for t in [
        "comos_whoami",
        "comos_peers",
        "comos_send",
        "comos_ask",
        "comos_wait",
        "comos_inbox",
        "comos_reply",
    ] {
        assert!(names.contains(&t), "missing {t}");
    }

    assert_eq!(
        a.tool("comos_whoami", json!({}))["name"],
        json!("claude.demo.1")
    );
    assert_eq!(
        b.tool("comos_whoami", json!({}))["name"],
        json!("codex.demo.1")
    );
    // Lists come back wrapped: MCP requires structuredContent to be an object.
    let peers = a.tool("comos_peers", json!({}));
    assert_eq!(peers["items"].as_array().map(Vec::len), Some(2), "{peers}");

    let sent = a.tool(
        "comos_ask",
        json!({ "to": "codex@demo", "text": "name a prime", "tier": "fast" }),
    );
    let thread = sent["thread"].clone();

    let inbox = b.tool("comos_wait", json!({ "timeout_s": 10 }));
    let ask = &inbox["messages"][0];
    assert_eq!(ask["text"], json!("name a prime"));
    assert_eq!(ask["from"], json!("claude.demo.1"));

    b.tool(
        "comos_reply",
        json!({ "message_id": ask["id"], "text": "7" }),
    );
    let back = a.tool("comos_wait", json!({ "thread": thread, "timeout_s": 10 }));
    assert_eq!(back["messages"][0]["text"], json!("7"));
    assert_eq!(back["messages"][0]["from"], json!("codex.demo.1"));

    drop(a);
    drop(b);
    // The first MCP server started the daemon, which outlives it; the guard stops it.
}

/// `comos_ask` with `wait_s` is ask and wait in one call: it returns the reply, or
/// `pending` with the thread when nothing came in time.
#[test]
fn ask_with_wait_s_returns_the_reply_in_the_same_call() {
    let dir = tempfile::tempdir().expect("tempdir");
    let home = dir.path().join("c");
    std::fs::create_dir_all(&home).expect("home");
    std::fs::write(home.join("config.toml"), "[wake]\nenabled = false\n").expect("config");
    let _guard = DaemonGuard::new(&home);
    let mut a = Mcp::start(&home, "claude", "demo", dir.path());
    let mut b = Mcp::start(&home, "codex", "demo", dir.path());
    b.tool("comos_whoami", json!({}));

    // B answers while A's one call is still open; each side blocks until the other has acted.
    let back = std::thread::scope(|s| {
        let asking = s.spawn(|| {
            a.tool(
                "comos_ask",
                json!({ "to": "codex@demo", "text": "name a prime", "wait_s": 50 }),
            )
        });
        let inbox = b.tool("comos_wait", json!({ "timeout_s": 50 }));
        let ask = &inbox["messages"][0];
        assert_eq!(ask["text"], json!("name a prime"), "{inbox}");
        b.tool("comos_reply", json!({ "message_id": ask["id"], "text": "7" }));
        asking.join().expect("asking thread")
    });
    assert_eq!(back["messages"][0]["text"], json!("7"), "{back}");
    assert_eq!(back["messages"][0]["kind"], json!("reply"), "{back}");
    assert_eq!(back["messages"][0]["thread"], back["thread"], "{back}");
    assert_ne!(back["pending"], json!(true), "{back}");

    // Nobody answers within wait_s: pending, with the thread to wait on later.
    let sent = a.tool(
        "comos_ask",
        json!({ "to": "codex@demo", "text": "and another", "wait_s": 1 }),
    );
    assert_eq!(sent["pending"], json!(true), "{sent}");
    let thread = sent["thread"].clone();
    assert!(thread.is_string(), "{sent}");
    let inbox = b.tool("comos_wait", json!({ "timeout_s": 50 }));
    b.tool(
        "comos_reply",
        json!({ "message_id": inbox["messages"][0]["id"], "text": "11" }),
    );
    let later = a.tool("comos_wait", json!({ "thread": thread, "timeout_s": 50 }));
    assert_eq!(later["messages"][0]["text"], json!("11"), "{later}");
}
