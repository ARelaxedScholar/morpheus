<p align="center">
  <img src="docs/assets/morpheus-pentachoron.gif" alt="Morpheus 4D Pentachoron" width="420" />
</p>

<p align="center">
  <a href="https://getmorpheus.dev"><img src="https://img.shields.io/badge/Website-getmorpheus.dev-e7f63b?style=flat&labelColor=111111" alt="Website" /></a>
  <a href="https://github.com/ARelaxedScholar/morpheus/actions/workflows/ci.yml"><img src="https://github.com/ARelaxedScholar/morpheus/actions/workflows/ci.yml/badge.svg" alt="CI" /></a>
  <a href="flake.nix"><img src="https://img.shields.io/badge/NixOS-Flake-7aa2f7?style=flat&logo=nixos" alt="NixOS Flake" /></a>
  <a href="LICENSE"><img src="https://img.shields.io/badge/License-MIT-a78bfa?style=flat" alt="MIT License" /></a>
</p>

# Morpheus

**Terminal-native universal agent control plane (~17 MiB Rust binary, 27 ms first frame, 8.3 MiB idle RSS, zero Electron, zero daemon) to run and hotswap Claude Code, Codex, AGY, OpenCode, Pi, and local LLMs.**

Runs everywhere you have a shell: local terminal, `tmux`, Neovim `:terminal`, SSH, and NixOS.

<p align="center">
  <a href="https://getmorpheus.dev/#pane">
    <img src="site/morpheus-demo-poster.png" alt="Morpheus terminal control plane preview (watch demo at getmorpheus.dev)" width="760" />
  </a>
</p>

> **Status (`0.2.0 beta`):** Deterministic test suite, Verus policy kernel, and `/bug` redacted diagnostics are green. Track open items in [docs/KNOWN_ISSUES.md](docs/KNOWN_ISSUES.md) and [CHANGELOG.md](CHANGELOG.md).

---

## Why Engineers Switch to Morpheus

### 1. 1-Second Zero-Migration Absorption (`morpheus absorb`)
Launch `morpheus` (or run `morpheus absorb`) in any repo and get an instant, read-only **Absorption Receipt** of everything already configured on your machine without touching a single vendor config file:
- Installed harnesses & auth state (`claude`, `codex`, `agy`, `opencode`, `pi`, `reasonix`, plus local Ollama/LM Studio/Unsloth/vLLM/llama.cpp/SGLang).
- Unified workspace & global rules (`/rules`: `AGENTS.md`, `CLAUDE.md`, `GEMINI.md`, `.cursorrules`, global `~/.config/morpheus/rules/`).
- Cross-harness Agent Skills (`/skills`), MCP servers across 12+ tools (`/mcp`), and searchable past sessions (`/resume`).

### 2. 13 ms `Ctrl+P` Hotswap, 1-Keystroke 429 Auto-Failover & Multimodal CLIs
Hit a rate limit, quota wall, or model blind spot? Press **`Ctrl+P`** (or `/swap`) to switch mid-conversation between Claude Code, Codex, AGY, OpenCode, Pi, Reasonix, or Morpheus's built-in 4-tool loop via a **13 ms sealed SHA-256 handoff packet** (or `/naked on` for verbatim native handoffs). When any harness hits a `429`, quota limit, `529` overload, or `403` auth wall, an inline banner lets you press **`Enter`** to seal the handoff, hotswap to the next ready harness, and auto-retry (`Tab` cycles candidates, `Esc` dismisses). Pasted images forward natively across `claude`, `codex`, `opencode`, `pi`, and ACP harnesses.

### 3. Terminal-Native Safety, Hooks, Sandbox & Zero-Bloat Context
- **Non-invasive Git `/undo` & Stage 2 `--parallel-writers`:** Automatic per-turn snapshots using a temporary `GIT_INDEX_FILE` under `refs/morpheus/checkpoints/*` (never touches `HEAD`, `.git/index`, or `git stash`), reversible `/undo`, colorized `/diff`, `/worktree` tabs, and opt-in `morpheus plan --parallel-writers` isolated Git worktree waves with atomic conflict rollback.
- **OS-Level `--sandbox` (`off|auto|strict`):** Zero-VM, sub-millisecond `bash` sandboxing via Linux `bwrap` (workspace RW, system toolchains RO, `--tmpfs /tmp`, masking `~/.ssh`/`~/.aws`/`~/.gnupg`/`secrets.toml`) and macOS `sandbox-exec` SBPL profiles, with fail-closed `strict` mode and a live status-bar pill (`sandbox:bwrap` / `sandbox:sbpl`).
- **6-Event Lifecycle Hooks (`hooks.json`) & `/goal`:** Discover `~/.config/morpheus/hooks.json`, `~/.gemini/config/hooks.json`, and Claude `settings.json` hooks (plus trusted workspace `.agents/hooks.json` / `.morpheus/hooks.json`) with zero-subprocess fast paths (`morpheus hooks` / `/hooks`), plus `/goal <objective>` fuel-bounded verification loops.
- **Deterministic `morpheus verify` Marks:** Knowledge cards promote to `[verified]` only after a real deterministic check passes (command exit code, content hash, or Verus proof), anchored in a SHA-256 hash-chained ledger.
- **Zero-LLM Deterministic Blackhole Compaction:** `/compact` and auto-compaction collapse superseded file reads and verbose tool dumps into lossless `sha256:` recallable handles with **0 LLM calls**, 0 token burn, and exact preservation of file paths, diffs, errors, and Marks.
- **Lazy MCP Tool Search & `/skills`:** When `>12` MCP tools exist, Morpheus swaps bloated tool schemas for `mcp_search_tools` + `mcp_call` on demand, alongside an interactive `/skills` fuzzy modal and auto-registered `/<skill>` slash commands.

