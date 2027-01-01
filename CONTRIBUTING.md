# Contributing to Morpheus

Morpheus is a fast, terminal-first Rust control plane and standalone coding harness.

## 1. Crate Boundaries

```text
morpheus-cli      CLI subcommands and Ratatui TUI (src/tui/)
      |
morpheus-runtime  Adapters, ACP, built-in loop, MCP, skills, rules, Git safety, ledger
      |
morpheus-core     Pure policy kernel (Verus + Edelweiss locked, zero I/O, zero unsafe)
```

- **`morpheus-core` (frozen policy kernel):** Pure policy math (`grant.rs`, `sight.rs`, `mark.rs`, `barricade.rs`, `memory.rs`, `sim.rs`) locked by [spec.edw.lock.json](morpheus-core/spec.edw.lock.json). Most PRs should not touch it; changes must pass `edw verify morpheus-core --lock morpheus-core/spec.edw.lock.json --json` with zero `assume`, `admit`, `unsafe`, or lint escapes.
- **`morpheus-runtime`:** All I/O, adapters, subprocess management, SQLite/ledger persistence, cross-harness MCP/skills/rules, and Git checkpoints. Keep business logic here rather than in `morpheus-cli`, and back changes with offline unit tests (temp dirs/fixtures, never live external APIs).
- **`morpheus-cli`:** Thin CLI wrapper and Ratatui TUI under `morpheus-cli/src/tui/`. Place new TUI subsystems in focused submodules rather than growing `mod.rs` (ratcheted in `morpheus-cli/tests/registry.rs`).

## 2. Architecture & Security Invariants

Core invariants are enforced in Rust types and automated gates (`morpheus-runtime/src/trust.rs`, `morpheus-runtime/src/secrets.rs`, `morpheus-cli/tests/registry.rs`):

- **Workspace trust & path containment:** Gate repo-scoped executable/policy config via `TrustedWorkspace::verify` (`morpheus_runtime::is_workspace_trusted`). Canonicalize workspace paths and refuse symlink/relative escapes.
- **Secret hygiene:** Hold secret values in `SecretString` / `SecretStore`, expand `${VAR}` only at spawn/connect time, redact sensitive flags/query params in display output, and block cross-origin credential forwarding.
- **Subprocess & TUI hygiene:** Kill and reap spawned subprocesses on cancel, timeout, drop, and exit; bound untrusted stdout/HTTP/SSE buffers; keep blocking I/O off the TUI render/input loop; preserve DEC 2026 synchronized frames, panic-safe terminal restoration, and SSH/tmux/macOS/Linux ergonomics.
- **Lean native footprint:** Zero Electron/Node runtime dependencies; avoid heavy new crates without strong justification.

## 3. Harness Adapters

- Check whether a declarative manifest (`~/.config/morpheus/harnesses/*.toml` via `/harness add`) covers a new harness before adding Rust code.
- Built-in adapter changes must include offline unit tests against recorded JSON/ACP streams (including malformed/truncated chunks), report honest capability flags (synced with `docs/CAPABILITIES.md` by `tests/registry.rs`), and never modify another harness's config files on disk.

## 4. Verification & Commits

Run `./scripts/verify.sh` before opening a PR.

- **Commit style:** Short, imperative, area-prefixed (`Runtime:`, `TUI:`, `CLI:`, `Docs:`, `Core:`).
- **Scope:** One cohesive problem per PR; note tested OS/terminal for clipboard, PTY, signal, or path changes; include exact commands and measured numbers for performance claims.
