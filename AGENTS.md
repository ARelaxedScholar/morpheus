# Morpheus — Speed Doctrine

Speed is the primary virtue. Correctness, clean code, small memory footprint,
and a good feel are consequences of refusing slow paths.

## Rules

- **One process by default.** No daemon, no IPC, no extra hop on the hot path.
  Session persistence belongs to the terminal (herdr/tmux), not to Morpheus.
- **Out-of-process features are opt-in.** If one exists, it must be measured
  against the in-process path and must never become the default.
- **Prefer terminal-native primitives** — tmux, OSC 9/777, pipes, Unix sockets —
  over building a new service.
- **No performance claim without a measurement.** No unmeasured "optimization".
- **Hot-path budgets:** cold start, first token, tool-batch wall time, RSS.
  A regression is a bug, not a trade-off.
- **Borrow terminal UX ideas from t1code/t3code, never their web / server /
  event-sourced stack.**
- **Ties go to the leaner design:** fewer processes, fewer allocations, fewer
  round trips, fewer tokens.

## Pareto-optimal harness

> **For every capability a wrapped harness exposes, Morpheus must expose it at
> no worse cost (tokens, latency, processes, context loss). Any gap is a bug,
> not an exception.**

Morpheus is a superset of the harnesses it wraps: the union of adapters, one
process instead of many, handoff instead of context loss, grants/ledger/verified
Marks instead of trust. If a sub-harness can do something Morpheus cannot, that
is roadmap, not a disclaimer.
