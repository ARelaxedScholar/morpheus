# Performance baseline

## Binary size, CLI boot, PTY metrics, and TCB measurements on 2027-01-01 (`0.2.0-beta.8`)

Measured on the Linux x86-64 release build (`target/release/morpheus`, `opt-level = 3`, `lto = "thin"`, `strip = "symbols"`, version `0.2.0-beta.8`; interactive PTY metrics report the 3-run median):

| Metric | Measured | Notes |
|---|---:|---|
| Stripped release binary (`target/release/morpheus`) | **25.7 MiB** (26,922,064 bytes) | `strip = "symbols"` release artifact |
| Gzipped release tarball (`morpheus-<target>.tar.gz`) | **10.8 MiB** (11,306,185 bytes) | `tar -czf` of the stripped binary |
| CLI boot (`morpheus --version`, 50 runs after 5 warmups) | **1.8 ms** median | min 1.5 ms, p95 2.2 ms |
| First interactive TUI frame (`perf_release`, 3-run median) | **10 ms** | runs `[15, 10, 8]` ms, budget `< 1,500 ms` |
| Idle RSS (`perf_release`, 3-run median, `0` idle child processes) | **16.1 MiB** (16,444 KiB) | runs `[16220, 16444, 16632]` KiB, budget `< 150 MiB` |
| Mid-thread `/swap` to sealed handoff (`perf_release`, 3-run median) | **1 ms** | runs `[1, 1, 2]` ms, SHA-256 handoff packet |
| Search 10,001 sessions (`perf_release`, 3-run median) | **34 ms** | runs `[34, 34, 38]` ms, budget `< 500 ms` |
| Verified policy core (`morpheus-core/src/*.rs`) | **4,793 LOC** | Verus + Edelweiss checked (0 `assume`, 0 `admit`, 0 `unsafe`) |
| Unverified imperative shell (`morpheus-runtime/src` + `morpheus-cli/src`) | **258,786 LOC** (~259k LOC) | 146,210 LOC runtime + 112,576 LOC CLI (outside formal proof) |

## Binary size, CLI boot, PTY metrics, and TCB measurements on 2026-12-27 (`0.2.0-beta.7`)

Measured on the Linux x86-64 release build (`target/release/morpheus`, `opt-level = 3`, `lto = "thin"`, `strip = "symbols"`, version `0.2.0-beta.7`; interactive PTY metrics report the 3-run median):

| Metric | Measured | Notes |
|---|---:|---|
| Stripped release binary (`target/release/morpheus`) | **22.5 MiB** (23,628,752 bytes) | `strip = "symbols"` release artifact |
| Gzipped release tarball (`morpheus-<target>.tar.gz`) | **9.5 MiB** (9,944,434 bytes) | `tar -czf` of the stripped binary |
| CLI boot (`morpheus --version`, 50 runs after 5 warmups) | **1.7 ms** median | min 1.4 ms, p95 2.3 ms |
| First interactive TUI frame (`perf_release`, 3-run median) | **7 ms** | runs `[11, 7, 7]` ms, budget `< 1,500 ms` |
| Idle RSS (`perf_release`, 3-run median, `0` idle child processes) | **11.4 MiB** (11,632 KiB) | runs `[10952, 11632, 11744]` KiB, budget `< 150 MiB` |
| Mid-thread `/swap` to sealed handoff (`perf_release`, 3-run median) | **2 ms** | runs `[2, 2, 1]` ms, SHA-256 handoff packet |
| Search 10,001 sessions (`perf_release`, 3-run median) | **33 ms** | runs `[33, 31, 36]` ms, budget `< 500 ms` |
| Verified policy core (`morpheus-core/src/*.rs`) | **3,493 LOC** | Verus + Edelweiss checked (0 `assume`, 0 `admit`, 0 `unsafe`) |
| Unverified imperative shell (`morpheus-runtime/src` + `morpheus-cli/src`) | **222,381 LOC** (~222k LOC) | 123,503 LOC runtime + 98,878 LOC CLI (outside formal proof) |

## Binary size, CLI boot, PTY metrics, and TCB measurements on 2026-12-27 (`0.2.0-beta.6`)

