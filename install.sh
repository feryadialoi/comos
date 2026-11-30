#!/bin/sh
# Install ComOS and connect it to the coding agents on this machine.
#
#   curl -fsSL https://raw.githubusercontent.com/feryadialoi/comos/main/install.sh | sh
#   ./install.sh                     # from a checkout: builds this source
#   ./install.sh --no-agents         # only the binary
#   ./install.sh --agents "claude pi"
#
# For each agent it finds (claude, codex, agy, opencode, pi) it registers the comos MCP server,
# adds the live-nudge hooks (DESIGN.md section 8) and the comos skill and, for claude, codex and agy,
# allows the comos tools without a prompt. Every config file it edits is copied to <file>.bak-comos first.
# Running it again changes nothing that is already in place.

# shellcheck disable=SC2016  # $bin and $s in single quotes are jq variables, not shell ones

set -eu

usage() {
    cat <<'USAGE'
Install ComOS and connect it to the coding agents on this machine.

  curl -fsSL https://raw.githubusercontent.com/feryadialoi/comos/main/install.sh | sh
  curl -fsSL .../install.sh | sh -s -- --no-agents     only the binary
  ./install.sh                                         from a checkout: builds this source
  ./install.sh --agents "claude pi"                    only these agents

For each agent it finds (claude, codex, agy, opencode, pi) it registers the comos MCP server,
adds the live-nudge hooks and the comos skill and, for claude, codex and agy, allows the comos tools
without a prompt. Every config file it edits is copied to <file>.bak-comos first. Running it again changes
nothing that is already in place.
USAGE
}

REPO="https://github.com/feryadialoi/comos"
RAW="https://raw.githubusercontent.com/feryadialoi/comos/main"
AGENTS="claude codex agy opencode pi"
SETUP_AGENTS=1

while [ $# -gt 0 ]; do
    case "$1" in
        --no-agents) SETUP_AGENTS=0 ;;
        --agents) shift; AGENTS="${1:?--agents needs a list, such as \"claude pi\"}" ;;
        -h|--help) usage; exit 0 ;;
        *) echo "comos install: unknown option $1" >&2; exit 2 ;;
    esac
    shift
done

say() { printf '%s\n' "$*"; }
step() { printf '\n== %s\n' "$*"; }
die() { printf 'comos install: %s\n' "$*" >&2; exit 1; }

# --- 1. The binary -----------------------------------------------------------------------------

command -v cargo >/dev/null 2>&1 || die "cargo is required: install Rust from https://rustup.rs"

SRC=""
case "$0" in
    */install.sh|install.sh)
        dir=$(CDPATH='' cd -- "$(dirname -- "$0")" && pwd)
        [ -f "$dir/crates/cli/Cargo.toml" ] && SRC="$dir"
        ;;
esac

step "Installing the comos binary"
if [ -n "$SRC" ]; then
    say "from $SRC"
    CARGO_INCREMENTAL=0 cargo install --locked --force --path "$SRC/crates/cli"
else
    say "from $REPO"
    CARGO_INCREMENTAL=0 cargo install --locked --force --git "$REPO" comos
fi
BIN="${CARGO_HOME:-$HOME/.cargo}/bin/comos"
[ -x "$BIN" ] || die "cargo did not install $BIN"
say "installed $BIN"

[ "$SETUP_AGENTS" = 1 ] || { say "Skipping agent setup (--no-agents)."; exit 0; }
command -v jq >/dev/null 2>&1 || die "jq is required to edit agent configs (brew install jq, apt install jq), or pass --no-agents"

# --- 2. Helpers ----------------------------------------------------------------------------------

# Copy a config file aside once before the first edit.
backup() {
    if [ -f "$1" ] && [ ! -f "$1.bak-comos" ]; then cp "$1" "$1.bak-comos"; fi
}

