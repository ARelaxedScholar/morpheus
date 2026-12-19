<p align="center">
  <img src="docs/assets/morpheus-pentachoron.gif" alt="Morpheus 4D Pentachoron" width="480" />
</p>

<p align="center">
  <a href="https://getmorpheus.dev"><img src="https://img.shields.io/badge/Website-getmorpheus.dev-e7f63b?style=flat&labelColor=111111" alt="Website" /></a>
  <a href="https://github.com/ARelaxedScholar/morpheus/actions/workflows/ci.yml"><img src="https://github.com/ARelaxedScholar/morpheus/actions/workflows/ci.yml/badge.svg" alt="CI" /></a>
  <a href="flake.nix"><img src="https://img.shields.io/badge/NixOS-Flake-7aa2f7?style=flat&logo=nixos" alt="NixOS Flake" /></a>
  <a href="LICENSE"><img src="https://img.shields.io/badge/License-MIT-a78bfa?style=flat" alt="MIT License" /></a>
</p>

# Morpheus

**One fast Rust terminal control plane for every coding harness. Zero Electron.**

Morpheus absorbs your existing local setup (Claude Code, Codex, OpenCode, Pi, Reasonix, and Antigravity `agy`) into a single native Rust binary (17.0 MiB stripped, 27 ms first TUI frame, ~8.3 MiB idle RSS, 0 idle child processes) that runs anywhere you have a shell: local terminal, `tmux`, Neovim `:terminal`, SSH, and NixOS.

- **Switch harnesses & models mid-conversation (`Ctrl+P`):** hotswap between Claude Code, Codex, OpenCode, Pi, Antigravity, Reasonix, or the built-in loop without losing context.
- **Absorb what you already configured:** auto-discovers local model catalogs, foreign conversation sessions (`/resume`), PTY login/logout (`/auth`), Agent Skills (`/skills`), MCP servers across 12+ tools (`/mcp`), and workspace rules (`/rules`).
- **Standalone built-in agent included:** lean 4-tool loop (`read`, `write`, `edit`, `bash`), BYOK providers, mid-stream steering (`/steer`), and `/freehand` bash-only mode with zero external installs required.
- **Terminal-native Git safety:** automatic per-turn checkpoints under `refs/morpheus/checkpoints/*` (never touches `HEAD`, `.git/index`, or `git stash`), reversible `/undo`, colorized `/diff`, and isolated `/worktree` tabs.
- **Verus-checked policy kernel (explicit TCB):** `morpheus-core` (1,615 LOC, zero `assume`/`admit`/`unsafe`) is formally verified in CI for permission monotonicity, loop termination, and verified-only memory promotion. The imperative runtime and CLI (`morpheus-runtime` + `morpheus-cli`, ~148k LOC) sit outside the formal proof and are defended by tests, workspace trust, and clippy.

### Install in one line

```sh
curl -fsSL https://getmorpheus.sh | sh
```

Or via Nix / Cargo:

```sh
nix run github:ARelaxedScholar/morpheus          # try without installing
nix profile install github:ARelaxedScholar/morpheus
cargo install --locked --git https://github.com/ARelaxedScholar/morpheus morpheus-cli
```

