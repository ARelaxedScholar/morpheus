# Performance baseline

Release build, measured 2026-12-12 on Linux amd64 (container). These are
**wall-clock regression signals**, not vendor-independent promises. Every
number is reproducible with the command below; provider latency is separated
from Morpheus overhead.

## How to reproduce

```sh
cargo build --release
MORPHEUS_PERF_BIN="$PWD/target/release/morpheus" \
  cargo test -p morpheus-cli --test perf -- \
  --ignored --nocapture --test-threads=1
```

The benchmark isolates `HOME` and all XDG directories inside its own temp
workspace and disables live model discovery. It talks to a local
OpenAI-compatible SSE provider with a fixed 20 ms delay, so the measured
"first content" includes that delay and Morpheus overhead, not a real network.

## Results

| Metric | Median | p95 | Reference budget | State |
|---|---:|---:|---:|---|
| `status` cold start (first run) | — | — | ≤ 1,000 ms | not reported separately; warmed first |
| `status` warm start | 1 ms | 1 ms | ≤ 1,000 ms | pass |
| First content, cold workspace (mock provider) | 26 ms | — | ≤ 3,000 ms | pass |
| First content, warm (mock provider) | 26 ms | 36 ms | ≤ 1,000 ms | pass |
| Whole one-shot turn (mock provider) | 26 ms | 38 ms | ≤ 2,000 ms | pass |
| Deterministic `learn` (no model) | 1 ms | 2 ms | ≤ 500 ms | pass |
| `learn` with one mock model call | 22 ms | 22 ms | — | reference |
| Peak RSS (one-shot process) | 9,228 KiB | — | ≤ 150,000 KiB | pass |

Environment: `target/release/morpheus`, isolated `HOME`/XDG, local mock
provider, `--model perf-model`, no MCP servers configured. The 20 ms provider
delay is included in first-content and turn-total.

## Measurement note: ambient configuration dominates cold start

The same benchmark first ran with the operator's real `HOME`. The cold first
content was **10,050 ms** and peak RSS was **144,468 KiB**; warm turns were
still 29 ms. Isolating `HOME`/XDG and disabling live model discovery produced
**26 ms** and **9,228 KiB**. The difference was ambient harness/MCP/model
discovery, not the agent loop.

Consequence: a cold-start claim is only meaningful with a named configuration.
A user with several MCP servers can legitimately pay seconds on the first
turn. That cost must be attributed to discovery, not hidden in a generic
"cold start" number. The benchmark now refuses to inherit ambient configs so a
regression in our own code is visible.

## Not yet measured (known gaps)

These require a PTY-driven or live-provider harness and are not claimed here:

- First interactive TUI frame (cold/warm).
- Enter-to-provider-dispatch latency inside the TUI.
- Provider-first-token-to-screen latency on a real network.
- Harness switching and sub-agent creation.
- Session search and conversation loading at 100 / 1,000 / 10,000 sessions.
- Rendering a conversation with thousands of tool calls.
- Token overhead introduced by Morpheus versus the native harness for the same
  task.
- Idle CPU and idle RSS of the TUI (the current RSS number is a one-shot
  process).

The Phase Two monitor and Phase Three session work must add these before those
phases can claim performance parity.

## Hot-path rules

- A regression in a table row is a bug, not a trade-off.
- No optimization lands without a before/after number from this harness.
- Keep provider latency out of Morpheus-overhead claims; the mock's fixed
  delay is the separator.
