# Morpheus GTM Launch Kit

Ready-to-post launch copy, pre-flight checklist, and comment FAQ. Every number below is grounded in `docs/PERFORMANCE.md`, `README.md`, and the current release binary.

---

## 0. Pre-Flight Checklist (Do Before Posting)

- [ ] **Deploy `site/`** so `https://getmorpheus.dev` serves the updated `og:image` (`morpheus-demo-poster.png`) and accurate `~16 MB` / `8.3 MiB RSS` / `27 ms TUI frame` copy.
- [ ] **Smoke-test the one-line installer** on a clean shell: `curl -fsSL https://getmorpheus.sh | sh` (and verify the latest GitHub Release has binaries for Linux x86_64/aarch64 and macOS x86_64/arm64).
- [ ] **Verify Twitter/OG card preview** for `https://getmorpheus.dev` (make sure `morpheus-demo-poster.png` renders).
- [ ] **Render the 3 short demo clips** (optional but high-leverage for X/Reddit):
  ```sh
  nix run nixpkgs#vhs -- docs/demos/01-hotswap.tape
  nix run nixpkgs#vhs -- docs/demos/02-git-safety.tape
  nix run nixpkgs#vhs -- docs/demos/03-speed-cli.tape
  ```
- [ ] **Timing:** Post Show HN between **8:30 AM and 10:30 AM ET (Tue/Wed/Thu)** and stay active in the comments for the first 3 hours.

---

## 1. Show HN

### Title Options (pick one, keep under 80 chars)
1. `Show HN: Morpheus – 16 MB Rust terminal control plane for Claude Code, Codex, etc.`
2. `Show HN: Morpheus, a zero-Electron Rust TUI that wraps every CLI coding agent`

(Note: HN titles conventionally use a short dash or comma; option 2 avoids dashes entirely.)

### URL
`https://github.com/ARelaxedScholar/morpheus` (or `https://getmorpheus.dev`, though Show HN usually converts better on GitHub repos)

### First Comment (post immediately after submitting)

> Hi HN,
>
> I built Morpheus because I live in `tmux`, Neovim, and SSH, and I kept bouncing between Claude Code, Codex, OpenCode, Pi, Antigravity, and Reasonix. Desktop ADEs like Orca solve the multi-agent problem well if you want an Electron app, but I wanted a single native Rust binary with zero Electron, zero Node daemon, and native terminal ergonomics.
>
> What Morpheus does today (`0.2.0 beta`, MIT):
>
> - **Absorbs your existing local setup:** opens in any repo and reads local model catalogs, foreign conversation sessions (`/resume`), Agent Skills (`/skills`), MCP servers across 12+ tools (`/mcp`), and workspace instruction files (`AGENTS.md`, `CLAUDE.md`, `GEMINI.md`, `.cursorrules`, etc.).
> - **Mid-conversation hotswap (`Ctrl+P` / `/swap`):** switch models or harnesses mid-thread with a sealed SHA-256 handoff packet (13 ms measured) or `/naked on` for full verbatim native history.
> - **Built-in standalone agent:** lean 4-tool loop (`read`, `write`, `edit`, `bash`), BYOK providers, mid-stream steering (`/steer`), and `/freehand` bash-only mode (cuts the tool payload from 9 tools / 4,932 bytes down to 2 tools / 997 bytes).
> - **Terminal-native Git safety:** before non-read-only turns, Morpheus snapshots tracked edits and untracked non-ignored files using a temporary `GIT_INDEX_FILE` and pins the tree under `refs/morpheus/checkpoints/*`. Your `HEAD`, `.git/index`, and `git stash` are never touched. `/diff`, reversible `/undo`, and isolated `/worktree` tabs work in-pane.
> - **Scriptable UNIX primitive:** `morpheus run`, `swap`, `verify`, `ledger`, `mcp`, `models`, `sessions`, and `agents` all support `--json`.
> - **Verus-verified policy kernel:** `morpheus-core` (~1.6k LOC, zero `assume`, zero `admit`, zero `unsafe`) is formally checked in CI for 5 pure state-machine invariants (permission monotonicity, deterministic 9-code refusals, fuel-bounded loop termination, verified-only memory promotion, and structured-only boundaries). To be completely transparent about the TCB: the ~53k LOC runtime/TUI (`morpheus-runtime`, `morpheus-cli`), I/O, and adapters sit outside the verified core and are defended by tests, clippy, and explicit workspace trust (`morpheus trust`).
>
> Measured numbers on Linux x86-64 release builds with isolated `HOME` fixtures (repro steps in `docs/PERFORMANCE.md`):
> - Stripped release binary: ~16 MB
> - First interactive TUI frame: 27 ms (4 ms typed text visible)
> - Idle RSS: ~8.3 MiB, 0 idle child processes
> - Session search across 10,001 conversations (behind 10k Claude sidechains): 20 ms (220 ms when streaming a 128 MiB conversation at 10.5 MiB peak RSS)
>
> Honest beta caveats: the deterministic fixture suite and Verus core are green, while live vendor-harness verification across every provider is still in progress (tracked openly in `docs/KNOWN_ISSUES.md`).
>
> Install: `curl -fsSL https://getmorpheus.sh | sh` or `nix run github:ARelaxedScholar/morpheus`.
>
> Happy to answer questions on the TUI architecture, Verus policy kernel, or how cross-harness session/MCP absorption works.

