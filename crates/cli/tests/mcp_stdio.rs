//! Two real `comos mcp` processes talk MCP over stdio; the first one starts the real daemon.

use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc;
use std::time::Duration;

use serde_json::{Value, json};

struct Mcp {
    child: Child,
    stdin: ChildStdin,
    rx: mpsc::Receiver<Value>,
    next: u64,
}

impl Mcp {
    fn start(home: &std::path::Path, kind: &str) -> Mcp {
        let mut child = Command::new(env!("CARGO_BIN_EXE_comos"))
            .args(["mcp", "--kind", kind, "--project", "demo"])
            .env("COMOS_HOME", home)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("spawn comos mcp");
        let stdin = child.stdin.take().expect("stdin");
        let stdout = child.stdout.take().expect("stdout");
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                if let Ok(v) = serde_json::from_str::<Value>(&line)
                    && tx.send(v).is_err()
                {
                    break;
                }
            }
        });
        let mut m = Mcp {
            child,
            stdin,
            rx,
            next: 1,
        };
        let init = m.request(
            "initialize",
            json!({ "protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": { "name": "test", "version": "0" } }),
        );
        assert_eq!(init["serverInfo"]["name"], json!("comos"));
        writeln!(
            m.stdin,
            "{}",
            json!({ "jsonrpc": "2.0", "method": "notifications/initialized" })
        )
        .expect("write");
        m
    }

    fn request(&mut self, method: &str, params: Value) -> Value {
        let id = self.next;
        self.next += 1;
        writeln!(
            self.stdin,
            "{}",
            json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params })
        )
        .expect("write");
        loop {
            let msg = self
                .rx
                .recv_timeout(Duration::from_secs(60))
                .expect("mcp response");
            if msg["id"] == json!(id) {
                assert!(msg.get("error").is_none(), "{msg}");
                return msg["result"].clone();
            }
        }
    }

    /// Call a tool and return its structured result, failing the test on a tool error.
    fn tool(&mut self, name: &str, args: Value) -> Value {
        let r = self.request("tools/call", json!({ "name": name, "arguments": args }));
        assert_ne!(r["isError"], json!(true), "{name}: {r}");
        r["structuredContent"].clone()
    }
}

impl Drop for Mcp {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn two_mcp_servers_ask_and_reply() {
    let dir = tempfile::tempdir().expect("tempdir");
    let home = dir.path().join("c");
    let mut a = Mcp::start(&home, "claude");
    let mut b = Mcp::start(&home, "codex");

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
    // The first MCP server started the daemon, which outlives it by design.
    stop_daemon(&home);
}

fn stop_daemon(home: &std::path::Path) {
    let pid = std::fs::read_to_string(home.join("comosd.lock")).expect("lock file holds the pid");
    let status = Command::new("kill").arg(pid.trim()).status().expect("kill");
    assert!(status.success(), "kill {pid}");
}