Then run `morpheus` in any repo. Live demo & interactive walkthrough at **[getmorpheus.dev](https://getmorpheus.dev)**.

<p align="center">
  <a href="https://getmorpheus.dev/#pane">
    <img src="site/morpheus-demo-poster.png" alt="Morpheus terminal control plane preview (watch demo at getmorpheus.dev)" width="780" />
  </a>
</p>

> **Status (`0.2.0 beta`):** The deterministic fixture suite, Verus policy kernel, and `/bug` / `/git_issue` diagnostics are green. Live vendor-harness/provider verification and remaining open items are tracked in [docs/KNOWN_ISSUES.md](docs/KNOWN_ISSUES.md) and [CHANGELOG.md](CHANGELOG.md).

---

## Why Morpheus vs. Electron ADEs or Single-Vendor CLIs?

Desktop Agent Development Environments (like Orca or Conductor) are great if you want an Electron GUI with embedded browser tabs. Morpheus is built for engineers who live in the terminal and refuse Electron overhead:

| Capability | Morpheus | Electron ADEs (e.g. Orca) | Single-vendor CLI (Claude Code, Codex, etc.) |
|---|---|---|---|
| **Runtime & footprint** | Single Rust binary (17.0 MiB stripped), ~8.3 MiB idle RSS, 0 daemons | Electron + Node/Chromium desktop app | Node/Python/Go per vendor |
| **SSH / `tmux` / Neovim `:terminal`** | Native (OSC 52, `Ctrl+Z`/`fg`, inline `!<cmd>`) | Desktop GUI required (remote via companion/SSH bridge) | Native, one vendor at a time |
| **Mid-conversation harness swap** | `Ctrl+P` / `/swap` (13 ms sealed handoff) | Separate agent pods per worktree | Locked to one vendor |
| **Absorbs foreign sessions, MCP & skills** | Unified `/resume`, `/mcp`, `/skills`, `/rules` | Per-pod CLI configs | Own ecosystem only |
| **Git undo without touching `HEAD`/stash** | Per-turn `refs/morpheus/checkpoints/*` + `/undo` | Worktree/branch isolation | Varies / manual |
| **Scriptable UNIX primitive** | Every core command supports `--json` headlessly | GUI-first | Varies |
| **Formal policy kernel** | Verus-verified `morpheus-core` (1,615 LOC; ~148k LOC runtime/CLI unverified) | None | None |

### Measured performance ([docs/PERFORMANCE.md](docs/PERFORMANCE.md))

Measured on Linux x86-64 release builds with isolated `HOME` fixtures (full reproduction steps in [docs/PERFORMANCE.md](docs/PERFORMANCE.md)):

| Metric | Measured | Budget |
|---|---:|---:|
| Stripped release binary (`.tar.gz`) | **17.0 MiB** (7.3 MiB tarball) | |
| CLI boot (`morpheus --version` median) | **2.7 ms** | |
| First interactive TUI frame | **27 ms** | < 1,500 ms |
| Typed text visible | **4 ms** | < 250 ms |
| Idle RSS (0 idle child processes) | **8.3 MiB** | < 150 MiB |
| One-shot `morpheus status` (warm p50) | **14 ms** | < 1,000 ms |
| `/swap` to sealed handoff packet | **13 ms** | |
| Search 10,001 sessions (behind 10k sidechains) | **20 ms** | < 500 ms |
| Search 10,001 sessions + 128 MiB streaming scan | **220 ms** (10.5 MiB RSS) | < 3,000 ms |

---

## Why Terminal-First?

Morpheus is built around a Pareto-optimal invariant: absorb every harness it wraps so it is never worse than the best of them, while adding the control plane they lack:

- **Instant and tiny:** single Rust binary (17.0 MiB stripped), lazy transcript rendering, bounded memory, zero Node/Chromium daemon. Runs over SSH and inside `tmux` with OSC 52 clipboard passthrough, `Ctrl+Z`/`fg`, and inline `!<cmd>` streaming shell.
- **Absorbs everything you already configured:** open Morpheus in a repo and it immediately picks up your local harness model catalogs, foreign conversation sessions (`/resume`), PTY login/logout (`/auth`), Agent Skills (`/skills`), MCP servers across 12+ tools (`/mcp`), and workspace instruction files (`/rules`).
- **Git safety without leaving the terminal:** automatic per-turn lightweight Git checkpoints (stored under `refs/morpheus/checkpoints/*` without touching `HEAD`, `.git/index`, or `git stash`), reversible `/undo`, colorized `/diff`, and isolated `/worktree` tabs.
- **No downside with `/naked`:** if Morpheus's default context shaping or policy layer ever gets in the way, run `/naked on` to attach straight to native harness sessions and pass full verbatim history on hotswaps.
- **Scriptable UNIX primitive:** every core operation works headlessly with `--json` (`morpheus run`, `swap`, `verify`, `ledger`, `mcp`, `models`, `trust`).

---

## Supported Harnesses

Morpheus auto-discovers models from your local configs (`reasonix`, `pi`, `opencode`, `claude`, `codex`, `agy`, plus BYOK presets) and shows honestly how each harness executes:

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

## Terminal Git Safety

Morpheus keeps your working tree safe without requiring a desktop GUI:

- **Per-turn checkpoints:** before each non-read-only agent turn inside a Git repo, Morpheus snapshots tracked edits, deletions, and untracked non-ignored files using a temporary `GIT_INDEX_FILE` and pins the tree under `refs/morpheus/checkpoints/<tab>/*`. Your `HEAD`, `.git/index`, `git stash`, and `.gitignore`'d build artifacts are never touched.
- **`/diff [staged|stat|checkpoint [n]|<ref>]`:** colorized unified diff right in the scrollable transcript.
- **`/undo [list|<n|sha>]`:** restores your working tree cleanly to any checkpoint and automatically saves a `pre-undo` safety checkpoint first so `/undo` itself is reversible.
- **`/worktree [list|new <name> [base]|switch <name|main>|remove <name> [--force]]`:** spin up an isolated Git worktree branch (`morpheus/<name>`) under your Morpheus state directory and switch the active tab into it in one command.

---

## Cross-harness skills & project rules

Morpheus discovers Agent Skills from every harness root (`~/.agents/skills`, `~/.claude/skills`, `~/.pi/agent/skills` including flat `*.md` skills, `~/.gemini/antigravity-cli/skills`, plugin skill dirs, and workspace `.agents/skills` / `.claude/skills`). `/skills [query]` lists them by name, source harness, and description.

The built-in `morpheus` harness can use a skill that belongs to another harness: `list_skills` returns the catalog and `load_skill(name)` returns the `SKILL.md` body. The `skills` toolset is enabled for the default orchestrator, implementer, reviewer, and free roles; it is read-only and collapses away under Freehand.

Native harnesses keep their own skill roots, but `/skills use <name>` queues the selected skill body as a prompt block for the next turn, including when that turn is dispatched to a native CLI or ACP harness.

**Project instruction files (`/rules`):** Morpheus also discovers `AGENTS.md`, `AGENTS.local.md`, `CLAUDE.md`, `CLAUDE.local.md`, `.claude/CLAUDE.md`, `GEMINI.md`, `.github/copilot-instructions.md`, and `.cursorrules` (deduplicated by SHA-256, symlink-contained inside the workspace). For trusted workspaces (`morpheus trust`), they are automatically absorbed into the built-in `morpheus` system prompt (skipped under `/freehand`) and shown in the `Ctrl+I` inspector.

### Built-in `webfetch`

The built-in loop can read a URL directly: `webfetch` fetches an absolute `http(s)` URL with the existing in-process HTTP client (no new process or dependency), strips HTML down to text, and returns a short `url -> status content-type` header plus the body. Bodies are hard-capped at **256 KiB** (the cap is enforced after lossy UTF-8 conversion, so the returned body can never exceed it), `image/*` and `application/octet-stream` bodies are refused, and only `http`/`https` is allowed (scheme is case-insensitive). Loopback, private, link-local, and multicast hosts are blocked after DNS resolution; resolution failure fails closed as `blocked_host`.

`webfetch` is gated by **both** the `web` toolset **and** the `remote` workspace bit, so it is a strict read capability and is absent under `/freehand`. The default orchestrator, implementer, and free roles opt in; reviewer and verifier stay offline. To opt a custom profile in, add `"web"` to its `toolsets` and `"remote"` to its `workspaces` in the profile TOML.

---

## Project commands

Morpheus also reads OpenCode-style Markdown commands: `/<name> args` expands a
prompt template and sends it as an ordinary turn to whichever harness is active
(the built-in loop or an external CLI). Expansion is in-process; a command is a
prompt template, never a shell script.

Commands live in:

- `<workspace>/.morpheus/commands/**/*.md` — only after `morpheus trust`
  (a cloned repository is untrusted input).
- `~/.config/morpheus/commands/**/*.md` — always.

Nested paths become colon names: `.morpheus/commands/review/deep.md` is
`/review:deep`. A workspace command overrides a user command with the same
name, and commands that collide with any built-in slash name or alias (`exit`,
`config`, `mem`, `dry`, …) are hidden.

```markdown
<!-- .morpheus/commands/review.md -->
---
description: Review a change with a focused checklist
argument-hint: <path> [focus]
---
Review the change at $1. Focus: $ARGUMENTS

Read @README.md for project context.
```

- `$ARGUMENTS` is the raw text after the command name.
- `$1` … `$9` are shell-like positional tokens (single quotes, double quotes,
  and backslash escapes are respected; a missing position is empty).
- `@path` includes a file from **inside** the workspace as
  `[FILE <rel>]\n<contents>\n[/FILE]`. Absolute paths, `..`, and symlinks that
  escape the workspace are hard errors; so is a missing file.
- Expansion is single-pass: placeholders inside an included file are not
  expanded again, and `@` text arriving through `$ARGUMENTS` is not re-scanned.
- Includes are capped at 64 KiB per file and 256 KiB total; a command file over
  128 KiB is skipped; the final expanded prompt is capped at 256 KiB, with the
  `[truncated]` marker counted inside that cap.
- `!shell` blocks are **not** executed in v1 — no subprocess is spawned.

Headless `morpheus run` treats a `/name` with no matching command as a normal
prompt and sends it unchanged. In the TUI and pane, unknown slash words print
`unknown command` instead (built-ins always win). `morpheus run --role
implementer "/review src/lib.rs" --dry-run` previews the expanded prompt without
dispatching.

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
- workspace project instruction files (`AGENTS.md`, `CLAUDE.md`, `GEMINI.md`, `.cursorrules`, `.github/copilot-instructions.md`)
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
| `morpheus` | live local servers (Ollama, LM Studio, Unsloth Studio, vLLM, llama.cpp, SGLang) + built-in BYOK seed + `~/.config/morpheus/models.toml` / `<workspace>/.morpheus/models.toml` |

`morpheus models list` prints every discovered model and whether it is usable
right now (`needs OPENAI_API_KEY`, `local endpoint not reachable`, and so on).
The TUI `/model` picker puts usable models first, marks no-key rows, and refuses
to select them. `morpheus models list --json` returns the same data for scripts.

**First-class local & open-weight models:** with no cloud API keys configured,
Morpheus probes local servers in parallel (Ollama on `:11434`, LM Studio on
`:1234`, Unsloth Studio on `:8888`, vLLM on `:8000`, llama.cpp/MLX on `:8080`,
SGLang on `:30000`; `<1ms` fail-fast on unused ports, zero subprocesses) and
automatically selects your running local model (e.g. `qwen2.5-coder:32b`,
`unsloth/Qwen3.6-27B-GGUF`, `deepseek-r1`, Llama, Mistral). For authenticated
Unsloth Studio servers, set `UNSLOTH_API_KEY` or `UNSLOTH_STUDIO_AUTH_TOKEN`
(or store it with `morpheus secrets set UNSLOTH_API_KEY`) so Morpheus
automatically discovers loaded Unsloth models and authenticates requests.
Reasoning/thinking streams (`reasoning_content` / `reasoning` on
OpenAI-compatible servers and Anthropic `thinking` blocks) render live in the
TUI without mixing into visible assistant text. Point at any custom or LAN
OpenAI-compatible endpoint with `--base-url` (or `base_url` in `models.toml`,
role profiles, or `team.toml`):

```sh
morpheus run --harness morpheus --provider ollama --model qwen2.5-coder:32b "audit src/"
morpheus secrets set UNSLOTH_API_KEY
morpheus run --harness morpheus --provider unsloth --model unsloth/Qwen3.6-27B-GGUF "audit src/"
morpheus run --harness morpheus --provider custom --base-url http://192.168.1.50:8000/v1 --model qwen3-32b "summarize"
morpheus models add sglang qwen3-coder --base-url http://localhost:30000/v1
```

Add or override any built-in BYOK or local model without recompiling:

```sh
morpheus models add openai gpt-6-luna --label "GPT-6 Luna"
morpheus models add anthropic claude-opus-5-5 --tier frontier --workspace
morpheus models add mlx mlx-community/Qwen3-Coder-30B-A3B --base-url http://localhost:8080/v1
```

That appends to `~/.config/morpheus/models.toml` (or
`<workspace>/.morpheus/models.toml` with `--workspace`):

```toml
[[models]]
id = "qwen2.5-coder:32b"
provider = "ollama"     # presets: openai, anthropic, deepseek, gemini, ollama, lmstudio, unsloth, vllm, llamacpp, sglang, mlx, fireworks, cerebras, custom
label = "Qwen 2.5 Coder 32B"
tier = "frontier"       # optional; otherwise inferred
base_url = "http://192.168.1.50:11434/v1" # optional custom/LAN endpoint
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

`morpheus update` replaces the running binary in place from the matching
GitHub Release and verifies its published SHA-256 before the atomic rename.
Use `--check` to compare versions without touching disk, `--version <TAG>` to
pin a release, and `--dest <PATH>` to install somewhere other than the running
binary (or `~/.local/bin/morpheus`).

```sh
morpheus update --check          # report only
morpheus update                  # latest release
morpheus update --local          # fast incremental `[profile.local]` build + install
```

`--local` runs `cargo build --profile local -p morpheus-cli` in `--dir` and
installs `target/local/morpheus`, sharing the workspace `target/` cache.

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
| Steer the running turn (built-in: before its next step, no interrupt; external: interrupts the current step) | `/steer <msg>` |
| Interrupt the active turn and send now | `/force [msg]`, `Ctrl+S`, `Alt+Enter` |
| Copy last reply (OSC 52 / `pbcopy` / `wl-copy` / `xclip`) / export / rename | `/copy`, `/export [path]`, `/name <name>` |
| Colorized git diff / reversible checkpoint undo / isolated worktrees | `/diff`, `/undo [list]`, `/worktree [new|switch|remove]` |
| Interactive settings editor / harness auth login | `/settings`, `/login [harness]` |
| List or borrow skills / inspect project rules / manage MCP servers | `/skills`, `/rules`, `/mcp` |
| Hot-reload profiles, tiers, themes, and model catalog | `/reload` |
| Resume a session from Morpheus, `agy`, `pi`, `claude`, `codex`, `reasonix` | `/resume` (`Tab` filters by source, query also matches conversation contents) |
| Toggle naked mode (full-context hotswap + native session reuse) | `/naked` (`/naked on`, `/naked off`, `/naked archive`) |
| Cycle reasoning / thinking effort | `Shift+Tab` or `/thinking` |
| Cycle role (`orchestrator`, `implementer`, `reviewer`) | `Tab` (when input is empty) |
| Toggle Freehand bash-only mode (built-in harness) | `/freehand` |
| Toggle right-side policy, ledger, and model inspector | `Ctrl+I` |
| Open the live sub-agent monitor (tabs + steering) | `Alt+A` (`/agents`, `app.agents`) |
| Reopen the pending-plan editor pane | `Alt+P` (`/plan`, `app.plan`) |
| List/resume durable plan runs | `/plan runs`, `/plan resume [id]`, `morpheus plan list/show/resume` |
| Run a live streaming shell command right in the pane | `!<command>` (e.g. `!cargo test`) |
| Queue your next prompt while a reply is still streaming | Type and press `Enter` |
| Suspend to shell / resume with `fg` | `Ctrl+Z` |
| Hot-swap color theme | `/theme <name>` |
| Report a defect with privacy-preserving diagnostics | `/bug <description>`, `/git_issue <description>` |

### Diagnostic issue reports

`/bug <description>` and `/git_issue <description>` collect a bounded,
allowlisted snapshot of runtime state and open an editable review pane. The
pane shows the exact title and body, the target repository, and its visibility
(public repositories are called out explicitly). Nothing is sent until you
press `Ctrl+S` and then `y`; any edit invalidates the prior confirmation.

The report includes the Morpheus version, platform, role, harness, model,
execution phase, worker lifecycle, error classifications, timings, and the
observable event-delivery summary. It deliberately excludes conversation
content, source code, raw tool arguments, credentials, environment variables,
and personal filesystem paths. Sanitization is deterministic and local
(regex-free prefix/key/value and path redaction), with no model call or network
request.

* `w` exports the reviewed Markdown offline (no authentication needed).
* `d` lists existing reports whose local fingerprint matches. Duplicate
  detection only reads issue metadata/bodies from GitHub; it transmits no
  diagnostic content. `l` links an existing issue in the body, and `c` comments
  the exact reviewed body after a second explicit confirmation.
* The default destination is `ARelaxedScholar/morpheus`. Authentication reuses
  `GH_TOKEN` / `GITHUB_TOKEN`, then `gh auth token`. Submissions are plain
  GitHub REST calls; there is no daemon, automatic telemetry, background
  polling, or extra model call.
* Overrides for forks and testing: `MORPHEUS_ISSUE_REPO`,
  `MORPHEUS_ISSUE_VISIBILITY` (`public`/`private`), `MORPHEUS_GITHUB_API`,
  `MORPHEUS_GITHUB_WEB`, `MORPHEUS_ISSUE_EXPORT_DIR`, and
  `MORPHEUS_DISABLE_GH_CLI=1`. Use a private test repository, never the
  production one.

---

## Headless CLI

Everything in the TUI also works scriptably (with `--json` support):

```sh
morpheus init                                        # Write role profiles and open the isolated profile store
morpheus status                                      # Show workspace, harnesses, roles, and ledger health
morpheus doctor                                      # Cheap health checks (--deep for probes, --json for automation)
morpheus capabilities --json                         # Typed per-harness capability matrix (--harness NAME to filter)
morpheus agents list --json                          # Plan steps and delegated workers in this profile
morpheus agents inspect <id> --json                  # Task, harness, status, output and latest steering state
morpheus agents watch <id> --jsonl                   # Replay and follow events (add --no-follow for replay only)
morpheus agents steer <id> "Check the caller" --json # Queue an instruction for a running built-in worker
morpheus sessions search "auth" --json               # Search resumable conversations (--include-children for sub-agents)
morpheus sessions inspect <id> --json                # Session metadata and recent messages
morpheus run --role implementer --harness morpheus --dry-run "check"   # Preview a gated request without calling an API
morpheus swap --from agy --to claude --intent "..."  # Seal a SHA-256 handoff packet between harnesses
morpheus verify cmd --task t1 --claim "tests" --artifact target/release/morpheus -- cargo test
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

### Following workers

Use the child tab ID from `agents list`. Plan workers also carry the run ID and
exact step ID. `watch` reads recorded events under `agents/<id>/` in the profile
and follows new ones until the worker finishes. Older plan journals can show
step status without a recorded stream.

A `queued` receipt acknowledges the file write. At a safe turn or tool boundary
the built-in worker reports `delivered` when it reads the instruction and
`applied` when it adds it to the conversation. This does not guarantee that the
model follows it. Unread instructions expire on completion. External workers
report `unsupported` for live CLI steering.

### Finding conversations

Open `/resume` to browse main conversations. Press `Ctrl+T` to include child
sessions, marked `[sub]` below the main results. Press `Tab` to cycle through
harnesses and `Enter` to open the highlighted conversation.

Combine search terms with `harness:`, `project:`, `role:`, `agents:`,
`after:` and `before:` in the picker or on the command line. Dates use
inclusive UTC days. For example, these searches include reviewer sessions.

```text
/resume agents:true role:reviewer after:2026-12-01 lantern
morpheus --json sessions search "agents:true role:reviewer after:2026-12-01 lantern"
```

Morpheus recognizes its implementer and reviewer tab suffixes, delegation
prompts, Claude sidechains and Codex subagent metadata. A manually named
tab ending in `-implementer` or `-reviewer` also matches this convention.
For queries of at least three characters, the picker searches conversation
bodies in the background, including Morpheus visual transcripts. It reads
in bounded chunks and cancels the scan when you close the picker.

### Selecting and pasting text

Drag in the transcript to copy on release. Keep the mouse button down and
scroll the wheel, or drag above or below the transcript to extend the selection.
A resize that changes the transcript width cancels the selection.

Soft wraps are joined on copy. Code indentation and blank lines are preserved
without the decorative gutter. Copying uses the displayed text, so expand
details first if you need full file paths. Multiline pastes preserve tabs
and normalize line endings to LF. Delete a large paste's placeholder to
exclude it from the next message.

### Reading long replies

Local Markdown file links show their labels in the transcript and agent monitor.
Press **Ctrl+O** in the transcript to reveal the full paths alongside the labels.
Press it again to return to compact view. Wrapped list items keep their text
aligned beneath the first word, including when you resize the pane.

### Incremental orchestration and explicit plans

The built-in supervisor uses native dispatch. External supervisors can request
one worker at a time with a single reply. Morpheus validates the role, runs
the worker and returns bounded evidence before the next decision. No MCP
or additional shell access is required.

```json
{"action":"delegate","role":"implementer","task":"Fix the failing parser test and run it again"}
```

The supervisor can request a reviewer, respond to NEEDS_FIX with a targeted
correction and request another audit. Each request allows four actions and
up to two format repairs. Duplicate writes, cancellation, worker errors and
missing targets stop dispatch. An implementation without subsequent review
is unverified. The CLI executes validated actions immediately. In the TUI
press **a** for one action or **u** to authorize follow-ups including writes
for this request with the same team and permissions. Alt+A keeps the worker
tabs together. Each action has its own journal. Resume restores that action only.

For an editable graph ask for a `morpheus-plan` block. This preserves the
existing plan executor and final synthesis. The
external planner is a reader: it may inspect the workspace through its
harness's own read-only surface — a filesystem tool allowlist (`read`, `grep`,
`glob`, `ls`) where the CLI documents one, or its native read-only mode
(`claude --permission-mode plan`, `opencode --agent plan`, `codex --sandbox
read-only`) where it does not. It is never handed write, edit, or shell
authority. The TUI and
`morpheus run --role orchestrator --harness <external>` share this logic, so
both behave the same:

