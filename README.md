# ComOS

A messaging, orchestration and control mesh for coding agents, written in Rust.

Any agent can message, spawn, dispatch to, watch, steer, approve for and stop any other:
Claude Code, Codex, Antigravity (`agy`), OpenCode and Pi, in every direction.
Each task carries a tier (`deep`, `standard`, `fast`) that maps to a model per agent,
for example Opus for planning and Haiku for quick mechanical work.

Status: phase 5. Agents ask and reply through a local daemon, and an `ask` to an agent that is
not running wakes it headless. Any agent can also supervise persistent workers of all five kinds:
spawn, dispatch, watch, steer, approve their permission requests, cancel and kill. Daemons on
different machines pair over QUIC, so an agent on one machine can ask an agent on another. A live
session sees its mail through its own hooks, and an idle Claude Code, pi or opencode session
answers an ask without anyone typing.
See [docs/DESIGN.md](docs/DESIGN.md).

## Use

Install the binary, then register it as an MCP server in each agent. The first `comos mcp` starts
the daemon (`~/.comos`, override with `COMOS_HOME`).

```sh
cargo install --path crates/cli

claude mcp add comos -- comos mcp --kind claude
codex mcp add comos -- comos mcp --kind codex
agy mcp add comos comos mcp --kind agy
pi mcp add comos -- comos mcp --kind pi
# pi: list the tools directly (its default codemode hides them from small models)
jq '.mcpServers.comos.exposure = "direct"' ~/.pi/agent/mcp.json > /tmp/m && mv /tmp/m ~/.pi/agent/mcp.json
opencode mcp add    # interactive: a local server running `comos mcp --kind opencode`
```

Each session gets a name like `claude.comos.1` and the tools `comos_whoami`, `comos_peers`,
`comos_send`, `comos_ask`, `comos_wait`, `comos_inbox` and `comos_reply`.

Each `ask` carries a tier (`deep`, `standard`, `fast`); a woken agent runs the model mapped to it.
Claude's tiers are built in (Opus, Sonnet, Haiku). Map the others in `~/.comos/config.toml`:

```toml
[tiers.agy]
fast = { model = "gemini-3.8-flash-low" }

[tiers.pi]
fast = { model = "opencode-go/claude-haiku-5-5" }

[wake]
registered = ["agy", "pi"]  # these load comos from their own MCP config (registered above)

[programs]            # when the daemon's PATH does not include a CLI
opencode = "/Users/you/.opencode/bin/opencode"
```

Supervising workers, from an agent through the tools `comos_spawn`, `comos_dispatch`,
`comos_watch`, `comos_steer`, `comos_approve`, `comos_cancel`, `comos_kill` and `comos_status`,
or from the CLI as `human`:

```sh
comos spawn --kind codex --tier fast           # -> codex.myproject.w1
comos dispatch codex.myproject.w1 "add a test for parse()"
comos watch <task>                             # events until the task ends
comos approve <request_id> --allow             # or --deny --note "why"
comos cancel <task>
comos status
comos tasks
comos kill codex.myproject.w1
```

Across machines: pair the two daemons once, each with the other's fingerprint. The machine that
can be reached (a VPS) listens; one behind NAT only dials.

```sh
# on the VPS: ~/.comos/config.toml has  [mesh] listen = "0.0.0.0:7443"
comos hosts                                    # prints this machine's fingerprint
comos pair mac <mac fingerprint>
# on the Mac
comos pair vps <vps fingerprint> --addr 203.0.113.7:7443
comos hosts                                    # vps: connected
comos peers --host vps
```

Then any agent can address the other machine: `pi@@vps` (any pi there, woken if none is running),
`codex@myproject@vps`, or an exact endpoint such as `pi.work.1@vps`.

Live nudges: each agent's hooks run `comos hook`, which hands the session its unread mail. Claude
Code, pi and opencode also answer while idle; Codex and agy pick mail up at the start or end of a
turn. `comos mcp` must be registered as a direct command (no wrapper shell): a hook finds its
session through it.

Claude Code, in `~/.claude/settings.json`:

```json
{ "hooks": {
  "SessionStart": [{ "hooks": [{ "type": "command", "command": "comos hook --kind claude idle", "async": true, "asyncRewake": true, "timeout": 86400 }] }],
  "Stop":         [{ "hooks": [{ "type": "command", "command": "comos hook --kind claude idle", "async": true, "asyncRewake": true, "timeout": 86400 }] }],
  "UserPromptSubmit": [{ "hooks": [{ "type": "command", "command": "comos hook --kind claude busy" }] }]
} }
```

Codex, in `~/.codex/hooks.json` (Codex asks you to trust them once):

```json
{ "hooks": {
  "UserPromptSubmit": [{ "hooks": [{ "type": "command", "command": "comos hook --kind codex busy", "timeout": 10 }] }],
  "Stop":             [{ "hooks": [{ "type": "command", "command": "comos hook --kind codex stop", "timeout": 10 }] }]
} }
```

agy, as one more entry in `~/.gemini/config/hooks.json`:

```json
{ "comos": { "Stop": [{ "type": "command", "command": "comos hook --kind agy stop", "timeout": 10 }] } }
```

pi and opencode (2.2 or later), as an extension and a plugin:

```sh
cp integrations/pi/comos.ts ~/.pi/agent/extensions/comos.ts
cp integrations/opencode/comos.ts ~/.config/opencode/plugins/comos.ts
```

```sh
comos peers          # who is registered, and live
comos log            # recent messages
comos log --thread <id>
```

## Layout

```
crates/proto   envelope, addresses, agent kinds, tiers, limits (no IO)
crates/store   SQLite endpoints and mailboxes
crates/daemon  comosd socket server, wake runner, config, client
crates/adapters per-agent headless command and output parser
crates/workers persistent workers: each CLI's control protocol as one event model
crates/mesh    comosd to comosd over QUIC with pinned certificates
crates/mcp     stdio MCP server
crates/cli     the comos binary
integrations   pi extension and opencode plugin for live nudges
docs/DESIGN.md design draft and decisions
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
