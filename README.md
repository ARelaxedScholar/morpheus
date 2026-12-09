<p align="center">
  <img src="docs/assets/morpheus-pentachoron.gif" alt="Morpheus 4D Pentachoron" width="520" />
</p>

<p align="center">
  <a href="https://github.com/ARelaxedScholar/morpheus/actions/workflows/ci.yml"><img src="https://github.com/ARelaxedScholar/morpheus/actions/workflows/ci.yml/badge.svg" alt="CI" /></a>
  <a href="morpheus-core/spec.edw.lock.json"><img src="https://img.shields.io/badge/Verus-Formally%20Verified-2dd4bf?style=flat&logo=rust" alt="Verus Formally Verified" /></a>
  <a href="https://github.com/ARelaxedScholar/edelweiss"><img src="https://img.shields.io/badge/Edelweiss-v0.3.0%20(0%20assume%20%C2%B7%200%20unsafe)-34d399?style=flat" alt="Edelweiss Verified" /></a>
  <a href="flake.nix"><img src="https://img.shields.io/badge/NixOS-Flake-7aa2f7?style=flat&logo=nixos" alt="NixOS Flake" /></a>
  <a href="LICENSE"><img src="https://img.shields.io/badge/License-MIT-a78bfa?style=flat" alt="MIT License" /></a>
</p>

# Morpheus

**The Pareto-optimal harness that learns with you.**

Morpheus is two things in one fast terminal UI:

1. **A standalone agent harness** with a lean 4-tool loop (`read`, `write`, `edit`, `bash`) and an optional `/freehand` bash-only mode for minimal token overhead.
2. **A single control pane over every harness you already use**: Claude Code, Codex, OpenCode, Pi, Reasonix, and Antigravity (`agy`).

Switch models and harnesses mid-conversation with `Ctrl+P`, resume conversations from any harness with `/resume`, keep an append-only tamper-evident log of every turn, and enforce role boundaries with a small formally verified Rust core.

---

## Why "Pareto-optimal"?

Two reasons: one structural, one empirical.

**1. Structurally, `/naked` mode makes it impossible to do worse.**
If Morpheus's default context shaping or policy layer ever underperforms your bare harness on a task, run `/naked on`. Morpheus steps out of the way: `/resume` attaches directly to the underlying harness's native session, and switching harnesses dumps your full conversation verbatim into the next one. You get the bare harness experience while keeping one unified UI, `Ctrl+P` switching, live streaming, and your audit log.

**2. Morpheus improves whenever any other harness improves.**
Instead of forcing you to abandon Claude Code, Codex, OpenCode, Pi, Reasonix, or `agy`, Morpheus absorbs them. You keep your existing subscriptions, local model configs, and favorite tools without juggling five terminal tabs. And when you want maximum token efficiency with zero external installs, Morpheus's built-in loop gives you the 4-tool surface or `/freehand` bash-only collapse.

---

## Supported Harnesses

Morpheus auto-discovers models from your local configs (`reasonix`, `pi`, `opencode`, plus curated presets and BYOK) and shows honestly how each harness executes:

| Harness | Mode | Live Streaming | Multi-turn | Thinking Effort |
|---|---|---|---|---|
| `morpheus` (built-in) | `wire` | Yes (tokens + tools) | Yes | Yes (`reasoning_effort`) |
| `agy` (Antigravity) | `acp` | Yes (thinking + tools + text) | Yes (warm ACP) | Yes (`session/set_model`) |
| `reasonix` | `acp` | Yes (thinking + tools + text) | Yes (warm ACP) | CLI `-p` only |
| `claude` (Claude Code) | `cli` | Yes (stream-json) | Yes (`--resume`) | Yes (`--effort`) |
| `codex` | `cli` | Yes (`exec --json`) | Yes (`exec resume`) | Yes (`model_reasoning_effort`) |
| `opencode` | `cli` | Yes (`--format json`) | Yes (`--session`) | Yes (`provider/model#effort`) |
| `pi` | `cli` | Yes (`--mode json`) | Yes (`--session-id`) | Yes (`--thinking`) |

---

## Cross-harness skills

Morpheus discovers Agent Skills from every harness root — `~/.agents/skills`,
`~/.claude/skills`, `~/.pi/agent/skills` (including flat `*.md` skills),
`~/.gemini/antigravity-cli/skills`, plugin skill dirs, and the workspace's
`.agents/skills` / `.claude/skills`. `/skills [query]` lists them by name,
source harness, and description.