Measured on the Linux x86-64 release build (`target/release/morpheus`, `opt-level = 3`, `lto = "thin"`, `strip = "symbols"`, version `0.2.0-beta.6`; interactive PTY metrics report the 3-run median):

| Metric | Measured | Notes |
|---|---:|---|
| Stripped release binary (`target/release/morpheus`) | **22.5 MiB** (23,618,256 bytes) | `strip = "symbols"` release artifact |
| Gzipped release tarball (`morpheus-<target>.tar.gz`) | **9.5 MiB** (9,943,345 bytes) | `tar -czf` of the stripped binary |
| CLI boot (`morpheus --version`, 50 runs after 5 warmups) | **1.6 ms** median | min 1.3 ms, p95 2.4 ms |
| First interactive TUI frame (`perf_release`, 3-run median) | **7 ms** | runs `[10, 6, 7]` ms, budget `< 1,500 ms` |
| Idle RSS (`perf_release`, 3-run median, `0` idle child processes) | **14.8 MiB** (15,180 KiB) | runs `[15172, 15180, 15216]` KiB, budget `< 150 MiB` |
| Mid-thread `/swap` to sealed handoff (`perf_release`, 3-run median) | **1 ms** | runs `[1, 2, 1]` ms, SHA-256 handoff packet |
| Search 10,001 sessions (`perf_release`, 3-run median) | **35 ms** | runs `[35, 32, 42]` ms, budget `< 500 ms` |
| Verified policy core (`morpheus-core/src/*.rs`) | **3,493 LOC** | Verus + Edelweiss checked (0 `assume`, 0 `admit`, 0 `unsafe`) |
| Unverified imperative shell (`morpheus-runtime/src` + `morpheus-cli/src`) | **222,133 LOC** (~222k LOC) | 123,350 LOC runtime + 98,783 LOC CLI (outside formal proof) |

## Binary size, CLI boot, PTY metrics, and TCB measurements on 2026-12-26

Measured on the Linux x86-64 release build (`target/release/morpheus`, `opt-level = 3`, `lto = "thin"`, `strip = "symbols"`, version `0.2.0-beta.5`):

| Metric | Measured | Notes |
|---|---:|---|
| Stripped release binary (`target/release/morpheus`) | **22.5 MiB** (23,618,384 bytes) | `strip = "symbols"` release artifact |
| Gzipped release tarball (`morpheus-<target>.tar.gz`) | **9.4 MiB** (9,877,990 bytes) | `tar -czf` of the stripped binary |
| CLI boot (`morpheus --version`, 50 runs after 5 warmups) | **2.3 ms** median | min 1.7 ms, p95 2.8 ms |
| First interactive TUI frame (`perf_release`) | **14 ms** | budget `< 1,500 ms` |
| Idle RSS (`perf_release`, `0` idle child processes) | **15.0 MiB** (15,360 KiB) | budget `< 150 MiB` |
| Mid-thread `/swap` to sealed handoff (`perf_release`) | **2 ms** | SHA-256 handoff packet |
| Search 10,001 sessions (`perf_release`) | **47 ms** | budget `< 500 ms` |
| Verified policy core (`morpheus-core/src/*.rs`) | **3,493 LOC** | Verus + Edelweiss checked (0 `assume`, 0 `admit`, 0 `unsafe`) |
| Unverified imperative shell (`morpheus-runtime/src` + `morpheus-cli/src`) | **222,009 LOC** (~222k LOC) | 123,350 LOC runtime + 98,659 LOC CLI (outside formal proof) |

## Binary size, CLI boot, and TCB measurements on 2026-12-19

Measured on the Linux x86-64 release build (`target/release/morpheus`, `opt-level = 3`, `lto = "thin"`, `strip = "symbols"`, version `0.2.0-beta.4`):

| Metric | Measured | Notes |
|---|---:|---|
| Stripped release binary (`target/release/morpheus`) | **17.0 MiB** (17,816,528 bytes) | `readelf -S` confirms no `.symtab` or debug sections |
| Gzipped release tarball (`morpheus-<target>.tar.gz`) | **7.3 MiB** (7,698,605 bytes) | `tar -czf` of the stripped binary |
| CLI boot (`morpheus --version`, 50 runs after 5 warmups) | **2.7 ms** median | min 2.4 ms, p95 3.2 ms |
| Verified policy core (`morpheus-core/src/*.rs`) | **1,615 LOC** | Verus + Edelweiss checked (0 `assume`, 0 `admit`, 0 `unsafe`) |
| Unverified imperative shell (`morpheus-runtime/src` + `morpheus-cli/src`) | **147,979 LOC** (~148k LOC) | 80,325 LOC runtime + 67,654 LOC CLI (outside formal proof) |