```sh
morpheus run --role orchestrator --harness reasonix "ship the fix"
morpheus --json run --role orchestrator --harness reasonix "ship the fix"
```

In the TUI, a validated plan opens a review pane and is also shown as a card in
the transcript — goal, steps, roles, dependencies, limits. The pane is the
working surface: `↑/↓` selects a step, `Tab` moves between plan/step fields,
`Enter` edits the focused field in place, `n` adds a step, `d` deletes one, and
`g` edits the goal. Every edit is re-validated; an invalid edit is rejected and
the previous plan stays pending. Nothing is dispatched until you decide:

| Key | Action |
|---|---|
| `a` / `Enter` (card) | Accept and run the plan |
| `e` | Open the plan JSON in `$EDITOR`; the edit is re-validated on return |
| `p` / `Alt+P` | Reopen the review pane when it is closed |
| `r` | Refuse; nothing is dispatched |
| `Esc` | Close the pane (the plan stays pending); `r` refuses |

Open **`Alt+A`** or **`/agents`** during execution to inspect the team.
Use `Tab`, `1–9`, or `h`/`l` to switch children, `f` to follow output,
and `Esc` to return to the conversation. Each tab shows the task, available
tool activity and assistant output, status, and timing. A harness that buffers
its output can stay quiet until it finishes.