---

## 2. X / Twitter Launch Thread

**Rules for reach:** Embed native video (`site/morpheus-demo.mp4` or `docs/assets/demo-hotswap.mp4`) directly in Tweet 1. Put NO external link in Tweet 1 (put GitHub + `getmorpheus.dev` in Tweet 2).

### Tweet 1 (Hook + Native Video)
> Everyone is building Electron wrappers around CLI coding agents.
>
> I built the opposite: Morpheus, a 16 MB native Rust terminal control plane for Claude Code, Codex, OpenCode, Pi, Antigravity, and Reasonix.
>
> - 27 ms first TUI frame
> - 8.3 MiB idle RSS, 0 daemons
> - Works natively in `tmux`, Neovim, and SSH
>
> Watch it absorb local tools and hotswap harnesses mid-thread:
> [ATTACH VIDEO]

### Tweet 2 (Links + Install)
> Open source (MIT), single binary, zero Electron.
>
> Try it in one line:
> `curl -fsSL https://getmorpheus.sh | sh`
> (or `nix run github:ARelaxedScholar/morpheus`)
>
> GitHub: https://github.com/ARelaxedScholar/morpheus
> Site & docs: https://getmorpheus.dev

### Tweet 3 (The Hotswap + Absorption Wedge)
> Open Morpheus in any repo and it immediately absorbs what you already configured:
>
> - Model catalogs from every installed harness
> - Foreign sessions (`/resume` searches 10,000+ conversations in 20 ms)
> - Skills (`/skills`), MCP servers across 12+ tools (`/mcp`), and `AGENTS.md`/`CLAUDE.md` (`/rules`)
> - Hit `Ctrl+P` to hotswap harnesses mid-conversation without losing context.

### Tweet 4 (Git Safety + Verus Core)
> Two things I refused to compromise on:
>
> 1. Git safety without touching `HEAD` or `git stash`: per-turn checkpoints live under `refs/morpheus/checkpoints/*` with colorized `/diff` and reversible `/undo`.
> 2. A Verus-verified Rust policy kernel (`morpheus-core`, ~1.6k LOC, 0 `assume`, 0 `unsafe`) that proves child agents can never escalate permissions.

### Tweet 5 (Scriptable UNIX Primitive)
> Everything in the TUI also works headlessly with `--json`:
>
> `morpheus sessions search "auth" --json`
> `morpheus swap --from agy --to claude --intent "..."`
> `morpheus mcp list --json`
> `morpheus ledger verify`
>
> Still 0.2.0 beta (known issues tracked openly in the repo). Feedback and bug reports (`/bug` right inside the TUI) are very welcome.

---

## 3. Lobste.rs

