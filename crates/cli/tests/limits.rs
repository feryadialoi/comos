//! Bounded supervision (DESIGN.md section 10): depth, live workers and the subtree token budget.
//! A real daemon, real git and a shell script that speaks pi's protocol, no mocks.

mod common;

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use comos_daemon::client::ClientError;
use comos_daemon::{Client, Paths, Presence};
use serde_json::{Value, json};

use common::{DaemonGuard, Mcp};

/// A worker that serves any number of turns, each using 1234 tokens. A prompt with
/// `please-hold` runs until it is steered or aborted, one with `please-quit` ends the process.
const WORKER: &str = r#"#!/bin/sh
say() { printf '%s\n' "$1"; }
end_turn() {
  say '{"type":"message_end","message":{"role":"assistant","stopReason":"stop","content":[{"type":"text","text":"done"}],"usage":{"input":1000,"output":200,"cacheRead":30,"cacheWrite":4}}}'
  say '{"type":"agent_settled","aborted":false}'
}
read -r state
say '{"type":"response","command":"get_state","success":true,"data":{"sessionId":"s1","model":{"id":"claude-haiku-5-5","provider":"opencode-go"}}}'
while read -r line; do
  case "$line" in
    *'"type":"steer"'*|*'"type":"abort"'*) end_turn ;;
    *'"type":"prompt"'*)
      case "$line" in
        *please-quit*) exit 0 ;;
        *please-hold*) ;;
        *) end_turn ;;
      esac ;;
  esac
done
"#;

/// A daemon of its own home, whose pi is [`WORKER`], with `limits` as the `[limits]` table.
struct Daemon {
    dir: tempfile::TempDir,
    home: PathBuf,
    cwd: PathBuf,
    rt: tokio::runtime::Runtime,
    client: Client,
    // Dropped before `dir`, which holds the lock file it reads.
    guard: Option<DaemonGuard>,
}

impl Drop for Daemon {
    fn drop(&mut self) {
        self.guard.take();
    }
}

