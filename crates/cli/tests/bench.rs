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
    assert!(r["tools_list"]["bytes"].as_u64() > Some(0), "{r}");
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
