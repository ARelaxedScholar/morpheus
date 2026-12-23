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

Terminal-native universal agent control plane (~17 MiB Rust binary, 27 ms first frame, 8.3 MiB idle RSS, no Electron, no daemon) for running and hotswapping Claude Code, Codex, AGY, OpenCode, Pi, Reasonix, and local LLMs.

Runs anywhere you have a shell: local terminal, `tmux`, Neovim `:terminal`, SSH, and NixOS. Live demo and walkthrough at [getmorpheus.dev](https://getmorpheus.dev).

<p align="center">
  <a href="https://getmorpheus.dev/#pane">
    <img src="site/morpheus-demo-poster.png" alt="Morpheus terminal control plane preview (watch demo at getmorpheus.dev)" width="760" />
  </a>
</p>

> Status (`0.2.0 beta`): Deterministic test suite, Verus policy kernel, and `/bug` redacted diagnostics are green. Track open items in [docs/KNOWN_ISSUES.md](docs/KNOWN_ISSUES.md) and [CHANGELOG.md](CHANGELOG.md).

---

## What Morpheus Does

### 1. Read-Only Local Absorption (`morpheus absorb`)
Launch `morpheus` (or run `morpheus absorb`) in any repo to inventory what is already configured on your machine without touching a single vendor config file:
- Installed harnesses and auth state (`claude`, `codex`, `agy`, `opencode`, `pi`, `reasonix`, plus local Ollama/LM Studio/Unsloth/vLLM/llama.cpp/SGLang).
- Unified workspace and global rules (`/rules`: `AGENTS.md`, `CLAUDE.md`, `GEMINI.md`, `.cursorrules`, global `~/.config/morpheus/rules/`).
- Cross-harness Agent Skills (`/skills`), MCP servers across 12+ tools (`/mcp`), and searchable past sessions (`/resume`).

### 2. Mid-Conversation Hotswap (`Ctrl+P`), 429 Auto-Failover & Multimodal CLIs
When a harness hits a rate limit, quota wall, or model blind spot, press `Ctrl+P` (or `/swap`) to switch mid-conversation between Claude Code, Codex, AGY, OpenCode, Pi, Reasonix, or the built-in 4-tool loop via a 13 ms sealed SHA-256 handoff packet (or `/naked on` for verbatim native handoffs). When a harness returns `429`, a quota limit, `529` overload, or `403` auth failure, an inline banner lets you press `Enter` to seal the handoff, hotswap to the next ready harness, and retry (`Tab` cycles candidates, `Esc` dismisses). Pasted images forward natively across `claude`, `codex`, `opencode`, `pi`, and ACP harnesses.

### 3. Terminal-Native Git Safety, Hooks, Sandbox & Context Management
- Automatic per-turn Git snapshots using a temporary `GIT_INDEX_FILE` under `refs/morpheus/checkpoints/*` (never touches `HEAD`, `.git/index`, or `git stash`), with reversible `/undo`, colorized `/diff`, `/worktree` tabs, and opt-in `morpheus plan --parallel-writers` isolated Git worktree waves with atomic conflict rollback.
- OS-level `--sandbox` (`off|auto|strict`) for `bash` execution via Linux `bwrap` (workspace RW, system toolchains RO, `--tmpfs /tmp`, masking `~/.ssh`/`~/.aws`/`~/.gnupg`/`secrets.toml`) and macOS `sandbox-exec` SBPL profiles, with fail-closed `strict` mode and a live status-bar indicator (`sandbox:bwrap` / `sandbox:sbpl`).
- 6-event lifecycle hooks (`hooks.json`) discovered from `~/.config/morpheus/hooks.json`, `~/.gemini/config/hooks.json`, Claude `settings.json`, and trusted workspace `.agents/hooks.json` / `.morpheus/hooks.json` (`morpheus hooks` / `/hooks`), plus `/goal <objective>` fuel-bounded verification loops.
- Deterministic `morpheus verify` Marks: knowledge cards promote to `[verified]` only after a real deterministic check passes (command exit code, content hash, or Verus proof), anchored in a SHA-256 hash-chained ledger.
- Deterministic blackhole compaction (`/compact` and auto-compaction): collapses superseded file reads and verbose tool dumps into lossless `sha256:` recallable handles with 0 LLM calls while preserving file paths, diffs, errors, and Marks.
- Lazy MCP tool search and `/skills`: when `>12` MCP tools exist, Morpheus swaps raw tool schemas for `mcp_search_tools` + `mcp_call` on demand, alongside an interactive `/skills` fuzzy modal and auto-registered `/<skill>` slash commands.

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

Arch Linux AUR `PKGBUILD` lives in [packaging/aur/PKGBUILD](packaging/aur/PKGBUILD).

### First 60 Seconds (Day-0 Quickstart)

100% local single-binary Rust control plane: zero cloud account, zero telemetry, zero background daemon, and zero modified vendor configs.

```sh
morpheus                             # launch the TUI (auto-opens 30s guided setup if no CLI/key is ready)
morpheus onboard                     # open the 4-step guided setup & hands-on workflow tour anytime
morpheus onboard --check             # non-interactive Day-0 readiness & workspace trust report (--json ready)
morpheus onboard --export-dotfiles   # multi-machine ~/.config/morpheus/ dotfiles inventory (0600 secrets excluded)
morpheus completions zsh             # generate shell tab-completions (bash | zsh | fish)
```

Inside `morpheus`:
- **`/onboard` (or `/tour`)**: connect existing CLI logins (`claude`, `codex`, `agy`, `opencode`, `pi`, `reasonix`) via embedded PTY OAuth, save persistent `0600 ~/.config/morpheus/secrets.toml` API keys, or probe local `Ollama`/`LM Studio`/`vLLM`/`llama.cpp`; pick tool posture (`ask` vs `reject` vs `allow`), 429 auto-failover, and live color theme; and test `Ctrl+P` hotswap, `/resume`, `/undo`, and `Ctrl+G` team orchestration live.
- **`/trust`**: inspect repo-scoped rules (`AGENTS.md`, `CLAUDE.md`, `.cursorrules`), `.mcp.json`, hooks, and profiles in the current repository and enable/revoke them with instant in-pane hot-reload.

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

## Security & TCB Boundary

Morpheus separates a small, pure policy kernel from its imperative runtime and TUI:

- Formally verified (`morpheus-core`, ~1.6k LOC): checked in CI with Verus and Edelweiss (`0 assume`, `0 admit`, `0 unsafe`) for permission monotonicity, deterministic 9-code refusals, loop fuel termination, verified-only Mark promotion, and structured output barricades.
- Unverified imperative shell (`morpheus-runtime` ~80k LOC and `morpheus-cli` ~68k LOC): covers HTTP, subprocess, filesystem, SQLite, Git I/O, terminal rendering, and adapters outside the formal proof, defended by tests, `clippy -D warnings`, symlink containment, and explicit workspace trust (`morpheus trust`).

Full threat model and responsible disclosure: [SECURITY.md](SECURITY.md).

---

## Neovim & Tmux Integration

- Tmux popup (1 line in `~/.tmux.conf`):
  ```tmux
  bind-key m display-popup -E -w 90% -h 90% "morpheus"
  ```
- Neovim plugin (no Lua deps, `lazy.nvim` ready): [editors/morpheus.nvim](editors/morpheus.nvim/README.md) adds `:Morpheus`, `:MorpheusSend` (file/visual range), `:MorpheusDiff`, and `:MorpheusUndo`.

---

## Documentation & Community

- [docs/REFERENCE.md](docs/REFERENCE.md): Full reference manual (supported harnesses, 429 auto-failover, native CLI images, `hooks.json`, `/goal`, `--sandbox`, `--parallel-writers`, `/skills`, `/rules`, `/mcp`, shortcuts, `/bug`, headless CLI, memory and verification).
- [docs/PERFORMANCE.md](docs/PERFORMANCE.md): Full benchmark methodology and regression budgets.
- [SECURITY.md](SECURITY.md) | [CONTRIBUTING.md](CONTRIBUTING.md) | [CHANGELOG.md](CHANGELOG.md) | [LICENSE](LICENSE) (MIT)
- Hit a bug? Run `/bug <description>` inside Morpheus to generate a locally redacted diagnostic report.