The built-in `morpheus` harness can use a skill that belongs to another
harness: `list_skills` returns the catalog and `load_skill(name)` returns the
`SKILL.md` body (frontmatter parsed, block descriptions included). The `skills`
toolset is enabled for the default orchestrator, implementer, reviewer, and
free roles; it is read-only and collapses away under Freehand.

Native harnesses keep their own skill roots, but `/skills use <name>` queues the
selected skill body as a prompt block for the next turn, including when that
turn is dispatched to a native CLI or ACP harness.

---

## Cross-harness MCP

Morpheus's own extension surface is not built on MCP, but `/mcp` is a
first-class command because MCP servers are where a lot of existing harness
configuration lives. Morpheus reads the server declarations from every harness
it supports and exposes the union as one catalog:

| Harness | Config read |
|---|---|
| Morpheus | `~/.config/morpheus/mcp.toml`, `<workspace>/.morpheus/mcp.toml` |
| Claude Code | `~/.claude.json` (`mcpServers`, per-project entries), `~/.claude/settings.json`, `<workspace>/.mcp.json` |
| Codex | `~/.codex/config.toml` `[mcp_servers.*]`, `<workspace>/.codex/config.toml` |
| OpenCode | `~/.config/opencode/opencode.json(c)` `mcp`, workspace `opencode.json(c)` |
| Pi | `~/.pi/agent/mcp.json`, `~/.pi/agent/settings.json`, `<workspace>/.pi/mcp.json` |
| Antigravity / Gemini | `~/.gemini/settings.json`, `~/.gemini/config/mcp_config.json`, `~/.gemini/antigravity*/mcp_config.json` |
| Reasonix | `~/.reasonix/config.toml` and `reasonix.toml` `[[plugins]]` entries |
| Also | `~/.copilot/mcp-config.json`, `~/.cursor/mcp.json`, VS Code `mcp.json`, Windsurf, Claude desktop |

`/mcp` is Morpheus-owned in every tab, so typing it under Claude Code, Codex,
OpenCode, or Pi opens the unified catalog instead of forwarding the native
command. Same-config duplicates are merged into one row with every source
shown; conflicting servers that share a name stay reachable as `name@source`.
Workspace-scoped MCP config can spawn processes, so it is ignored until the
workspace is trusted (`morpheus trust`). Morpheus never rewrites another
harness's config.

```sh
/mcp                          # list servers discovered across every harness
/mcp tools [server]           # connect and list live tools
/mcp call <server> <tool> {}  # invoke a tool
/mcp add <name> -- <cmd...>   # add a stdio server to ~/.config/morpheus/mcp.toml
/mcp add <name> --url <url>   # add a streamable-HTTP server
/mcp import <name>            # copy a foreign server into Morpheus config
/mcp show|remove|enable|disable|reload
```

The same operations are scriptable:

```sh
morpheus mcp list [--json]
morpheus mcp tools [server] [--json]
morpheus mcp call <server> <tool> --args '{"query":"..."}'
morpheus mcp add <name> --workspace -- node server.js
```

Morpheus's own config uses the same declaration in TOML:

```toml
[[servers]]
name = "switchboard"
command = "node"                 # stdio
args = ["server.js"]
env = { WORKSPACE = "/repo" }

[[servers]]
name = "context7"
url = "https://mcp.context7.com/mcp"   # streamable HTTP
headers = { Authorization = "Bearer ${CONTEXT7_TOKEN}" }
```

`${VAR}` and `${VAR:-default}` are expanded from the environment when the
server is launched, so secrets can stay out of the config file.

Transports: stdio subprocesses, streamable HTTP, and legacy HTTP+SSE. The
built-in loop exposes live MCP tools through the `mcp` toolset (enabled for
the default `free` role; add `mcp` to another role's `toolsets` to opt in).
Read-only roles only see tools that declare MCP's `readOnlyHint`, and the
Freehand collapse still removes every MCP tool. Tool output is truncated at
the normal tool-result cap, and images returned by MCP are attached visually.
Like a plugin, an MCP server runs with your user authority; only enable
servers you trust. Remote servers that require an interactive OAuth login
still need their native harness, or a pre-issued bearer token in `headers`.

---

## Workspace trust

A cloned repository is untrusted input. Repo-scoped configuration that can
choose a program or grant authority is ignored until you trust the workspace:

- `.morpheus/plugins/*.toml` (hooks, filters, and tools)
- `.morpheus/harnesses/*.toml`
- workspace MCP declarations (`.morpheus/mcp.toml`, `.mcp.json`, and harness-specific workspace configs)
- `profiles/*.toml` and `.morpheus/profiles/*.toml`

```sh
morpheus trust                 # trust --dir (default: the current workspace)
morpheus trust --list
morpheus trust --revoke
MORPHEUS_TRUST_WORKSPACE=1 morpheus run ...   # ephemeral/CI opt-in
```

`morpheus init` trusts the workspace it initializes. User-level config under
`~/.config/morpheus/` is always trusted. Plugin subprocesses also lose
Morpheus's own provider credential variables (`OPENAI_API_KEY`,
`ANTHROPIC_API_KEY`, …) so a plugin cannot read your model keys.