impl Daemon {
    fn start(limits: &str) -> Daemon {
        let dir = tempfile::tempdir().expect("tempdir");
        let home = dir.path().join("h");
        let cwd = dir.path().join("proj");
        std::fs::create_dir_all(&home).expect("create home");
        std::fs::create_dir_all(&cwd).expect("create cwd");
        let script = dir.path().join("worker.sh");
        std::fs::write(&script, WORKER).expect("write script");
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).expect("chmod");
        std::fs::write(
            home.join("config.toml"),
            format!(
                "[wake]\nenabled = false\n\n[limits]\n{limits}\n[programs]\npi = \"{}\"\n",
                script.display()
            ),
        )
        .expect("write config");
        let guard = DaemonGuard::new(&home);
        let daemon = Daemon {
            client: Client::new(Paths::new(&home)),
            rt: tokio::runtime::Runtime::new().expect("runtime"),
            dir,
            home,
            cwd,
            guard: Some(guard),
        };
        daemon.run();
        daemon
    }

    fn run(&self) {
        let exe = Path::new(env!("CARGO_BIN_EXE_comos"));
        self.rt
            .block_on(comos_daemon::ensure_running(&Paths::new(&self.home), exe))
            .expect("start daemon");
    }

    fn restart(&self) {
        common::stop_daemon(&self.home);
        wait_for("the daemon stopping", || {
            self.rt
                .block_on(self.client.call("ping", json!(null)))
                .is_err()
        });
        self.run();
    }

    fn call(&self, method: &str, params: Value) -> Value {
        self.rt
            .block_on(self.client.call(method, params))
            .unwrap_or_else(|e| panic!("{method}: {e}"))
    }

    /// The reason and message of a call that must be refused.
    fn refused(&self, method: &str, params: Value) -> (String, String) {
        let answer = self.rt.block_on(self.client.call(method, params));
        match answer {
            Err(ClientError::Rpc(e)) => (e.reason().unwrap_or("").to_owned(), e.message),
            other => panic!("{method} was not refused: {other:?}"),
        }
    }

    fn spawn_params(&self, caller: &str) -> Value {
        json!({ "as": caller, "kind": "pi", "cwd": self.cwd })
    }

    fn spawn(&self, caller: &str) -> String {
        name_of(&self.call("spawn", self.spawn_params(caller))["name"])
    }

    fn spawn_refused(&self, caller: &str) -> (String, String) {
        self.refused("spawn", self.spawn_params(caller))
    }

    /// Make a worker's name a live endpoint, as its own `comos mcp` would, so it can
    /// supervise. The script has no MCP server.
    fn register(&self, worker: &str) -> Presence {
        let project = worker.split('.').nth(1).expect("project in the name");
        let params = json!({ "kind": "pi", "project": project, "name": worker });
        let presence = self
            .rt
            .block_on(Presence::register(&Paths::new(&self.home), params))
            .expect("register a worker");
        assert_eq!(presence.name, worker);
        presence
    }

    /// An agent session, a supervisor that is no worker.
    fn session(&self) -> Presence {
        let params = json!({ "kind": "claude", "project": "home" });
        self.rt
            .block_on(Presence::register(&Paths::new(&self.home), params))
            .expect("register a session")
    }

    fn status(&self, worker: &str) -> Value {
        self.call("status", json!({ "worker": worker }))[0].clone()
    }

    fn workers(&self) -> usize {
        let status = self.call("status", json!({}));
        status.as_array().map_or(0, Vec::len)
    }

    fn task(&self, id: &str) -> Value {
        self.call("tasks", json!({ "limit": 200 }))
            .as_array()
            .and_then(|tasks| tasks.iter().find(|t| t["id"] == json!(id)))
            .cloned()
            .expect("task")
    }

    fn dispatch(&self, worker: &str, prompt: &str) -> String {
        let params = json!({ "as": "human", "worker": worker, "prompt": prompt });
        name_of(&self.call("dispatch", params)["task"])
    }

    fn until_task(&self, id: &str, state: &str) {
        wait_for(&format!("task {id} to be {state}"), || {
            self.task(id)["state"] == json!(state)
        });
    }

    /// One whole turn of `worker`: 1234 more tokens.
    fn turn(&self, worker: &str) {
        let task = self.dispatch(worker, "work");
        self.until_task(&task, "done");
    }

    fn until_exited(&self, worker: &str) {
        wait_for(&format!("{worker} to exit"), || {
            self.status(worker)["state"] == json!("exited")
        });
    }

    fn kill(&self, worker: &str) {
        self.call("kill", json!({ "as": "human", "worker": worker }));
        self.until_exited(worker);
    }
}

fn name_of(value: &Value) -> String {
    value.as_str().expect("a string").to_owned()
}