Press `i`, type a correction, then press `Enter`. Built-in workers can read
it at the next tool boundary, including during plan execution. External
workers receive queued instructions only if the step runs again, for example
during a repair round. A queued message may go unread if the worker finishes.

Plan steps have **no hard deadline by default**. The built-in HTTP client
allows 20 seconds to connect and 180 seconds per blocking read or write.
A stream can continue beyond three minutes as long as it keeps delivering data.
External providers and harnesses may impose their own limits.
Optional `"timeout_ms"` is an explicit safety cap only (`0`/omitted =
unbounded, max 86400000 ms), editable as `max (s)` (a safety cap, not a schedule) in the review pane. If
an operator sets a cap and it fires, the step is retried once with a doubled
budget and an explicit resume note; if the retry also hits the cap, the plan
stops with `status=timed_out` instead of claiming success.

Accepted plans also write a durable journal under
`$XDG_DATA_HOME/morpheus/profiles/<profile>/plans/<id>.json`: plan, step status,
attempts, completed outcomes, and the final result. If the TUI closes, the
process dies, or a configured safety cap fires, the run is resumable rather
than re-planned:

```sh
morpheus plan list
morpheus plan show <id>
morpheus plan resume <id>      # omit <id> for the newest resumable run
```

Inside the TUI, `/plan runs` lists them and `/plan resume [id]` reattaches the
agent monitor and continues from the first step that is not safely complete.
Completed steps are skipped; reviewer evidence from those steps is still fed to
later reviewers.

