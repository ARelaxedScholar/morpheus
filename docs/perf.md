# Lightspeed measurements

The harness is ignored by default so CI stays deterministic:

```bash
cargo test -p morpheus-cli --test perf -- --ignored --nocapture --test-threads=1
```

Use a release binary for meaningful numbers (the test binary itself is debug):

```bash
cargo build --release -p morpheus-cli
MORPHEUS_PERF_BIN="$PWD/target/release/morpheus" \
  cargo test -p morpheus-cli --test perf -- --ignored --nocapture --test-threads=1
```

Set `MORPHEUS_PERF_BUDGETS=1` to enforce the reference budgets (currently
`status < 1s`, `first content < 3s`, `turn < 5s`, `peak RSS < 150 MiB`).

## What is measured

- `status_*`: cold process start → `morpheus --json status` completion, median /
  p95 / max over 7 runs in a fresh profile store.
- `first_content_*`: process start → first `bench-ok` byte from a local
  OpenAI-compatible SSE mock (the mock adds a fixed 20 ms delay).
- `turn_total_*`: process start → turn exit.
- `peak_rss_kb`: `getrusage(RUSAGE_CHILDREN).ru_maxrss` after the runs (Linux,
  KiB). This is the max across all children, so it reflects the heaviest run.

## Reference (2026-12-10, release)

| Metric | Value |
|---|---|
| status median | 8 ms |
| status p95 | 8 ms |
| first content | 769 ms |
| turn total | 798 ms |
| peak RSS | 148,568 KiB (~145 MiB) |

Debug binary for comparison: status 29 ms, first content 892 ms, total 925 ms.

## Finding: MCP startup dominates the turn

`strace -f -e trace=execve` on a dry-run turn shows ~107 `execve` calls: the
engine starts every MCP server configured across the user's harnesses before the
provider request is made. The actual HTTP request is sent ~0.88 s after process
start; `status` is single-digit milliseconds. The mock provider only accounts
for 20 ms.

That is the current lightspeed ceiling for a one-shot turn on a machine with
several MCP servers. The next optimization is **lazy / disk-cached MCP tool
schemas**: discover tool names from a cache, start a server only when a tool is
actually called, and invalidate on config change or `/mcp reload`. Measuring
that change against this harness is the acceptance test.