**Title:** `Morpheus: A 16 MB Rust terminal control plane for CLI coding agents (with a Verus policy kernel)`
**Tags:** `rust`, `cli`, `ai`, `formalmethods`
**URL:** `https://github.com/ARelaxedScholar/morpheus`

---

## 4. Tailored Reddit Posts

### A. `r/rust`
**Title:** `I built Morpheus: a 16 MB zero-Electron Rust TUI & CLI control plane for coding agents, with a Verus-verified policy kernel`

Focus on:
- Single binary, ~8.3 MiB idle RSS, 27 ms first interactive frame, 0 idle child processes.
- Streaming 128 MiB JSONL session search in fixed 64 KiB chunks at 10.5 MiB peak RSS (`docs/PERFORMANCE.md`).
- Crate boundary architecture (`morpheus-core` Verus-verified ~1.6k LOC vs. `morpheus-runtime` / `morpheus-cli`), explicit TCB honesty.
- Workspace trust boundary (`morpheus trust`) stripping provider API keys from plugin subprocesses.

### B. `r/neovim` and `r/tmux`
**Title:** `Morpheus: a native Rust TUI control plane for Claude Code, Codex, and OpenCode built for tmux, Neovim :terminal, and SSH`

Focus on:
- Zero Electron / zero desktop app requirement.
- First-class terminal ergonomics: OSC 52 clipboard passthrough, `Ctrl+Z`/`fg`, inline `!<cmd>` streaming shell, drag-to-copy with soft-wrap joining, `Ctrl+P` cross-harness model switch, `/diff`, `/undo`, `/worktree` without leaving your pane.
- One-liner install + Nix flake (`nix run github:ARelaxedScholar/morpheus`).

### C. `r/ClaudeAI` / `r/LocalLLaMA`
**Title:** `I got tired of switching between Claude Code, Codex, OpenCode, and local BYOK models, so I built a single Rust terminal pane that absorbs them all`

Focus on:
- Mid-conversation `Ctrl+P` hotswapping between Claude Code, Codex, OpenCode, Pi, Antigravity, Reasonix, and BYOK/Ollama models.
- Absorbs existing `/resume` sessions, `/skills`, `/mcp` servers, and `CLAUDE.md`/`AGENTS.md` without rewriting your configs.
- `/freehand` bash-only mode (built-in loop cuts tool schema overhead from 4,932 bytes to 997 bytes) and `/naked on` escape hatch.

---

## 5. Comment FAQ & Objection Cheat Sheet

**"Why not just use Orca?"**
> Orca is great if you want an Electron desktop IDE with embedded Chromium preview tabs and Linear/Jira UI. Morpheus is for people who live in `tmux`, Neovim, and SSH and don't want an Electron/Node stack (~16 MB binary, ~8.3 MiB idle RSS, 27 ms TUI frame), plus mid-conversation harness hotswapping (`Ctrl+P`), ref-based `/undo` checkpoints, and scriptable `--json` CLI commands.

**"Why not just run Claude Code and Codex in two `tmux` panes?"**
> You totally can! Morpheus is what I built when I wanted one place to: (1) hotswap harnesses mid-conversation without copy-pasting context, (2) `/resume` and search across all harnesses' past sessions at once, (3) share MCP servers, skills, and rules across tools, and (4) get automatic ref-based `/undo` checkpoints on every turn.

**"Does Morpheus proxy my API keys or add telemetry?"**
> No. Everything runs locally on your machine using your existing CLI logins or local env vars (`BYOK`). There is no daemon, no cloud proxy, and no automatic telemetry. Even `/bug` is 100% opt-in and shows you the exact redacted Markdown before you confirm sending it.

**"Isn't the Verus verification just theater if the runtime isn't verified?"**
> Fair question, and we explicitly document the TCB boundary in `README.md`. `morpheus-core` (~1.6k LOC, 0 `assume`, 0 `admit`, 0 `unsafe`) proves 5 pure policy invariants (permission monotonicity, deterministic 9-code refusals, fuel termination, verified-only memory promotion, structured-only boundaries). The ~53k LOC imperative runtime, I/O, and TUI sit outside the verified core and are covered by deterministic fixture tests, clippy `-D warnings`, and explicit workspace trust.
