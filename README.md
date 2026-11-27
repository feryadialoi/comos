# ComOS

A messaging, orchestration and control mesh for coding agents, written in Rust.

Any agent can message, spawn, dispatch to, watch, steer, approve for and stop any other:
Claude Code, Codex, Antigravity (`agy`), OpenCode and Pi, in every direction.
Each task carries a tier (`deep`, `standard`, `fast`) that maps to a model per agent,
for example Opus for planning and Haiku for quick mechanical work.

Status: phase 0. Only the wire types in `crates/proto` exist. See [docs/DESIGN.md](docs/DESIGN.md).

## Layout

```
crates/proto   envelope, addresses, agent kinds, tiers, limits (no IO)
crates/cli     the comos binary
docs/DESIGN.md design draft and open decisions
```

## Develop

```sh
cargo test
cargo clippy --all-targets -- -D warnings
```
