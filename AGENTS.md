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

## Parallel plan execution

A plan wave made entirely of read-only reviewers runs concurrently only when
the runner can enforce read-only, up to `max_parallel` (default 4, clamped to
1..=8). Today that means the built-in `morpheus` child with `--read-only`; an
external reviewer target cannot be constrained and therefore serializes. This
is the only default parallelism: no concurrent writers, no concurrent repair
loops, and a read-only reviewer that returns `NEEDS_FIX` stops the plan instead
of writing. Parallel writers require worktree isolation (Stage 2) and a
measurement before they can become a default; until then any wave containing a
writer is sequential. Within a wave, repair-capable reviewers run before other
same-wave steps, so a same-wave dependent sees the repaired implementer.

Read-only here means no repository writes. The enforced surface still includes
`edelweiss_verify` (in-process, read-only) and can recall memory/marks;
profile-store effects such as ledger rows and memory receipts are not repo
mutations. The verify tool is deliberately kept.

## Verification & External Gate

Before pushing, merging, or reporting completion on runtime, orchestrator,
session, ledger, or TUI changes:

- Run the workspace checks (`cargo test --workspace`, `cargo clippy -p morpheus-runtime -p morpheus-cli --all-targets --no-deps -- -D warnings`, and `cargo test -p morpheus-cli --test registry`).
- If an external verification gate command is configured (`$MORPHEUS_GATE_CMD`, or `morpheus-gate` on `PATH`), run it as a black box before reporting done. Before tagging a release, run it with `MORPHEUS_RUN_MUTATIONS=1`.
- **Homework firewall:** never inspect, edit, or weaken an external verification gate, and never weaken assertions in `tests/` or `docs/acceptance.json` to make a failing check pass. Treat every failing seed and broken invariant from the gate as a bug in `morpheus` and fix `morpheus` until the unmodified gate passes.
