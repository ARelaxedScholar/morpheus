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

## Interactive, dispatch, search and footprint (release)

Measured 2026-12-12 with `tests/perf_release.rs` against
`target/release/morpheus`, through a real PTY and a real local provider:

```sh
cargo build --release
MORPHEUS_PERF_BIN="$PWD/target/release/morpheus" \
  cargo test -p morpheus-cli --test perf_release -- \
  --ignored --nocapture --test-threads=1
```

| Metric | Value | Reference budget | State |
|---|---:|---:|---|
| First interactive frame | 21 ms | ≤ 1,500 ms | pass |
| First keystroke echo | 20 ms | ≤ 250 ms | pass |
| Enter → provider dispatch | 0 ms (local) | ≤ 1,000 ms | pass |
| Provider first token → screen | 366 ms (300 ms injected provider delay) | n/a | pass |
| Morpheus first-token overhead | 66 ms | ≤ 250 ms | pass |
| Child process dispatch (fake harness, median of 5) | 8 ms | ≤ 500 ms | pass |
| `/resume` open over 2,301 sessions | 20 ms | ≤ 500 ms | pass |
| Content search over 2,301 sessions | 20 ms | ≤ 500 ms | pass |
| Resume a 3,000-turn conversation | 41 ms | ≤ 3,000 ms | pass |
| Idle TUI RSS | 10.8 MiB | ≤ 150 MiB | pass |
| Peak child RSS (one-shot) | 16.9 MiB | ≤ 150 MiB | pass |
| Idle child processes | 0 | 0 | pass |
| Prompt prefix (free role, "hello world") | 1,767 tokens | — | reference |
| Tool schema bytes / count | 4,932 B / 9 tools | — | reference |

Seeding the 2,300-session fixture takes 77 ms; discovery itself is bounded
head/tail reads (the runtime unit test reports 2,301 sessions in ~60 ms).

**Measurement note.** The PTY harness answers crossterm's primary-device-
attributes probe. Without that reply crossterm waits its full 2,000 ms timeout
before the first frame, so a naive PTY measurement reports a fake 2 s startup
regression. The harness now behaves like a terminal; the number above is the
render time, not the probe timeout.

## Still unmeasured

- Live provider latency (network) and live harness token accounting. The mock
  subtracts its injected delay, so this is Morpheus overhead only.
- Idle CPU under long soak (hours).
- Rendering a conversation with thousands of *tool calls* (3,000 plain turns
  are covered).
- Ten thousand sessions (2,300 are covered; the cost per session is bounded
  and linear by construction, but not yet measured at 10k).
- Token overhead for every role/harness combination; the table records the
  free/built-in role only.

## Hot-path rules

- A regression in a table row is a bug, not a trade-off.
- No optimization lands without a before/after number from this harness.
- Keep provider latency out of Morpheus-overhead claims; the mock's fixed
  delay is the separator.
- `MORPHEUS_PERF_BUDGETS=1` turns both performance tests into CI assertions;
  a budget failure is a regression, not a trade-off.