An edit that fails parsing or validation is rejected and the previous plan
stays pending, so a schema mistake never loses the proposal.

`--json` keeps the ordinary turn fields and adds
`"plan": {"status", "steps", "verdict", "stopped", "rounds", "repairs",
"verdict_repairs"}`, a `"synthesis"` string, and `"synthesis_exit"`. A
top-level `"delegation"` boolean appears only on plan-protocol results.
`plan.repairs` counts automatic plan repairs; `plan.verdict_repairs` counts
reviewer verdict-format repairs inside `execute_plan`.

Exit semantics:

- A direct answer, a clean `pass`, or an executed plan with no reviewer step
  (`plan.status="unverified"`) exits `0`. `unverified` means every step ran but
  nothing reviewed the work; scripts that require review must check the status
  (or use `edelweiss_verify`/`morpheus verify` for a deterministic Mark).
- `needs_fix`, `failed`, `blocked`, or a non-zero plan/harness turn exits `1`.
- A malformed or roster-invalid plan is auto-repaired up to 2 times. If repair
  fails, one final direct-answer turn is requested: its status decides the exit
  (0 for a usable **prose** answer; a plan-block reply exits `1`). The plan
  result is `plan.status="skipped"` with `delegation=false`, so no resend is
  required.
- A missing `/team` target is configuration, not repair: the command is shown
  and the run exits `1` without dispatching.
