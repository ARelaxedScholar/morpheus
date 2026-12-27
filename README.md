<p align="center">
  <img src="docs/assets/morpheus-pentachoron.gif" alt="Morpheus 4D Pentachoron" width="420" />
</p>

<p align="center">
  <a href="https://getmorpheus.dev"><img src="https://img.shields.io/badge/Website-getmorpheus.dev-e7f63b?style=flat&labelColor=111111" alt="Website" /></a>
  <a href="https://github.com/ARelaxedScholar/morpheus/releases/latest"><img src="https://img.shields.io/github/v/release/ARelaxedScholar/morpheus?include_prereleases&style=flat&color=e7f63b&labelColor=111111" alt="Latest Release" /></a>
  <a href="https://github.com/ARelaxedScholar/morpheus/actions/workflows/ci.yml"><img src="https://github.com/ARelaxedScholar/morpheus/actions/workflows/ci.yml/badge.svg" alt="CI" /></a>
  <a href="flake.nix"><img src="https://img.shields.io/badge/NixOS-Flake-7aa2f7?style=flat&logo=nixos" alt="NixOS Flake" /></a>
  <a href="LICENSE"><img src="https://img.shields.io/badge/License-MIT-a78bfa?style=flat" alt="MIT License" /></a>
</p>

# Morpheus

**One fast Rust terminal control plane for every AI coding harness.**
Run and hotswap **Claude Code, Codex, `omp` (`oh-my-pi`), Pi, OpenCode, AGY, Reasonix, and local LLMs** in one pane without Electron, background daemons, custom terminal lock-in, or re-explaining your codebase when you hit `HTTP 429`.

`22.5 MiB` stripped Rust binary (`9.5 MiB` `.tar.gz`) | `1.7 ms` CLI boot | `7 ms` first TUI frame | `11.4 MiB` idle RSS | `0` idle child processes | `MIT`