---

## Install

```sh
# SHA-256 verified release binary (macOS & Linux, falls back to cargo/nix)
curl -fsSL https://getmorpheus.sh | sh

# Homebrew (local formula in packaging/homebrew/morpheus.rb)
brew install --formula packaging/homebrew/morpheus.rb

# Nix Flakes (try without installing, or install to profile)
nix run github:ARelaxedScholar/morpheus
nix profile install github:ARelaxedScholar/morpheus

# Cargo prebuilt binary (binstall) or build from source
cargo binstall morpheus-cli
cargo install --locked --git https://github.com/ARelaxedScholar/morpheus morpheus-cli
```

Arch Linux AUR `PKGBUILD` lives in [packaging/aur/PKGBUILD](packaging/aur/PKGBUILD). Then run:

```sh
morpheus absorb    # 1-second read-only inventory of your existing harnesses, rules, skills & MCP
morpheus           # launch the interactive terminal control plane
```

---

## Reproducible Benchmarks

Measured on Linux x86-64 release builds (`0.2.0-beta.4`, isolated `HOME` fixtures; full methodology in [docs/PERFORMANCE.md](docs/PERFORMANCE.md)):

| Metric | Measured | Budget |
|---|---:|---:|
| Stripped release binary (`.tar.gz`) | **17.0 MiB** (7.3 MiB tarball) | |
| CLI cold boot (`morpheus --version` median) | **2.7 ms** | |
| First interactive TUI frame | **27 ms** | < 1,500 ms |
| Idle RSS (0 idle child processes) | **8.3 MiB** | < 150 MiB |
| Mid-thread `/swap` to sealed handoff | **13 ms** | |
| Search 10,001 sessions (behind 10k sidechains) | **20 ms** | < 500 ms |

Measure directly on your own machine against your installed CLIs:

```sh
morpheus bench --markdown     # local overhead & cold-start scoreboard
./scripts/bench-compare.sh    # standalone comparative cold-start & RSS benchmark
```

---

## Honest Security & TCB Boundary

Morpheus splits a tiny, pure policy kernel from its imperative runtime and TUI:

- **Formally verified (`1,615 LOC`):** `morpheus-core` is verified in CI with Verus + Edelweiss (`0 assume`, `0 admit`, `0 unsafe`) for permission monotonicity, deterministic 9-code refusals, loop fuel termination, verified-only Mark promotion, and structured output barricades.
- **Unverified imperative shell (`~148k LOC`):** `morpheus-runtime` (~80k LOC) and `morpheus-cli` (~68k LOC), covering HTTP/subprocess/filesystem/SQLite/Git I/O, terminal rendering, and adapters, sit **outside** the formal proof and are defended by tests, `clippy -D warnings`, symlink containment, and explicit workspace trust (`morpheus trust`).

Full threat model and responsible disclosure: [SECURITY.md](SECURITY.md).

---

## Neovim & Tmux Integration

- **Tmux popup (1 line in `~/.tmux.conf`):**
  ```tmux
  bind-key m display-popup -E -w 90% -h 90% "morpheus"
  ```
- **Neovim plugin (zero Lua deps, `lazy.nvim` ready):** [editors/morpheus.nvim](editors/morpheus.nvim/README.md) adds `:Morpheus`, `:MorpheusSend` (file/visual range), `:MorpheusDiff`, and `:MorpheusUndo`.

---

## Documentation & Community

- **[docs/REFERENCE.md](docs/REFERENCE.md):** Full reference manual (supported harnesses, 429 auto-failover, native CLI images, `hooks.json`, `/goal`, `--sandbox`, `--parallel-writers`, `/skills`, `/rules`, `/mcp`, shortcuts, `/bug`, headless CLI, memory/verification).
- **[docs/PERFORMANCE.md](docs/PERFORMANCE.md):** Full benchmark methodology and regression budgets.
- **[SECURITY.md](SECURITY.md)** | **[CONTRIBUTING.md](CONTRIBUTING.md)** | **[CHANGELOG.md](CHANGELOG.md)** | **[LICENSE](LICENSE)** (MIT)
- Hit a bug? Run `/bug <description>` inside Morpheus to generate a locally redacted diagnostic report.
