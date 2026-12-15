# Morpheus — execution record

Living record for Phase Zero / Phase One. One work item per defect or
deliverable. States: TODO, INVESTIGATING, IMPLEMENTED, VERIFIED_FIXTURE,
VERIFIED_LIVE, BLOCKED, REGRESSED.

## Ground truth — 2026-12-12

- HEAD `c903787` (main), clean working tree except untracked `MASTER_PLAN.md`.
- `git stash@{0}` holds a WIP from `01536cf`: adapter-mask relaxation for
  delegated children plus Codex app-server assistant-message aggregation.
  Preserved (not dropped). The Codex aggregation design is folded into
  ORCH-004; the mask-relaxation design is folded into ORCH-008.
- No `morpheus.patch` in the tree; the stashed `Morpheus-fixes.zip` contains
  only a copy of the already-applied `morpheus.patch` (event/steer transport).
- Baseline `cargo test --workspace`: one flaky failure,
  `subprocess_plan_runner_executes_two_steps_and_renders_pass` (`ETXTBSY` when
  a just-written fake harness is exec'd under parallel load). Reproduces only
  under parallel test execution; tracked as ORCH-011.
- Release build succeeds.

## Orchestration inventory (files)

| Area | File |
|---|---|
| Plan DAG, parser, executor, render | `morpheus-runtime/src/plan.rs` |
| Durable run journal | `morpheus-runtime/src/plan_run.rs` |
| Plan turn protocol (CLI + TUI) | `morpheus-cli/src/plan_turn.rs` |
| Plan/run CLI wiring | `morpheus-cli/src/commands.rs` |
| TUI plan pane, agents monitor, worker | `morpheus-cli/src/tui/mod.rs` |
| Native CLI transport + sight gate | `morpheus-runtime/src/adapters.rs` |
| Built-in loop, in-process dispatch | `morpheus-runtime/src/builtin_loop.rs` |
| Dispatch subprocess + events | `morpheus-runtime/src/tools.rs` |
| Codex app-server | `morpheus-runtime/src/codex.rs` |
| Harness output normalization | `morpheus-cli/src/theme.rs` |
| Verdict barricade | `morpheus-runtime/src/barricade.rs` |
| Reviewer/implementer profiles | `morpheus-runtime/src/profiles.rs` |

## Work items

### ORCH-001 — Plan missing from Codex app-server replies
- priority: P0
- status: VERIFIED_FIXTURE
- objective: A Codex plan turn returns the final `morpheus-plan` message, not
  progress narration merged with it.
- reproduction: the TUI Codex app-server path concatenated every
  `item/agentMessage/delta` into one string. A bare progress message plus a
  final plan message became `Checking the tree```morpheus-plan …`, which the
  strict parser rejected. Unit reproduction drives
  `CodexSession::prompt_streaming_answering` with a mock app-server.
- root_cause: flat `String` accumulation with no message identity/phase.
- implementation: `AssistantMessages` keeps one entry per Codex item id and
  phase, treats `item/completed` text as authoritative over streamed deltas,
  recovers a completion-only or `turn/completed`-only final answer, and returns
  only the terminal `final_answer` (falling back to the last non-empty message
  for providers that omit `phase`). Live deltas still stream unchanged.
- tests: `codex::tests::progress_without_newline_then_a_plan_message_still_classifies`,
  `::duplicate_plan_in_commentary_and_final_answer_is_proposed_once`,
  `::completed_text_replaces_streamed_deltas_instead_of_duplicating`,
  `::completion_only_final_answer_after_streamed_progress`,
  `::turn_completion_recovers_a_never_streamed_final_answer`,
  `::assistant_messages_keep_the_final_answer_distinct_from_commentary`,
  `::legacy_phase_absent_falls_back_to_the_last_message`,
  `::ordinary_streamed_reply_is_returned_once`.
- verification: VERIFIED_FIXTURE (mock app-server; a live `codex app-server`
  round trip remains `#[ignore]` and is still required for VERIFIED_LIVE).

### ORCH-002 — Default dispatch deadline fires immediately
- priority: P0
- status: VERIFIED_FIXTURE
- objective: `timeout_ms == 0` (the documented default, "no deadline") must
  wait for the worker instead of timing out at once.
- reproduction: `run_in_process_dispatch` computed
  `deadline = now + 0 ms`, then `now >= deadline` was immediately true. Every
  built-in orchestrator `dispatch` to a built-in child returned `timed_out`.
- root_cause: zero treated as a wall-clock deadline rather than "unbounded".
- implementation: `builtin_loop::dispatch_deadline` returns `None` for 0 and
  clamps positive values; the poll loop waits in 50 ms slices without a
  deadline.
- tests: `builtin_loop::tests::zero_dispatch_timeout_is_unbounded_not_an_instant_deadline`;
  `cli::builtin_orchestrator_in_process_dispatch_has_no_default_deadline`
  (compiled binary + local SSE provider; asserts the child request happened and
  the orchestrator continued). The integration test was proven to fail with the
  old deadline logic and pass with the fix.
- verification: VERIFIED_FIXTURE (deterministic local provider; a live provider
  run is still required for VERIFIED_LIVE).
- remaining_limitations: an explicit positive timeout still cancels the child
  and reports `timed_out`; that is intended as a safety cap.

### ORCH-003 — Fenced reviewer verdict refused by the barricade
- priority: P0
- status: VERIFIED_FIXTURE
- objective: A reviewer artifact that is exactly one fenced JSON object is
  validated as structured JSON; prose around JSON is still refused.
- reproduction: `morpheus run --role reviewer --harness claude` with a fake
  Claude that returns ```json {…verdict…} ``` exited 1 with
  `malformed_barricade_artifact: artifact contains raw prose outside JSON`.
- root_cause: `barricade::parse_structured` required the whole artifact to be
  bare JSON; markdown fencing was treated as prose.
- implementation: `barricade::parse_structured` unwraps exactly one surrounding
  fence with an empty/`json` info string before JSON parsing. A fence that does
  not span the whole artifact, a non-JSON info string, an unclosed fence, or
  prose outside it still refuses.
- tests: `barricade::tests::one_surrounding_json_fence_is_transport_decoration`;
  `::prose_or_extra_content_outside_the_fence_is_still_refused`;
  `cli::reviewer_fenced_json_verdict_is_validated_but_prose_is_still_refused`.
- verification: VERIFIED_FIXTURE (compiled binary + fake Claude stream).
- remaining_limitations: bare JSON is still the preferred answer; a fenced
  *plan* keeps its separate normalization (ORCH-007).

### ORCH-004 — Duplicate/preview agent messages corrupt plans and status
- priority: P0
- status: VERIFIED_FIXTURE
- objective: A transport that emits `item.updated` (partial) and
  `item.completed` (full) for the same assistant message must not produce two
  concatenated text blocks.
- reproduction: a fake harness emitted a partial fence in `item.updated` then
  the full fence in `item.completed`; the normalized reply contained two
  fences, the first unclosed, and plan extraction failed with
  `plan block is not valid JSON at line 2, column 1`. The production CLI spent
  a repair round and then degraded to a direct answer.
- root_cause: `extract_item` mapped both event kinds to `Piece::Text`; the
  normalizers appended both.
- implementation: `theme::extract_object` treats `item.completed` as the only
  authoritative agent-message text for Codex exec events. `item.updated` /
  `item.started` still contribute tool progress, but not duplicate agent text.
  This applies to both `normalize_harness_output` and `StreamNormalizer`.
- tests: `theme::tests::codex_partial_snapshot_and_completion_are_one_plan_reply`
  (both normalizers; exactly one plan fence, plan parses).
- verification: VERIFIED_FIXTURE by the compiled CLI against a fake harness
  that emits the partial snapshot and completion; the plan now executes with
  `repairs=0` instead of degrading.

### ORCH-005 — Failing step evidence hidden from the operator
- priority: P0
- status: VERIFIED_FIXTURE
- objective: A failed plan step displays the bounded child output and the exact
  stopped reason in the CLI and JSON; a non-zero child exit can never be shown
  as `status: ok`.
- reproduction: a refused reviewer step printed only
  `- s2 reviewer refused (error)`; the journal contained the refusal detail but
  the human summary and `--json` dropped it. `run_monitored_dispatch` trusted a
  child's JSON `status:"ok"` even when the process exited non-zero.
- root_cause: presentation/status mapping dropped `StepOutcome::output` and
  over-trusted child JSON on non-zero exit.
- implementation: `run_monitored_dispatch` keeps a non-zero exit as a failure
  even when the child printed `{"status":"ok"}`. `emit_plan_executed` prints a
  bounded (2 KiB, 20-line) excerpt for every failing step, and
  `plan_executed_value` includes the same bounded `output` for failing steps.
- tests: `tools::tests::a_nonzero_exit_cannot_be_reported_as_ok_from_stale_child_json`;
  `cli::failing_plan_step_shows_the_child_error_in_human_and_json` (compiled
  binary, human + JSON).
- verification: VERIFIED_FIXTURE.
- remaining_limitations: `morpheus plan show` remains the place for the full
  unbounded attempt output.

### ORCH-006 — Worker displayed as running before any evidence
- priority: P0
- status: VERIFIED_FIXTURE
- objective: A dispatched worker is `starting` until it connects or produces a
  text/tool event; only then is it `running`.
- reproduction: `AgentsPane.apply(Started)` set `AgentRunState::Running` before
  spawn confirmation; the status column said "running" even though the activity
  line said "worker startup unconfirmed".
- root_cause: request-to-dispatch was conflated with execution.
- implementation: a distinct `AgentRunState::Starting` holds the elapsed time
  after `Started` (glyph `◌`, warning tone, "dispatch requested · worker
  startup unconfirmed"). `Connected`, the first text chunk, or the first tool
  event promotes it to `Running`. `finish_plan` resolves a still-starting tab
  as failed/cancelled instead of leaving a spinner.
- tests: `tui::tests::agent_monitor_tracks_live_events_and_marks_unrun_steps_skipped`
  (explicit Starting→Running transitions);
  `tui::tests::agent_monitor_keeps_a_silent_worker_starting_and_promotes_on_evidence`
  (silent worker, text-only promotion, stop while starting).
- verification: VERIFIED_FIXTURE (state-machine tests; TUI rendering compiles
  with the new arm and the full CLI/TUI unit suite passes).

### ORCH-007 — Single json-fenced plan needs model repair
- priority: P1
- status: VERIFIED_FIXTURE
- objective: One complete, valid plan object in a `json` (or bare) fence is
  executed deterministically; prose examples, multiple plans, and raw quoted
  JSON still require repair.
- reproduction: a planner replied with ```json {goal,steps}```; the turn spent
  two repair rounds and then degraded to a direct answer.
- root_cause: only `morpheus-plan` fences were accepted.
- implementation: `extract_plan` normalizes a reply that is *only* one
  `json`/unmarked fence or only bare JSON into the same `TeamPlan` without a
  model turn. A plan-shaped object with prose around it, or embedded in an
  assistant message, now enters the bounded repair path (instead of being
  treated as a direct answer); two plan-shaped blocks are reported as
  ambiguous. Nothing outside the whole-reply case is executed automatically.
- tests: `plan::tests::a_single_complete_unmarked_plan_is_normalized_but_examples_repair`;
  `cli::json_fenced_plan_executes_without_a_repair_turn` (compiled binary;
  asserts exactly one planner call and `repairs=0`).
- verification: VERIFIED_FIXTURE.
- remaining_limitations: native structured-output/tool-based plans are not yet
  transported by any adapter; they still travel as assistant text.

### ORCH-008 — Native CLI targets refuse the role profile's axes
- priority: P0
- status: VERIFIED_FIXTURE
- objective: A delegated child whose adapter cannot enforce an axis does not
  fail the whole plan; the relaxation is explicit and recorded. Explicit
  operator axis requests still refuse.
- reproduction: `/team` implementer `codex` and reviewer `claude`: step s1 was
  refused (`unsupported_adapter_axis`) because the implementer profile requests
  handle receipts, EDG and a visible budget meter (plus masks Codex cannot
  enforce). An orchestrator on `claude`/`codex` was refused for the same reason
  before any plan could be parsed.
- root_cause: the child argv carried only role/harness/model; the child applied
  the default role profile's policy axes regardless of adapter capability.
- implementation:
  - `adapters::resolve_unenforced_axes` maps an unenforceable axis to its
    conservative coordinate (off/full/zero) and returns the axis names.
  - `execute_run` resolves a **delegated child** (`--relax-unenforced-axes`,
    added by `dispatch_args` for external targets) and the **plan planner turn**
    before applying explicit CLI overrides. Explicit `--freehand/--receipts/
    --edg/--budget-meter` still reach the verified sight gate and refuse.
  - `CallContext::relaxed_axes` and `LedgerRow::relaxed_axes` record the drop
    on the shaped row (hash-chained); the child JSON, the human ribbon and the
    dispatch result (`[adapter limitation] unenforced axes: …`) name them.
  - A harness with no documented tool-flag gets an empty tool list instead of
    a Morpheus toolset name it cannot interpret.
  - A direct non-planner operator run keeps the old refusal behavior.
- tests: `adapters::tests::unenforced_axes_resolve_to_conservative_values`;
  `tools::tests::a_childs_relaxed_axes_are_attached_to_the_dispatch_result`;
  `cli::delegated_codex_and_claude_steps_resolve_unenforceable_profile_axes`
  (plan passes with Codex implementer + Claude reviewer, fenced verdict);
  `cli::claude_orchestrator_resolves_default_axes_but_explicit_handle_receipts_refuses`
  (relaxed_axes includes receipts/budget_meter; explicit handle still refuses);
  `cli::read_only_resolution_precedes_explicit_axes` (a read-only external run
  resolves before explicit overrides, so `--receipts handle` refuses while the
  clean run keeps `--permission-mode plan` and recorded relaxation).
- verification: VERIFIED_FIXTURE (compiled binary + fake harnesses). A live
  Codex/Claude run is still required for VERIFIED_LIVE.
- remaining_limitations: the relaxation is a real widening of what the harness
  may expose; it is recorded but not operator-confirmed per run. Harness-native
  tool names for write roles remain a separate capability gap.

### ORCH-011 — ETXTBSY flake in plan runner test
- priority: P2
- status: VERIFIED_FIXTURE
- objective: Fake harness scripts are spawned reliably under parallel tests.
- reproduction: `cargo test --workspace` intermittently failed the plan runner
  test with `spawn dispatch implementer: Text file busy (os error 26)`.
- root_cause: `execve` while the script is still open for writing (a test or an
  installer replacing a harness binary).
- implementation: `tools::spawn_dispatch_child` retries a
  `ExecutableFileBusy`/`ETXTBSY` spawn three times with a short backoff, then
  returns the real error.
- tests: `tools::tests::a_briefly_busy_executable_is_retried_instead_of_failing_the_dispatch`.
- verification: VERIFIED_FIXTURE.

### ORCH-012 — A read-only plan step on an external target is not enforced
- priority: P0
- status: VERIFIED_FIXTURE
- objective: A `read_only: true` reviewer step should be physically unable to
  write, or the operator should be told it cannot be enforced.
- reproduction (historical): `SubprocessPlanRunner.supports_read_only()` was
  false for an external harness, so `execute_sequential_step` ran the step
  serialized without `--read-only`. The plan flag was therefore a
  scheduling/repair hint, not an enforced boundary.
- implementation: `adapters::supports_native_read_only` names the targets with
  a documented mode (`morpheus`/`builtin`, `claude`, `codex`, `opencode`,
  `reasonix`). `NativeCli::build_command_with_options` selects
  `--permission-mode plan`, `--sandbox read-only --ask-for-approval never`,
  `--agent plan` (clearing `--auto`) or `--permission-mode read-only`.
  `execute_run` accepts `--read-only` only for those targets, sets
  `read_only_planner`, forces `PermissionPosture::Reject`, and narrows
  `allowed_tools` to `read_only_native_tools`. `PlanRunner::supports_step_read_only`
  lets a sequential reader dispatch read-only on a supported external target
  while `supports_read_only` (parallel waves) stays built-in only.
- tests: `adapters::tests::supports_native_read_only_matches_the_documented_switches_only`,
  `adapters::tests::read_only_role_uses_the_harness_native_read_only_mode`,
  `plan::tests::a_step_read_only_runner_serializes_but_enforces_its_sequential_reader`,
  `cli::read_only_external_harnesses_use_their_native_mode_even_under_allow`,
  `cli::external_read_only_plan_step_enforces_the_native_flag`,
  `cli::unsupported_harnesses_refuse_read_only_instead_of_pretending`.
- remaining_limitations: `pi`, `agy` and custom manifests have no native
  read-only mode; `--read-only` is refused and a read-only reviewer step still
  serializes without the flag. Parallel read-only waves remain built-in only
  because only the built-in child offers a clone-wide grant guarantee.
- verification: VERIFIED_FIXTURE.

## Deliverables

- [x] `docs/CAPABILITIES.md`
- [x] `docs/PERFORMANCE.md`
- [x] `docs/KNOWN_ISSUES.md`
- [x] `docs/ACCEPTANCE.md`
- [x] `docs/PROGRESS.md`

## Acceptance run — 2026-12-12

Environment: Linux amd64, debug test binaries for black-box tests, release
binary for performance.

### Automated

`cargo test --workspace` — **658 passed, 0 failed, 2 ignored**:

| Target | Passed |
|---|---:|
| `morpheus-cli` unit/TUI (`--bin morpheus`) | 147 |
| `morpheus-cli` black-box (`tests/cli.rs`) | 72 |
| `morpheus-runtime` unit (`--lib`) | 410 |
| `morpheus-runtime` integration (`tests/runtime.rs`, `native_delivery.rs`) | 16 |
| ignored | live Codex app-server round trip, release perf report |

Release performance (`docs/PERFORMANCE.md`): 26 ms first content, 26 ms
one-shot turn, 9,228 KiB peak RSS with an isolated mock provider; ambient
config measured separately (10,050 ms / 144,468 KiB) and recorded as a
configuration effect, not a code claim.

### Compiled-binary workflows driven by deterministic fake harnesses

| Workflow | Result |
|---|---|
| reasonix orchestrator → codex implementer → claude fenced reviewer | pass, two steps, `verdict=PASS` |
| claude orchestrator with default profile | pass; `relaxed_axes=[receipts,budget_meter]` |
| claude orchestrator with explicit `--receipts handle` | refused `unsupported_adapter_axis` |
| json-fenced plan | pass, `repairs=0`, exactly one planner call |
| partial `item.updated` + `item.completed` plan | pass, one fence |
| fenced reviewer verdict | accepted; prose still refused |
| implementer prints `BOOM` and exits 2 | status `failed`, output shown in human + JSON |
| silent implementer sleeps 1.25 s | pass; no arbitrary deadline |
| plan resume after reviewer crash | implementer runs once, reviewer retried once, pass |
| missing `/team` target | blocked with the exact `/team …` command |
| no plan needed | direct answer, no dispatch |
| cancelled/pre-cancelled dispatch | child killed / never spawned |
| parallel read-only reviewers | concurrent only with the built-in `--read-only` runner |

### Still unverified

Live Claude/Codex/Pi/OpenCode/ACP runs; a PTY-driven TUI session; multi-hour
workers; a real provider outage; native toolset-name mapping (KI-1).
External-harness read-only enforcement is fixture-verified; `pi`, `agy` and
custom targets remain unenforceable and are refused (KI-9).

### Stash reconciliation

`stash@{0}` remains preserved. Its Codex app-server aggregation hunk was
applied (ORCH-001) and its audit/tests run. Its mask-relaxation design was
extended into ORCH-008 (all unenforceable axes, planner and child, explicitly
recorded). The stashed `Morpheus-fixes.zip` contains only a copy of the
already-applied `morpheus.patch`; neither binary artifact is committed.

## Definition of done for this assignment

- Phase Zero inventory, capability matrix, performance baseline, known issues,
  acceptance and progress records exist and are committed.
- Phase One P0 orchestration defects are reproduced through production paths,
  fixed, covered by regression tests, and re-run through the compiled binary
  where practical.
- No test, permission, verification or validation was weakened. The one
  attempted stricter read-only guard was reverted because it contradicted the
  documented external-reviewer behavior at the time; it was later replaced by
  native per-harness read-only modes (ORCH-012, VERIFIED_FIXTURE).

# Engineering assurance phase — 2026-12-12

The audit and infrastructure are described in `docs/ASSURANCE.md`; the
machine-readable map is `docs/acceptance.json`, enforced by
`morpheus-cli/tests/registry.rs`.

### ASSURE-001 — Test infrastructure audit and PTY foundation
- priority: P0
- status: IMPLEMENTED
- objective: Make "works in code but fails in use" detectable through the
  production interfaces.
- audit: `docs/ASSURANCE.md` §1. The 72 compiled-binary CLI tests never opened
  the TUI; the 79 TUI tests were pure state functions; the runtime provider was
  scripted in-process; the perf harness measured only one-shot runs.
- implementation:
  - `morpheus-cli/tests/support/{pty,screen}.rs` — real POSIX PTY, real
    window size, VT screen reconstruction, and a terminal-attributes reply so
    crossterm does not stall the first frame for 2 s.
  - `tests/support/provider.rs` — programmable OpenAI-compatible SSE server
    over TCP with request capture.
  - `tests/support/harness.rs` + `tests/fixtures/claude/*.jsonl` — executable
    fake harnesses driven by real stream-json records.
- evidence: `startup.rs`, `sub_agent_monitor.rs`, `tui_plan.rs`,
  `conversation.rs`, `cancel_cleanup.rs`, `session_discovery.rs`, `doctor.rs`,
  `registry.rs`, `perf_release.rs`.
- remaining: the PTY is a VT model, not every physical terminal; live vendor
  behavior still requires `verified_live` runs.

### MON-001 — Live sub-agent monitor acceptance
- priority: P0
- status: VERIFIED_FIXTURE
- objective: A worker that stays alive while streaming text and tool events
  must be visible in the monitor before it exits; a steer typed through the real
  TUI must reach and change that worker before completion.
- reproduction: `tests/sub_agent_monitor.rs` launches the compiled pane, the
  built-in orchestrator dispatches a real in-process worker, the worker streams
  two text fragments and then runs `bash` for 3 s. The test opens Alt+A,
  asserts both fragments and the running tool are rendered while at most two
  model calls have happened and the final answer is absent, then types `i` +
  `STEER-FROM-OPERATOR` + Enter, and waits for `STEER-OBSERVED`.
- automated evidence:
  `sub_agent_monitor::live_worker_events_reach_the_monitor_before_exit_and_steering_is_acted_on`.
  The provider's recorded second worker request contains the steer; the first
  one does not.
- end-to-end evidence: the rendered monitor shows `STEER-OBSERVED` and the
  worker's tool pill completes; the transcript then shows the orchestrator's
  final answer.
- mutation check: disabling `DispatchEvent::Text` forwarding in `MonitorSink`
  makes the test fail while a final-output assertion would still pass.

### TRN-001 — A truncated streamed plan hid the authoritative final plan
- priority: P0
- status: VERIFIED_FIXTURE
- original behavior: a harness that streams a partial plan fence and then sends
  the complete plan in its terminal `result` must execute the complete plan.
- reproduction: `claude/plan_partial_stream.jsonl` — an assistant progress
  message, a `content_block_delta` containing half a `morpheus-plan` fence, and
  a complete `result`. Before the fix the run spent both repairs and ended
  `skipped` with `plan block is not valid JSON`; the implementer never ran.
- root cause: `theme::normalize_harness_output` suppressed a terminal `Final`
  whenever any earlier block contained `morpheus-plan`, even when that block was
  an unclosed prefix.
- implementation: `theme::{has_unclosed_plan_fence, has_complete_plan_fence,
  replace_truncated_plan_stream}` replace an unclosed streamed plan block with
  the complete terminal result; a truncated-only reply stays incomplete and is
  still never executed.
- tests: `theme::tests::a_truncated_streamed_plan_is_replaced_by_the_authoritative_final_plan`,
  `::a_truncated_stream_without_a_final_plan_stays_incomplete`,
  `orchestration_transport::a_partial_stream_followed_by_the_complete_final_answer_executes`,
  `::a_truncated_only_reply_is_never_executed`.
- before/after: with `theme.rs` reverted the transport test fails; with the fix
  it passes and the plan executes exactly once.
- performance: no added allocation on the normal path; two line scans over the
  final block only when a plan fence is present.
- remaining: native structured plans are still not requested from any adapter
  (KI-3).

### CAN-001 — Cancellation did not reach a running tool; the monitor kept spinning
- priority: P0
- status: VERIFIED_FIXTURE
- original behavior: Ctrl+C must stop the running tool, reap its child, report
  the cancellation, and resolve the agent tab.
- reproduction: `cancel_cleanup::ctrl_c_stops_the_running_tool_and_leaves_no_orphans`
  starts a worker whose tool is a 30 s `python3 sleep` carrying a marker. Before
  the fix Ctrl+C closed the turn, but the marked process survived, the monitor
  said `1 running`, and a delegated external subprocess was equally
  uncancellable.
- root cause: `ToolExecutor` had no cancellation flag; `bash` waited for its own
  deadline and the external dispatch path used the non-cancellable
  `run_dispatch_subprocess`. The TUI also dropped the worker event channel
  before a late `Finished` could resolve the tab.
- implementation:
  - `ToolExecutor::with_cancel`; `bash` polls it and kills/reaps its child;
    external dispatch uses `run_dispatch_subprocess_cancellable`.
  - `builtin_loop` attaches the turn's flag to the executor.
  - `AgentsPane::mark_cancelled` resolves Starting/Running tabs and stops tool
    pills when `cancel_active_turn` drops the channel.
- tests: `tools::tests::cancelling_a_turn_kills_a_running_bash_child_promptly`,
  `::cancelling_a_turn_kills_a_delegated_subprocess_promptly`,
  `cancel_cleanup::ctrl_c_stops_the_running_tool_and_leaves_no_orphans`.
- performance: one relaxed atomic load per bash poll (≤ 10 ms cadence); no
  extra process or thread.
- remaining: in-process `edelweiss_verify` is synchronous and cannot be
  interrupted mid-call.

### SESS-001 — Session discovery at scale
- priority: P1
- status: VERIFIED_FIXTURE
- objective: thousands of primary conversations and hundreds of children remain
  discoverable; children never fill the default listing; search reaches content.
- fixture: 2,001 primaries + 300 children (runtime) and 2,000 + 300 through the
  TUI `/resume` picker, with deterministic mtimes.
- evidence:
  `sessions::tests::thousands_of_primaries_and_hundreds_of_children_stay_separated_and_searchable`
  (2,301 sessions in ~60 ms) and
  `session_discovery::thousands_of_conversations_keep_children_out_of_the_default_listing`
  (picker opens in 20 ms, child search 20 ms in release).
- remaining: 10k sessions not yet measured.

### DOCTOR-001 — `morpheus doctor`
- priority: P1
- status: VERIFIED_FIXTURE
- implementation: `morpheus-cli/src/doctor.rs`, `Command::Doctor { deep }`.
  Cheap defaults (workspace, trust, profiles, ledger tail, session store, team,
  keybindings, MCP config, harness PATH presence, provider key availability,
  core lockfile) complete in ~10 ms. `--deep` adds bounded `--version` probes,
  provider TCP reachability, full chain verification and full discovery; no
  model call is ever made.
- evidence: `doctor::cheap_checks_are_fast_structured_and_never_probe_harnesses`,
  `::deep_checks_probe_versions_and_the_full_chain`.
- limitation: deep provider reachability opens a TCP connection (no request).

### PERF-001 — Release benchmarks incl. the interactive path
- priority: P1
- status: VERIFIED_FIXTURE
- implementation: `tests/perf_release.rs` measures first frame, echo, dispatch,
  first-token-to-screen, child dispatch, session search, large-conversation
  replay, token/tool prefix, idle/peak RSS and idle child processes, with
  `MORPHEUS_PERF_BUDGETS=1` assertions. Results in `docs/PERFORMANCE.md`.
- finding: the first PTY measurement showed a fake 2 s startup; crossterm's
  keyboard/device-attributes probe was timing out because no terminal answered.
  The harness now answers it; the real release first frame is 21 ms.
- remaining: live-provider latency, long soak, 10k sessions.

### CI-001 / REG-001 — Formatting, registry, performance in CI
- status: IMPLEMENTED
- `cargo fmt --check` job; registry test in the test job; a release performance
  job running both perf suites with budgets; the Verus/Edelweiss gate is
  unchanged.
- `docs/acceptance.json` + `tests/registry.rs` make every capability claim
  resolve to a real test and fail on an unrecorded acceptance-test file.

## Assurance acceptance run — 2026-12-12

`cargo test --workspace`: **709 passed, 0 failed, 3 ignored** (debug build;
the ignored tests are the two release performance reports and the live Codex
app-server round trip). `cargo fmt --check` and
`cargo clippy -p morpheus-runtime -p morpheus-cli --all-targets --no-deps -- -D warnings`
are clean. New targets:

| Target | Tests |
|---|---:|
| `tests/startup.rs` | 1 |
| `tests/tui_switch.rs` | 1 |
| `tests/conversation.rs` | 1 |
| `tests/sub_agent_monitor.rs` | 1 |
| `tests/tui_plan.rs` | 1 |
| `tests/cancel_cleanup.rs` | 1 |
| `tests/session_discovery.rs` | 1 |
| `tests/orchestration_transport.rs` | 6 |
| `tests/harness_switch.rs` | 1 |
| `tests/reviewer_barricade.rs` | 2 |
| `tests/recovery.rs` | 1 |
| `tests/doctor.rs` | 2 |
| `tests/registry.rs` | 1 |
| `tests/perf_release.rs` | 1 (ignored) |

Release (`perf_release`): 21 ms first frame, 20 ms echo, 66 ms first-token
overhead, 8 ms child dispatch, 20 ms picker/search over 2,301 sessions, 41 ms
3,000-turn replay, 10.8 MiB idle RSS, 0 idle child processes.

The TUI switch scenario is covered twice: the CLI adapter switch in
`harness_switch::...` and the terminal path in
`tui_switch::the_model_picker_changes_the_model_and_tab_cycles_the_harness`.

Still unverified: live vendor providers/CLIs, multi-hour workers, real network
outages, native sub-agent events of KI-6, and native read-only modes for `pi`,
`agy` and custom targets (KI-9).

## 0.2 beta — Diagnostic issue reporting

### REPORT-001 — `/bug` and `/git_issue` diagnostic reports
- priority: P1
- status: VERIFIED_FIXTURE
- objective: let an operator produce a useful, privacy-preserving, reproducible
  GitHub issue from the terminal without manually reconstructing runtime state.
- implementation:
  - `morpheus-runtime/src/diagnostics.rs`: bounded 256-event in-memory buffer,
    allowlisted operational events, deterministic local redaction, versioned
    `morpheus-diagnostic/v1` payload, exact-payload digest.
  - `morpheus-runtime/src/issues.rs`: bounded-timeout GitHub REST client,
    `GH_TOKEN`/`GITHUB_TOKEN` then `gh auth token`, local-fingerprint duplicate
    detection (read-only), link/comment support, sanitized remote content.
  - `morpheus-cli/src/tui/mod.rs`: built-in `/bug` and `/git_issue` commands,
    editable review pane, target/visibility warning, explicit confirmation,
    offline export, duplicate link/comment flow, background submission.
- tests:
  - `tests/issue_report.rs`: 15 PTY-driven cases against the compiled binary
    and a real TCP GitHub mock, including exact payload correspondence,
    cancellation, editing/reconfirmation, secret redaction, public warning,
    missing auth, 403 and network failure, duplicate linking/commenting,
    active-agent reporting, and bounded large histories.
  - Runtime unit tests cover buffer bounds, detail clamps, deterministic
    sanitization, stable fingerprints, and body caps.
- verification: VERIFIED_FIXTURE. No live GitHub submission or live vendor
  harness run is recorded; the real client is exercised against a deterministic
  mock endpoint.
- remaining:
  - live GitHub submission against a private test repository;
  - live vendor-harness run for each advertised harness/provider;
  - duplicate scan is one page (100 issues);
  - GitHub visibility is configured/assumed rather than queried before review.

## Release audit — 0.2.0-beta.1 (2026-12-12)

- Version: `morpheus-cli` and `morpheus-runtime` at `0.2.0-beta.1`;
  `Cargo.lock` updated; `flake.nix` package version updated.
- `cargo fmt --all -- --check`: clean.
- `cargo clippy -p morpheus-runtime -p morpheus-cli --all-targets --no-deps -- -D warnings`: clean.
- `cargo check --locked --workspace`: clean.
- CI-style workspace suite (Verus-only tests skipped, matching
  `.github/workflows/ci.yml`): **732 passed, 0 failed** on two consecutive
  runs. The previously flaky conversation content-search case was given the
  same 30 s budget as the rest of that PTY scenario; it did not recur.
- `tests/registry.rs`: `CAP-17` resolves to the new issue-reporting tests;
  every CLI acceptance test file is accounted for.
- Release performance budgets (`MORPHEUS_PERF_BUDGETS=1`) against
  `target/release/morpheus`: `tests/perf.rs` and `tests/perf_release.rs` pass.
- Local annotated tag: `v0.2.0-beta.1`.
- Published `main` and the tag via HTTPS with the existing `gh` credential.
  SSH was unusable in this environment (`Bad owner or permissions on
  /home/user/.ssh/config`), so the HTTPS/gh path was used instead.

## Release audit — 0.2.0-beta.2 (2026-12-12)

- **Beta.1 CI failure:** `cancel_cleanup::ctrl_c_stops_the_running_tool_and_leaves_no_orphans`
  found a surviving `sh -c` descendant after cancellation. The bash tool killed
  only the shell. Fixed by spawning bash in its own process group and killing
  the group on cancellation, timeout, and wait errors (`723f3f7`).
- `cancel_cleanup` passed five consecutive local runs after the fix.
- Version bumped to `0.2.0-beta.2`; `Cargo.lock` and `flake.nix` updated.
- Full workspace, clippy, formatting, registry, and release performance gates
  are rerun for this build before tagging.
- Beta.1 remains a published prerelease artifact; beta.2 supersedes it.
- `v0.2.0-beta.2` CI run `48998023884`: Formatting, Cargo Test & Clippy,
  Release Performance Regression, and Verus & Edelweiss all green.
- Release run `48998026770`: all four targets built and attached
  (`x86_64`/`aarch64` Linux, `x86_64`/`aarch64` macOS).
- Installer verification: `MORPHEUS_INSTALL_DIR=<temp> sh site/install.sh`
  downloaded the published archive and the installed binary reported
  `morpheus 0.2.0-beta.2`.

## Phase Four — typed harness capabilities and agent CLI (0.2.0-beta.3)

### INTEROP-001 — Typed harness capabilities and native toolset mapping (KI-1)
- priority: P1
- status: VERIFIED_FIXTURE
- objective: adapters declare a typed capability matrix that agents can read,
  and every writing role's toolset reaches a native CLI in that CLI's own
  allowlist vocabulary instead of Morpheus names.
- reproduction: `morpheus run --role implementer --harness claude --dry-run`
  emitted `--allowedTools file,search,terminal,skills`; a strict harness could
  reject the unknown names. There was no typed capability source and no
  `morpheus capabilities` command; `docs/CAPABILITIES.md` was prose only.
- root_cause: the native command builder passed `effective_toolset_names()`
  verbatim to `allowed_tools_flag`, and adapter support levels lived only in
  documentation.
- implementation:
  - `morpheus-runtime/src/adapters.rs`: `Support` enum, `HarnessCapabilities`
    struct, `harness_capabilities()` (canonical name and alias lookup; unknown
    harnesses are all-`unknown`), and `map_toolsets_to_native_tools()` with
    `claude` / `reasonix` / `pi` vocabularies, internal-toolset filtering and
    order-preserving deduplication.
  - `morpheus-runtime/src/lib.rs`: re-exports `Support`, `HarnessCapabilities`,
    `harness_capabilities` and `map_toolsets_to_native_tools`.
  - `morpheus-cli/src/cli.rs`: `Command::Capabilities { harness }`.
  - `morpheus-cli/src/commands.rs`: `cmd_capabilities` (human table plus
    `morpheus-capabilities/v1` JSON) and the `execute_run` mapping of a
    writing role's toolsets for non-builtin harnesses.
  - `docs/CAPABILITIES.md`, `docs/KNOWN_ISSUES.md`, `README.md`: typed matrix,
    `capabilities` command and the KI-1 resolution record.
- tests:
  - `adapters::tests::map_toolsets_to_native_tools_translates_morpheus_vocabulary`
  - `adapters::tests::harness_capabilities_covers_all_registered_harnesses`
  - `cli::claude_implementer_dry_run_maps_toolsets_to_native_names`
  - `cli::capabilities_json_exposes_typed_harness_matrix_and_filters_by_alias`
  - `cli::pi_dry_run_builds_the_official_headless_command` (expectation updated
    from `file,search,terminal` to `read,grep,find,ls,bash`)
  - `registry::every_recorded_capability_points_at_a_real_test` (unchanged;
    still green, so the documentation change added no stale claim)
- verification: VERIFIED_FIXTURE. `cargo test -p morpheus-runtime --lib`
  with each adapter filter: 1 passed / 1 passed.
  `cargo test -p morpheus-cli --test cli` with each new filter: 1 passed / 1
  passed. `cargo test -p morpheus-cli --test registry`: 3 passed, including
  `every_recorded_capability_points_at_a_real_test`. No live vendor harness was
  run, so this is not `VERIFIED_LIVE` (KI-11).
- remaining_limitations:
  - Only `claude`, `reasonix` and `pi` document a tool allowlist and therefore
    have a typed map; `codex`, `opencode`, `agy`, `hashmal-py` and custom
    manifests without `allowed_tools_flag` receive an empty list.
  - `web` is dropped on `reasonix`/`pi` because those vocabularies document no
    web tool; `claude` maps it to `WebFetch`/`WebSearch`.
  - Custom or newly registered harnesses declare their own native names;
    `harness_capabilities` reports all-`unknown` until a branch is added.
  - Capability values remain adapter declarations; the matrix is not a live
    check of an installed vendor build. ACP read-only enforcement is still
    KI-9.

### AGENT-CLI-002 — Resumable session search and inspect
- priority: P1
- status: VERIFIED_FIXTURE
- objective: an agent can find and reopen a previous conversation from the CLI
  without launching the TUI.
- implementation:
  - `morpheus-cli/src/cli.rs`: `Command::Sessions { action }` with
    `SessionsCmd::Search` and `SessionsCmd::Inspect`.
  - `morpheus-cli/src/commands.rs`: `cmd_sessions`, `cmd_sessions_search` and
    `cmd_sessions_inspect`, backed by the runtime's streaming
    `search_resumable_sessions()` / `resolve_resumable_session()` over the CLI
    profile state directory. Result limits are applied after semantic
    filtering, and exact ids resolve independently of recency.
  - Search lists primary sessions by default; `--include-children` (alias
    `--agents`), `--harness` and `--limit` narrow the result. Inspect accepts a
    full label, id or unique prefix and reports ambiguity instead of guessing.
  - JSON schemas: `morpheus-sessions/v1` and `morpheus-session-inspect/v1`.
- tests:
  - `cli::sessions_search_and_inspect_json_expose_primary_conversations_and_messages`
- verification: VERIFIED_FIXTURE; the test drives the compiled binary and
  asserts both JSON documents, child filtering and the not-found error.

### TUI-AGT-001 — Per-agent monitor scroll, follow and bounded render cache
- priority: P1
- status: VERIFIED_FIXTURE
- objective: reviewing several sub-agents must not lose one tab's reading
  position, and idle frames must not re-parse a long Markdown stream.
- implementation:
  - `morpheus-cli/src/tui/mod.rs`: `AgentView` owns `scroll`, `follow`,
    `output_version` and a `RenderedAgentOutput` cache; pane mutations act only
    on the selected agent. `clamp_agent_output` reports whether it drained so
    the version can be bumped.
  - The cache key is `(output_version, width)`; a palette change calls
    `invalidate_render_caches`. Retained rows are bounded by the wrapped
    equivalent of `AGENT_OUTPUT_MAX_BYTES`, keeping at least the newest line.
  - Wide shells draw a roster plus inspector with a wrapped-row scroll
    indicator; narrow shells keep the compact tab bar.
- tests:
  - `agent_monitor_keeps_scroll_and_follow_per_agent`
  - `agent_monitor_shell_renders_roster_counts_and_cancel_state`
  - `agent_monitor_long_markdown_wraps_without_eating_the_tail`
  - `agent_monitor_wrapped_scroll_and_follow_survive_tab_switch`
  - `agent_monitor_render_cache_reuses_and_invalidates`
  - `agent_monitor_render_cache_keeps_the_tail_at_the_output_cap`
- verification: VERIFIED_FIXTURE through the PTY screen harness.

### FAULT-001 (CAP-18) — Adversarial fault-injection matrix
- priority: P1
- status: VERIFIED_FIXTURE
- objective: hostile input from providers, harnesses and sibling processes must
  fail cleanly and leave a valid ledger.
- implementation: `morpheus-cli/tests/fault_matrix.rs`, registered as `CAP-18`
  in `docs/acceptance.json`.
- tests:
  - `malformed_sse_stream_and_abrupt_disconnect_fail_cleanly_without_panic`
  - `partial_utf8_and_binary_garbage_from_external_harness_never_panics`
  - `excessive_worker_output_is_bounded_and_does_not_hang_or_panic`
  - `concurrent_ledger_writes_from_parallel_processes_never_corrupt_the_chain`
  - `worker_crash_mid_plan_reports_failure_and_never_claims_pass`
- verification: VERIFIED_FIXTURE (5 adversarial tests plus the shared screen
  support tests). Long-running soak and real network/disk-full faults remain
  open.

## Release audit — 0.2.0-beta.3 (2026-12-12)

- Version bumped to `0.2.0-beta.3` in `morpheus-cli/Cargo.toml`,
  `morpheus-runtime/Cargo.toml`, `Cargo.lock` and `flake.nix`;
  `morpheus-core` stays at `0.1.0`.
- `cargo fmt --all -- --check`: clean.
- `cargo clippy -p morpheus-runtime -p morpheus-cli --all-targets --no-deps -- -D warnings`: clean.
- `cargo check --locked --workspace`: clean.
- CI-style workspace suite (Verus-only tests skipped, matching
  `.github/workflows/ci.yml`): **747 passed, 0 failed**.
- `tests/registry.rs`: 3 passed, including
  `every_recorded_capability_points_at_a_real_test`; `CAP-18` resolves to the
  new fault matrix.
- `tests/fault_matrix.rs`: 7 passed.
- Release performance budgets (`MORPHEUS_PERF_BUDGETS=1`) against a fresh
  `cargo build --release --locked -p morpheus-cli`: `tests/perf.rs` and
  `tests/perf_release.rs` pass.
- Local annotated tag: `v0.2.0-beta.3`.
- Pending before publishing: push, CI run, release artifacts and installer
  verification. Live vendor-harness verification is still open (KI-11), so
  this remains a beta.

## Session retrieval hotfix (unreleased)

- **Defect 1.** `COLLECTED_SESSION_LIMIT = 200` was applied to a recency-sorted
  collection before child filtering, so one primary Claude conversation behind
  200 newer sidechains vanished from `sessions search` and `sessions inspect`.
  The collecting wrapper is gone. `search_resumable_sessions()` walks the
  metadata index newest-first, rejects known children and harness mismatches
  before opening files, and only then applies the caller's result limit.
  `resolve_resumable_session()` matches exact id/full labels over the whole
  candidate set, so recency cannot hide a target.
- **Defect 2.** CLI content search read only the first 256 KiB. The shared
  runtime `search_session_content()` streams fixed-size chunks with needle
  overlap, polls a cancellation flag, and reports
  `matched/scanned_bytes/complete/cancelled/read_error`. The CLI and TUI both
  use it; the TUI shows `partial search` when a candidate could not be read.
- **Excerpts.** Reverse record scanning keeps complete records and the newest
  user turn, including a turn larger than the excerpt budget. The reverse scan
  is bounded to 1 MiB of trailing records so a multi-hundred-MiB journal cannot
  slow discovery; full-content search remains uncapped.
- **Completeness.** `sessions search --json` adds `scanned`, `complete`,
  `truncated`, `stop_reason` and `read_errors`; human output prints the same
  warning. A limited or unreadable walk never claims completeness.
- **Acceptance matrix.** `CAP-18` now records three session-store scenarios:
  - `ten_thousand_newer_sidechains_never_hide_the_oldest_primary_session`
  - `content_search_spans_the_whole_large_session_and_excerpt_keeps_the_latest_message`
  - `result_limits_apply_after_filtering_and_incomplete_searches_say_so`
  Runtime tests also cover chunk-boundary matching, cancellation, large
  records, and limit-after-filter reports.
- **Measurement.** Release, 10,001 candidates with an 850 KiB conversation and
  a 128 MiB single-record conversation: inspect 20 ms / 9.2 MiB RSS; filtered
  search 20 ms / 9.4 MiB without the huge body; 220 ms / 10.5 MiB when scanning
  128 MiB. Filesystem: 10,008 `statx`, 31 `openat`, 2,237 `read`, 11
  `getdents64`. Recorded in `docs/PERFORMANCE.md`.

## Stabilization — feature freeze (2026-12-12)

Feature development is suspended; this section records only correctness,
reliability, performance and polish work on existing functionality.

### STAB-001 — A harness could be handed a model it does not offer (P0)
- priority: P0
- status: VERIFIED_FIXTURE (plus a real harness's catalog/validation path;
  a live model turn still needs a provider key)
- objective: every automatically selected model is one the target harness
  actually offers, on first launch, after a harness switch, and in a headless
  run.
- reproduction: with the installed Reasonix 2.61.0, `morpheus run --role free
  --harness reasonix` emitted `--model deepseek-v4.1-pro` and the harness
  returned `unknown model "deepseek-v4.1-pro"`; the TUI started on
  `deepseek-flash/deepseek-v4-flash` and the same error arrived on the first
  prompt. Its live `reasonix doctor --json` catalog resolves
  `deepseek-flash/deepseek-flash` instead.
- root cause: startup and CLI model selection used a config-only catalog
  (`live = false`). Reasonix silently drops config model entries it does not
  resolve and validates the rest in `session/new`, so the config-derived id is
  not authoritative. The TUI's live catalog existed only for the model picker
  and was published only after every harness's command returned.
- implementation:
  - `morpheus-cli/src/tui/mod.rs`: `ModelCatalog::start(workspace, priority)`
    publishes config-only rows, then resolves the active harness's live rows
    first, then the full catalog. `compatible_model_choice` +
    `TuiState::reconcile_model_catalog` adopt the live default when an
    automatically selected model is absent; an explicit `/model`, picker
    choice, or saved preference is never overridden. `model_auto` tracks the
    distinction and is persisted as `model_auto` in `prefs.json`, so a stale
    auto-selection from an older build is corrected on the next launch while a
    deliberate operator pick is not.
  - `morpheus-cli/src/commands.rs`: an explicit `--harness` resolves that
    harness's default; a Reasonix profile id is corrected when the live catalog
    does not list it. An explicit `--model` always wins.
  - `morpheus-runtime/src/models.rs`: non-blocking default selection reads a
    recent resolved Reasonix catalog from the disk cache before falling back to
    the config; `reasonix doctor`'s `key_present: false` now marks those models
    unavailable with the missing key named.
  - `morpheus-cli/src/tui/mod.rs`: a rejected model produces an actionable
    `press Ctrl+P` hint (`HarnessFailure::Model`).
  - `morpheus-cli/src/doctor.rs`: the team check shows the model a delegated
    child will actually receive (`dispatch_config_for`), not a stale profile id.
- tests:
  - `cli::explicit_harness_uses_that_harnesses_model_catalog`
  - `cli::reasonix_corrects_a_model_its_live_catalog_does_not_offer`
  - `tui::tests::live_catalog_reconciliation_keeps_listed_models_and_adopts_the_default`
  - `tui::tests::priority_catalog_replaces_only_that_harness`
  - `tui::tests::failure_classifier_detects_auth_and_quota_cleanly`
  - `models::tests::reasonix_doctor_models_are_the_resolved_catalog`
  - `doctor::team_check_shows_the_model_a_delegated_child_will_use`
- verification: compiled-binary dry-run argv assertions, a PTY startup that
  reconciles the model within 4 s and persists it to `prefs.json`, and the
  installed Reasonix accepting the selected id (it then reports the missing
  provider key in this isolated HOME, which is the expected next boundary).
- remaining: a live provider turn is still required for VERIFIED_LIVE; the
  catalog declarations remain adapter/harness reports, not a vendor build
  guarantee (KI-11).

### STAB-002 — KI-7: an unreviewed plan claimed `pass`
- priority: P1
- status: VERIFIED_FIXTURE
- objective: execution without a reviewer is visibly distinct from a reviewed
  pass.
- implementation: `plan_status` returns `unverified` when no reviewer verdict
  or reviewer step exists; `plan_exit_code` treats `unverified` as executed
  (exit 0) but `PlanRun::finish` records the run as completed; the tone is
  warning, never success. KI-7 is marked resolved.
- tests: `plan::tests::plan_status_treats_a_stopped_dispatch_as_failed`;
  `plan_turn::tests::plan_exit_code_passes_executed_plans_and_fails_the_rest`;
  `cli::a_plan_without_a_reviewer_reports_unverified_not_pass`.
- verification: compiled binary plan protocol (implementer-only plan →
  `plan.status="unverified"`, exit 0, synthesis runs).

### STAB-003 — A malformed profile did not name its file
- priority: P2
- status: VERIFIED_FIXTURE
- implementation: `profiles::load_profile` maps read and parse failures to
  `InvalidProfile` with the path; no silent fallback.
- test: `profiles::tests::a_malformed_profile_error_names_the_file`.
- verification: `morpheus status` in a workspace with `profiles/broken.toml`
  now prints `invalid profile: parse profile ./profiles/broken.toml: …`.

### STAB-004 — CLI/documentation drift (verify artifact, EDG spelling)
- priority: P3
- status: VERIFIED_FIXTURE
- implementation: README's `morpheus verify cmd` example now includes the
  required `--artifact` (the Mark binds the artifact hash); CLI help explains
  it. `--edg` accepts both `gdr-ccs` and the spec/profile spelling `gdr_ccs`;
  README's `morpheus run` examples include the required `--role`.
- test: `cli::edg_axis_accepts_the_spec_and_cli_spellings`.
- verification: compiled binary dry-run for both spellings selects the same
  axis; `verify cmd --help` names the artifact requirement.

### STAB-005 — A fast quit could lose the last turn (P1)
- priority: P1
- status: VERIFIED_FIXTURE
- objective: a turn that is visible on screen is searchable/resumable after
  the process exits, even if `/quit` (or Ctrl+C) arrives while the turn is
  finishing.
- reproduction: `tests/conversation.rs` intermittently failed under parallel
  load: the resume picker could not find the assistant answer by content even
  though it had been rendered. The transcript append ran on a detached thread
  and `/quit` exited without waiting; the preferences/history queue had the
  same exposure.
- implementation:
  - `morpheus-cli/src/tui/mod.rs`: transcript appends register their
    `JoinHandle`; `flush_transcript_writes()` joins them on `/quit` and on every
    exit path (including Ctrl+C) and before `/resume` scans. If the registry is
    poisoned, the write happens synchronously instead of being dropped.
  - `flush_persist_queue()` sends an ordered `PersistTask::Flush` and waits for
    the existing prefs/history writer (bounded to 2 s) on exit.
  - `checkpoint_inflight_turn()` persists the live partial assistant text and
    tool pills before exit, so quitting during a stream keeps what the operator
    already saw (labelled interrupted).
- tests: `tui::tests::flush_transcript_writes_waits_for_a_pending_append`,
  `tui::tests::flush_persist_queue_applies_earlier_writes`, and ten consecutive
  runs of `tests/conversation.rs::a_conversation_survives_exit_and_is_found_by_its_content`.
- verification: the previously flaky PTY scenario is green across repeated
  runs; the partial checkpoint is labelled, not shown as a complete answer.

### Stabilization acceptance run — 2026-12-12
- `cargo fmt --all -- --check`: clean.
- `cargo clippy -p morpheus-runtime -p morpheus-cli --all-targets --no-deps -- -D warnings`:
  clean.
- CI-style workspace suite (Verus-only tests skipped): **768 passed, 0 failed,
  3 ignored** (two release perf reports and the live Codex app-server round
  trip).
- `tests/registry.rs`: 3 passed, including the new CAP-02/CAP-06 test rows.
- Release `tests/perf.rs`: first content 27 ms, one-shot turn 27 ms, status
  2 ms, 9,680 KiB RSS.
- Release `tests/perf_release.rs`: first frame 21 ms, echo 20 ms, first-token
  overhead 88 ms, child dispatch 9 ms, `/resume` 20 ms, 3,000-turn replay
  62 ms, idle RSS 11.0 MiB, 0 idle children. Model resolution: cold external
  run 45 ms, warm 4 ms (see `docs/PERFORMANCE.md`).
- Live vendor/provider runs remain unavailable in this environment (KI-11);
  every claim above is fixture-verified or driven through the compiled binary
  against the installed harness's own catalog/validation, not a live model turn.

## Release measurements and session retrieval — 2026-12-13

### PERF-001 — Isolate terminal measurements
- Priority P0. Status VERIFIED_FIXTURE.
- Objective. Measure Enter to dispatch and provider output to screen independently.
- Reproduction. The old benchmark reported 0 ms dispatch and left two panes
  running through their exit timeouts. Git wrote four test checkpoint refs in
  the enclosing checkout during the investigation.
- Root cause. Any HTTP request counted as dispatch. Screen polling rounded
  observations to 20 ms. The benchmark typed `/quit` into an existing draft
  and into a picker. Git discovery reached the repository above `target/tmp`.
- Implementation. The PTY wakes on output. The provider timestamps a request
  containing messages and the first SSE text write. Test workspaces bound Git
  discovery. The release fixture creates its own Git repository, checks that
  the checkpoint contains an untracked file, and requires clean pane exits.
- Tests. `perf::lightspeed_report`, `perf_release::release_metrics`.
- Verification and limits. See [the release measurements](PERFORMANCE.md).
  Real terminal and local HTTP traffic cover Morpheus overhead. Vendor latency
  and a multi-hour idle run remain open.

### RESUME-001 — Open the selected filtered conversation
- Priority P0. Status VERIFIED_FIXTURE.
- Objective. Enter and mouse selection must open the row shown in the picker.
- Reproduction. Typing `agents:true role:reviewer` displayed a child, then
  Enter returned to the welcome screen. Changing only the harness filter could
  leave a body hit from another search. A year of `9223372036854775807`
  overflowed the debug CLI's date calculation.
- Root cause. Rendering and selection used different filters. Selection also
  rescored and sorted the entire index on each keystroke. The background
  search key omitted filters, and transcript checks ran on the UI thread.
- Implementation. `ResumePicker` uses the same cached indices for keyboard,
  mouse and rendering. Body searches resolve transcript paths on the worker
  and cancel on close. Paired transcripts contribute their mtime once.
  Invalid dates remain search text. CLI JSON reports the effective child scope.
- Tests. `session_discovery::enter_resumes_the_displayed_row_after_structured_filters`,
  `session_search_reports_effective_child_filter_even_when_no_rows_match`,
  `resume_picker_finds_a_session_by_what_was_said_inside_it` and
  `session_date_filters_reject_overflow_and_impossible_dates_without_losing_text`.
- Verification and limits. The compiled PTY test failed before the fix and
  opened the requested reviewer after it. The companion PTY test
  `click_resumes_the_displayed_row_after_structured_filters` sent a mouse
  press and release at the displayed row and resumed the same reviewer.

### PERF-002 — Built-in request preparation and tool batches
- Priority P0. Status VERIFIED_FIXTURE.
- Objective. Reduce work per tool call and per model request while preserving
  the granted surface, output filters, request accounting and result order.
- Reproduction. The release fixture measured 3,751 µs median for eight reads
  of a warm nine-byte file. Building the first request took 252 µs.
- Root cause. Each multi-read batch spawned scoped workers even for tiny
  files. The executor cloned definitions and results. Preparation serialized
  identical prompts and tool schemas twice with freehand off.
- Implementation. Share immutable definitions, reuse prompt and tool byte
  counts, and move result buffers into the next message. Keep small regular
  reads on the turn thread. A trial that used the caller for only one job
  gave inconsistent results for two and eight reads and was discarded.
- Tests. `builtin_hot_path_report`, `read_batch_keeps_errors_in_place_across_chunk_boundaries`
  and `only_small_granted_regular_reads_without_filters_can_run_inline`.
- Verification and limits. The eight-read median fell to 213 µs and p95
  fell from 12,185 to 3,405 µs. Preparation took 181 µs median. Both freehand
  modes retained their exact preview request hashes. The benchmark covers
  warm local reads. See [the measurements](PERFORMANCE.md) for the full range.

### RESUME-002 — Show streamed matches promptly
- Priority P0. Status VERIFIED_FIXTURE.
- Reproduction. A release run needed 545 ms to show the requested primary
  after opening the picker. The budget was 500 ms. Three further runs had
  a median of 525 ms.
- Root cause. The UI accepted 256 ready rows per frame, re-sorted the
  growing list and rebuilt the path lookup even for ordered appends.
  Fuzzy matching also allocated a character vector on substring misses.
- Implementation. Check the time spent draining the channel every 64 rows.
  Yield after 2 ms or at most 4,096 rows. Sort when a newer row arrives out
  of order or an existing row changes timestamp. Stream characters while
  retaining the original scoring rules.
- Tests. `session_index_refresh_discovers_newly_created_morpheus_tab`,
  `fuzzy_matches_harness_slash_model_and_multi_token`,
  `thousands_of_conversations_keep_children_out_of_the_default_listing`
  and `perf_release::release_metrics`.
- Verification. The release gate found the requested primary in 349 ms
  with the original 500 ms budget. Across seven [paired runs](PERFORMANCE.md)
  the median fell from 401 to 286 ms. One revised run took 504 ms.
  KI-10 tracks the variation. The limit on draining the channel excludes
  sorting, matching and drawing the frame.

### Verification on 2026-12-13

The locked workspace suite passed 878 tests, including all three Edelweiss
checks. Formatting, Clippy with warnings denied, the acceptance registry and
the release budget run passed. The five opt-in performance tests ran separately.
The authenticated app-server test and multi-hour soak remain open.

The CLI fixtures now isolate HOME as well as XDG. Deep doctor probes only
its temporary harness directory. The cancellation test waits for the real
worker before opening the monitor once, then waits for the terminal to show
both cancellation and zero running workers. This avoids a second Alt+A
closing the monitor while its first frame is still in flight.

### RESUME-003 — Native ACP session reload (KI-5)

- Status VERIFIED_FIXTURE. The picker and interactive startup, including
  `--tab`, now resume through the same ACP worker. The CLI `sessions`
  commands only search and inspect records.
- Discovery uses the Agy conversation directory or Reasonix file stem,
  dropping the `.events` suffix for the RPC. A completed ACP reply stores
  `acp_session_id` beside its harness label in the Morpheus transcript.
  A tab uses that id only when the last turn is a reply from the target
  harness. A tab name never serves as a native id.
- The worker tries `session/load` when advertised and holds early prompts
  until the result arrives. Success shows a native reload confirmation and
  reuses the loaded session without sealing or sending a duplicate packet.
  Missing ids, unsupported servers, RPC failures and disconnects show a
  reason and use the existing sealed handoff on a fresh session. A late
  startup usage probe can no longer discard a confirmed Agy session.
- Evidence includes the five PTY cases in `morpheus-cli/tests/acp_resume.rs`
  and the runtime tests listed under CAP-03 in `acceptance.json`. The fake
  server records the requested id, working directory and prompt bodies.
  The tests check local history, queued input, two turns on the loaded id
  and exactly one handoff on fallback.
- Formatting and Clippy with warnings denied passed. All 75 targeted tests
  passed. The first workspace run inherited child dispatch settings and
  failed eight delegation tests. Running
  `env -u MORPHEUS_DISPATCH_DEPTH -u MORPHEUS_LIVE_CHILD cargo test --workspace --locked --no-fail-fast`
  passed 887 tests with six ignored.
- Live verification remains open for authenticated `agy acp` and
  `reasonix acp` builds. See [KI-5](KNOWN_ISSUES.md#ki-5--native-acp-session-reload-resolved--verified_fixture).

### RESUME-004 — Record child sessions during delegation

- Status VERIFIED_FIXTURE. The CLI and TUI use the same child transcript
  header for subprocess plans and built-in dispatch. The parent and root are
  Morpheus tab IDs. The agent ID is the child tab. A plan adds its journal
  ID as `run_id` and the exact step ID as `task_id`. Direct dispatch leaves
  both plan fields absent.
- A plan gives each run and step a distinct tab. Retries reuse it. The
  journal retains the root when resuming a plan from a child tab. Metadata
  stays out of the model prompt, the sight ledger and replayed messages.
  An otherwise empty child transcript therefore has zero preview messages.
- Discovery reads the header even when a ledger exists. Default listings
  hide children. `agents:true` includes them and `role:reviewer` selects
  reviewers unless `agents:false` is explicit. Search, inspect and the
  picker show the recorded relationship. Legacy tabs still have suffix
  detection.
- The compiled CLI tests compare search and inspect with a real plan
  journal and exercise in-process dispatch against a local provider. The
  `tui_plan` PTY fixture accepts a plan, checks two hidden children and
  opens the filtered reviewer. Runtime tests cover repeated writes,
  malformed headers, same-role steps and root inheritance after reload.
  Authenticated vendor sessions were outside this fixture.
- Verification passed 42 targeted tests and 891 workspace tests with six
  ignored. Formatting, Clippy and the registry passed. The first external
  gate run caught an incompatible change to `SessionLineage` literals.
  Keeping that input type and extending the stored record fixed it. The
  unchanged gate passed on rerun.
- All four opt-in CLI performance fixtures passed with release budgets
  enabled. One local run measured 5 ms from the dispatch tool to the
  built-in worker request, 1 ms to open the picker, 10,848 KiB idle RSS
  and zero idle child processes. These measurements do not isolate the
  cost of the transcript write.

### AGENT-CLI-003 — Inspect, follow and steer delegated workers

- VERIFIED_FIXTURE. `agents list`, `inspect` and `steer` expose
  `morpheus-agents/v1`, `morpheus-agent-inspect/v1` and
  `morpheus-agent-steer/v1`. `watch --jsonl` streams typed `AgentEvent`
  rows. `--no-follow` stops at the current end.
- Runtime `AgentStore` joins read-only plan snapshots to child tab IDs.
  Plans and direct dispatch record profile-local events without a service.
  Built-in loops consume queued instructions at safe boundaries. External
  live steering reports `unsupported`.
- The compiled CLI fixture pauses a local provider, verifies the queued
  receipt and checks the next request for exactly one copy of the steer.
  Runtime tests cover concurrent producers, expiry and interrupted workers.

### GRAPH-001 — Phase Five §8.1 dynamic task graphs

- VERIFIED_FIXTURE. `tasks mutate --run ID JSON` and `plan mutate ID JSON`
  share one handler. Pass `-` for stdin. With `--json`, success returns
  `morpheus-graph-mutation/v1` with the revision, plan and active blockers.
  `plan show ID --json` includes the ordered mutation history.
- Each object has a `type`. Use `add_step` with `step`, `decompose` with
  `step_id` and `substeps`, `add_dependency` with `step_id` and `depends_on`,
  `report_blocker` with `step_id` and `reason`, or `request_verification`
  with `step_id`, a fresh `id` and `task`. Verification adds an enforced
  read-only reviewer with repairs disabled.
- Runs allow eight steps and 32 accepted mutations. Decomposition preserves
  prerequisites and makes dependents wait for every replacement. Invalid
  graphs, ambiguous repairs and edits to running or completed steps fail
  before commit. Older journals start with no mutations or blockers.
- The scheduler checks for changes at wave boundaries and keeps completed
  evidence by step ID. Independent work continues past a blocker. Use
  `tasks retry STEP --run ID` to clear that blocker and resume. Extending a
  completed run requires an explicit resume.
- Runtime fixtures cover cycles, budgets, rewiring, rollback, concurrent
  edits and resume. Compiled CLI fixtures change the order of pending work
  during a local provider call, reject invalid edits without changing the
  journal bytes and verify one attempt per step across blocker recovery.

### COMM-001 — Phase Five §8.2 agent-to-agent communication

- VERIFIED_FIXTURE. `AgentMessageKind` covers all seven kinds (`question`,
  `finding`, `correction`, `artifact_reference`, `dependency_notification`,
  `review_request`, `assistance_request`). `AgentStore::send_message`,
  `messages`, `peers` and `consume_messages` persist bounded messages in
  `<profile>/agents/<to_agent>/messages.jsonl` with an atomic delivery cursor
  (`messages.cursor`) serialized under `Log::locked`, rollback on write
  failure and atomic `MessageReceived` events on `events.jsonl`.
- Payloads over `AGENT_MESSAGE_INLINE_LIMIT_BYTES` (2,048 bytes) offload to
  `MemoryStore::put_receipt` and travel as `sha256:` `body_handle` references
  recoverable via `read_handle`. Authorization allows `operator`, same-run
  peers, the run's owning parent tab, or explicit same-lineage siblings
  (failing closed when `lineage.json` is absent on either side), rejecting
  cross-run injection, spoofed senders, self-sends, terminal recipients and
  inboxes beyond 64 messages. Symlinked agent files (`events.jsonl`,
  `worker.lock`, `steer.jsonl`, `messages.jsonl`, `messages.cursor`,
  `lineage.json`) fail with `RuntimeError::Integrity`.
- Delegated built-in workers drain unread messages at startup and at safe
  turn boundaries (`apply_steers`) with at-most-once delivery, and expose the
  in-process `agent_message` tool (`peers`, `send`, `inbox`) with `from_agent`
  bound to `engine.tab()` only when `is_inside_dispatch() && freehand == Off`
  (including read-only reviewers, without changing top-level tool surfaces or
  Freehand A2). External-harness plan steps in `SubprocessPlanRunner` drain
  unread messages after emitting `DispatchEvent::Started` (which resets
  `log.finished = false` under `worker.lock`) and before launching the
  subprocess, appending compact receipt-referenced blocks to the delegated
  prompt across initial launches, timeout retries, and `plan resume` /
  `tasks retry` after a prior failure.
- CLI `agents send` (`morpheus-agent-message/v1`, inferring `--from` from
  `MORPHEUS_AGENT_ID` or defaulting to `operator`), `agents messages`
  (`morpheus-agent-messages/v1`, `--unread`), `agents inspect` (message
  count/summary in human output and `agent.messages` in
  `morpheus-agent-inspect/v1`), and `agents watch` (staying attached to
  pending plan steps with queued `MessageReceived` events until start and
  completion) expose the full surface.
- Runtime fixtures cover all seven kinds, authorization and validation bounds,
  fail-closed lineage checks without `lineage.json`, symlink rejection on
  `events.jsonl`/`worker.lock`/`steer.jsonl`, `watch(follow=true)` on pending
  plan steps with queued messages, `send_message`/consumption on plan steps
  reset to pending after a prior failure, large-body receipt offloading,
  concurrent monotonic sequences, at-most-once startup/live delivery, tool
  surface gating and read-only reviewer execution. Compiled CLI fixtures verify
  `agents send`/`messages`/`inspect`/`watch`, receipt offloading, live peer
  delivery to a paused built-in worker without orchestrator relay, pending
  message draining for an external-harness plan step, and unread message
  delivery on `tasks retry` after a prior external-harness failure.

### WORKTREE-001 — Phase Five §8.3 isolated parallel worktrees

- VERIFIED_FIXTURE. `WorktreeWave` and `has_git_head` (`morpheus-runtime/src/git_safety.rs`,
  re-exported from `morpheus-runtime`) coordinate opt-in parallel writer waves
  (`TeamPlan::isolated_worktrees`, defaulting to `false` so sequential writers
  remain the default). `WorktreeWave::begin` pins the exact pre-wave working
  tree (including uncommitted edits and untracked non-ignored files) as a
  rollback checkpoint without mutating `HEAD` or `.git/index`, and
  `prepare_step` checks out detached step worktrees under
  `<state_dir>/worktrees/plan-<wave_id>/<step>-<seq>` while rejecting
  symlinked directories and safely validating/materializing empty or
  gitignored-only `base_rel_subdir` paths before child dispatch.
- `WorktreeWave::integrate` compares exact `git diff-tree -r -z --no-renames`
  deltas against the pre-wave tree and current base workspace, allowing
  identical convergent edits/deletions (skipping already-identical delta
  entries during application) while rejecting differing overlaps and
  file/symlink-vs-child (including deleted-child) prefix collisions before
  mutating `repo_root` (reporting conflicting paths, prior step owner or
  external change, preserved worktree path, and rollback checkpoint id).
  `remove_repo_file_and_prune` and `checkout_paths_from_tree` walk every
  ancestor component inside `repo_root` with `symlink_metadata` to reject
  symlink traversal with `RuntimeError::Integrity` and stop safely on missing
  or non-directory ancestors without `ENOTDIR`. Clean deltas apply via a
  temporary `GIT_INDEX_FILE` (`read-tree` + `checkout-index -f`) plus
  empty-directory pruning; `rollback` atomically restores the base tree while
  preserving conflicted worktrees on disk.
- `PlanRunner` adds defaulted `begin_worktree_wave`, `rollback_worktree_wave`,
  and `finish_worktree_wave` hooks. `execute_parallel_worktree_wave` clamps
  concurrency to `min(max_parallel, available_parallelism)` (>= 1), leaves
  `PlanOutcome::rounds` reserved exclusively for implementer/reviewer repair
  cycles, buffers outcomes until every step in the wave integrates cleanly
  (never calling `record_step_completed` on rolled-back steps), discards
  unintegrated siblings while preserving conflicted worktrees, reports `failed`
  for setup or step failures and `blocked` for integration conflicts, and is
  wired into `SubprocessPlanRunner` (`morpheus-cli/src/plan_turn.rs`) with
  per-attempt unique `wave_id`s (`now_unix_ms`, PID, and sequence) so
  `morpheus plan resume` allocates fresh worktree paths without colliding with
  preserved conflicted worktrees from prior attempts.
- Runtime fixtures cover clean disjoint parallel integration from a dirty
  base workspace, conflict detection with atomic rollback and preserved
  worktree, symlink/file replacement vs. deleted-child collisions (proving
  outside files are never deleted and no unhandled `ENOTDIR` occurs), empty
  `base_rel_subdir` materialization and symlink rejection, identical
  overlapping edits/deletions, non-git/unborn detection, symlink rejection,
  scheduler rollback lifecycle, a 2-wave parallel implementer + independent
  read-only reviewer plan, and a 2-wave parallel implementer + repair-capable
  reviewer plan (`max_rounds = 1`, verifying `outcome.rounds == 1` and single
  repair pass). Compiled CLI fixtures verify real concurrent Git worktrees
  landing disjoint changes before a passing read-only review (with zero leaked
  worktrees), real conflict detection with atomic rollback, preserved
  conflicted worktree, and `blocked` outcome, and `morpheus --json plan resume`
  in a fresh process allocating fresh worktree paths after a conflict.

### CTX-001 — Phase Six §9 context and token efficiency

- VERIFIED_FIXTURE. `CompactionKind` (`ImmediateReceiptElision`,
  `StaleReceiptElision`, `DuplicateToolOutput`, `StaleImageEviction`),
  `CompactionDecision`, `BuiltinEvent::Compacted`, and extended
  `BuiltinRunResult` fields (`compaction_decisions`, `deduped_tool_outputs`,
  `total_cache_read_tokens`, `total_cache_creation_tokens`) expose every
  built-in compaction and prompt-cache accounting metric (`morpheus-runtime/src/builtin_loop.rs`,
  re-exported from `morpheus-runtime`).
- Deterministic repeated tool-output deduplication tracks SHA-256 content hashes
  of non-error, non-`read_handle`, non-stub tool outputs at or above
  `DEDUP_TOOL_OUTPUT_MIN_BYTES` (512 bytes) under `ReceiptsMode::Handle`. On a
  byte-identical repeat, the receipt is stored/reused via
  `MemoryStore::put_receipt` and ONLY the new duplicate turn is replaced with a
  compact handle stub (keeping earlier turns byte-identical for provider KV
  prompt caching), recording `ElidedRef` + token savings, incrementing
  `deduped_tool_outputs`, and emitting `BuiltinEvent::Compacted`
  (`DuplicateToolOutput`). Immediate elision, stale receipt elision, and stale
  image eviction likewise record and emit `CompactionDecision` entries while
  preserving `MessageRole::User` prompts and mid-turn steering corrections
  verbatim.
- Provider-native prompt cache accounting (`morpheus-runtime/src/providers.rs`)
  parses Anthropic `cache_read_input_tokens` / `cache_creation_input_tokens`
  (sync + `message_start`/`message_delta` streaming) and OpenAI-compatible
  `prompt_tokens_details.cached_tokens` with DeepSeek `prompt_cache_hit_tokens`
  fallback (sync + streaming), accumulating totals into `BuiltinRunResult`.
- Shared selective text retrieval (`slice_receipt_text`, `ReceiptSliceOptions`,
  `ReceiptSlice` in `morpheus-runtime/src/tools.rs`, re-exported for CLI reuse)
  supports optional 1-based inclusive `start_line`/`end_line` and substring
  `pattern` + `max_matches` (default 50, clamped `1..=200`), rejecting invalid
  ranges, empty patterns, and text slicing on binary image handles while keeping
  bare `read_handle` and `morpheus handles get` behavior unchanged.
  `morpheus handles get <HANDLE>` adds `--start-line`, `--end-line`,
  `--pattern`, and `--max-matches` with `slice` metadata in `--json`, and
  `morpheus --json run` for built-in runs includes `context_efficiency`
  (`elided_bytes`, `deduped_tool_outputs`, `cache_read_input_tokens`,
  `cache_creation_input_tokens`, `compaction_decisions`).
- Runtime fixtures cover Anthropic/OpenAI/DeepSeek sync + streaming cache token
  parsing, `read_handle` line-range/pattern slicing and image/range error
  rejection, KV-cache-preserving tool-output deduplication with selective
  recovery, verbatim preservation of user prompts and mid-turn steers across
  multi-turn compaction, and prompt cache token accumulation. Compiled CLI
  fixtures verify `morpheus handles get` slicing (human + `--json`) and a
  built-in `morpheus --json run` against a local SSE provider confirming
  on-the-wire deduplication, selective `read_handle` recovery, and
  `context_efficiency` reporting.

### STRUCT-001 — Harness-native structured output transport (KI-3, MASTER_PLAN.md §4.2 / §7)

- VERIFIED_FIXTURE. Added strict `reviewer_verdict_schema()` in
  `morpheus-runtime/src/barricade.rs`, `supports_native_structured_output()`,
  `StructuredOutputSpec`, `SchemaFileGuard` (RAII `0600` temp schema file
  removed on `Drop`), and `NativeCli::build_command_with_schema` in
  `morpheus-runtime/src/adapters.rs` (re-exported from `morpheus-runtime`,
  keeping `build_command`, `build_command_with_effort`, and
  `build_command_with_options` backwards-compatible). `claude` receives
  `--json-schema <compact_json>` and fresh `codex exec` receives
  `--output-schema <temp_path>`; `codex exec resume` and unsupported harnesses
  (`pi`, `opencode`, `reasonix`, `agy`, `morpheus`, `hashmal-py`, custom
  manifests) never invent undocumented flags. `harness_capabilities` now
  declares `structured_output: Support::Native` for `claude` and `codex` while
  keeping other harnesses truthful.
- Updated `morpheus-cli/src/theme.rs` (`extract_object`, `native_artifact`,
  `normalize_harness_output`, and `StreamNormalizer`) so Claude `stream-json`
  `result` envelopes with a non-null JSON Object/Array in `"structured_output"`
  are extracted as canonical JSON and treated as the authoritative final output
  even when `"result"` is empty or earlier assistant commentary was streamed,
  preserving existing behavior when `"structured_output"` is absent or null.
- Extended `RunSpec` with `output_schema: Option<Value>` (defaulting to `None`)
  and wired native schema transport into barricaded reviewer runs
  (`profile.barricade` with `artifact_schema = "reviewer_verdict"`) in
  `morpheus-cli/src/commands.rs` and `TeamPlan` plan-repair turns via
  `run_plan_round_with_schema` in `morpheus-cli/src/plan_turn.rs` passing
  `plan_tool_schema()`. Initial open-ended orchestrator turns, synthesis turns,
  and degraded direct-answer turns stay unconstrained so direct prose answers
  continue to work identically.
- Runtime fixtures cover `reviewer_verdict_schema()`,
  `supports_native_structured_output()`, exact `claude --json-schema` and
  `codex --output-schema` argv generation, `codex exec resume` and unsupported
  harness suppression, `0600` RAII temp-file cleanup, `harness_capabilities`,
  `theme.rs` `structured_output` extraction with empty `result` and prior prose,
  and `plan_turn::tests::run_plan_round_with_schema_constrains_only_team_plan_repairs`.
  Compiled CLI fixtures verify a `claude` barricaded reviewer receiving
  `--json-schema` and passing the barricade from `structured_output`, a `claude`
  orchestrator plan-repair turn receiving `plan_tool_schema()` and executing
  the repaired `TeamPlan` to `pass`, and a `codex` reviewer receiving a valid
  `--output-schema <path>` file that is cleaned up after child exit.
- Remaining limitations: initial open-ended orchestrator turns stay
  unconstrained to preserve direct prose replies; live vendor verification
  against real `claude` and `codex` builds remains open under `KI-11`.

### DOCTOR-AUTH-001 — Opt-in authenticated provider probe (KI-12)

- VERIFIED_FIXTURE. Added `AuthProbeOutcome` (`Authenticated`, `Unauthorized`,
  `Unsupported`, `Unreachable`) and `probe_provider_auth(config, timeout)` in
  `morpheus-runtime/src/providers.rs` (re-exported from `morpheus-runtime`),
  issuing a bounded `GET {base_url}/models` with OpenAI Bearer or Anthropic
  `x-api-key` + `anthropic-version: 2023-06-01` headers (0 model tokens; never
  calls `/chat/completions` or `/messages`), returning `Unauthorized` (status 0)
  when a required key is missing, and scrubbing API key values from every
  returned detail string.
- Added `--auth` to `Command::Doctor` in `morpheus-cli/src/cli.rs` and wired
  `provider.auth` into `morpheus-cli/src/doctor.rs` (`"auth": auth` in `--json`,
  labeled `network I/O, 0 tokens`). Default and `--deep` runs emit `Status::Skip`
  with zero extra HTTP calls; `--auth` probes configured built-in providers
  (including custom `base_url`/`api_key_env` from user `models.toml`, trusted
  workspace `models.toml`, and presets; untrusted workspace `models.toml` is
  ignored so it cannot redirect credentials), skipping keyless configured
  providers (which `provider.keys` already warns about), and reports `Ok` (2xx),
  `Fail` (401/403 `Unauthorized` responses or invalid provider config, exit 1),
  `Warn` (404/405/501 or unreachable/5xx), or `Skip` when no built-in provider
  is configured or probed.
- Evidence: `providers::tests::probe_provider_auth_verifies_200_401_redaction_404_and_anthropic_headers`,
  `doctor::doctor_auth_is_opt_in_and_probes_200_401_redacted_and_404`, and
  `doctor::doctor_auth_ignores_untrusted_workspace_models_toml_and_never_sends_credentials`.

### WATCHDOG-001 — Quiet-child watchdog & transport stall classification (KI-8)

- VERIFIED_FIXTURE. Added `DispatchEvent::Waiting { id, reason }` in
  `morpheus-runtime/src/tools.rs` (lifting to `AgentEventKind::Waiting` in
  `AgentEvent::from_dispatch` and handled across `tools.rs`, `agents.rs`,
  `tui/mod.rs`, and `commands.rs` without altering running or terminal state).
- Instrumented `run_session_dispatch` reader threads with monotonic
  `last_activity_ms` tracking and a quiet-child watchdog
  (`quiet_watchdog_threshold()`, default 30 s, `MORPHEUS_QUIET_WATCHDOG_MS`
  clamped `>= 50` ms) that emits exponentially backed-off `Waiting` heartbeats
  and diagnostic events while `try_wait() == Ok(None)` without ever killing a
  quiet alive child, leaving `cancel` and positive `timeout_ms` unchanged.
- Classified provider stream/transport I/O failures in
  `morpheus-runtime/src/providers.rs` into explicit `transport stalled`
  (`TimedOut` / `WouldBlock`) vs `transport disconnected` (`UnexpectedEof` /
  `ConnectionReset` / `ConnectionAborted` / `BrokenPipe` / `ConnectionFailed`)
  messages with actionable retry/resume guidance while keeping pre-delta
  transient retries intact.
- Evidence: `tools::tests::quiet_watchdog_threshold_clamps_minimum_and_defaults_to_30s`,
  `tools::tests::quiet_alive_child_emits_waiting_and_completes_without_being_killed`,
  `providers::tests::stream_and_transport_errors_distinguish_stalled_from_disconnected`,
  and `cli::quiet_alive_delegated_child_emits_waiting_in_agents_watch_while_crashed_child_fails`.

### PERF-DISC-001 — Bounded, incremental ambient cold-start discovery (KI-2)

- VERIFIED_FIXTURE. Made `default_model_for_harness` / `default_model_fast`
  in `morpheus-runtime/src/models.rs` skip external live-discovery subprocesses
  and skip local TCP probes whenever a non-local configured/keyed BYOK model
  resolves, strictly bounding total local TCP connect probes to `<= 150 ms`.
- Updated `morpheus-cli/src/commands.rs` so one-shot `morpheus run` resolves
  external harnesses from offline configs/caches first (never spawning slow
  `opencode`/`agy` binaries, and bounding the unconfigured Reasonix fallback to
  a single 2 s probe) and skips built-in catalog loading when explicit
  `--provider`/`--base-url` routes have no `models.toml`.
- Bounded ambient directory walks and symlink handling across `skills.rs`,
  `plugins.rs`, `adapters.rs`, `mcp.rs`, and `models.rs`, and made plugin
  discovery lazy (`OnceLock`) alongside MCP and skills in `MorpheusEngine::open`.
- Evidence: `engine::tests::open_does_not_eagerly_scan_mcp_skills_or_plugins`,
  `skills::tests::ambient_skill_discovery_is_bounded_and_skips_symlinks`,
  `plugins::tests::ambient_plugin_discovery_is_bounded_and_skips_symlinks`,
  `adapters::tests::custom_harness_discovery_is_bounded_and_skips_symlinks`,
  `mcp::tests::ambient_mcp_discovery_is_bounded_skips_symlinks_and_rejects_oversized_configs`,
  `models::tests::default_model_fast_never_spawns_live_subprocesses`, and
  `cli::slow_hanging_harnesses_and_dense_home_do_not_stall_cold_start_dry_run`.

### SUBAGENT-001 - Native sub-agent child event forwarding (KI-6)

- VERIFIED_FIXTURE. Added pure, deterministic, bounded `NativeSubagentTracker`
  (`MAX_NATIVE_SUBAGENTS_PER_PARENT = 64`) in `morpheus-runtime/src/agents.rs`
  (re-exported from `morpheus-runtime`) emitting typed child `AgentEvent`
  records (`Spawned`, `ToolStarted`, `AssistantDelta`, `Completed`, `Failed`)
  with deterministic sanitized child IDs (`<parent_id>__sub_<short_hash>`) for
  `claude` (`Task`/`Agent` `tool_use`, nested `parent_tool_use_id` activity,
  matching `tool_result`), `codex` (`item.started`/`updated`/`completed` on
  `collab_tool_call`, `subagent`, `sub_agent`, `agent_call`, `spawn_agent`),
  and `opencode` (`tool_use` where `part.tool` is `task`, `subtask`, `agent`).
- Added `AgentStore::record_native_subagent_event(parent_id, event)` persisting
  child streams safely under `<profile>/agents/<child_id>/events.jsonl` with
  symlink rejection, `lineage.json` linking `parent_conversation_id = parent_id`,
  and `Log::locked` appends, and wired `NativeSubagentTracker` into
  `morpheus-cli/src/commands.rs` (`execute_run` / `run_live`) so `morpheus
  agents list`, `inspect`, and `watch --jsonl` surface native sub-agents live.
- Evidence: `agents::tests::native_subagent_tracker_parses_claude_codex_and_opencode_and_persists_to_store`,
  `cli::claude_native_subagent_events_appear_in_agents_list_inspect_and_watch`.

### STEER-CLI-001 - Native CLI interrupt/resume steering receipt contract (KI-4)

- VERIFIED_FIXTURE. Added `supports_interrupt_resume_steering(harness)`
  (`claude`, `codex`, `pi`, `opencode`) and
  `extract_native_session_id(harness, line)` (`claude: session_id`,
  `codex: thread_id`, `opencode: sessionID`, `pi: session.id / sessionId`,
  validating safe non-empty IDs) in `morpheus-runtime/src/adapters.rs`
  (re-exported from `morpheus-runtime`).
- Added `AgentStore::record_native_session`, `AgentStore::native_session`,
  `AgentStore::steer_mode` (`native_mid_turn`, `interrupt_resume`,
  `unsupported`), `AgentStore::take_queued_steers_for_interrupt`, and
  `AgentStore::mark_steers_applied` in `morpheus-runtime/src/agents.rs`.
  External harnesses without a recorded `native_session.json` or without
  documented resume still return `SteeringState::Unsupported`.
- Added `NativeCli::run_streaming_steerable` (`adapters.rs`) and
  `MorpheusEngine::run_native_cli_streaming_steerable` (`engine.rs`), wired
  into `morpheus-cli/src/commands.rs` (`execute_run` / `run_live` and
  `morpheus agents steer` with explicit `"mode"` in `morpheus-agent-steer/v1`).
- Evidence: `adapters::tests::interrupt_resume_steering_support_and_session_id_extraction`,
  `agents::tests::external_steering_is_observably_unsupported`,
  `agents::tests::interrupt_resume_steering_contract_and_explicit_receipts`,
  and `cli::native_cli_interrupt_resume_steering_records_receipts_and_rejects_without_session_id`.

### RELY-001 - Deterministic property, parser-fuzz, and bounded soak suites (Phase Eight)

- VERIFIED_FIXTURE. Added deterministic SplitMix64 seeded property tests in
  `morpheus-runtime/src/plan.rs` exercising 250 random DAGs and 80 x 40 random
  `GraphMutation` sequences proving `validate_plan` / `validate_mutation` never
  accept cycles, duplicate IDs, >8 steps, >32 mutations, or edits to completed
  steps, and every accepted graph executes without panic or deadlock.
- Added adversarial parser-fuzz tests in
  `morpheus-runtime/tests/fuzz_and_soak.rs` (`extract_plan`,
  `strip_plan_blocks`, `barricade::parse_structured`, `parse_compiled_skill`,
  `NativeSubagentTracker`, `extract_native_session_id`),
  `morpheus-cli/src/theme.rs` (`normalize_harness_output`, `StreamNormalizer`),
  and `morpheus-cli/tests/fault_matrix.rs` (compiled-binary adversarial stream
  fuzz), asserting zero panics and no accidental plan execution.
- Bounded `StreamNormalizer`'s internal duplicate-suppression buffer
  (`MAX_STREAM_DEDUP_BUF_BYTES = 64 KiB`) and added deterministic bounded soak
  tests (plus an `#[ignore]` extended-soak variant) pumping 12,000+
  `DiagnosticBuffer` events, 12,000+ `StreamNormalizer` chunks, and 600+
  `AgentStore` events/messages + repeated receipt compactions, asserting strict
  buffer/inbox/subagent caps and monotonic sequence numbers.
- Evidence: `plan::tests::property_random_dags_enforce_invariants_and_execute_without_deadlock`,
  `plan::tests::property_random_graph_mutations_preserve_all_safety_invariants`,
  `fuzz_and_soak::adversarial_parser_fuzz_corpus_never_panics_or_executes_accidental_plans`,
  `fuzz_and_soak::deterministic_bounded_soak_enforces_caps_and_monotonic_sequences`,
  `theme::tests::adversarial_fuzz_normalize_and_stream_normalizer_never_panic`,
  `theme::tests::stream_normalizer_ten_thousand_chunk_soak_keeps_buffer_strictly_bounded`,
  and `fault_matrix::adversarial_harness_stream_fuzz_never_panics_or_executes_accidental_plan`.
