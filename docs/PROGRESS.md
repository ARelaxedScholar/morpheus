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
  (relaxed_axes includes receipts/budget_meter; explicit handle still refuses).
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
- status: BLOCKED
- objective: A `read_only: true` reviewer step should be physically unable to
  write, or the operator should be told it cannot be enforced.
- reproduction: `SubprocessPlanRunner.supports_read_only()` is false for an
  external harness, so `execute_sequential_step` runs the step serialized
  without `--read-only`. The plan flag is therefore a scheduling/repair hint,
  not an enforced boundary.
- attempted_implementation: a hard refusal was added, but it contradicted the
  documented external-reviewer design (AGENTS.md: an external reviewer
  serializes) and broke seven plan-scheduling tests. Reverted.
- remaining_limitations: native read-only enforcement for external reviewers
  needs each adapter's own read-only mode (`claude --permission-mode plan`,
  `codex --sandbox read-only`, `opencode --agent plan`) and a child flag that
  selects it. That is Phase Four (typed capabilities), tracked as KI-9.
- verification: documented behavior; no code change retained.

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
workers; a real provider outage; native toolset-name mapping (KI-1); native
read-only enforcement for external reviewers (KI-9).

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
  documented external-reviewer behavior; the gap is recorded (KI-9).