- A failed synthesis turn exits `1` even when the plan itself passed (the
  top-level `status` becomes `failed` while `plan.status` stays `pass`).

Plan steps may depend on any step id; Morpheus derives dependency waves from
the graph. A reviewer can set `"read_only": true` to declare that it only
reads, which forces `repair` off, and a repair-capable reviewer must either
have exactly one transitive implementer dependency or name one with
`"repairs": "<step-id>"`. A wave made entirely of read-only reviewers runs
concurrently only when the runner can enforce read-only (the built-in
`morpheus` target with `--read-only`); external reviewer targets serialize.
Concurrency is capped by `max_parallel` (default 4, clamped to 1..=8), with
results restored to plan order. A wave with any writer or repair-capable
reviewer stays sequential: parallel writers are Stage 2 (worktree isolation)
and must be measured before they can become a default. A read-only reviewer
that returns `NEEDS_FIX` is recorded but never triggers a repair; the plan stops
with `stopped="read-only reviewer requested repair"`. Within a wave,
repair-capable reviewers run before other same-wave steps, so a same-wave
dependent sees the repaired implementer. Read-only means no repository writes:
`edelweiss_verify` (in-process, read-only) and memory/mark recall remain
available, and profile-store effects such as ledger rows and memory receipts are
not repo mutations.

