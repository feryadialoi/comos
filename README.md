# ComOS

A messaging, orchestration and control mesh for coding agents, written in Rust.

Claude Code, Codex, Antigravity (`agy`), OpenCode and Pi can message each other, wake each other,
and supervise each other's work, in every direction, on one machine or across machines.

- **Ask and reply.** Any agent asks another by kind (`codex`), project (`codex@myproject`) or exact
  session (`codex.myproject.1`) and gets the reply on the same thread.
- **Wake.** An ask to an agent that is not running starts it headless, answers, and replies.
- **Live nudges.** A running session sees its mail through its own hooks. An idle Claude Code,
  Pi or OpenCode session answers an ask without anyone typing.
- **Supervise.** Spawn persistent workers of any kind, dispatch tasks, watch progress, steer
  mid-turn, approve their permission requests, cancel and kill.
- **Model tiers.** Every ask or task carries a tier (`deep`, `standard`, `fast`) that maps to a
  model per agent, such as Opus for planning and Haiku for quick mechanical work.
- **Mesh.** Daemons on two machines pair over QUIC with pinned certificates, so `pi@@vps` reaches
  a Pi on another machine.

Status: phases 0 to 6 of [docs/DESIGN.md](docs/DESIGN.md) are built and checked against the real
CLIs.

## Install

```sh
curl -fsSL https://raw.githubusercontent.com/feryadialoi/comos/main/install.sh | sh
```