---

## Model discovery

Morpheus reads each harness's own current catalog instead of shipping a stale
snapshot:

| Harness | Source |
|---|---|
| `codex` | `~/.codex/models_cache.json` (visible models) + `~/.codex/config.toml` default |
| `claude` | `~/.claude/cache/model-catalog/*.json` (main section) + `~/.claude/settings.json` alias |
| `opencode` | live `opencode models` (falls back to `~/.config/opencode/opencode.json`) |
| `agy` | live `agy models` (falls back to a current-built-in list) |
| `reasonix` | `~/.reasonix/config.toml` provider `models` (legacy `~/.config/reasonix/config.toml` last) |
| `pi` | `~/.pi/agent/models.json` |
| `morpheus` | built-in BYOK seed + `~/.config/morpheus/models.toml` / `<workspace>/.morpheus/models.toml` |

`morpheus models list` prints every discovered model and whether it is usable
right now (`needs OPENAI_API_KEY`, `local endpoint not reachable`, and so on).
The TUI `/model` picker puts usable models first, marks no-key rows, and refuses
to select them. `morpheus models list --json` returns the same data for scripts.

Add or override a built-in BYOK model without recompiling:

```sh
morpheus models add openai gpt-6-luna --label "GPT-6 Luna"
morpheus models add anthropic claude-opus-5-5 --tier frontier --workspace
```

That appends to `~/.config/morpheus/models.toml` (or
`<workspace>/.morpheus/models.toml` with `--workspace`):

```toml
[[models]]
id = "gpt-6-luna"
provider = "openai"     # any provider preset: openai, anthropic, deepseek, gemini, ollama, ...
label = "GPT-6 Luna"
tier = "frontier"       # optional; otherwise inferred
```

Set `MORPHEUS_DISABLE_LIVE_MODEL_DISCOVERY=1` to keep discovery fully offline
(configs/caches only). Live harness commands have a timeout and are cached for
60 seconds.

---

## Quick Start

### Install

```sh
# Cargo (from a local checkout)
cargo install --path morpheus-cli

# NixOS / Nix flakes
nix profile install github:ARelaxedScholar/morpheus
# or run without installing
nix run github:ARelaxedScholar/morpheus
```

### Launch

```sh
# Open the interactive TUI (remembers your last harness, model, role, and theme)
morpheus
```

### Everyday Shortcuts & Commands

| Action | Shortcut / Command |
|---|---|
| Fuzzy-switch model across all harnesses | `Ctrl+P` or `/model` (`Tab` filters by harness) |
| Start a fresh conversation tab (resets context & warm ACP) | `/new` (or `/new <name>`) |
| Fork, browse, or rewind conversation branches | `/fork [name]`, `/tree [phrase]` (full history incl. resumed turns & tool calls; type or pass a phrase to fuzzy-find a jump point) |
| Compact context & reset warm session | `/compact [focus]` |
| Copy last reply / export transcript / rename tab | `/copy`, `/export [path]`, `/name <name>` |
| Interactive settings editor / harness auth login | `/settings`, `/login [harness]` |
| List, inspect, import, or call MCP servers from every harness | `/mcp` (`/mcp tools`, `/mcp import <name>`) |
| Hot-reload profiles, tiers, themes, and model catalog | `/reload` |
| Resume a session from Morpheus, `agy`, `pi`, `claude`, `codex`, `reasonix` | `/resume` (`Tab` filters by source) |
| Toggle naked mode (full-context hotswap + native session reuse) | `/naked` (`/naked on`, `/naked off`, `/naked archive`) |
| Cycle reasoning / thinking effort | `Shift+Tab` or `/thinking` |
| Cycle role (`orchestrator`, `implementer`, `reviewer`) | `Tab` (when input is empty) |
| Toggle Freehand bash-only mode (built-in harness) | `/freehand` |
| Toggle right-side policy, ledger, and model inspector | `Ctrl+I` |
| Run a live streaming shell command right in the pane | `!<command>` (e.g. `!cargo test`) |
| Queue your next prompt while a reply is still streaming | Type and press `Enter` |
| Suspend to shell / resume with `fg` | `Ctrl+Z` |
| Hot-swap color theme | `/theme <name>` |