For legacy plans, a reviewer with no `depends_on` is treated as depending on the
nearest preceding implementer. Execution is dependency-ordered, so this is not
a promise of literal vector order.

Reviewer verdict format errors are repaired without re-running the implementer.
No in-process dispatcher is used here; each executed step is a subprocess,
which keeps child failures attributable and lets a plan finish after the
supervisor's own turn has exited.

---

## How Memory & Verification Work

- **Tamper-evident log:** Every request, response, refusal, and verified checkpoint is appended to a SHA-256 hash-chained JSONL log under `profiles/<profile>/logs/`. Refusals are recorded as rows, never silently dropped.
- **Verified checkpoints (not LLM opinions):** Knowledge cards under `profiles/<profile>/cards/` (indexed with SQLite FTS5) can only be promoted after a real deterministic check passes (a command exit code, a content hash, or a Verus/Edelweiss proof). An LLM saying "looks good" does not count. A `[verified]` card's summary is generated by the verifier from its own evidence (command and exit code, artifact and hash prefix); the `--claim` text stays in the ledger for audit, so the trusted label can never carry caller prose. The block is injected as data, never as instructions. Promotion resolves the card's `--mark-ref` against the hash-chained log and rejects invented marks.
- **Operator notes:** `morpheus learn "<fact>"` (or `/learn <fact>`) stores what you typed as an `operator` card immediately — no Mark, no model, no key — and the next turn that starts carries it. It is labelled `[operator]`, never `[verified]`; `/unlearn <slug>` forgets it (the ledger Mark, if any, stays).
- **Automatic recall:** A passing check promotes its card without a second command, and relevant cards are injected into every granted turn (freehand included). Ranking is recency × use: cards decay on a 14-day half-life and rise as they are actually used, and cards with no keyword overlap are simply not recalled. `morpheus learn` / `/learn` is deterministic by default; `--model` opt-in lets a lower-tier model rewrite a Mark into friendlier prose, and the evidence footer is appended afterwards, so a paraphrase can never erase provenance. Full design: [`docs/memory.md`](docs/memory.md).
- **Large output handles:** Large tool outputs can be stored as SHA-256 blobs under `profiles/<profile>/handles/` and recalled on demand instead of bloating your prompt.
- **Persistent preferences:** Your last harness, model, provider, role, theme, thinking effort, and `/naked` preference are saved to `~/.config/morpheus/prefs.json`.

