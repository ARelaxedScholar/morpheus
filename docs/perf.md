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
| status median | 12 ms |
| status p95 | 13 ms |
| cold first content (first run, cache empty) | 1650 ms |
| first content (warm cache) | 55 ms |
| turn total (warm cache) | 57 ms |
| peak RSS | 144,816 KiB (~141 MiB, cold run) |

Debug binary before the cache for comparison: status 29 ms, first content
892 ms, total 925 ms.

## Finding: MCP startup dominated the turn

`strace -f -e trace=execve` on a dry-run turn showed ~107 `execve` calls: the
engine started every MCP server configured across the user's harnesses before
the provider request. The HTTP request was sent ~0.88 s after process start;
`status` was single-digit milliseconds and the mock provider only accounts for
20 ms.

## Fix: on-disk MCP tool schema cache

`list_tools_cached` now checks `$XDG_CACHE_HOME/morpheus/mcp-tools/<fingerprint>.json`
(6 h TTL) before starting a server. Config changes flip the fingerprint;
`/mcp reload` removes the directory. A warm run therefore builds tool schemas
without spawning anything, and a server starts only when one of its tools is
actually called.

Warm first content dropped **755 ms → 55 ms** and turn total **778 ms → 57 ms**.
The cold first run still pays server startup (1650 ms here) because it
populates the cache; that is the one-time cost per config change.

`peak_rss_kb` is `RUSAGE_CHILDREN.ru_maxrss` across the whole test, so it
reflects the cold run that spawned the servers; a warm run's RSS is not
separately measured yet.

## Cost: `learn` with and without a model

`morpheus learn` is deterministic and makes no network call by default. The
model path is opt-in (`--model`); measured against a local mock that sleeps
20 ms, release binary, median of 7 / 5 runs:

| Path | Median | p95 |
|---|---|---|
| `learn` deterministic | 7 ms | 7 ms |
| `learn --model` (20 ms mock) | 28 ms | 28 ms |

So the in-process overhead is ~8 ms on top of the mock; a real provider's
latency dominates. This is the reason the default stays deterministic: the
memory mechanism must not depend on a round trip.

## Finding: per-turn discovery on a real `$HOME`

A one-shot `run` re-discovers the user's harness trees every process. Measured
with a local mock (no artificial delay), median of 8–15 runs, same workspace
and profile store, only `HOME` changed:

| Command / role | real `$HOME` | empty `$HOME` |
|---|---|---|
| `status` | **2.8 ms** (was 7.7) | 2.6 ms |
| verifier (no skills, no mcp) | **11.3 ms** (was 19.9) | 9.2 ms |
| implementer (skills) | **9.6 ms** (was 17.9) | 7.6 ms |
| free (skills + mcp) | ~17–18 ms (was 21.2 before lazy skills) | 8.3 ms |

Causes fixed:

- `MorpheusEngine::open` built the MCP registry eagerly, so **every** command
  paid the walk of every harness's MCP configs (`status` 7.7 → 2.8 ms). It is
  now a `OnceLock`, built on first `engine.mcp()`.
- The loop attached the skill catalog and the MCP manager to every turn,
  whatever the grant: ~10 ms of scanning ~370 `SKILL.md` files with a real
  home. Skills now load on the first `list_skills`/`load_skill`, and both
  registries attach only when their toolset is granted.
- Failed MCP probes are now persisted on disk for 5 minutes (successes stay at
  6 h). Before: a server whose command is missing was re-spawned on every
  process — 18 failed `execve` per warm turn; now 1.
- The loop rebuilt the "expanded" tool set (freehand off) on every turn even
  when freehand was already off, deep-cloning every MCP schema a second time.
  It now reuses the active set: free role 18.3 → **15.4 ms**.

### Registry snapshot

`McpRegistry::discover` parses ~40 harness config files and five plugin trees
on every MCP-granted process. The parsed registry is now cached under
`$XDG_CACHE_HOME/morpheus/mcp-registry/`, keyed by a fingerprint of:

- `(path, len, mtime)` for every config file discovery can read, including
  `CODEX_HOME` and the XDG config home, plus the workspace's own configs;
- each `<plugin>/mcp_config.json` under `.gemini/{config,extensions,<flavor>}/plugins`.

Nothing else is hashed — unrelated churn in `$HOME` or the workspace does not
invalidate it. A cache hit is valid only when the fingerprint matches, so any
edit, addition, or removal flips it; `/mcp reload` deletes the directory.
`source_path` is stored alongside the registry because `McpServer` skips it in
its own serde (it is discovery metadata, not config).

Measured with the tool cache warm and only the registry cache toggled, median
of runs on the free role:

| | cold registry | warm registry |
|---|---|---|
| free turn | 17.4 ms | **13.7 ms** |
| `mcp list` | 12.1 ms | **2.0 ms** |

Cold/warm outputs are identical (12 servers), and a synthetic home proves
adds, removes, and new plugin directories all invalidate the snapshot.

## Finding: live model discovery is dominated by one slow harness

`morpheus models list` (all harnesses) took **2.1 s** on this machine: `agy`
live discovery alone was 1.84 s and `opencode` 128 ms, while the other
harnesses answered in 2–4 ms.

Live catalogs are now cached on disk in
`$XDG_CACHE_HOME/morpheus/model-catalog/`, keyed by harness + program + args +
the **resolved executable's mtime** (so upgrading a harness invalidates it).
Successes live for 1 h, failed/timed-out probes for 5 min so a broken harness
is not re-spawned on every call.

| | before | after |
|---|---|---|
| `models list` cold (cache empty) | 2.2 s | 2.2 s |
| `models list` warm | 2.2 s | **10–13 ms** |
| `models list --fresh` | — | 6.3 s (forced re-probe) |

`/reload` clears the catalog cache, and `--fresh` forces a re-probe without
leaving the old entries. The cached and live lists were verified identical
(agy 20 models, opencode 462).

The perf harness's `turn_total` includes its mock provider's fixed 20 ms sleep,
so 41 ms there is ~21 ms of work on this machine.

## Cost: automatic memory recall

Every granted turn now scans `profiles/<profile>/cards/` to rank verified cards
by recency × use. Measured on the release binary as the delta of
`morpheus --json cards list` (includes process start; the delta isolates the
scan), 25 runs each:

| Cards | Median | Delta |
|---|---|---|
| 0 | 6.80 ms | — |
| 200 | 10.45 ms | ~3.7 ms (~18 µs/card) |

A warm turn is 57 ms, so recall is under 1% at the sizes seen today (0 cards,
0 recalls) and ~6% with 200 cards. The scan is a plain readdir + read/parse with
no index, daemon, or extra process. If a profile ever grows into the thousands
of cards, the escape hatch is a one-file digest written on promotion; do not
add a second store until the numbers above are the problem.
