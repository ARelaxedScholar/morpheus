# Engineering assurance

Morpheus has repeatedly shipped features that exist in code, compile, and pass
unit tests but fail in use: a plan that never parses, a worker whose output
never reaches the monitor, a monitor that spins forever after Ctrl+C, a
cancelled tool whose child keeps running. This document describes the
permanent infrastructure that makes that class of failure detectable before a
release, and the evidence each layer produces.

The rule behind every layer: **a test is only evidence when it drives the
production path.** A state-struct assertion, a compilation, or a green unit
suite is not evidence that an operator can do the thing.

## 1. Audit of the pre-existing infrastructure

| Target | What it actually exercises | Gap it left |
|---|---|---|
| `morpheus-cli/tests/cli.rs` (72 tests) | The compiled binary: gating, refusals, ledger, fake harness CLIs, plan protocol, reviewer barricade | Never launched the TUI. Workflows were CLI-only. |
| `morpheus-cli/src/tui/tests.rs` (79 tests) | Pure TUI state functions: layout math, pickers, plan pane, agent-pane state transitions | No renderer, no input parser, no worker plumbing, no terminal. |
| `morpheus-runtime/tests/*` (16 tests) | Engine, built-in loop, adapters with `ScriptedProvider` | Provider was scripted in-process, never HTTP; no UI. |
| `morpheus-cli/tests/perf.rs` (1 ignored) | One-shot release process, `status`, `learn` | No startup frame, rendering, dispatch, search, process count, or interactive footprint. |
| source unit tests | Parser/normalizer edge cases | Could not catch a producer and consumer disagreeing across a process/socket/PTY boundary. |

Concrete failures this audit predicted and the new tests then found:

- A partial streamed plan fence suppressed the authoritative final plan
  (`TRN-001`), because the normalizer was only tested with complete inputs.
- Ctrl+C ended the turn but left a running `bash` child and a perpetual
  "1 running" monitor (`CAN-001`), because cancellation was tested at the loop
  boundary, never while a tool was blocked.
- Session discovery had no fixture large enough to prove children do not
  swamp the default listing; now 2,300 sessions are exercised in 60–80 ms.

## 2. Layers

### L1 — Deterministic unit and integration tests

Existing tests remain. New invariants were added where a pure function owns the
decision: truncated-stream replacement (`theme::tests`), tool cancellation
(`tools::tests`), and 2,301-session discovery (`sessions::tests`).

### L2 — Compiled-binary black-box tests

`morpheus-cli/tests/{orchestration_transport,harness_switch,reviewer_barricade,recovery}.rs`
spawn the real binary with an isolated `HOME`/XDG store and fake harness
executables on `PATH`. They assert the child process boundary, the ledger
chain, plan execution counts, barricade refusals, and SIGKILL→resume.

### L3 — PTY-driven terminal acceptance

`tests/support/pty.rs` launches the compiled binary on a POSIX PTY with a real
window size, raw mode, alternate screen, and the real Ratatui renderer.
`tests/support/screen.rs` reconstructs the visible screen from the emitted VT
stream (cursor addressing, erases, wrapping, scrolling, OSC strings, SGR
ignored). Tests assert on what an operator would see.

The harness answers crossterm's primary-device-attributes probe the way a real
terminal does; without that reply crossterm waits two seconds before every
first frame, which would turn a harness artifact into a fake startup
regression.

Tests: `startup.rs`, `conversation.rs`, `sub_agent_monitor.rs`,
`tui_plan.rs`, `cancel_cleanup.rs`, `session_discovery.rs`, `perf_release.rs`.

### L4 — Realistic protocol fixtures

`morpheus-cli/tests/fixtures/claude/*.jsonl` are real `stream-json` records:
progress message, streamed deltas, and terminal `result` envelopes, including
valid, duplicated, partially streamed, truncated-only, malformed and
synthesis-only replies. `tests/support/provider.rs` is a real OpenAI-compatible
SSE server over TCP: tests can program text deltas, tool calls, usage, delays,
malformed chunks and aborted streams, and inspect the exact request bodies the
production client sent.

`tests/support/harness.rs` turns fixtures into executable fake harnesses and
records argv, so switching, dispatch and repair are exercised through the
production adapters.

### L5 — Diagnostics

`morpheus doctor` provides cheap, structured checks (`--json`) and an opt-in
`--deep` pass. It reports workspace writability, trust, profile parsing, ledger
tail, session store, team roster, keybindings, MCP config, harness presence,
provider key availability and the frozen-core lockfile. `--deep` additionally
runs bounded `--version` probes, provider TCP reachability, full ledger-chain
verification and a full session discovery. It never makes a model call. Every
check has a stable id; exit code 1 only on a failed check.

