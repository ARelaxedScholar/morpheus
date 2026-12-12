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
| First content, cold workspace (mock provider) | 36 ms | — | ≤ 3,000 ms | pass |
| First content, warm (mock provider) | 27 ms | 27 ms | ≤ 1,000 ms | pass |
| Whole one-shot turn (mock provider) | 27 ms | 28 ms | ≤ 2,000 ms | pass |
| Deterministic `learn` (no model) | 1 ms | 2 ms | ≤ 500 ms | pass |
| `learn` with one mock model call | 22 ms | 22 ms | — | reference |
| Peak RSS (one-shot process) | 9,680 KiB | — | ≤ 150,000 KiB | pass |

Environment: `target/release/morpheus`, isolated `HOME`/XDG, local mock
provider, `--model perf-model`, no MCP servers configured. The 20 ms provider
delay is included in first-content and turn-total.

### Model resolution (reasonix, release, isolated HOME)

A one-shot run against an external harness resolves that harness's own model
catalog. With the installed Reasonix 2.61.0, `run --role free --dry-run`
measured:

| Path | Wall clock |
|---|---:|
| Cold (runs `reasonix doctor --json`) | 45 ms |
| Warm (in-process/disk catalog cache) | 4 ms |
| `MORPHEUS_DISABLE_LIVE_MODEL_DISCOVERY=1`, no cache | 7 ms |

So the correctness fix costs one bounded harness-catalog call on a cold
external-harness run (38 ms here) and nothing on the warm path. The TUI does the
same call on a background thread after the first frame; the first interactive
frame remains 21 ms in the PTY budget below.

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
| Provider first token → screen | 388 ms (300 ms injected provider delay) | n/a | pass |
| Morpheus first-token overhead | 88 ms | ≤ 250 ms | pass |
| Child process dispatch (fake harness, median of 5) | 9 ms | ≤ 500 ms | pass |
| `/resume` open over 2,301 sessions | 20 ms | ≤ 500 ms | pass |
| Content search over 2,301 sessions | 20 ms | ≤ 500 ms | pass |
| Resume a 3,000-turn conversation | 62 ms | ≤ 3,000 ms | pass |
| Idle TUI RSS | 11.0 MiB | ≤ 150 MiB | pass |
| Peak child RSS (one-shot) | 17.3 MiB | ≤ 150 MiB | pass |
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

## Ten-thousand-session retrieval and unbounded content search (release)

Measured 2026-12-12 against `target/release/morpheus` after the beta.3 session
retrieval fix. The fixture is one Claude primary conversation behind **10,000
newer Claude sidechains** (`projects/bulk/subagents/*.jsonl`), one ~850 KiB
conversation whose unique markers sit at the opening, middle and end, and one
128 MiB single-record conversation with a marker at its end. All sessions live
under an isolated `HOME`/XDG store.

| Metric | Value | Reference budget | State |
|---|---:|---:|---|
| `sessions inspect` oldest primary by exact id (10,001 candidates) | 20 ms | ≤ 1,000 ms | pass |
| `sessions search` title/excerpt over 10,001 candidates + 128 MiB file | 220 ms | ≤ 3,000 ms | pass |
| `sessions search` over 10,001 candidates without the 128 MiB file | 20 ms | ≤ 500 ms | pass |
| `sessions search` marker in the middle of the 850 KiB file | 20 ms | ≤ 500 ms | pass |
| Peak RSS, inspect / search (incl. 128 MiB file) | 9.2 / 10.5 MiB | ≤ 150 MiB | pass |
| `read` syscalls, search incl. 128 MiB file | 2,237 | — | reference |
| `statx` calls, 10,001-candidate walk | 10,008 | — | reference |
| `openat` calls, search after filtering | 31 | — | reference |
| `getdents64` calls | 11 | — | reference |

The 10,001-candidate walk costs ~20 ms when no huge body must be scanned; the
remaining ~200 ms is a full 128 MiB content scan. The walk issues one `statx`
per candidate but opens only the candidate bodies that survive child/harness
filtering and metadata misses (3 bodies here), so a store full of sidechains
does not turn into thousands of file opens. Peak RSS stays within ~10.5 MiB
while streaming the 128 MiB file: search uses fixed 64 KiB chunks with needle
overlap, and excerpt scanning reads at most 256 KiB of trailing records through
one ring buffer.

The excerpt marker in the final user turn of the 850 KiB file is retained, and
the 128 MiB body marker is found by the uncapped streaming search (the excerpt
itself stays intentionally bounded). Search reports `complete`, `scanned`,
`read_errors` and `stop_reason` so a limited or unreadable walk never claims a
complete answer. Full discovery over the operator's real 4,815-session store
takes 0.81 s release / 5.4 s debug with ~34 MiB peak RSS.

## Still unmeasured

- Live provider latency (network) and live harness token accounting. The mock
  subtracts its injected delay, so this is Morpheus overhead only.
- Idle CPU under long soak (hours).
- Rendering a conversation with thousands of *tool calls* (3,000 plain turns
  are covered).
- Token overhead for every role/harness combination; the table records the
  free/built-in role only.

## Hot-path rules

- A regression in a table row is a bug, not a trade-off.
- No optimization lands without a before/after number from this harness.
- Keep provider latency out of Morpheus-overhead claims; the mock's fixed
  delay is the separator.
- `MORPHEUS_PERF_BUDGETS=1` turns both performance tests into CI assertions;
  a budget failure is a regression, not a trade-off.
