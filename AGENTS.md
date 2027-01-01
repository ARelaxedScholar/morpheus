# Morpheus — Speed Doctrine

Speed is the primary virtue. Correctness, clean code, small memory footprint, and good feel follow from refusing slow paths.

## Rules

- **One process by default.** No daemon, no IPC, no extra hop on the hot path. Session persistence belongs to the terminal (herdr/tmux), not Morpheus.
- **Out-of-process features are opt-in.** Any out-of-process path must be measured against the in-process path and never become the default.
- **Prefer terminal-native primitives** (tmux, OSC 9/777, pipes, Unix sockets) over new services.
- **No performance claim without a measurement.** Hot-path budgets (cold start, first token, tool-batch wall time, RSS): regressions are bugs, not trade-offs.
- **Ties go to the leaner design:** fewer processes, fewer allocations, fewer round trips, fewer tokens. Borrow terminal UX ideas from t1code/t3code, never their web/server/event-sourced stack.

## Pareto-optimal harness

> **For every capability a wrapped harness exposes, Morpheus must expose it at no worse cost (tokens, latency, processes, context loss). Any gap is a bug, not an exception.**

Plan-wave concurrency rules (parallel read-only built-in reviewers, serialized writers, repair ordering) are enforced and tested in `morpheus-runtime/src/plan.rs`.

## Verification & Homework Firewall

- Before pushing, merging, or reporting completion, run `./scripts/verify.sh` (fmt, locked check, clippy `-D warnings`, workspace tests, `registry` architecture/doc-sync gates, and `$MORPHEUS_GATE_CMD` if configured). Before tagging a release, run the external gate with `MORPHEUS_RUN_MUTATIONS=1`.
- **Homework firewall:** never inspect, edit, or weaken an external verification gate, and never weaken assertions in `tests/` or `docs/acceptance.json` to make a failing check pass. Fix `morpheus` until the unmodified gate passes.