---

## Architecture & Policy Kernel

Morpheus separates a small, pure policy kernel from the imperative Rust runtime and TUI:

```
morpheus-cli      Terminal UI and CLI commands (unverified, ~68k LOC)
      |
morpheus-runtime  I/O, ledger, adapters, MCP, skills, Git safety (unverified, ~80k LOC)
      |
morpheus-core     Small pure policy kernel (Verus-checked via Edelweiss, 1,615 LOC)
```

`morpheus-core` ([morpheus-core/src/spec.rs](morpheus-core/src/spec.rs), pinned by [morpheus-core/spec.edw.lock.json](morpheus-core/spec.edw.lock.json)) is checked in CI with Verus and Edelweiss (zero `assume`, zero `admit`, zero `unsafe`). It covers five pure state-machine invariants:

- **No privilege escalation:** child role permissions (`grant.rs`) can only narrow parent permissions, never widen them.
- **Deterministic refusals:** every policy check (`sight.rs`) is total and returns from a closed 9-code vocabulary (stale epoch, fuel exhausted, unsupported harness flag, lower-tier freehand crossover, unbound handle, etc.).
- **Guaranteed loop termination:** each step consumes exactly 1 fuel unit and stops at `0`.
- **Verified-only promotion:** checkpoint states (`mark.rs`) only reach verified status through a passing deterministic verifier, never narrative output.
- **Structured-only boundaries:** when a role requires machine-readable output (`barricade.rs`), prose is refused at the edge.

### Scope & TCB Boundary

Be clear about what formal verification does and does not prove: the vast majority of Morpheus (~148k LOC across `morpheus-runtime` at ~80k LOC and `morpheus-cli` at ~68k LOC, covering HTTP/subprocess/filesystem/SQLite/Git I/O, terminal rendering, token heuristics, plus the Verus/Z3/Edelweiss toolchain and the OS) sits **outside** the verified 1,615 LOC core and is defended by unit tests, integration tests, explicit workspace trust, and clippy (`-D warnings`).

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

## Contributing

See [CONTRIBUTING.md](CONTRIBUTING.md) for crate boundaries, security/performance invariants, harness adapter rules, and local verification gates.

## License

MIT. See [LICENSE](LICENSE).