## Release measurements on 2026-12-13

The baseline is the incoming working tree on `82d4127`, including the
uncommitted session and plan work. Both builds used the same Linux x86-64
host and the same benchmark code. The host had competing CPU load. Timing
and RSS vary with scheduling and cache state. All providers here are local
fixtures. The reports identify the binary used for each PTY run.

### Reproduction

```sh
cargo build --locked --release -p morpheus-cli
MORPHEUS_PERF_BIN="$PWD/target/release/morpheus" MORPHEUS_PERF_BUDGETS=1 \
  cargo test --locked -p morpheus-cli --test perf --test perf_release -- \
  --ignored --nocapture --test-threads=1
cargo test --locked --release -p morpheus-runtime --lib builtin_hot_path_report -- \
  --ignored --nocapture --test-threads=1
```

The CLI fixtures isolate HOME and XDG and disable live model discovery.
A cold launch uses a fresh profile. It does not flush the OS page cache.
The PTY responds to the terminal capabilities probe and wakes waiters on
output. It checks clean exits. Git checkpoints run in a small temporary
repository and the test verifies the contents of an untracked file in the
checkpoint. Model dispatch requires an HTTP request containing messages.
The provider marks the first SSE text write after a 300 ms delay. This
separates submit time from the time to show the provider's first token.

### Built-in tools and request preparation

Five paired runs in alternating order. Each cell shows the median of the
five reported percentiles in **microseconds**. Each run uses 10 warmups
and 201 timed samples per case. The implementer fixture builds a first
request and digest without network traffic. The read fixture checks every
result against the same warm nine-byte UTF-8 file.

| Work | Before p50 | After p50 | Before p95 | After p95 | Before p99 | After p99 |
|---|---:|---:|---:|---:|---:|---:|
| Prepare and hash request | 251.8 | 181.4 | 3,456.0 | 3,258.3 | 9,437.6 | 3,865.9 |
| 1 read | 20.0 | 17.9 | 22.7 | 19.4 | 61.0 | 46.9 |
| 2 reads | 2,376.4 | 50.1 | 5,039.2 | 71.3 | 6,681.7 | 3,138.6 |
| 4 reads | 3,004.9 | 102.7 | 5,267.7 | 137.1 | 8,207.4 | 4,185.8 |
| 8 reads | 3,751.3 | 212.9 | 12,185.1 | 3,404.8 | 18,355.3 | 6,410.2 |
| 9 reads | 4,860.3 | 233.1 | 12,186.3 | 3,448.5 | 21,667.1 | 6,439.8 |

The turn thread handles a chunk of up to eight plain reads when all files
are regular, granted, at most 8 KiB each and have no custom output filter.
A lone tail call stays on that thread too. Other multi-call read-only
chunks retain scoped workers. Every read still validates the path and grant.
The fixture does not establish the crossover for cold storage, large files
or network mounts. Timings include scheduler delays, especially at p99.

The free-role `hello world` dry run produced identical request bodies and
SHA-256 digests across builds for both freehand settings. With freehand off,
the tool list contained 9 tools and 4,932 bytes. With freehand on, it
contained 2 tools and 997 bytes. The reported input prefix was 1,767 tokens
in both modes.

### One-shot commands

The local one-shot provider adds 20 ms. Warm measurements include that
delay. The table reports the median across 21 paired benchmark runs in
milliseconds except where noted.

| Metric | Before | After | Budget |
|---|---:|---:|---:|
| First status | 14 | 15 | < 1,000 |
| Warm status, p50 / p95 | 13 / 16 | 14 / 17 | < 1,000 p50 |
| First content on a cold turn | 43 | 48 | < 3,000 |
| Warm first content, p50 / p95 | 42 / 46 | 42 / 49 | < 1,000 p50 |
| Whole turn, p50 / p95 | 44 / 46 | 46 / 51 | < 2,000 p50 |
| Deterministic learn, p50 / p95 | 15 / 17 | 14 / 17 | < 500 p50 |
| Learn with a model call, p50 / p95 | 37 / 39 | 36 / 40 | — |
| Peak child RSS (KiB) | 7,296 | 7,244 | < 150,000 |