# Apply a jq filter to a JSON file in place, creating it from $3 (default {}) when missing.
jq_edit() {
    file="$1"; filter="$2"; init="${3:-"{}"}"
    mkdir -p "$(dirname "$file")"
    backup "$file"
    [ -f "$file" ] || printf '%s\n' "$init" > "$file"
    tmp="$file.tmp-comos"
    jq --arg bin "$BIN" "$filter" "$file" > "$tmp" && jq -e . "$tmp" >/dev/null && mv "$tmp" "$file"
}

# A file from integrations/: the checkout's copy, or the one on main.
integration() {
    if [ -n "$SRC" ]; then cp "$SRC/integrations/$1" "$2"; else curl -fsSL "$RAW/integrations/$1" -o "$2"; fi
}

has() { command -v "$1" >/dev/null 2>&1; }

# The comos skill (integrations/skill/comos/SKILL.md) into a skills folder.
install_skill() {
    mkdir -p "$1/comos"
    integration skill/comos/SKILL.md "$1/comos/SKILL.md"
    say "skill: $1/comos/SKILL.md"
}

# --- 3. Each agent -------------------------------------------------------------------------------

setup_claude() {
    if claude mcp get comos >/dev/null 2>&1; then say "MCP server: already registered"
    else claude mcp add --scope user comos -- "$BIN" mcp --kind claude >/dev/null; say "MCP server: registered (user scope)"; fi

    f="$HOME/.claude/settings.json"
    if [ -f "$f" ] && grep -q 'comos hook --kind claude' "$f"; then say "hooks: already in $f"
    else
        jq_edit "$f" '
          .hooks.SessionStart = ((.hooks.SessionStart // []) + [{hooks: [{type: "command", command: ($bin + " hook --kind claude idle"), async: true, asyncRewake: true, timeout: 86400}]}])
          | .hooks.Stop = ((.hooks.Stop // []) + [{hooks: [{type: "command", command: ($bin + " hook --kind claude idle"), async: true, asyncRewake: true, timeout: 86400}]}])
          | .hooks.UserPromptSubmit = ((.hooks.UserPromptSubmit // []) + [{hooks: [{type: "command", command: ($bin + " hook --kind claude busy")}]}])'
        say "hooks: added to $f"
    fi
    if jq -e '(.permissions.allow // []) | index("mcp__comos")' "$f" >/dev/null 2>&1; then say "allow rule: already in $f"
    else jq_edit "$f" '.permissions.allow = ((.permissions.allow // []) + ["mcp__comos"])'; say "allow rule: mcp__comos added"; fi
}

setup_codex() {
    if codex mcp get comos >/dev/null 2>&1; then say "MCP server: already registered"
    else codex mcp add comos -- "$BIN" mcp --kind codex >/dev/null; say "MCP server: registered"; fi

    cfg="${CODEX_HOME:-$HOME/.codex}/config.toml"
    if awk '/^\[/{in_comos=($0=="[mcp_servers.comos]")} in_comos && /^default_tools_approval_mode/{found=1} END{exit !found}' "$cfg"; then
        say "allow rule: already in $cfg"
    else
        backup "$cfg"
        awk '{print} $0=="[mcp_servers.comos]"{print "default_tools_approval_mode = \"approve\""}' "$cfg" > "$cfg.tmp-comos" && mv "$cfg.tmp-comos" "$cfg"
        say "allow rule: default_tools_approval_mode = \"approve\" for comos"
    fi

    f="${CODEX_HOME:-$HOME/.codex}/hooks.json"
    if [ -f "$f" ] && grep -q 'comos hook --kind codex' "$f"; then say "hooks: already in $f"
    else
        jq_edit "$f" '
          .hooks.UserPromptSubmit = ((.hooks.UserPromptSubmit // []) + [{hooks: [{type: "command", command: ($bin + " hook --kind codex busy"), timeout: 10}]}])
          | .hooks.Stop = ((.hooks.Stop // []) + [{hooks: [{type: "command", command: ($bin + " hook --kind codex stop"), timeout: 10}]}])' '{"hooks":{}}'
        say "hooks: added to $f (codex asks you to trust them once)"
    fi
}

setup_agy() {
    if agy mcp list 2>/dev/null | grep -qw comos; then say "MCP server: already registered"
    else agy mcp add comos "$BIN" mcp --kind agy >/dev/null; say "MCP server: registered"; fi

    f="$HOME/.gemini/config/hooks.json"
    # PreInvocation marks the session busy, so comosd types a nudge into its pane only while idle.
    if [ -f "$f" ] && grep -q 'hook --kind agy active' "$f"; then say "hooks: already in $f"
    else
        jq_edit "$f" '.comos = {
            PreInvocation: [{type: "command", command: ($bin + " hook --kind agy active"), timeout: 10}],
            Stop: [{type: "command", command: ($bin + " hook --kind agy stop"), timeout: 10}]}'
        say "hooks: added to $f"
    fi
    # The same rule a woken agy gets through --settings; `mcp(comos)` alone does not match the tools.
    f="$HOME/.gemini/antigravity-cli/settings.json"
    if jq -e '(.permissions.allow // []) | index("mcp(comos/*)")' "$f" >/dev/null 2>&1; then say "allow rule: already in $f"
    else jq_edit "$f" '.permissions.allow = ((.permissions.allow // []) + ["mcp(comos/*)"])'; say "allow rule: mcp(comos/*) added"; fi
}

setup_opencode() {
    dir="${XDG_CONFIG_HOME:-$HOME/.config}/opencode"
    f="$dir/opencode.json"
    if [ -f "$f" ] && jq -e '.mcp.comos // .mcp.servers.comos' "$f" >/dev/null 2>&1; then say "MCP server: already in $f"
    else
        jq_edit "$f" '
          {type: "local", command: [$bin, "mcp", "--kind", "opencode"], enabled: true} as $s
          | if .mcp.servers then .mcp.servers.comos = $s else .mcp.comos = $s end' '{"$schema":"https://opencode.ai/config.json"}'
        say "MCP server: added to $f"
    fi
    mkdir -p "$dir/plugins"
    integration opencode/comos.ts "$dir/plugins/comos.ts"
    say "plugin: $dir/plugins/comos.ts (needs opencode 2.2 or later)"
}

setup_pi() {
    dir="${PI_CODING_AGENT_DIR:-$HOME/.pi/agent}"
    f="$dir/mcp.json"
    if [ -f "$f" ] && jq -e '.mcpServers.comos' "$f" >/dev/null 2>&1; then say "MCP server: already in $f"
    else
        jq_edit "$f" '.mcpServers.comos = {command: $bin, args: ["mcp", "--kind", "pi"], exposure: "direct"}'
        say "MCP server: added to $f"
    fi
    mkdir -p "$dir/extensions"
    integration pi/comos.ts "$dir/extensions/comos.ts"
    say "extension: $dir/extensions/comos.ts"
    if [ -f "$dir/settings.json" ] && grep -q -- '-builtin:mcp' "$dir/settings.json"; then
        say "note: $dir/settings.json turns MCP off (-builtin:mcp); run pi with -e builtin:mcp to use comos"
    fi
}

for agent in $AGENTS; do
    case "$agent" in
        claude|codex|agy|pi) found=$(has "$agent" && echo yes || echo no) ;;
        opencode) found=$( { has opencode || [ -x "$HOME/.opencode/bin/opencode" ]; } && echo yes || echo no) ;;
        *) die "unknown agent $agent (claude, codex, agy, opencode, pi)" ;;
    esac
    step "$agent"
    if [ "$found" = no ]; then say "not installed, skipped"; continue; fi
    "setup_$agent"
    case "$agent" in
        claude) install_skill "$HOME/.claude/skills" ;;
        *) shared_skill=1 ;;
    esac
done

# Codex, agy, OpenCode and Pi all read the shared Agent Skills folder.
if [ "${shared_skill:-0}" = 1 ]; then
    step "shared skill"
    install_skill "$HOME/.agents/skills"
fi

step "Done"
say "Restart running agent sessions to pick up comos. Pair machines with: comos hosts, comos pair."