fn wait_for(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(30);
    while !done() {
        assert!(Instant::now() < deadline, "{what} did not happen");
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .output()
        .expect("run git");
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

#[test]
fn depth_three_is_allowed_and_four_is_refused_with_the_chain() {
    let d = Daemon::start("");
    let root = d.session();
    assert_eq!(root.name, "claude.home.1");
    let w1 = d.spawn(&root.name);
    let p1 = d.register(&w1);
    let w2 = d.spawn(&w1);
    let p2 = d.register(&w2);
    let w3 = d.spawn(&w2);
    let p3 = d.register(&w3);
    for (worker, depth) in [(&w1, 1), (&w2, 2), (&w3, 3)] {
        assert_eq!(d.status(worker)["depth"], json!(depth), "{worker}");
        assert_eq!(d.status(worker)["root"], json!("claude.home.1"), "{worker}");
    }

    let (reason, message) = d.spawn_refused(&w3);
    assert_eq!(reason, "depth_limit");
    let chain = format!("claude.home.1 > {w1} > {w2} > {w3} > new worker");
    assert!(message.starts_with("depth_limit: "), "{message}");
    assert!(message.contains(&chain), "{message}");
    assert!(message.contains("depth 4, over max_depth 3"), "{message}");
    assert_eq!(d.workers(), 3, "nothing was added");

    // A worker above that is gone makes nobody below it shallower.
    d.kill(&w1);
    d.kill(&w2);
    assert_eq!(d.spawn_refused(&w3).0, "depth_limit");

    // Nor does a restart, which restores only the worker that is left.
    drop((root, p1, p2, p3));
    d.restart();
    assert_eq!(d.status(&w3)["depth"], json!(3));
    let _p3 = d.register(&w3);
    let (reason, message) = d.spawn_refused(&w3);
    assert_eq!(reason, "depth_limit");
    assert!(message.contains(&chain), "{message}");

    // The human is a root like any agent session.
    let top = d.spawn("human");
    assert_eq!(d.status(&top)["depth"], json!(1));
}

#[test]
fn a_supervisor_and_the_machine_have_limits_and_an_ended_worker_frees_its_place() {
    let d = Daemon::start("max_workers_per_supervisor = 2\nmax_workers = 3\n");
    let other = d.session();
    let first = d.spawn("human");
    let second = d.spawn("human");
    let (reason, message) = d.spawn_refused("human");
    assert_eq!(reason, "supervisor_limit", "{message}");
    assert!(message.contains("human has 2 live workers"), "{message}");
    assert!(
        message.contains("max_workers_per_supervisor is 2"),
        "{message}"
    );

    let third = d.spawn(&other.name);
    let (reason, message) = d.spawn_refused(&other.name);
    assert_eq!(reason, "machine_limit", "{message}");
    assert!(message.starts_with("machine_limit: "), "{message}");
    assert!(
        message.contains("3 live workers, and max_workers is 3"),
        "{message}"
    );

    // A killed worker frees a place, of its supervisor and of the machine.
    d.kill(&first);
    let fourth = d.spawn("human");
    assert_eq!(d.spawn_refused(&other.name).0, "machine_limit");

    // So does one that ends by itself.
    d.dispatch(&second, "please-quit");
    d.until_exited(&second);
    d.spawn("human");
    assert_eq!(d.spawn_refused("human").0, "supervisor_limit");
    for worker in [third, fourth] {
        assert_eq!(d.status(&worker)["state"], json!("idle"), "{worker}");
    }
}

#[test]
fn of_spawns_racing_for_the_last_place_exactly_one_wins() {
    let d = Daemon::start("max_workers = 1\n");
    for round in 0..5 {
        let answers = d.rt.block_on(async {
            let (a, b, c, e) = tokio::join!(
                d.client.call("spawn", d.spawn_params("human")),
                d.client.call("spawn", d.spawn_params("human")),
                d.client.call("spawn", d.spawn_params("human")),
                d.client.call("spawn", d.spawn_params("human")),
            );
            [a, b, c, e]
        });
        let mut won = Vec::new();
        for answer in answers {
            match answer {
                Ok(worker) => won.push(name_of(&worker["name"])),
                Err(ClientError::Rpc(e)) => {
                    assert_eq!(e.reason(), Some("machine_limit"), "{e:?}");
                }
                Err(e) => panic!("round {round}: {e}"),
            }
        }
        assert_eq!(won.len(), 1, "round {round}: {won:?}");
        d.kill(&won[0]);
    }
}

#[test]
fn a_refused_worktree_spawn_leaves_nothing_behind() {
    let d = Daemon::start("max_workers_per_supervisor = 1\nmax_depth = 1\n");
    let repo = d.dir.path().join("repo");
    std::fs::create_dir_all(&repo).expect("repo");
    git(&repo, &["init", "-q", "-b", "scratch"]);
    for (key, value) in [
        ("user.name", "comos test"),
        ("user.email", "test@example.invalid"),
        ("commit.gpgsign", "false"),
    ] {
        git(&repo, &["config", key, value]);
    }
    git(&repo, &["commit", "-q", "--allow-empty", "-m", "start"]);
    let params =
        |caller: &str| json!({ "as": caller, "kind": "pi", "cwd": repo, "worktree": true });
    let first = name_of(&d.call("spawn", params("human"))["name"]);
    assert_eq!(first, "pi.repo.w1");
    let _first = d.register(&first);
    let untouched = || {
        let branches = git(
            &repo,
            &["branch", "--list", "comos/*", "--format=%(refname:short)"],
        );
        assert_eq!(branches, "comos/pi.repo.w1");
        let trees = std::fs::read_dir(repo.join(".comos/worktrees"))
            .expect("worktrees")
            .count();
        assert_eq!(trees, 1);
        assert_eq!(git(&repo, &["worktree", "list"]).lines().count(), 2);
    };

    for (caller, wanted) in [
        ("human", "supervisor_limit"),
        (first.as_str(), "depth_limit"),
    ] {
        assert_eq!(d.refused("spawn", params(caller)).0, wanted);
        untouched();
    }
    assert_eq!(d.workers(), 1);

    // The name the refused spawns would have taken is nobody's.
    let other = d.session();
    let next = d.call("spawn", params(&other.name));
    assert_eq!(next["name"], json!("pi.repo.w2"), "{next}");
}

#[test]
fn a_subtree_over_its_token_budget_gets_no_spawn_or_dispatch() {
    // Two turns are exactly the budget, which is not yet more than it.
    let d = Daemon::start("subtree_token_budget = 2468\n");
    let root = d.session();
    let lead = d.spawn(&root.name);
    let lead_session = d.register(&lead);
    let child = d.spawn(&lead);
    let idle = d.spawn(&root.name);

    d.turn(&lead);
    d.turn(&child);
    d.turn(&child);
    // 3702 under the root: the lead's turn and, through the lead, its child's two.
    let over = |reason: &str, message: &str| {
        assert_eq!(reason, "budget_exceeded", "{message}");
        assert!(message.starts_with("budget_exceeded: "), "{message}");
        assert!(message.contains("under claude.home.1"), "{message}");
        assert!(message.contains("used 3702 tokens"), "{message}");
        assert!(
            message.contains("subtree_token_budget of 2468"),
            "{message}"
        );
    };
    let dispatch = |worker: &str| {
        let params = json!({ "as": "human", "worker": worker, "prompt": "more" });
        d.refused("dispatch", params)
    };
    let check = |callers: &[&str]| {
        for caller in callers {
            let (reason, message) = d.spawn_refused(caller);
            over(&reason, &message);
        }
        for worker in [&lead, &idle] {
            let (reason, message) = dispatch(worker);
            over(&reason, &message);
        }
    };
    let tasks = || d.call("tasks", json!({})).as_array().map(Vec::len);
    // The child's own subtree is empty; it is refused as part of the root's.
    check(&[&root.name, &lead]);
    assert_eq!((tasks(), d.workers()), (Some(3), 3));
    let limits = d.call("limits", json!({}));
    assert_eq!(limits["subtree_tokens"], json!({ "claude.home.1": 3702 }));

    // Another root has a budget of its own.
    let own = d.spawn("human");
    d.turn(&own);

    // An exited worker's tokens still count, its name or not, and after a restart too.
    d.kill(&child);
    check(&[&root.name, &lead]);
    drop((root, lead_session));
    d.restart();
    let (reason, message) = dispatch(&lead);
    over(&reason, &message);
    d.turn(&own);
}

#[test]
fn a_dispatch_at_the_budget_is_still_allowed() {
    let d = Daemon::start("subtree_token_budget = 2468\n");
    let worker = d.spawn("human");
    d.turn(&worker);
    d.turn(&worker);
    // Exactly the budget: neither is refused.
    d.spawn("human");
    d.turn(&worker);
    assert_eq!(d.spawn_refused("human").0, "budget_exceeded");
}

#[test]
fn a_handover_to_an_existing_worker_is_a_dispatch_for_the_budget() {
    let d = Daemon::start("subtree_token_budget = 1000\n");
    let (busy, spare) = (d.spawn("human"), d.spawn("human"));
    let held = d.dispatch(&busy, "please-hold");
    d.until_task(&held, "running");
    d.turn(&spare);
    for to in [spare.as_str(), "pi"] {
        let params = json!({ "as": "human", "task": held, "to": to });
        assert_eq!(d.refused("handover", params).0, "budget_exceeded", "{to}");
    }
    assert_eq!(d.task(&held)["state"], json!("running"));
    assert_eq!(d.workers(), 2);
}

#[test]
fn a_handover_spawns_at_the_depth_of_the_old_worker_and_counts_like_any_spawn() {
    let d = Daemon::start("max_depth = 2\nmax_workers_per_supervisor = 2\n");
    let w1 = d.spawn("human");
    let _p1 = d.register(&w1);
    let w2 = d.spawn(&w1);
    let _p2 = d.register(&w2);
    assert_eq!(d.spawn_refused(&w2).0, "depth_limit");
    let held = d.dispatch(&w2, "please-hold");
    d.until_task(&held, "running");
    let params = json!({ "as": "human", "task": held, "to": "pi" });

    // With its supervisor full, the handover is refused and the task goes on.
    let sibling = d.spawn(&w1);
    let (reason, message) = d.refused("handover", params.clone());
    assert_eq!(reason, "supervisor_limit", "{message}");
    assert_eq!(d.task(&held)["state"], json!("running"));
    d.kill(&sibling);

    // At the depth limit, the successor stands where the old worker stands.
    let answer = d.call("handover", params);
    let successor = name_of(&answer["worker"]);
    let status = d.status(&successor);
    assert_eq!(status["depth"], json!(2), "{status}");
    assert_eq!(status["supervisor"], json!(w1), "{status}");
    d.until_task(&held, "cancelled");
    let _p3 = d.register(&successor);
    assert_eq!(d.spawn_refused(&successor).0, "depth_limit");
}

#[test]
fn the_mcp_tools_pass_a_refusal_through() {
    let d = Daemon::start("max_workers_per_supervisor = 1\n");
    let mut supervisor = Mcp::start(&d.home, "claude", "home", &d.cwd);
    supervisor.tool("comos_spawn", json!({ "kind": "pi" }));
    let answer = supervisor.request(
        "tools/call",
        json!({ "name": "comos_spawn", "arguments": { "kind": "pi" } }),
    );
    assert_eq!(answer["isError"], json!(true), "{answer}");
    let said = answer["content"][0]["text"].as_str().unwrap_or("");
    assert!(
        said.starts_with("supervisor_limit: claude.home.1 has 1 live workers"),
        "{said}"
    );
}

#[test]
fn top_shows_depth_full_the_machine_limit_and_the_budget() {
    let d = Daemon::start("max_workers_per_supervisor = 2\nsubtree_token_budget = 5000\n");
    let root = d.session();
    let lead = d.spawn(&root.name);
    let _lead = d.register(&lead);
    let helper = d.spawn(&lead);
    let second = d.spawn(&lead);
    d.turn(&helper);

    let frame = |args: &[&str]| {
        let out = Command::new(env!("CARGO_BIN_EXE_comos"))
            .args(["top", "--once"])
            .args(args)
            .env("COMOS_HOME", &d.home)
            .env("COLUMNS", "100")
            .output()
            .expect("comos top");
        assert!(out.status.success(), "{out:?}");
        let frame = String::from_utf8_lossy(&out.stdout).into_owned();
        println!("{frame}");
        assert!(frame.lines().all(|l| l.chars().count() <= 100), "{frame}");
        frame
    };
    let line = |frame: &str, wanted: &str| {
        let found = frame.lines().find(|l| l.contains(wanted));
        found
            .unwrap_or_else(|| panic!("no line with {wanted:?} in\n{frame}"))
            .to_owned()
    };
    // A row may carry its tags beside it or on the line under it.
    let row = |frame: &str, name: &str| {
        let lines: Vec<&str> = frame.lines().collect();
        let tree = lines.iter().take_while(|l| !l.contains("╭─ task "));
        let at = tree
            .clone()
            .position(|l| l.contains(name))
            .unwrap_or_else(|| panic!("no row of {name} in\n{frame}"));
        let mut row = lines[at].to_owned();
        if lines.get(at + 1).is_some_and(|l| !l.contains(" pi.")) {
            row.push_str(lines[at + 1]);
        }
        row
    };

    let all = frame(&[]);
    line(&all, "3 of 10 workers · 0 waiting on you · 1.2k tokens");
    let of_lead = row(&all, &lead);
    assert!(of_lead.contains("full"), "{all}");
    assert!(!of_lead.contains("depth 1"), "{all}");
    for helper in [&helper, &second] {
        let of_helper = row(&all, helper);
        assert!(of_helper.contains("depth 2 of 3"), "{all}");
    }
    assert!(!line(&all, "✻ claude.home.1").contains("full"), "{all}");

    let focused = frame(&["--focus", &root.name]);
    line(&focused, "1.2k tokens · subtree budget 1.2k of 5.0k");
    line(&focused, "depth 2 of 3");
    line(&focused, " · full · no worktree");

    // A supervisor that is no worker shows it too.
    d.spawn(&root.name);
    let filled = frame(&[]);
    assert!(
        line(&filled, "✻ claude.home.1").contains("supervisor · full"),
        "{filled}"
    );
    let focused = frame(&["--focus", &root.name]);
    line(
        &focused,
        "─ focus: ✻ claude.home.1 · unknown · full · 1 of 1 ",
    );
}