---

## Headless CLI

Everything in the TUI also works scriptably (with `--json` support):

```sh
morpheus init                                        # Write role profiles and open the isolated profile store
morpheus status                                      # Show workspace, harnesses, roles, and ledger health
morpheus run --harness morpheus --dry-run "check"    # Preview gated request without calling an API
morpheus swap --from agy --to claude --intent "..."  # Seal a SHA-256 handoff packet between harnesses
morpheus verify cmd --task t1 --claim "tests" -- cargo test
morpheus ledger verify                               # Verify the SHA-256 hash chain
morpheus mcp list --json                             # MCP servers discovered from every harness
morpheus mcp tools context7 --json                   # Live tools from one server
```

The TUI and CLI share one isolated profile store outside the repo:
`$XDG_DATA_HOME/morpheus/profiles/<profile>/` (normally
`~/.local/share/morpheus/profiles/<profile>/`). `MORPHEUS_PROFILE` wins, then
the directory's `/profile` pin, then `default`. Role definitions and plugins
still come from `<workspace>/profiles/*.toml` and
`<workspace>/.morpheus/plugins/`.

---

## How Memory & Verification Work

- **Tamper-evident log:** Every request, response, refusal, and verified checkpoint is appended to a SHA-256 hash-chained JSONL log under `profiles/<profile>/logs/`. Refusals are recorded as rows, never silently dropped.
- **Verified checkpoints (not LLM opinions):** Knowledge cards under `profiles/<profile>/cards/` (indexed with SQLite FTS5) can only be promoted after a real deterministic check passes (a command exit code, a content hash, or a Verus/Edelweiss proof). An LLM saying "looks good" does not count.
- **Large output handles:** Large tool outputs can be stored as SHA-256 blobs under `profiles/<profile>/handles/` and recalled on demand instead of bloating your prompt.
- **Persistent preferences:** Your last harness, model, provider, role, theme, thinking effort, and `/naked` preference are saved to `~/.config/morpheus/prefs.json`.

---

## Architecture & Formal Verification

Morpheus follows a strict **functional core, imperative shell** split:

```
morpheus-cli      Terminal UI and CLI commands (unverified)
      |
morpheus-runtime  I/O, ledger, adapters, ACP/CLI runners, memory (unverified)
      |
morpheus-core     Pure policy engine (Verus-verified via Edelweiss)
```

`morpheus-core` contains the entire policy surface ([morpheus-core/src/spec.rs](morpheus-core/src/spec.rs), pinned by [morpheus-core/spec.edw.lock.json](morpheus-core/spec.edw.lock.json)) and is checked in CI on every push using Verus `0.2026.12.06.d8ac11a` with **zero `assume`**, **zero `admit`**, **zero `unsafe`**, and **zero lint escapes**.

What the proofs guarantee:

- **No privilege escalation:** child role permissions (`grant.rs`) can only narrow parent permissions, never widen them.
- **Deterministic refusals:** every policy check (`sight.rs`) is total and returns from a closed 9-code vocabulary (stale epoch, fuel exhausted, unsupported harness flag, lower-tier freehand crossover, unbound handle, etc.).
- **Guaranteed loop termination:** each step consumes exactly 1 fuel unit and stops at `0`.
- **Verified-only promotion:** checkpoint states (`mark.rs`) only reach verified status through a passing deterministic verifier, never narrative output.
- **Structured-only boundaries:** when a role requires machine-readable output (`barricade.rs`), prose is refused at the edge.

### Explicitly Outside the Proof (TCB)

To stay honest about what formal verification covers: `morpheus-runtime`, `morpheus-cli`, HTTP/subprocess/filesystem/SQLite I/O, token-count heuristics, the Verus/Z3/Edelweiss toolchain, and the OS are **outside** the verified core.

---

## Development & Verification

```sh
# 1. Verify the frozen policy core (Verus + Edelweiss anti-cheat audit)
edw verify morpheus-core --lock morpheus-core/spec.edw.lock.json --json

# 2. Run the full workspace test suite
cargo test --workspace

# 3. Run clippy with warnings denied
cargo clippy -p morpheus-runtime -p morpheus-cli --all-targets --no-deps -- -D warnings

# 4. Build the NixOS flake package
nix build . --no-link
```

## License

MIT. See [LICENSE](LICENSE).
