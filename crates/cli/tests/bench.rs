//! `comos bench` on its own temp home: two real `comos mcp` processes and a real daemon.
//! The checks are on what was measured and on the byte counts, never on a timing.

use std::process::Command;

use serde_json::Value;

fn bench(rounds: &str) -> Value {
    let out = Command::new(env!("CARGO_BIN_EXE_comos"))
        .args(["bench", "--json", "--rounds", rounds])
        .env_remove("COMOS_WORKER")
        .output()
        .expect("run comos bench");
    assert!(
        out.status.success(),
        "comos bench: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).expect("json report")
}

fn check(r: &Value, rounds: u64) {
    assert_eq!(r["rounds"].as_u64(), Some(rounds), "{r}");
    let modes = r["round_trip"].as_object().expect("round trips");
    assert!(modes.contains_key("ask_then_wait"), "{r}");
    assert!(modes.contains_key("ask_wait_s"), "{r}");
    for (mode, p) in modes {
        let (p50, p95) = (p["p50_ms"].as_f64(), p["p95_ms"].as_f64());
        assert!(p50 > Some(0.0) && p95 >= p50, "{mode}: {p}");
    }
    let results = r["tool_results"].as_object().expect("tool results");
    for tool in [
        "comos_whoami",
        "comos_peers",
        "comos_send",
        "comos_ask",
        "comos_wait (pending)",
        "comos_wait (1 message)",
        "comos_inbox (1 message)",
        "comos_reply",
        "comos_spawn",
        "comos_dispatch",
        "comos_watch",
        "comos_status (1 worker)",
        "comos_cancel",
        "comos_kill",
    ] {
        assert!(results[tool]["bytes"].as_u64() > Some(0), "{tool}: {r}");
    }
    // The tool list is in every session's context: 8819 bytes and 5073 description
    // characters before it was tightened.
    let list = &r["tools_list"];
    assert_eq!(list["tools"].as_u64(), Some(19), "{r}");
    // comos_result and the dispatch's done_when, max_steps_without_change, expects and
    // shape (DESIGN.md 16.12) took 2712 description characters and 7714 bytes; spawn's
    // permissions, hold and allow_default_model and dispatch's hold (DESIGN.md 16.15) took
    // them to 2931 and 8206.
    assert!(list["description_chars"].as_u64() < Some(3000), "{r}");
    // The bytes grew with the ComOS protocol's parameters (DESIGN.md section 5); the
    // description characters above did not.
    assert!(list["bytes"].as_u64() < Some(8300), "{r}");
    // Budgets (DESIGN.md section 16.8). Before the results were made lean, the same calls
    // took 7996 bytes in total and a waited-for message 763.
    let bytes = |tool: &str| results[tool]["bytes"].as_u64().expect("bytes");
    assert!(bytes("comos_wait (1 message)") < 400, "{r}");
    assert!(bytes("comos_ask (wait_s, reply)") < 480, "{r}");
    assert!(r["tool_results_total_bytes"].as_u64() < Some(3600), "{r}");
}

#[test]
fn bench_measures_round_trips_and_sizes() {
    check(&bench("5"), 5);
}

#[test]
#[ignore = "200 round trips, for the numbers: cargo test -p comos --test bench -- --ignored --nocapture"]
fn bench_200_round_trips() {
    let r = bench("200");
    check(&r, 200);
    eprintln!("{}", serde_json::to_string_pretty(&r).expect("json"));
}
