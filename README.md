# ComOS

A messaging, orchestration and control mesh for coding agents, written in Rust.

Any agent can message, spawn, dispatch to, watch, steer, approve for and stop any other:
Claude Code, Codex, Antigravity (`agy`), OpenCode and Pi, in every direction.
Each task carries a tier (`deep`, `standard`, `fast`) that maps to a model per agent,
for example Opus for planning and Haiku for quick mechanical work.

Status: phase 1. Agents that are running can ask and reply through a local daemon. Waking idle agents,
the control plane and the cross-machine mesh are next. See [docs/DESIGN.md](docs/DESIGN.md).

## Use

Install the binary, then register it as an MCP server in each agent. The first `comos mcp` starts
the daemon (`~/.comos`, override with `COMOS_HOME`).

```sh
cargo install --path crates/cli

claude mcp add comos -- comos mcp --kind claude
codex mcp add comos -- comos mcp --kind codex
agy mcp add comos comos mcp --kind agy
pi mcp add comos -- comos mcp --kind pi
opencode mcp add    # interactive: a local server running `comos mcp --kind opencode`
```

Each session gets a name like `claude.comos.1` and the tools `comos_whoami`, `comos_peers`,
`comos_send`, `comos_ask`, `comos_wait`, `comos_inbox` and `comos_reply`.

```sh
comos peers          # who is registered, and live
comos log            # recent messages
comos log --thread <id>
```

## Layout

```
crates/proto   envelope, addresses, agent kinds, tiers, limits (no IO)
crates/store   SQLite endpoints and mailboxes
crates/daemon  comosd socket server and its client
crates/mcp     stdio MCP server
crates/cli     the comos binary
docs/DESIGN.md design draft and decisions
```

## Develop

```sh
cargo test
cargo clippy --all-targets -- -D warnings
```