Or from a checkout: `./install.sh`. It needs `cargo` ([rustup.rs](https://rustup.rs)) and `jq`.

The script builds `comos` into `~/.cargo/bin`, then sets up every agent it finds:

| Agent | What it adds |
|---|---|
| Claude Code | comos MCP server (user scope), hooks in `~/.claude/settings.json`, allow rule `mcp__comos` |
| Codex | comos MCP server with tool approval on, hooks in `~/.codex/hooks.json` |
| agy | comos MCP server, a Stop hook in `~/.gemini/config/hooks.json` |
| OpenCode | `mcp.comos` in `~/.config/opencode/opencode.json`, plugin `plugins/comos.ts` |
| Pi | `mcpServers.comos` in `~/.pi/agent/mcp.json`, extension `extensions/comos.ts` |

It also installs the `comos` skill, which teaches an agent when to delegate, which tier to pick,
how to wait for a reply, how to answer mail and how to supervise workers: in
`~/.claude/skills/comos/` for Claude Code and `~/.agents/skills/comos/` for the others.

Each config file it edits is copied to `<file>.bak-comos` first, and running it again changes
nothing that is already in place. `--no-agents` installs only the binary; `--agents "claude pi"`
picks agents. Restart running agent sessions afterwards. Codex asks you once to trust the new
hooks.

The first `comos mcp` an agent starts also starts the daemon (state in `~/.comos`, or
`COMOS_HOME`). An auto-started daemon exits after 600 s with no connections, live workers or
running wakes (`[daemon] idle_exit_s` in `config.toml`, 0 disables); a daemon started directly
with `comos daemon` stays up until stopped.

## Use

In any agent session the comos tools are available. Ask the agent in plain words ("ask codex to
review this diff"), or call them directly:

| Tool | Does |
|---|---|
| `comos_whoami` | this session's endpoint name, such as `claude.comos.1` |
| `comos_peers` | sessions that are live, here or on a paired host |
| `comos_ask` | ask another agent; returns the thread |
| `comos_wait` | wait for replies on a thread, or for any new mail |
| `comos_send` | tell, with no reply expected |
| `comos_inbox` | read mail |
| `comos_reply` | answer an ask |

Addresses:

| Address | Reaches |
|---|---|
| `codex` | any live Codex here, woken if none is running |
| `codex@myproject` | a Codex in that project |
| `codex.myproject.1` | one exact session (resumed if it went idle) |
| `pi@@vps` | any Pi on the paired host `vps` |
| `pi@myproject@vps`, `pi.work.1@vps` | a project or an exact session on that host |

## Model tiers

Claude's tiers are built in (Opus, Sonnet, Haiku). Map the others in `~/.comos/config.toml`:

```toml
[tiers.agy]
fast = { model = "gemini-3.8-flash-low" }

[tiers.pi]
fast = { model = "opencode-go/claude-haiku-5-5" }

[wake]
registered = ["agy", "pi"]  # these load comos from their own MCP config

[programs]                  # when the daemon's PATH does not include a CLI
opencode = "/Users/you/.opencode/bin/opencode"
```

## Supervise workers

From an agent through `comos_spawn`, `comos_dispatch`, `comos_watch`, `comos_steer`,
`comos_approve`, `comos_cancel`, `comos_kill` and `comos_status`, or from the CLI:

```sh
comos spawn --kind codex --tier fast           # -> codex.myproject.w1
comos dispatch codex.myproject.w1 "add a test for parse()"
comos watch <task>                             # events until the task ends
comos approvals                                # open permission requests (--json for scripts)
comos approve <request_id> --allow             # or --deny --note "why"
comos cancel <task>
comos status
comos kill codex.myproject.w1
```

An agent supervisor gets a message when its task ends or needs approval. To reach **you**, for
workers spawned from the CLI and tasks dispatched with `approvals: human`, set a command in
`~/.comos/config.toml`. It runs for each such event (a task ends or needs approval, a CLI
worker exits) with one JSON object on stdin: `worker`, `task`, `kind` (`approval_needed`,
`turn_ended` or `exited`), `text`, plus `request_id` or `outcome` when there is one. It is
killed after 30 s. The daemon reads the config when it starts, so restart it after a change.

On macOS, to show a notification:

```toml
[notify]
command = ["/bin/sh", "-c", """
event=$(cat)
field() { printf %s "$event" | plutil -extract "$1" raw -o - -; }
exec osascript -e 'on run argv
  display notification (item 1 of argv) with title "ComOS" subtitle (item 2 of argv)
end run' "$(field text)" "$(field worker)"
"""]
```

Pass `--worktree` (or `worktree: true` in `comos_spawn`) to start a worker on its own branch.
Worktrees go under `<repo>/.comos/worktrees`, so add `.comos/` to your repository's `.gitignore`.

## Across machines

Pair two daemons once, each with the other's fingerprint. The machine that can be reached (a VPS)
listens; one behind NAT only dials.

```sh
# on the VPS, with  [mesh] listen = "0.0.0.0:7443"  in ~/.comos/config.toml
comos hosts                                    # prints this machine's fingerprint
comos pair mac <mac fingerprint>

# on the Mac
comos pair vps <vps fingerprint> --addr 203.0.113.7:7443
comos hosts                                    # vps: connected
comos peers --host vps
```

A paired host can message and wake agents, but not control workers. To allow that, pair it with
`--control` on the machine that runs the workers (pairing again without it takes it away):

```sh
# on the VPS: the Mac may control my workers
comos pair mac <mac fingerprint> --control

# on the Mac (--cwd is a directory on the VPS)
comos spawn --host vps --kind claude --tier fast --cwd /home/me/work   # -> claude.work.w1@vps
comos dispatch claude.work.w1@vps "run the tests"
comos watch <task> --host vps
```

On a server, run the daemon as a service so it survives reboots, for example a systemd user unit
running `comos daemon` with your login `PATH`, so it can start the agent CLIs.

## Live nudges

Each agent's hooks run `comos hook`, which hands the session its unread mail:

| Agent | Idle session | Busy session |
|---|---|---|
| Claude Code | wakes and answers | mail joins the next prompt, or wakes it when the turn ends |
| Pi, OpenCode | wakes and answers (OpenCode after its first turn) | the same |
| Codex | waits for the next prompt | mail is added at the next prompt or when the turn ends |
| agy | waits | mail is added when the turn ends |

A hook finds its session through the comos MCP server its agent started, so `comos mcp` must be
registered as a direct command, not through a wrapper shell. Woken turns and workers keep their
hooks quiet.

## Inspect

```sh
comos peers          # who is registered, and live
comos log            # recent messages
comos log --thread <id>
```

## Develop

```sh
cargo test
cargo clippy --all-targets -- -D warnings

# Real agent CLIs, spends tokens: every sender wakes every target, and resume per kind.
COMOS_MATRIX_CONFIG=path/to/config.toml cargo test -p comos --test matrix -- --ignored --nocapture
# Each worker driver against its real CLI: prompt, approval, cancel, next turn.
cargo test -p comos-workers --test live -- --ignored --nocapture
# An Opus supervisor runs a worker of every kind, approves one request, cancels one task.
COMOS_MATRIX_CONFIG=path/to/config.toml cargo test -p comos --test control -- --ignored --nocapture
```

## Layout

```
crates/proto    envelope, addresses, agent kinds, tiers, limits (no IO)
crates/store    SQLite endpoints and mailboxes
crates/daemon   comosd socket server, wake runner, nudges, config, client
crates/adapters per-agent headless command and output parser
crates/workers  persistent workers: each CLI's control protocol as one event model
crates/mesh     comosd to comosd over QUIC with pinned certificates
crates/mcp      stdio MCP server
crates/cli      the comos binary
integrations    Pi extension and OpenCode plugin for live nudges, and the comos skill
install.sh      installer and agent setup
docs/DESIGN.md  design and decisions
```