### L6 — Release performance

`tests/perf.rs` (one-shot) and `tests/perf_release.rs` (interactive) publish
JSON measurements for startup, input echo, dispatch, first-token-to-screen,
session search, large-conversation replay, token/tool prefix overhead, idle
RSS, peak RSS and idle child-process count. `MORPHEUS_PERF_BUDGETS=1` turns the
reference budgets into assertions.

### L7 — Machine-readable registry

`docs/acceptance.json` records every capability, its state
(`verified_fixture`, `verified_live`, …), the exact tests that establish it,
and its limitations. `tests/registry.rs` resolves every `file::test` reference
against the repository and fails if a claim points at a deleted/renamed test or
if an acceptance test file is not recorded. A claim cannot silently rot.

## 3. Scenario → evidence map

The authoritative map is `docs/acceptance.json`. Summary:

| Requirement | Test |
|---|---|
| Startup and responsiveness | `startup::the_pane_reaches_an_interactive_frame...` |
| Model and harness switching | `harness_switch::switching_harness_and_model...`, `tui_switch::the_model_picker...` |
| Conversation persistence | `conversation::a_conversation_survives_exit...` |
| Conversation content search | `conversation::...`, `session_discovery::...` |
| Parent–child separation | `session_discovery::...` + `sessions::tests::thousands...` |
| Plan generation | `tui_plan::...`, `orchestration_transport::a_valid_plan...` |
| Validation and repair | `orchestration_transport::a_malformed_plan...`, `::a_truncated_only...`, `::a_partial_stream...` |
| Subprocess delegation | `tui_plan::...` (parent pid, separate ledger tab) |
| Live sub-agent events | `sub_agent_monitor::live_worker_events...` |
| Monitor rendering | `sub_agent_monitor::...`, `cancel_cleanup::...` |
| Mid-execution steering | `sub_agent_monitor::...` |
| Cancellation and cleanup | `cancel_cleanup::...` + `tools::tests::cancelling...` |
| Reviewer artifact validation | `reviewer_barricade::a_prose_reviewer...` |
| Interrupted recovery | `recovery::a_sigkilled_plan_resumes...` |
| Diagnostics | `doctor::...` |
| Release performance | `perf::lightspeed_report`, `perf_release::release_metrics` |

## 4. Failure-detection evidence

Tests were shown to fail before the corresponding fix and pass after it:

- `TRN-001` (partial stream hides the complete final plan): with
  `morpheus-cli/src/theme.rs` reverted, `orchestration_transport::
  a_partial_stream_followed_by_the_complete_final_answer_executes` fails; with
  the replacement rule it passes.
- `CAN-001` (cancelled turn leaves a running tool and a spinning tab):
  `cancel_cleanup::ctrl_c_stops_the_running_tool_and_leaves_no_orphans`
  failed with a live `python3` child and "1 running"; after propagating the
  turn's cancel flag into the tool executor it passes. The unit tests
  `tools::tests::cancelling_a_turn_kills_a_running_bash_child_promptly` and
  `::cancelling_a_turn_kills_a_delegated_subprocess_promptly` isolate the same
  behavior without the UI.
- `MON-001` (monitor liveness): the acceptance test asserts
  `WORKER-STREAM-ALPHA/BETA` and the running `bash` pill are on screen while
  the provider has seen at most the first two model calls and the final answer
  is absent. Disabling `DispatchEvent::Text` forwarding in `MonitorSink`
  makes that assertion fail; the final-output-only check would still pass,
  which is exactly why the test does not rely on final output.

## 5. Honesty boundaries

- A test that drives a fake harness is reported as `verified_fixture`, never
  `verified_live`. Live vendor runs remain required for `verified_live`.
- The PTY tests exercise the real renderer and input parser, but the terminal
  is a VT model, not every physical terminal.
- The mock provider measures Morpheus overhead with the injected delay
  subtracted; it is not a claim about a vendor's network.
- `morpheus doctor --deep` never makes a model call; it opens no request body.

## 6. Running it

```sh
# Fast, deterministic; includes the PTY acceptance suite.
cargo test --workspace

# Diagnostics for a real workspace.
morpheus doctor
morpheus doctor --deep
morpheus --json doctor

# Release measurements.
cargo build --release
MORPHEUS_PERF_BIN="$PWD/target/release/morpheus" \
  cargo test -p morpheus-cli --test perf_release -- --ignored --nocapture --test-threads=1

# Release budgets (CI).
MORPHEUS_PERF_BIN="$PWD/target/release/morpheus" MORPHEUS_PERF_BUDGETS=1 \
  cargo test -p morpheus-cli --test perf --test perf_release -- \
  --ignored --test-threads=1
```
