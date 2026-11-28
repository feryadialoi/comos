//! Two real daemons, each with its own home, paired over real QUIC on loopback (DESIGN.md
//! section 12.1). `a` plays the Mac: it has no listener and dials `b`, which plays the VPS.

mod common;

use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

use common::{Mcp, stop_daemon};
use serde_json::{Value, json};

fn comos(home: &Path, args: &[&str]) -> Value {
    let out = Command::new(env!("CARGO_BIN_EXE_comos"))
        .args(args)
        .env("COMOS_HOME", home)
        .output()
        .expect("run comos");
    assert!(
        out.status.success(),
        "comos {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).expect("json output")
}

fn host<'a>(hosts: &'a Value, label: &str) -> &'a Value {
    hosts["hosts"]
        .as_array()
        .and_then(|a| a.iter().find(|h| h["label"] == json!(label)))
        .unwrap_or(&Value::Null)
}

fn until(what: &str, secs: u64, mut ok: impl FnMut() -> bool) {
    let end = Instant::now() + Duration::from_secs(secs);
    while !ok() {
        assert!(Instant::now() < end, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(200));
    }
}

fn free_udp_port() -> u16 {
    std::net::UdpSocket::bind("127.0.0.1:0")
        .and_then(|s| s.local_addr())
        .expect("udp port")
        .port()
}

#[test]
fn paired_daemons_ask_reply_bounce_and_queue_across_hosts() {
    let dir = tempfile::tempdir().expect("tempdir");
    let (a_home, b_home) = (dir.path().join("a"), dir.path().join("b"));
    let port = free_udp_port();
    for (h, extra) in [
        (&a_home, String::new()),
        (&b_home, format!("[mesh]\nlisten = \"127.0.0.1:{port}\"\n")),
    ] {
        std::fs::create_dir_all(h).expect("home");
        // Live delivery only: never wake a real agent from this test.
        std::fs::write(
            h.join("config.toml"),
            format!("[wake]\nenabled = false\n{extra}"),
        )
        .expect("config");
    }

    // `comos hosts` starts each daemon, which makes its certificate.
    let a_fp = comos(&a_home, &["hosts"])["fingerprint"].clone();
    let b0 = comos(&b_home, &["hosts"]);
    assert_eq!(
        b0["listen"],
        Value::Null,
        "no listener before a pair exists"
    );
    let b_fp = b0["fingerprint"].clone();
    let (a_fp, b_fp) = (a_fp.as_str().expect("fp"), b_fp.as_str().expect("fp"));

    comos(&b_home, &["pair", "mac", a_fp]);
    assert_eq!(
        comos(&b_home, &["hosts"])["listen"],
        json!(format!("127.0.0.1:{port}"))
    );
    comos(
        &a_home,
        &["pair", "vps", b_fp, "--addr", &format!("127.0.0.1:{port}")],
    );
    until("a to connect to vps", 20, || {
        host(&comos(&a_home, &["hosts"]), "vps")["connected"] == json!(true)
    });
    assert_eq!(
        host(&comos(&b_home, &["hosts"]), "mac")["connected"],
        json!(true)
    );

    let mut a = Mcp::start(&a_home, "claude", "p", dir.path());
    let mut b = Mcp::start(&b_home, "pi", "q", dir.path());
    assert_eq!(b.tool("comos_whoami", json!({}))["name"], json!("pi.q.1"));

    // a lists the live endpoints on vps, each with the address to use from here.
    let peers = a.tool("comos_peers", json!({ "host": "vps" }));
    let items = peers["items"].as_array().expect("items");
    assert!(
        items.iter().any(|p| p["address"] == json!("pi.q.1@vps")),
        "{peers}"
    );

    // Ask by kind on the host; the reply comes back on the same thread.
    let sent = a.tool(
        "comos_ask",
        json!({ "to": "pi@@vps", "text": "name a prime" }),
    );
    assert_eq!(sent["host"], json!("vps"));
    let thread = sent["thread"].clone();
    let inbox = b.tool("comos_wait", json!({ "timeout_s": 20 }));
    let ask = &inbox["messages"][0];
    assert_eq!(ask["text"], json!("name a prime"), "{inbox}");
    assert_eq!(ask["from"], json!("claude.p.1@mac"));
    b.tool(
        "comos_reply",
        json!({ "message_id": ask["id"], "text": "7" }),
    );
    let back = a.tool("comos_wait", json!({ "thread": thread, "timeout_s": 20 }));
    assert_eq!(back["messages"][0]["text"], json!("7"), "{back}");
    assert_eq!(back["messages"][0]["from"], json!("pi.q.1@vps"));
    assert_eq!(back["messages"][0]["kind"], json!("reply"));

    // vps refuses a tell to an agent it does not have: a's sender gets an error back.
    let t = a.tool(
        "comos_send",
        json!({ "to": "codex@@vps", "text": "anyone?" }),
    );
    let err = a.tool(
        "comos_wait",
        json!({ "thread": t["thread"], "timeout_s": 20 }),
    );
    assert_eq!(err["messages"][0]["kind"], json!("error"), "{err}");
    assert!(
        err["messages"][0]["text"]
            .as_str()
            .is_some_and(|s| s.contains("no_live_endpoint")),
        "{err}"
    );
    // An unpaired host is refused at once.
    let r = a.request(
        "tools/call",
        json!({ "name": "comos_send", "arguments": { "to": "pi@@nowhere", "text": "x" } }),
    );
    assert_eq!(r["isError"], json!(true), "{r}");

    // vps goes down: an ask waits in a's outbox and is delivered once vps is back.
    drop(b);
    stop_daemon(&b_home);
    until("a to see vps gone", 20, || {
        host(&comos(&a_home, &["hosts"]), "vps")["connected"] == json!(false)
    });
    let queued = a.tool(
        "comos_ask",
        json!({ "to": "pi.q.1@vps", "text": "still there?" }),
    );
    until("the ask to be queued", 10, || {
        host(&comos(&a_home, &["hosts"]), "vps")["queued"] == json!(1)
    });
    // Starting the MCP server restarts vps's daemon and claims pi.q.1 again.
    let mut b = Mcp::start(&b_home, "pi", "q", dir.path());
    assert_eq!(b.tool("comos_whoami", json!({}))["name"], json!("pi.q.1"));
    let late = b.tool("comos_wait", json!({ "timeout_s": 45 }));
    assert_eq!(late["messages"][0]["text"], json!("still there?"), "{late}");
    assert_eq!(late["messages"][0]["thread"], queued["thread"]);
    until("the outbox to drain", 10, || {
        host(&comos(&a_home, &["hosts"]), "vps")["queued"] == json!(0)
    });

    drop(a);
    drop(b);
    stop_daemon(&a_home);
    stop_daemon(&b_home);
}