Each run samples warm status seven times and warm turns three times. The
reported p95 for those small series is their maximum.

The 5 ms increase in cold first content warranted a second check. In a
separate series of 101 alternating pairs, each launch used a fresh profile,
one status command and a single free-role turn. A local HTTP server again
waited 20 ms. Timing ran from process launch to the first `bench-ok` bytes
on stdout. Median latency was 44.91 ms before and 45.01 ms after, with
p95 of 53.31 and 52.14 ms and p99 of 61.30 and 56.85 ms. The median
within-pair change was +0.02 ms. The 5 ms shift did not repeat.

### Interactive results

The table gives the median of seven paired PTY runs in milliseconds.
The search timer starts when typing begins and includes any remaining background
indexing. The 2,300 seeded tabs comprise 2,000 primaries and 300 children.
The picker query matches a title. The separate CLI test below searches
for an assistant reply.

| Metric | Before | After | Budget |
|---|---:|---:|---:|
| First interactive frame | 29 | 27 | < 1,500 |
| Typed text visible | 4 | 4 | < 250 |
| Enter to model request | 150 | 152 | < 1,000 |
| First SSE text to screen | 12 | 13 | < 250 |
| Enter to screen, including delay | 466 | 461 | — |
| External Pi fixture, median of five | 60 | 59 | < 500 |
| Dispatch tool write to built-in worker request | 20 | 17 | — |
| Enter on `/swap pi` to sealed handoff | 21 | 13 | — |
| Picker opens | 7 | 8 | < 500 |
| Picker finds `PERF-TOPIC-0042` | 401 | 286 | < 500 |
| Replay 3,000 messages | 233 | 206 | < 3,000 |
| Replay 1,000 tool calls | 259 | 158 | < 3,000 |
| CLI finds a primary behind 10,000 sidechains | 214 | 169 | < 1,000 |
| Idle CPU over 1.5 s (% of one core) | 5.33 | 5.33 | — |
| Idle RSS (KiB) | 8,392 | 8,280 | < 150,000 |
| Peak child RSS through the first pane exit (KiB) | 7,992 | 7,908 | — |
| Idle child processes | 0 | 0 | 0 |

Picker search times ranged from 311 to 919 ms before and 214 to 504 ms
after. Two baseline runs and one revised run exceeded the 500 ms budget.
The separate run with budget assertions enabled passed at 349 ms.
Investigate the remaining variability under CPU and filesystem load.

The worker test checks that the supervisor received the worker reply, then
verifies the source, destination and sealed packet in the terminal. It stops
before sending a prompt to the destination. The idle sample includes the
animated welcome screen. RSS samples use Linux /proc and getrusage.

The primary-only CLI search places one unique marker in the assistant
response of a Claude-format conversation. The test verifies a complete scan
and the exact matching ID. A single run on the revised build recorded
18 ms for 100 conversations, 136 ms for 1,000 and 573 ms for 10,000.

## Historical measurements from 2026-12-12

The historical numbers below use an older driver in a Linux container.
The old terminal driver polled every 20 ms. It could count a connection
prewarm as dispatch and measured first-token overhead by subtracting a
nominal delay. Use the 2026-12-13 protocol for new comparisons.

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
same call on a background thread after the first frame; the historical PTY measurement was 21 ms.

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

- Live network latency and provider-reported token usage across all roles and harnesses.
- Idle CPU and memory growth over a multi-hour soak.
- Read batches across cold or remote storage and the crossover at different file sizes.
- Harness switching with long histories and a live destination model.

## Hot-path rules

- Investigate regressions against the same fixture and configuration.
- Record before and after measurements for performance changes.
- Time provider latency separately from terminal and runtime overhead.
- Set `MORPHEUS_PERF_BUDGETS=1` to enforce CLI and PTY budgets. The
  built-in percentile report, primary body scan, worker and switch timings
  are descriptive. Their correctness assertions run whenever invoked.