Runs anywhere you have a shell: Ghostty, Kitty, Alacritty, `tmux`, Neovim `:terminal`, SSH, and NixOS. Watch the walkthrough at [getmorpheus.dev](https://getmorpheus.dev).

## Try It in 30 Seconds (Zero Config Edits)

```sh
# macOS & Linux (Homebrew)
brew install ARelaxedScholar/tap/morpheus

# macOS & Linux (SHA-256 verified prebuilt binary)
curl -fsSL https://getmorpheus.sh | sh

# NixOS / Nix Flakes (try without installing)
nix run github:ARelaxedScholar/morpheus
```

Then run `morpheus` inside any Git repository. On frame 0 it inspects your existing CLI logins, rules, skills, MCP servers, and past sessions **strictly read-only** without touching a single vendor config file. Zero cloud account, zero telemetry, zero ads in `stdout`.

<details>
<summary>Other install methods (Cargo, Cargo Binstall, Nix profile, Arch AUR)</summary>

```sh
# Cargo prebuilt binary (binstall) or build from source
cargo binstall morpheus-cli
cargo install --locked --git https://github.com/ARelaxedScholar/morpheus morpheus-cli

# Nix profile install
nix profile install github:ARelaxedScholar/morpheus
```

Arch Linux AUR `PKGBUILD` lives in [packaging/aur/PKGBUILD](packaging/aur/PKGBUILD).

</details>

<p align="center">
  <a href="https://getmorpheus.dev/#pane">
    <img src="site/morpheus-demo-poster.png" alt="Morpheus terminal control plane preview (watch demo at getmorpheus.dev)" width="760" />
  </a>
</p>

> Status (`0.2.0-beta.7`): Workspace tests, Verus + Edelweiss policy proofs, 22 release mutation checks, and `/bug` redacted diagnostics are green. Track open items in [docs/KNOWN_ISSUES.md](docs/KNOWN_ISSUES.md) and [CHANGELOG.md](CHANGELOG.md).

---

## Why Developers Switch

### 1. Press `Enter` on `HTTP 429` (2 ms Sealed Hotswap + 0-LLM `/compact`)
When Claude Code or Codex hits a `429` rate limit, `529` overload, or `403` auth failure mid-refactor, remote compaction fails because the rate-limited model cannot summarize itself. In Morpheus:
- Press `Enter` on the inline failover banner (or `Ctrl+P` / `/swap` anytime) to seal a deterministic SHA-256 handoff packet in **2 ms** (or `/naked on` for verbatim native handoffs) and continue seamlessly in your next ready harness (`Tab` cycles candidates, `Esc` dismisses).
- Round-robin multi-key 429 cooldown pool rotates API keys automatically across retries.
- Deterministic blackhole `/compact` collapses stale file reads and verbose tool dumps into lossless `sha256:` recallable handles with **0 LLM calls**, so compaction works even while rate-limited.
- Pasted images forward natively across `claude`, `codex`, `opencode`, `pi`, `omp`, and ACP harnesses.

### 2. Zero-Setup Local Absorption (`morpheus absorb`)
Launch `morpheus` (or run `morpheus absorb`) in any repo to inventory what is already configured on your laptop without modifying vendor files:
- **Harnesses & auth state:** `claude`, `codex`, `omp` (`oh-my-pi`), `pi`, `opencode`, `agy`, `reasonix`, plus local `Ollama`, `LM Studio`, `Unsloth`, `vLLM`, `llama.cpp`, and `SGLang`.
- **Unified rules (`/rules`):** `AGENTS.md`, `CLAUDE.md`, `GEMINI.md`, `.cursorrules`, and `~/.config/morpheus/rules/`.
- **Skills, lazy MCP & cross-harness `/resume`:** Shared Agent Skills (`/skills` fuzzy modal + auto-registered `/<skill>` commands), MCP servers across 12+ tools with lazy on-demand `mcp_search_tools` once `>12` tools are configured (so idle schemas stop burning context before prompt #1), and full-transcript `/resume` across 10,000+ past sessions in **33 ms**.

### 3. Boundaries Enforced in Rust, Not Polite Markdown Suggestions
- **Per-turn Git checkpoints (`/undo`, `/diff`, `/gitview`, `/worktree`):** Every non-read-only turn snapshots your working tree using a temporary `GIT_INDEX_FILE` under `refs/morpheus/checkpoints/*` (never touches `HEAD`, `.git/index`, or `git stash`). Review inline diff annotations in `/gitview`, roll back cleanly with `/undo`, or run opt-in `morpheus plan --parallel-writers` isolated Git worktree waves with atomic conflict rollback.
- **OS-level bash sandbox (`--sandbox off|auto|strict`):** Linux `bwrap` (workspace RW, system toolchains RO, `--tmpfs /tmp`, masking `~/.ssh`, `~/.aws`, `~/.gnupg`, and `secrets.toml`) and macOS `sandbox-exec` SBPL profiles with fail-closed `strict` mode.
- **Built-in agent power tools (zero external CLI required):** Hash-anchored edits (`hashline`), TTSR mid-stream `stream_regex` guardrails, structured `/review` verdict ranking, background read-only advisor, opt-in trust-gated lazy LSP diagnostics, zero-schema-tax `conflict://` / `issue://` / `pr://` virtual URIs, ephemeral read-only `/ask` side-threads, 6-event `hooks.json` lifecycle hooks, `/goal <objective>` fuel-bounded verification loops, `morpheus verify` Marks in a SHA-256 hash-chained ledger, and `morpheus sim` / `morpheus evolve` self-improvement memory.

---

## Benchmark Your Own Machine (and Share the Scorecard)

Measured on Linux x86-64 release builds (`0.2.0-beta.7`, isolated `HOME` fixtures, 3-run median; full methodology in [docs/PERFORMANCE.md](docs/PERFORMANCE.md)):

| Metric | Measured (`0.2.0-beta.7`) | Budget |
|---|---:|---:|
| Stripped release binary (`.tar.gz`) | **22.5 MiB** (9.5 MiB tarball) | |
| CLI cold boot (`morpheus --version` median, 50 runs) | **1.7 ms** (min 1.4 ms, p95 2.3 ms) | |
| First interactive TUI frame | **7 ms** | < 1,500 ms |
| Idle RSS (`0` idle child processes) | **11.4 MiB** | < 150 MiB |
| Mid-thread `/swap` to sealed handoff | **2 ms** | |
| Search 10,001 sessions (behind 10k sidechains) | **33 ms** | < 500 ms |

Run the exact same benchmark locally against the CLIs installed on your machine:

```sh
morpheus bench --markdown     # shareable local overhead & cold-start scorecard
./scripts/bench-compare.sh    # standalone comparative cold-start & RSS benchmark
```

---

## First 60 Seconds (Day-0 Quickstart)

```sh
morpheus                             # launch the TUI (auto-opens 30s guided setup if no CLI/key is ready)
morpheus absorb                      # read-only inventory of harnesses, rules, MCPs, skills & sessions
morpheus onboard                     # open the 4-step guided setup & workflow tour anytime
morpheus onboard --check             # non-interactive Day-0 readiness & workspace trust report (--json ready)
morpheus onboard --export-dotfiles   # multi-machine ~/.config/morpheus/ dotfiles inventory (0600 secrets excluded)
morpheus completions zsh             # generate shell tab-completions (bash | zsh | fish)
```

Inside `morpheus`:
- **`/onboard` (or `/tour`)**: connect existing CLI logins via embedded PTY OAuth, save `0600 ~/.config/morpheus/secrets.toml` API keys, or probe local inference servers; configure tool posture (`ask` vs `reject` vs `allow`), 429 auto-failover, and color themes.
- **`/trust`**: inspect repo-scoped rules (`AGENTS.md`, `CLAUDE.md`, `.cursorrules`), `.mcp.json`, hooks, LSP servers, and profiles in the current repository and enable/revoke them with instant hot-reload.

---

## Neovim & Tmux Integration

- **Tmux popup** (1 line in `~/.tmux.conf`):
  ```tmux
  bind-key m display-popup -E -w 90% -h 90% "morpheus"
  ```
- **Neovim plugin** (zero Lua deps, `lazy.nvim` ready): [editors/morpheus.nvim](editors/morpheus.nvim/README.md) adds `:Morpheus`, `:MorpheusSend` (file/visual range), `:MorpheusDiff`, and `:MorpheusUndo`.

---

## Security & TCB Boundary

Morpheus separates a small, pure policy kernel from its imperative runtime and TUI so formal claims stay honest:

- **Formally verified (`morpheus-core`, 3,493 LOC):** checked in CI with Verus and Edelweiss (`0 assume`, `0 admit`, `0 unsafe`) for permission monotonicity, deterministic 9-code refusals, loop fuel termination, verified-only Mark promotion, structured output barricades, and SIM/CRSI held-out non-interference.
- **Unverified imperative shell (`morpheus-runtime` 123k LOC + `morpheus-cli` 99k LOC):** handles HTTP, subprocesses, filesystem, SQLite, Git I/O, terminal rendering, and adapters outside the formal proof, defended by explicit workspace trust (`morpheus trust`), symlink containment, `clippy -D warnings`, and release mutation checks.

Full threat model and responsible disclosure: [SECURITY.md](SECURITY.md).

---

## Documentation & Community

- [docs/REFERENCE.md](docs/REFERENCE.md): Full reference manual (supported harnesses, 429 auto-failover, native CLI images, `hooks.json`, `/goal`, `--sandbox`, `--parallel-writers`, `/skills`, `/rules`, `/mcp`, `/review`, `/gitview`, shortcuts, `/bug`, headless CLI, memory and verification).
- [docs/PERFORMANCE.md](docs/PERFORMANCE.md): Full benchmark methodology and regression budgets.
- [SECURITY.md](SECURITY.md) | [CONTRIBUTING.md](CONTRIBUTING.md) | [CHANGELOG.md](CHANGELOG.md) | [LICENSE](LICENSE) (MIT)
- Hit a bug? Run `/bug <description>` inside Morpheus to generate a locally redacted diagnostic report.
