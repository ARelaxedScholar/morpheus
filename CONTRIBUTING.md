# Contributing to Morpheus

Morpheus is a fast, terminal-first Rust control plane and standalone coding harness. Contributions are welcome, from bug fixes and harness parser tests to TUI modularization and new terminal ergonomics.

This guide defines the architecture boundaries, invariants, and verification gates every pull request is checked against (both by maintainers and automated review pipelines).

---

## 1. Crate Boundaries

Morpheus is split into three workspace crates:

```
morpheus-cli      CLI subcommands and Ratatui TUI (src/tui/)
      |
morpheus-runtime  Adapters, ACP, built-in loop, MCP, skills, rules, Git safety, ledger
      |
morpheus-core     Small pure policy kernel (Verus + Edelweiss locked, ~1.6k LOC)
```

* **`morpheus-core` (frozen policy kernel):** Pure, zero-I/O, zero-`unsafe` policy math (`grant.rs`, `sight.rs`, `mark.rs`, `barricade.rs`) locked by [morpheus-core/spec.edw.lock.json](morpheus-core/spec.edw.lock.json). Most feature PRs should not touch this crate. Any change inside `morpheus-core` must pass `edw verify` with zero `assume`, zero `admit`, zero `unsafe`, and zero lint escapes. Changes to `spec.rs` require an explicit lockfile re-freeze and rationale in the PR description.
* **`morpheus-runtime`:** All I/O, adapters, subprocess management, ledger/SQLite persistence, cross-harness MCP/skills/rules, and Git checkpoints. Keep business logic here rather than in `morpheus-cli`, and back every feature or bugfix with offline unit tests (using temp dirs or local fixtures, never live external APIs).
* **`morpheus-cli`:** Thin CLI wrapper plus the Ratatui TUI under `morpheus-cli/src/tui/` (`mod.rs`, `clipboard.rs`, `emblem.rs`, `layout.rs`, `tests.rs`). Place new TUI subsystems in focused submodules under `morpheus-cli/src/tui/` rather than growing `mod.rs`.

---

## 2. Hard Invariants (PR Review Checklist)

Every PR is evaluated against these non-negotiable rules:

1. **Workspace trust boundary:** Any repo-scoped file that can spawn processes, register tools/harnesses/MCP servers, alter role grants, or inject system-prompt instructions (`AGENTS.md`, `CLAUDE.md`, `.mcp.json`, `.morpheus/*`, `profiles/*`) must be ignored unless `morpheus_runtime::is_workspace_trusted(&workspace)` is true.
2. **Path and symlink containment:** Workspace file access must canonicalize paths and refuse symlinks or relative escapes outside the workspace root.
3. **Secret hygiene:** Never print or log raw API keys, environment secrets, or `Authorization` headers. Expand `${VAR}` expressions only at spawn/connect time, redact sensitive flags/query parameters in display output, and block cross-origin credential forwarding (such as cross-origin SSE endpoint redirects).
4. **Process and resource cleanup:** Every spawned subprocess (CLI harnesses, ACP sessions, stdio MCP servers) must be killed and reaped on cancel, timeout, drop, and process exit. Bounded buffers/line caps are required on untrusted stdout/HTTP/SSE streams.
5. **TUI smoothness and terminal hygiene:**
   * Zero blocking network calls, heavy subprocesses, or unbounded file reads on the render/input loop.
   * Preserve DEC 2026 synchronized frames, lazy transcript rendering, bounded in-memory history, and panic-safe terminal restoration.
   * Preserve SSH, `tmux`, macOS, and Linux ergonomics (including OSC 52 + `pbcopy` + Wayland/X11 clipboard support).
6. **Lean native footprint:** Local-first with zero Electron/Node runtime dependencies, and avoid adding heavy dependencies to `Cargo.toml` without a strong reason.

---

## 3. Adding or Updating a Harness Adapter

* Before adding Rust code for a new harness, check if a declarative manifest (`~/.config/morpheus/harnesses/*.toml` via `/harness add`) already covers it.
* Changes to built-in adapters (`claude`, `codex`, `opencode`, `pi`, `reasonix`, `agy`) must:
  * Include unit tests against real recorded JSON/ACP stream lines (including truncated or malformed chunks and error responses).
  * Report honest capability flags instead of faking unsupported modes.
  * Never rewrite another harness's config files on disk (discovery is read-only).

---

## 4. Required Local Verification

Run these checks locally before opening a PR (CI runs the same gates):

```sh
# 1. Lint with warnings denied
cargo clippy -p morpheus-runtime -p morpheus-cli --all-targets --no-deps -- -D warnings

# 2. Full workspace test suite
cargo test --workspace

# 3. Verify Cargo.lock stays in sync for release builds
cargo check --locked --workspace
```

If you modified anything in `morpheus-core` (or have `edw` + Verus installed locally):

```sh
edw verify morpheus-core --lock morpheus-core/spec.edw.lock.json --json
```

---

## 5. Development Tips

* **Commit style:** Short, imperative, prefixed by area (`Runtime: ...`, `TUI: ...`, `CLI: ...`, `Docs: ...`, `Core: ...`).
* **Scope:** One cohesive problem per PR. Keep refactors separate from behavioral changes when practical.
* **Platform testing:** If your change touches clipboard, PTY login, signals, or path handling, note which OS/terminal (`kitty`, `alacritty`, `ghostty`, `tmux`, SSH, macOS, Linux) you tested on.
* **No silent behavior claims:** If you report a benchmark or speedup in a PR, include the exact command and measured numbers before and after.
