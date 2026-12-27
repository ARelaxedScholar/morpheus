# Morpheus Reference Manual

Complete reference for Morpheus commands, supported harnesses, MCP aggregation, Agent Skills, project commands, orchestration plans, JSON schemas, headless CLI, memory/verification, and formal policy architecture.

For the quick overview and install guide, see [README.md](../README.md).

---

## Table of Contents

- [Why Morpheus vs. Electron ADEs or Single-Vendor CLIs](#why-morpheus-vs-electron-ades-or-single-vendor-clis)
- [Supported Harnesses](#supported-harnesses)
  - [1-Keystroke 429 Auto-Failover & Native CLI Image Attachments](#1-keystroke-429-auto-failover--native-cli-image-attachments)
- [Terminal Git Safety](#terminal-git-safety)
- [Lifecycle Hooks (`hooks.json`), `/goal` & OS Sandbox (`--sandbox`)](#lifecycle-hooks-hooksjson-goal--os-sandbox---sandbox)
- [Cross-Harness Skills & Project Rules](#cross-harness-skills--project-rules)
  - [Built-in `webfetch`](#built-in-webfetch)
- [Project Commands](#project-commands)
- [Cross-Harness MCP & Lazy Tool Search](#cross-harness-mcp--lazy-tool-search)
- [Workspace Trust](#workspace-trust)
- [Model Discovery & Local LLMs](#model-discovery--local-llms)
- [Updating Morpheus](#updating-morpheus)
- [Everyday TUI Shortcuts & Slash Commands](#everyday-tui-shortcuts--slash-commands)
- [Diagnostic Issue Reports (`/bug` & `/git_issue`)](#diagnostic-issue-reports-bug--git_issue)
- [Headless CLI & Scripting](#headless-cli--scripting)
  - [Absorption & Reproducible Benchmarks](#absorption--reproducible-benchmarks)
  - [Following Workers](#following-workers)
  - [Finding Conversations](#finding-conversations)
  - [Selecting, Pasting & Reading Long Replies](#selecting-pasting--reading-long-replies)
- [Incremental Orchestration & Explicit Plans](#incremental-orchestration--explicit-plans)
  - [JSON Output Schema & Exit Semantics](#json-output-schema--exit-semantics)
  - [Dependency Waves, Parallel Reviewers & Legacy Plans](#dependency-waves-parallel-reviewers--legacy-plans)
- [Memory, Compaction & Verification](#memory-compaction--verification)
- [Architecture & Formal Policy Kernel](#architecture--formal-policy-kernel)
- [Development & Verification](#development--verification)

---

## Why Morpheus vs. Electron ADEs or Single-Vendor CLIs

Desktop Agent Development Environments and daemon-backed dashboards (such as `t3code`, `Orca`, or `Paseo`) are built around Electron GUIs, browser tabs, and persistent Node/TypeScript servers. Morpheus is built for engineers who live in the terminal and refuse Electron and daemon overhead:

| Capability | Morpheus | Electron / Daemon ADEs (`t3code`, `Orca`, `Paseo`) | Single-vendor CLI (Claude Code, Codex, etc.) |
|---|---|---|---|
| **Runtime & footprint** | Single Rust binary (22.5 MiB stripped), ~11.4 MiB idle RSS, 0 daemons | Electron + Node/TypeScript server + Chromium/React | Node/Python/Go/Rust per vendor |
| **SSH / `tmux` / Neovim `:terminal`** | Native (OSC 52, `Ctrl+Z`/`fg`, inline `!<cmd>`) | Desktop/web GUI or persistent local server required | Native, one vendor at a time |
| **Mid-conversation harness swap** | `Ctrl+P` / `/swap` (~2 ms sealed SHA-256 handoff) + inline 429 banner | Separate agent pods/worktrees or manual thread switch | Locked to one vendor |
| **Absorbs foreign sessions, MCP & skills** | Unified `/resume`, lazy `/mcp` (`>12` tools), `/skills`, `/rules` | Per-pod CLI configs (eager MCP schema load) | Own ecosystem only |
| **Git undo without touching `HEAD`/stash** | Per-turn `refs/morpheus/checkpoints/*` + `/undo` + `/worktree` | Worktree/branch isolation | Varies / manual |
| **Context compaction** | Zero-LLM deterministic blackhole compaction (`sha256:` handles) | Vendor-dependent | LLM prose summarization |
| **Scriptable UNIX primitive** | Every core command supports `--json` headlessly + standalone Rust loop | GUI/daemon-first (requires external CLIs installed) | Varies |
| **Formal policy kernel** | Verus + Edelweiss `morpheus-core` (3,493 LOC; ~222k LOC runtime/CLI unverified) | None | None |

**No downside with `/naked`:** if Morpheus's default context shaping or policy layer ever gets in the way, run `/naked on` to attach straight to native harness sessions and pass full verbatim history on hotswaps.

---

## Supported Harnesses

Morpheus auto-discovers models from your local configs (`reasonix`, `omp`, `pi`, `opencode`, `claude`, `codex`, `agy`, plus BYOK and local presets) and reports honestly how each harness executes:

| Harness | Mode | Live Streaming | Multi-turn | Thinking Effort |
|---|---|---|---|---|
| `morpheus` (built-in) | `wire` | Yes (tokens + tools) | Yes | Yes (`reasoning_effort`) |
| `agy` (Antigravity) | `acp` | Yes (thinking + tools + text) | Yes (warm ACP) | Yes (`session/set_model`) |
| `reasonix` | `acp` | Yes (thinking + tools + text) | Yes (warm ACP) | CLI `-p` only |
| `claude` (Claude Code) | `cli` | Yes (stream-json) | Yes (`--resume`) | Yes (`--effort`) |
| `codex` | `cli` | Yes (`exec --json`) | Yes (`exec resume`) | Yes (`model_reasoning_effort`) |
| `opencode` | `cli` | Yes (`--format json`) | Yes (`--session`) | Yes (`provider/model#effort`) |
| `omp` (`oh-my-pi`) | `cli` | Yes (`--mode json`) | Yes (`--session-id`) | Yes (`--thinking`) |
| `pi` | `cli` | Yes (`--mode json`) | Yes (`--session-id`) | Yes (`--thinking`) |

### 1-Keystroke 429 Auto-Failover & Native CLI Image Attachments

- **1-Keystroke 429 / Quota-Wall Auto-Failover:** Morpheus deterministically detects vendor rate-limit, quota, overload, auth-block, and stall-timeout errors across Claude (`429`, `rate_limit_error`, 5-hour/weekly limits, `529`/`overloaded_error`, `oauth_not_allowed`), Codex/OpenAI (`429`, `insufficient_quota`, `usage limit`), Gemini/`agy` (`RESOURCE_EXHAUSTED`, `quota`, `429`), OpenCode, Pi, and generic HTTP `429`/`529`/`403`/`408`/`504`. Using zero-subprocess detection (`<5 ms`), Morpheus ranks ready fallback harnesses (`claude` -> `codex` -> `agy` -> `opencode` -> `pi` -> built-in `morpheus` with detected key or local Ollama) and surfaces a non-blocking inline banner above the composer: press **`Enter`** to seal a `HandoffPacket`, hotswap to the next ready harness, and auto-retry the interrupted prompt; press **`Tab`** to cycle candidates; press **`Esc`** to dismiss.
- **Native CLI Image Attachments:** Pasted or attached images are materialized once into content-addressed files under `<state_dir>/attachments/<sha256>.<ext>` (strict `png|jpg|webp|gif` MIME validation, 20 MiB cap, `0600`/`0700` atomic writes, deterministic deduplication) and forwarded natively per harness: `codex --image <path>` (fresh `exec` and `exec resume`), `opencode --file <path>`, `pi @<path>`, `claude --input-format stream-json` multimodal base64 blocks on stdin plus `--add-dir`, ACP `image` blocks, and `reasonix --add-dir` with path reference (`Partial`). See [docs/CAPABILITIES.md](CAPABILITIES.md) for the live capability matrix.

---

## Terminal Git Safety

Morpheus keeps your working tree safe without requiring a desktop GUI:

- **Per-turn checkpoints:** before each non-read-only agent turn inside a Git repo, Morpheus snapshots tracked edits, deletions, and untracked non-ignored files using a temporary `GIT_INDEX_FILE` and pins the tree under `refs/morpheus/checkpoints/<tab>/*`. Your `HEAD`, `.git/index`, `git stash`, and `.gitignore`'d build artifacts are never touched.
- **`/diff [staged|stat|checkpoint [n]|<ref>]`:** colorized unified diff right in the scrollable transcript.
- **`/undo [list|<n|sha>]`:** restores your working tree cleanly to any checkpoint and automatically saves a `pre-undo` safety checkpoint first so `/undo` itself is reversible.
- **`/worktree [list|new <name> [base]|switch <name|main>|remove <name> [--force]]`:** spin up an isolated Git worktree branch (`morpheus/<name>`) under your Morpheus state directory and switch the active tab into it in one command.

---

## Lifecycle Hooks (`hooks.json`), `/goal` & OS Sandbox (`--sandbox`)

### 6-Event Lifecycle Hooks (`hooks.json`)

Morpheus discovers user hooks from `~/.config/morpheus/hooks.json`, `~/.gemini/config/hooks.json`, and read-only absorbs `~/.claude/settings.json` (`hooks` section). Workspace hooks (`.agents/hooks.json`, `.morpheus/hooks.json`, `.claude/settings.json`) are strictly gated on `morpheus trust`. Discovery is cached via an mtime fingerprint and spawns **zero subprocesses** when no hook matches an event.

- **Events & JSON stdin/stdout contract:**
  - `SessionStart`: runs once at session start.
  - `PreToolUse`: supports `allow`, `deny`, `ask`, `force_ask`, and shallow JSON `overwrite` of tool arguments.
  - `PostToolUse`: supports `overwriteResult` to filter or rewrite tool output.
  - `PreInvocation`: supports `injectSteps` or `terminate`.
  - `PostInvocation`: supports `force_continue` or `terminate`.
  - `Stop`: supports `continue` and `reason` to gate loop termination.
- **Safety defaults:** Compiled linear-time regex tool matchers (including Claude PascalCase tool aliases), provider API keys stripped from child environments, 5-second default timeout, fail-open for user hooks, and fail-closed for policy hooks.
- **Inspection:** Run `morpheus hooks [--json]` in the CLI or `/hooks` in the TUI to list every discovered hook (source, event, matcher, command, timeout, fail policy, trust status, and skipped untrusted workspace files).

### `/goal` Verification Loop

Run `/goal <objective>` in the TUI (or `/goal off` to clear) to activate a built-in `Stop` verification gate (`◎ goal` status-bar pill and composer hint). While active, Morpheus blocks premature `NO_TOOL_CALL` completion until concrete tool/Mark verification evidence has been recorded or an explicit `<goal_complete>` evidence checklist is present, while remaining strictly bounded by the role's `max_fuel` ceiling.

### OS-Level `bash` Sandbox (`--sandbox`)

Pass the global `--sandbox <off|auto|strict>` flag (`morpheus --sandbox auto`, `morpheus run --sandbox strict ...`, `morpheus pane --sandbox auto`, or `MORPHEUS_SANDBOX=auto`) to enable zero-VM, zero-daemon, sub-millisecond OS sandboxing for built-in `bash` tool calls:

- **Linux (`bwrap`):** Runs commands inside `bubblewrap` with the workspace mounted read-write, system toolchains (`/usr`, `/bin`, `/sbin`, `/lib`, `/lib64`, `/nix`, `/etc`) read-only, a fresh `--tmpfs /tmp`, sensitive credential paths (`~/.ssh`, `~/.aws`, `~/.gnupg`, `~/.config/morpheus/secrets.toml`) masked, and `--unshare-net` when network access is disabled.
- **macOS (`sandbox-exec`):** Generates a Seatbelt SBPL profile with workspace read-write, system toolchains read-only, deny-after-allow masking for `~/.ssh`, `~/.aws`, and `secrets.toml`, and optional `(deny network*)`.
- **Honest backend reporting & allow-rules:** `off` (default) disables sandboxing; `auto` enables it when a backend is available and shows a compact pill in the TUI status bar (`sandbox:bwrap` / `sandbox:sbpl`); `strict` fails closed with an explicit error if no OS sandbox backend is available (`sandbox:bwrap!`). Also supports granular `command(...)` glob allow-rules (with shell-chaining rejection) alongside `Grant` and reports active sandbox settings in `morpheus run --dry-run`.

---

## Cross-Harness Skills & Project Rules

Morpheus discovers Agent Skills from every harness root (`~/.agents/skills`, `~/.claude/skills`, `~/.pi/agent/skills` including flat `*.md` skills, `~/.gemini/antigravity-cli/skills`, `~/.gemini/config/skills`, plugin skill dirs, and trusted workspace `.agents/skills` / `.claude/skills`), including symlinked skill directories.

- `/skills` opens the interactive skill browser modal; `/skills [query]` filters by name, source harness, and description.
- `/<skill-name> [args]` auto-registers discovered skills as slash commands (expanding `$ARGUMENTS`, skipping skills that set `disable-slash-command`).
- `/skills pin <name>`, `/skills unpin <name>`, `/skills clear`, and `/skills reload` manage multi-skill session pinning and dynamic hot-reloading.
- The built-in `morpheus` harness uses progressive skill disclosure: a bounded `<skills>` catalog index is injected into the system prompt, and `list_skills` / `load_skill(name, file?)` load the `SKILL.md` body and bundled reference files on demand while enforcing `allowed-tools` narrowing (never widening the role grant). The `skills` toolset is enabled for the default orchestrator, implementer, reviewer, and free roles; it is read-only and collapses away under Freehand.
- Native harnesses keep their own skill roots, and `/skills use <name>` queues the selected skill body as a prompt block for the next turn, including when dispatched to a native CLI or ACP harness.

**Project instruction files (`/rules`):** Morpheus discovers global user rules (`~/.config/morpheus/AGENTS.md`, `~/.config/morpheus/rules/*.md`) and ancestor/workspace rules (`AGENTS.md`, `AGENTS.local.md`, `CLAUDE.md`, `CLAUDE.local.md`, `.claude/CLAUDE.md`, `GEMINI.md`, `.github/copilot-instructions.md`, `.cursorrules`), deduplicated by SHA-256 and symlink-contained inside the workspace. Global user rules always load; workspace rules load after `morpheus trust` and are automatically absorbed into the built-in `morpheus` system prompt (skipped under `/freehand`) and shown in the `Ctrl+I` inspector.

### Built-in `webfetch`

The built-in loop can read a URL directly: `webfetch` fetches an absolute `http(s)` URL with the existing in-process HTTP client (no new process or dependency), strips HTML down to text, and returns a short `url -> status content-type` header plus the body. Bodies are hard-capped at **256 KiB** (enforced after lossy UTF-8 conversion, so the returned body can never exceed it), `image/*` and `application/octet-stream` bodies are refused, and only `http`/`https` is allowed (scheme is case-insensitive). Loopback, private, link-local, and multicast hosts are blocked after DNS resolution; resolution failure fails closed as `blocked_host`.

`webfetch` is gated by **both** the `web` toolset **and** the `remote` workspace bit, so it is a strict read capability and is absent under `/freehand`. The default orchestrator, implementer, and free roles opt in; reviewer and verifier stay offline. To opt a custom profile in, add `"web"` to its `toolsets` and `"remote"` to its `workspaces` in the profile TOML.

---

## Project Commands

Morpheus reads OpenCode-style Markdown commands: `/<name> args` expands a prompt template and sends it as an ordinary turn to whichever harness is active (the built-in loop or an external CLI). Expansion is in-process; a command is a prompt template, never a shell script.

Commands live in:

- `<workspace>/.morpheus/commands/**/*.md` (only after `morpheus trust`; a cloned repository is untrusted input).
- `~/.config/morpheus/commands/**/*.md` (always trusted).

Nested paths become colon names: `.morpheus/commands/review/deep.md` is `/review:deep`. A workspace command overrides a user command with the same name, and commands that collide with any built-in slash name or alias (`exit`, `config`, `mem`, `dry`, etc.) are hidden.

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
- `$1` ... `$9` are shell-like positional tokens (single quotes, double quotes, and backslash escapes are respected; a missing position is empty).
- `@path` includes a file from **inside** the workspace as `[FILE <rel>]\n<contents>\n[/FILE]`. Absolute paths, `..`, and symlinks that escape the workspace are hard errors; so is a missing file.
- Expansion is single-pass: placeholders inside an included file are not expanded again, and `@` text arriving through `$ARGUMENTS` is not re-scanned.
- Includes are capped at 64 KiB per file and 256 KiB total; a command file over 128 KiB is skipped; the final expanded prompt is capped at 256 KiB, with the `[truncated]` marker counted inside that cap.
- `!shell` blocks are **not** executed in v1 (no subprocess is spawned).

Headless `morpheus run` treats a `/name` with no matching command as a normal prompt and sends it unchanged. In the TUI and pane, unknown slash words print `unknown command` instead (built-ins always win). `morpheus run --role implementer "/review src/lib.rs" --dry-run` previews the expanded prompt without dispatching.

---

## Cross-Harness MCP & Lazy Tool Search

Morpheus's own extension surface is not built on MCP, but `/mcp` is a first-class command because MCP servers are where much of existing harness configuration lives. Morpheus reads the server declarations from every harness it supports and exposes the union as one catalog:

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

`/mcp` is Morpheus-owned in every tab, so typing it under Claude Code, Codex, OpenCode, or Pi opens the unified catalog instead of forwarding the native command (use `/<harness>:mcp` if you ever want native passthrough). Same-config duplicates are merged into one row with every source shown; conflicting servers that share a name stay reachable as `name@source`. Workspace-scoped MCP config can spawn processes, so it is ignored until the workspace is trusted (`morpheus trust`). Morpheus never rewrites another harness's config.

**Lazy MCP Tool Search:** when discovered MCP servers expose more than 12 tools (`LAZY_MCP_TOOL_THRESHOLD = 12`), the built-in loop avoids dumping dozens of JSON schemas into every prompt. Instead, it injects a compact `<mcp_servers>` server inventory and exposes two meta-tools (`mcp_search_tools` and `mcp_call`) that resolve and invoke tools on demand while enforcing enabled-server checks and `readOnlyHint` restrictions. When 12 or fewer tools are configured, direct `mcp__*` tool schemas remain exposed as usual.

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

Morpheus's own config uses TOML:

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

`${VAR}` and `${VAR:-default}` are expanded from the environment when the server is launched, so secrets stay out of the config file.

Transports: stdio subprocesses, streamable HTTP, and legacy HTTP+SSE. The built-in loop exposes live MCP tools through the `mcp` toolset (enabled for the default `free` role; add `mcp` to another role's `toolsets` to opt in). Read-only roles only see tools that declare MCP's `readOnlyHint`, and the Freehand collapse still removes every MCP tool. Tool output is truncated at the normal tool-result cap, and images returned by MCP are attached visually. Like a plugin, an MCP server runs with your user authority; only enable servers you trust. Remote servers that require an interactive OAuth login still need their native harness, or a pre-issued bearer token in `headers`.

---

## Workspace Trust

A cloned repository is untrusted input. Repo-scoped configuration that can choose a program or grant authority is ignored until you trust the workspace:

- `.morpheus/plugins/*.toml` (hooks, filters, and tools)
- workspace lifecycle hooks (`.agents/hooks.json`, `.morpheus/hooks.json`, `.claude/settings.json` `hooks`)
- `.morpheus/harnesses/*.toml`
- `.morpheus/commands/**/*.md`
- workspace MCP declarations (`.morpheus/mcp.toml`, `.mcp.json`, and harness-specific workspace configs)
- workspace Agent Skills (`.agents/skills`, `.claude/skills`)
- workspace project instruction files (`AGENTS.md`, `CLAUDE.md`, `GEMINI.md`, `.cursorrules`, `.github/copilot-instructions.md`)
- `profiles/*.toml` and `.morpheus/profiles/*.toml`

```sh
morpheus trust                 # trust --dir (default: the current workspace)
morpheus trust --list
morpheus trust --revoke
MORPHEUS_TRUST_WORKSPACE=1 morpheus run ...   # ephemeral/CI opt-in
```

Inside the TUI, run `/trust` (or `/trust status`, `/trust revoke`, `/trust list`) to inspect discovered repo-scoped files (`AGENTS.md`, `CLAUDE.md`, `.mcp.json`, hooks, profiles, plugins) and enable or revoke workspace trust with live in-pane hot-reload (no restart needed).

`morpheus init` trusts the workspace it initializes. User-level config under `~/.config/morpheus/` is always trusted. Plugin subprocesses also lose Morpheus's own provider credential variables (`OPENAI_API_KEY`, `ANTHROPIC_API_KEY`, etc.) so a plugin cannot read your model keys.

---

## Model Discovery & Local LLMs

Morpheus reads each harness's own current catalog instead of shipping a stale snapshot:

| Harness | Source |
|---|---|
| `codex` | `~/.codex/models_cache.json` (visible models) + `~/.codex/config.toml` default |
| `claude` | `~/.claude/cache/model-catalog/*.json` (main section) + `~/.claude/settings.json` alias |
| `opencode` | live `opencode models` (falls back to `~/.config/opencode/opencode.json`) |
| `agy` | live `agy models` (falls back to a current built-in list) |
| `reasonix` | `~/.reasonix/config.toml` provider `models` (legacy `~/.config/reasonix/config.toml` last) |
| `pi` | `~/.pi/agent/models.json` |
| `morpheus` | live local servers (Ollama, LM Studio, Unsloth Studio, vLLM, llama.cpp, SGLang) + built-in BYOK seed + `~/.config/morpheus/models.toml` / `<workspace>/.morpheus/models.toml` |

`morpheus models list` prints every discovered model and whether it is usable right now (`needs OPENAI_API_KEY`, `local endpoint not reachable`, and so on). The TUI `/model` picker puts usable models first, marks no-key rows, and refuses to select them. `morpheus models list --json` returns the same data for scripts.

**First-class local & open-weight models:** with no cloud API keys configured, Morpheus probes local servers in parallel (Ollama on `:11434`, LM Studio on `:1234`, Unsloth Studio on `:8888`, vLLM on `:8000`, llama.cpp/MLX on `:8080`, SGLang on `:30000`; `<1ms` fail-fast on unused ports, zero subprocesses) and automatically selects your running local model (e.g. `qwen2.5-coder:32b`, `unsloth/Qwen3.6-27B-GGUF`, `deepseek-r1`, Llama, Mistral). For authenticated Unsloth Studio servers, set `UNSLOTH_API_KEY` or `UNSLOTH_STUDIO_AUTH_TOKEN` (or store it with `morpheus secrets set UNSLOTH_API_KEY`) so Morpheus automatically discovers loaded Unsloth models and authenticates requests. Reasoning/thinking streams (`reasoning_content` / `reasoning` on OpenAI-compatible servers and Anthropic `thinking` blocks) render live in the TUI without mixing into visible assistant text. Point at any custom or LAN OpenAI-compatible endpoint with `--base-url` (or `base_url` in `models.toml`, role profiles, or `team.toml`):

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

That appends to `~/.config/morpheus/models.toml` (or `<workspace>/.morpheus/models.toml` with `--workspace`):

```toml
[[models]]
id = "qwen2.5-coder:32b"
provider = "ollama"     # presets: openai, anthropic, deepseek, gemini, ollama, lmstudio, unsloth, vllm, llamacpp, sglang, mlx, fireworks, cerebras, custom
label = "Qwen 2.5 Coder 32B"
tier = "frontier"       # optional; otherwise inferred
base_url = "http://192.168.1.50:11434/v1" # optional custom/LAN endpoint
```

Set `MORPHEUS_DISABLE_LIVE_MODEL_DISCOVERY=1` to keep discovery fully offline (configs/caches only). Live harness commands have a timeout and are cached for 60 seconds.

---

## Updating Morpheus

`morpheus update` replaces the running binary in place from the matching GitHub Release and verifies its published SHA-256 before the atomic rename. Use `--check` to compare versions without touching disk, `--version <TAG>` to pin a release, and `--dest <PATH>` to install somewhere other than the running binary (or `~/.local/bin/morpheus`).

```sh
morpheus update --check          # report only
morpheus update                  # latest release
morpheus update --local          # fast incremental `[profile.local]` build + install
```

`--local` runs `cargo build --profile local -p morpheus-cli` in `--dir` and installs `target/local/morpheus`, sharing the workspace `target/` cache.

---

## Everyday TUI Shortcuts & Slash Commands

| Action | Shortcut / Command |
|---|---|
| Guided 4-step setup & hands-on workflow tour | `/onboard` (aliases `/setup`, `/quickstart`, `/tour`) |
| Inspect & enable/revoke workspace trust with live hot-reload | `/trust` (`/trust status`, `/trust revoke`, `/trust list`) |
| Fuzzy-switch model across all harnesses | `Ctrl+P` or `/model` (`Tab` filters by harness) |
| Start a fresh conversation tab (resets context & warm ACP) | `/new` (or `/new <name>`) |
| Fork, browse, or rewind conversation branches | `/fork [name]`, `/tree [phrase]` (full history incl. resumed turns & tool calls; fuzzy-find a jump point) |
| Deterministic zero-LLM blackhole compaction (opt-in `--llm` for prose) | `/compact [focus]` (also `--continue` / `--next` / `=> <instruction>`) |
| Steer the running turn (built-in: next step; external: interrupts step) | `/steer <msg>` |
| Interrupt the active turn and send now | `/force [msg]`, `Ctrl+S`, `Alt+Enter` |
| Copy last reply (OSC 52 / `pbcopy` / `wl-copy` / `xclip`) / export / rename | `/copy`, `/export [path]`, `/name <name>` |
| Colorized git diff / reversible checkpoint undo / isolated worktrees | `/diff`, `/undo [list]`, `/worktree [new|switch|remove]` |
| Interactive settings editor / harness auth login | `/settings`, `/login [harness]`, `/auth` |
| Browse/pin/borrow skills, inspect rules, hooks, and MCP servers | `/skills`, `/<skill-name> [args]`, `/rules`, `/hooks`, `/mcp` |
| Enable/disable fuel-bounded `/goal` verification loop | `/goal <objective>`, `/goal off` |
| 1-keystroke 429 / quota-wall auto-failover (when banner is visible) | `Enter` (sealed handoff + retry), `Tab` (next candidate), `Esc` (dismiss) |
| Forward a slash command directly to a native harness | `/<harness>:<cmd> [args]` (e.g. `/claude:compact`) |
| Hot-reload profiles, tiers, themes, skills, and model catalog | `/reload` |
| Resume a session from Morpheus, `agy`, `pi`, `claude`, `codex`, `reasonix` | `/resume` (`Tab` filters by source, `Ctrl+T` toggles child sessions) |
| Toggle naked mode (full-context hotswap + native session reuse) | `/naked` (`/naked on`, `/naked off`, `/naked archive`) |
| Cycle reasoning / thinking effort | `Shift+Tab` or `/thinking` |
| Cycle role (`orchestrator`, `implementer`, `reviewer`) | `Tab` (when input is empty) |
| Toggle Freehand bash-only mode (built-in harness) | `/freehand` |
| Toggle right-side policy, ledger, harness-tax, and model inspector | `Ctrl+I` |
| Open the live sub-agent monitor (tabs + steering) | `Alt+A` (`/agents`, `app.agents`) |
| Reopen the pending-plan editor pane | `Alt+P` (`/plan`, `app.plan`) |
| List/resume durable plan runs | `/plan runs`, `/plan resume [id]`, `morpheus plan list/show/resume` |
| Run a live streaming shell command right in the pane | `!<command>` (e.g. `!cargo test`) |
| Queue your next prompt while a reply is still streaming | Type and press `Enter` |
| Suspend to shell / resume with `fg` | `Ctrl+Z` |
| Hot-swap color theme | `/theme <name>` |
| Report a defect with privacy-preserving diagnostics | `/bug <description>`, `/git_issue <description>` |

---

## Diagnostic Issue Reports (`/bug` & `/git_issue`)

`/bug <description>` and `/git_issue <description>` collect a bounded, allowlisted snapshot of runtime state and open an editable review pane. The pane shows the exact title and body, the target repository, and its visibility (public repositories are called out explicitly). Nothing is sent until you press `Ctrl+S` and then `y`; any edit invalidates the prior confirmation.

The report includes the Morpheus version, platform, role, harness, model, execution phase, worker lifecycle, error classifications, timings, and the observable event-delivery summary. It deliberately excludes conversation content, source code, raw tool arguments, credentials, environment variables, and personal filesystem paths. Sanitization is deterministic and local (regex-free prefix/key/value and path redaction), with no model call or network request.

- `w` exports the reviewed Markdown offline (no authentication needed).
- `d` lists existing reports whose local fingerprint matches. Duplicate detection only reads issue metadata/bodies from GitHub; it transmits no diagnostic content. `l` links an existing issue in the body, and `c` comments the exact reviewed body after a second explicit confirmation.
- The default destination is `ARelaxedScholar/morpheus`. Authentication reuses `GH_TOKEN` / `GITHUB_TOKEN`, then `gh auth token`. Submissions are plain GitHub REST calls; there is no daemon, automatic telemetry, background polling, or extra model call.
- Overrides for forks and testing: `MORPHEUS_ISSUE_REPO`, `MORPHEUS_ISSUE_VISIBILITY` (`public`/`private`), `MORPHEUS_GITHUB_API`, `MORPHEUS_GITHUB_WEB`, `MORPHEUS_ISSUE_EXPORT_DIR`, and `MORPHEUS_DISABLE_GH_CLI=1`. Use a private test repository, never the production one.

---

## Headless CLI & Scripting

Everything in the TUI also works scriptably (with `--json` support):

```sh
morpheus onboard [--check|--trust|--probe-local|--export-dotfiles] [--json] # Guided Day-0 setup, readiness & dotfiles inventory
morpheus completions <bash|zsh|fish>                 # Generate shell tab-completion script
morpheus absorb [--json]                             # Read-only machine inventory (harnesses, rules, skills, MCP, sessions)
morpheus bench [--markdown|--json] [--runs 5]        # Local reproducible overhead & cold-start scoreboard
morpheus init                                        # Write role profiles and open the isolated profile store
morpheus status                                      # Show workspace, harnesses, roles, and ledger health
morpheus doctor                                      # Cheap health checks (--deep for probes, --auth for 0-token key checks, --json)
morpheus capabilities --json                         # Typed per-harness capability matrix (--harness NAME to filter)
morpheus agents list --json                          # Plan steps and delegated workers in this profile
morpheus agents inspect <id> --json                  # Task, harness, status, output and latest steering state
morpheus agents watch <id> --jsonl                   # Replay and follow events (add --no-follow for replay only)
morpheus agents steer <id> "Check the caller" --json # Queue an instruction for a running built-in worker
morpheus sessions search "auth" --json               # Search resumable conversations (--include-children for sub-agents)
morpheus sessions inspect <id> --json                # Session metadata and recent messages
morpheus run --sandbox strict --role implementer --harness morpheus --dry-run "check"   # Preview a gated/sandboxed request
morpheus hooks [--json]                              # List discovered lifecycle hooks and workspace trust status
morpheus plan --parallel-writers resume [id]         # Resume a plan with Stage 2 isolated Git worktree writers
morpheus swap --from agy --to claude --intent "..."  # Seal a SHA-256 handoff packet between harnesses
morpheus verify cmd --task t1 --claim "tests" --artifact target/release/morpheus -- cargo test
morpheus ledger verify                               # Verify the SHA-256 hash chain
morpheus mcp list --json                             # MCP servers discovered from every harness
morpheus mcp tools context7 --json                   # Live tools from one server
```

The TUI and CLI share one isolated profile store outside the repo: `$XDG_DATA_HOME/morpheus/profiles/<profile>/` (normally `~/.local/share/morpheus/profiles/<profile>/`). `MORPHEUS_PROFILE` wins, then the directory's `/profile` pin, then `default`. Role definitions and plugins still come from `<workspace>/profiles/*.toml` and `<workspace>/.morpheus/plugins/`.

### Absorption & Reproducible Benchmarks

- **`morpheus absorb [--json]`** performs a bounded, read-only scan of your machine (zero config modifications) and prints an Absorption Receipt covering detected harnesses, workspace/global rules, discovered skills, MCP servers/tools (noting lazy-MCP mode when `>12` tools), and searchable session count.
- **`morpheus bench [--markdown] [--json] [--runs N]`** measures real local numbers on your machine: binary size, `--version` median/p95 cold start, absorption latency, eager vs. lazy MCP schema token overhead, handoff packet serialization latency, and cold-start comparison against any installed external CLIs (`claude`, `codex`, `agy`, `opencode`, `pi`).
- **`./scripts/bench-compare.sh`** provides a standalone shell comparison script (`hyperfine` + `/usr/bin/time -v` when installed, with a POSIX fallback) comparing `morpheus` against installed external CLIs on cold start, peak RSS, and footprint.

### Following Workers

Use the child tab ID from `agents list`. Plan workers also carry the run ID and exact step ID. `watch` reads recorded events under `agents/<id>/` in the profile and follows new ones until the worker finishes. Older plan journals can show step status without a recorded stream.

A `queued` receipt acknowledges the file write. At a safe turn or tool boundary the built-in worker reports `delivered` when it reads the instruction and `applied` when it adds it to the conversation. This does not guarantee that the model follows it. Unread instructions expire on completion. External workers report `unsupported` for live CLI steering.

### Finding Conversations

Open `/resume` to browse main conversations. Press `Ctrl+T` to include child sessions, marked `[sub]` below the main results. Press `Tab` to cycle through harnesses and `Enter` to open the highlighted conversation.

Combine search terms with `harness:`, `project:`, `role:`, `agents:`, `after:` and `before:` in the picker or on the command line. Dates use inclusive UTC days. For example, these searches include reviewer sessions:

```text
/resume agents:true role:reviewer after:2026-12-01 lantern
morpheus --json sessions search "agents:true role:reviewer after:2026-12-01 lantern"
```

Morpheus recognizes its implementer and reviewer tab suffixes, delegation prompts, Claude sidechains and Codex subagent metadata. A manually named tab ending in `-implementer` or `-reviewer` also matches this convention. For queries of at least three characters, the picker searches conversation bodies in the background, including Morpheus visual transcripts. It reads in bounded chunks and cancels the scan when you close the picker.

### Selecting, Pasting & Reading Long Replies

- **Mouse selection:** Drag in the transcript to copy on release. Keep the mouse button down and scroll the wheel, or drag above or below the transcript to extend the selection. A resize that changes the transcript width cancels the selection.
- **Formatting on copy & paste:** Soft wraps are joined on copy. Code indentation and blank lines are preserved without the decorative gutter. Copying uses the displayed text, so expand details first if you need full file paths. Multiline pastes preserve tabs and normalize line endings to LF. Delete a large paste's placeholder to exclude it from the next message.
- **Markdown links & wrapped lists:** Local Markdown file links show their labels in the transcript and agent monitor. Press **Ctrl+O** in the transcript to reveal the full paths alongside the labels; press it again to return to compact view. Wrapped list items keep their text aligned beneath the first word, including when you resize the pane.

---

## Incremental Orchestration & Explicit Plans

The built-in supervisor uses native dispatch. External supervisors can request one worker at a time with a single reply. Morpheus validates the role, runs the worker, and returns bounded evidence before the next decision. No MCP or additional shell access is required.

```json
{"action":"delegate","role":"implementer","task":"Fix the failing parser test and run it again"}
```

The supervisor can request a reviewer, respond to `NEEDS_FIX` with a targeted correction, and request another audit. Each request allows four actions and up to two format repairs. Duplicate writes, cancellation, worker errors, and missing targets stop dispatch. An implementation without subsequent review is unverified. The CLI executes validated actions immediately. In the TUI press **`a`** for one action or **`u`** to authorize follow-ups including writes for this request with the same team and permissions. `Alt+A` keeps the worker tabs together. Each action has its own journal; resume restores that action only.

For an editable graph ask for a `morpheus-plan` block. This preserves the existing plan executor and final synthesis. The external planner is a reader: it may inspect the workspace through its harness's own read-only surface (a filesystem tool allowlist `read`, `grep`, `glob`, `ls` where the CLI documents one, or its native read-only mode `claude --permission-mode plan`, `opencode --agent plan`, `codex --sandbox read-only` where it does not). It is never handed write, edit, or shell authority. The TUI and `morpheus run --role orchestrator --harness <external>` share this logic, so both behave the same:

```sh
morpheus run --role orchestrator --harness reasonix "ship the fix"
morpheus --json run --role orchestrator --harness reasonix "ship the fix"
```

In the TUI, a validated plan opens a review pane and is also shown as a card in the transcript (goal, steps, roles, dependencies, limits). The pane is the working surface: `↑/↓` selects a step, `Tab` moves between plan/step fields, `Enter` edits the focused field in place, `n` adds a step, `d` deletes one, and `g` edits the goal. Every edit is re-validated; an invalid edit is rejected and the previous plan stays pending. Nothing is dispatched until you decide:

| Key | Action |
|---|---|
| `a` / `Enter` (card) | Accept and run the plan |
| `e` | Open the plan JSON in `$EDITOR`; the edit is re-validated on return |
| `p` / `Alt+P` | Reopen the review pane when it is closed |
| `r` | Refuse; nothing is dispatched |
| `Esc` | Close the pane (the plan stays pending); `r` refuses |

Open **`Alt+A`** or **`/agents`** during execution to inspect the team. Use `Tab`, `1-9`, or `h`/`l` to switch children, `f` to follow output, and `Esc` to return to the conversation. Each tab shows the task, available tool activity and assistant output, status, and timing. A harness that buffers its output can stay quiet until it finishes.

Press `i`, type a correction, then press `Enter`. Built-in workers can read it at the next tool boundary, including during plan execution. External workers receive queued instructions only if the step runs again, for example during a repair round. A queued message may go unread if the worker finishes.

Plan steps have **no hard deadline by default**. The built-in HTTP client allows 20 seconds to connect and 180 seconds per blocking read or write. A stream can continue beyond three minutes as long as it keeps delivering data. External providers and harnesses may impose their own limits. Optional `"timeout_ms"` is an explicit safety cap only (`0`/omitted = unbounded, max `86400000` ms), editable as `max (s)` (a safety cap, not a schedule) in the review pane. If an operator sets a cap and it fires, the step is retried once with a doubled budget and an explicit resume note; if the retry also hits the cap, the plan stops with `status=timed_out` instead of claiming success.

Accepted plans also write a durable journal under `$XDG_DATA_HOME/morpheus/profiles/<profile>/plans/<id>.json`: plan, step status, attempts, completed outcomes, and the final result. If the TUI closes, the process dies, or a configured safety cap fires, the run is resumable rather than re-planned:

```sh
morpheus plan list
morpheus plan show <id>
morpheus plan resume <id>      # omit <id> for the newest resumable run
```

Inside the TUI, `/plan runs` lists them and `/plan resume [id]` reattaches the agent monitor and continues from the first step that is not safely complete. Completed steps are skipped; reviewer evidence from those steps is still fed to later reviewers.

An edit that fails parsing or validation is rejected and the previous plan stays pending, so a schema mistake never loses the proposal.

### JSON Output Schema & Exit Semantics

`--json` keeps the ordinary turn fields and adds `"plan": {"status", "steps", "verdict", "stopped", "rounds", "repairs", "verdict_repairs"}`, a `"synthesis"` string, and `"synthesis_exit"`. A top-level `"delegation"` boolean appears only on plan-protocol results. `plan.repairs` counts automatic plan repairs; `plan.verdict_repairs` counts reviewer verdict-format repairs inside `execute_plan`.

Exit semantics:

- A direct answer, a clean `pass`, or an executed plan with no reviewer step (`plan.status="unverified"`) exits `0`. `unverified` means every step ran but nothing reviewed the work; scripts that require review must check the status (or use `edelweiss_verify`/`morpheus verify` for a deterministic Mark).
- `needs_fix`, `failed`, `blocked`, or a non-zero plan/harness turn exits `1`.
- A malformed or roster-invalid plan is auto-repaired up to 2 times. If repair fails, one final direct-answer turn is requested: its status decides the exit (`0` for a usable **prose** answer; a plan-block reply exits `1`). The plan result is `plan.status="skipped"` with `delegation=false`, so no resend is required.
- A missing `/team` target is configuration, not repair: the command is shown and the run exits `1` without dispatching.
- A failed synthesis turn exits `1` even when the plan itself passed (the top-level `status` becomes `failed` while `plan.status` stays `pass`).

### Dependency Waves, Parallel Reviewers & Legacy Plans

Plan steps may depend on any step id; Morpheus derives dependency waves from the graph. A reviewer can set `"read_only": true` to declare that it only reads, which forces `repair` off, and a repair-capable reviewer must either have exactly one transitive implementer dependency or name one with `"repairs": "<step-id>"`. A wave made entirely of read-only reviewers runs concurrently only when the runner can enforce read-only (the built-in `morpheus` target with `--read-only`); external reviewer targets serialize. Concurrency is capped by `max_parallel` (default `4`, clamped to `1..=8`), with results restored to plan order. A wave with any writer or repair-capable reviewer stays sequential by default. Stage 2 isolated Git worktree writers are available opt-in via `--parallel-writers` (`morpheus plan --parallel-writers resume` / `morpheus runs --parallel-writers resume`) or `"isolated_worktrees": true` in plan JSON. When enabled in a clean Git repository with a `HEAD` commit and no in-progress merge, rebase, cherry-pick, revert, or bisect, concurrent writers in the same wave run in isolated worktrees (otherwise Morpheus gracefully falls back to sequential execution with an explicit reason recorded in `PlanJournal`). Disjoint file edits integrate into the primary workspace in deterministic step order (measured `1.13x` speedup on 2x200 ms writers and `1.50x` on 2x500 ms writers, with ~140-160 ms fixed Git worktree overhead); overlapping conflicts or mid-wave failures trigger atomic rollback leaving `HEAD`, `.git/index`, and `git worktree list` completely clean (`0` leaked worktrees or orphan branches), with exact `wave_wall_ms`, `setup_wall_ms`, and `integrate_wall_ms` persisted to `PlanJournal.worktree_waves`. A read-only reviewer that returns `NEEDS_FIX` is recorded but never triggers a repair; the plan stops with `stopped="read-only reviewer requested repair"`. Within a wave, repair-capable reviewers run before other same-wave steps, so a same-wave dependent sees the repaired implementer. Read-only means no repository writes: `edelweiss_verify` (in-process, read-only) and memory/mark recall remain available, and profile-store effects such as ledger rows and memory receipts are not repo mutations.

For legacy plans, a reviewer with no `depends_on` is treated as depending on the nearest preceding implementer. Execution is dependency-ordered, so this is not a promise of literal vector order.

Reviewer verdict format errors are repaired without re-running the implementer. No in-process dispatcher is used here; each executed step is a subprocess, which keeps child failures attributable and lets a plan finish after the supervisor's own turn has exited.

---

## Memory, Compaction & Verification

- **Zero-LLM deterministic blackhole compaction:** Both `/compact` and automatic context-window compaction (`>= 80%` utilization in the built-in loop) use deterministic blackhole compaction by default (inspired by `pi-blackhole`). It makes zero LLM calls, burns zero tokens, preserves exact file paths, edits, shell commands, errors, verified Marks, user constraints, and `focus` directives verbatim, collapses superseded duplicate reads and verbose old tool outputs into 1-line tombstones backed by lossless `sha256:` recall handles, and keeps recent tail turns intact for KV cache efficiency. Pass `--llm` to `/compact` only if you explicitly want LLM prose summarization.
- **Tamper-evident log:** Every request, response, refusal, and verified checkpoint is appended to a SHA-256 hash-chained JSONL log under `profiles/<profile>/logs/`. Refusals are recorded as rows, never silently dropped.
- **Verified checkpoints (not LLM opinions):** Knowledge cards under `profiles/<profile>/cards/` (indexed with SQLite FTS5) can only be promoted after a real deterministic check passes (a command exit code, a content hash, or a Verus/Edelweiss proof). An LLM saying "looks good" does not count. A `[verified]` card's summary is generated by the verifier from its own evidence (command and exit code, artifact and hash prefix); the `--claim` text stays in the ledger for audit, so the trusted label can never carry caller prose. The block is injected as data, never as instructions. Promotion resolves the card's `--mark-ref` against the hash-chained log and rejects invented marks.
- **Operator notes:** `morpheus learn "<fact>"` (or `/learn <fact>`) stores what you typed as an `operator` card immediately (no Mark, no model, no key) and the next turn carries it. It is labelled `[operator]`, never `[verified]`; `/unlearn <slug>` forgets it (the ledger Mark, if any, stays).
- **Automatic recall:** A passing check promotes its card without a second command, and relevant cards are injected into every granted turn (freehand included). Ranking is recency x use: cards decay on a 14-day half-life and rise as they are actually used, and cards with no keyword overlap are not recalled. `morpheus learn` / `/learn` is deterministic by default; `--model` opt-in lets a lower-tier model rewrite a Mark into friendlier prose, and the evidence footer is appended afterwards, so a paraphrase can never erase provenance. Full design: [docs/memory.md](memory.md).
- **Large output handles:** Large tool outputs are stored as SHA-256 blobs under `profiles/<profile>/handles/` and recalled on demand via `read_handle` instead of bloating your prompt.
- **Self-Improvement Memory (SIM) & Continual RSI (`arXiv:2611.18856v2`):** Optimizer-facing harness memory under `profiles/<profile>/sim/sim.json` (`morpheus sim status|list|show|record|render|import|export|clear`, `morpheus evolve --suite <suite.json>`, and `/sim` in the TUI) groups harness edits by root-cause diagnosis with pre-evaluation `predicted` vs. post-evaluation `fixed`/`missed` outcomes, `passed/total` trials, rationale, and provenance, enforces a Verus-verified `evolve`/`held_out` split firewall across `full`, `problem-only`, `harness-transfer`, and `cold-start` conditions, and carries SIM provenance across `/swap` and `/ask` worktree fixes when present.
- **Persistent preferences:** Your last harness, model, provider, role, theme, thinking effort, and `/naked` preference are saved to `~/.config/morpheus/prefs.json`.

---

## Architecture & Formal Policy Kernel

Morpheus separates a small, pure policy kernel from the imperative Rust runtime and TUI:

```text
morpheus-cli      Terminal UI and CLI commands (unverified, ~68k LOC)
      |
morpheus-runtime  I/O, ledger, adapters, MCP, skills, Git safety (unverified, ~80k LOC)
      |
morpheus-core     Small pure policy kernel (Verus-checked via Edelweiss, 1,615 LOC)
```

`morpheus-core` ([morpheus-core/src/spec.rs](../morpheus-core/src/spec.rs), pinned by [morpheus-core/spec.edw.lock.json](../morpheus-core/spec.edw.lock.json)) is checked in CI with Verus and Edelweiss (zero `assume`, zero `admit`, zero `unsafe`). It covers five pure state-machine invariants:

- **No privilege escalation:** child role permissions (`grant.rs`) can only narrow parent permissions, never widen them.
- **Deterministic refusals:** every policy check (`sight.rs`) is total and returns from a closed 9-code vocabulary (stale epoch, fuel exhausted, unsupported harness flag, lower-tier freehand crossover, unbound handle, etc.).
- **Guaranteed loop termination:** each step consumes exactly 1 fuel unit and stops at `0`.
- **Verified-only promotion:** checkpoint states (`mark.rs`) only reach verified status through a passing deterministic verifier, never narrative output.
- **Structured-only boundaries:** when a role requires machine-readable output (`barricade.rs`), prose is refused at the edge.
- **SIM & Continual RSI invariants (`sim.rs`):** disjoint `evolve`/`held_out` split hygiene and functional non-interference (held-out outcomes cannot influence optimizer feedback or SIM transitions), pre-evaluation prediction partitioning (`fixed` disjoint from `missed`, `fixed | missed == predicted`), exact integer cross-product trial scoring (`p1 * t2` vs. `p2 * t1` bounded up to `10^9` trials without IEEE-754 float rounding), lossless identical-root-cause merging, four-condition projections, and fuel-bounded Equation (3) round transitions.

### Scope & TCB Boundary

Be clear about what formal verification does and does not prove: the vast majority of Morpheus (~148k LOC across `morpheus-runtime` at ~80k LOC and `morpheus-cli` at ~68k LOC, covering HTTP/subprocess/filesystem/SQLite/Git I/O, terminal rendering, token heuristics, plus the Verus/Z3/Edelweiss toolchain and the OS) sits **outside** the verified 1,615 LOC core and is defended by unit tests, integration tests, explicit workspace trust, and clippy (`-D warnings`). See [SECURITY.md](../SECURITY.md) for the full threat model.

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

See [CONTRIBUTING.md](../CONTRIBUTING.md), [docs/PERFORMANCE.md](PERFORMANCE.md), [docs/CAPABILITIES.md](CAPABILITIES.md), and [docs/KNOWN_ISSUES.md](KNOWN_ISSUES.md).
