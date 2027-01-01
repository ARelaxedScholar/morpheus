# Phase One acceptance

Scenarios from MASTER_PLAN §4.6. "Fixture" means the compiled binary or the
production state machine was driven by a deterministic fake harness/provider;
"live" means a real vendor CLI/provider. Nothing here is claimed live unless
stated.

| # | Scenario | Expected | Evidence | State |
|---|---|---|---|---|
| 1 | Simple implementation | plan → execute → review → synthesize | `cli::external_orchestrator_runs_a_valid_plan_and_synthesizes`; `cli::a_single_complete_unmarked_plan_is_normalized...`; `cli::json_fenced_plan_executes_without_a_repair_turn` | Fixture |
| 2 | Malformed plan | recover with actionable diagnostics | `cli::external_orchestrator_malformed_plan_degrades_after_repairs`; `plan::tests::extract_rejects_bad_json`; `plan::tests::a_single_complete_unmarked_plan...` (prose/embedded repair) | Fixture |
| 3 | Missing target | explain exactly how to configure it | `cli::external_orchestrator_missing_team_target_exits_one_without_dispatch`; `emit_plan_config_missing` prints `/team …` | Fixture |
| 4 | Long-running worker | stay active without arbitrary termination | `cli::a_long_running_silent_worker_is_not_broken_by_an_arbitrary_deadline` (1.25 s silent child, compiled binary); `tools::tests::a_zero_timeout_waits_for_a_long_child...`; `builtin_loop::tests::zero_dispatch_timeout...`; plan steps default `timeout_ms=0` | Fixture (seconds); hours not tested |
| 5 | Silent worker | accurate waiting information | `cli::a_long_running_silent_worker...` (the child emits nothing until it finishes and is not killed); `tui::tests::agent_monitor_keeps_a_silent_worker_starting...`; `AgentRunState::Starting` is not "running" | Fixture (state machine + process) |
| 6 | Crashed worker | detect failure and offer recovery | `cli::pane_eof_returns_the_last_failed_turn_status`; `codex::tests::server_death_mid_turn...`; `tools::tests::a_nonzero_exit_cannot_be_reported_as_ok...`; `cli::failing_plan_step_shows...` | Fixture |
| 7 | Invalid reviewer response | recover or explicitly block | `cli::external_orchestrator_repairs_a_reviewer_verdict`; `barricade::tests::one_surrounding_json_fence...`; `::prose_or_extra_content...`; `cli::reviewer_fenced_json_verdict...` | Fixture |
| 8 | Reviewer requests correction | repair and review again | plan repair-loop tests (`needs_fix`, `read_only_reviewer_needs_fix...`); `SubprocessPlanRunner` repair round | Fixture |
| 9 | User cancellation | stop execution and descendants | `tools::tests::cancellable_dispatch_kills_a_sleeping_child_promptly`; `::a_pre_cancelled_dispatch_never_spawns`; `tui::tests::cancelling_a_plan_stays_busy...` | Fixture |
| 10 | Provider failure | preserve completed work | durable `PlanJournal`; `plan resume` reuses completed steps; synthesis-failure exit test | Partial (no live provider outage) |
| 11 | Parallel reviewers | concurrent where authorized | `plan::tests` parallel read-only wave; `SubprocessPlanRunner::supports_read_only` only for built-in | Fixture |
| 12 | Restart | resume without duplicating completed work | `cli::plan_resume_skips_a_completed_step_and_finishes_the_failed_one` (compiled binary: implementer runs once, failed reviewer retried once); `plan_run` journal tests | Fixture |
| 13 | Harness switch | preserve task identity and context | `handoff` tests; `tui::tests::switch_handoff_queues_recent_turns...`; `resume_foreign_session` tests | Fixture |
| 14 | No delegation needed | answer directly | `cli::external_orchestrator_without_a_plan_answers_directly` | Fixture |
| 15 | Claude/Codex orchestration | run with default profiles | `cli::delegated_codex_and_claude_steps_resolve_unenforceable_profile_axes`; `cli::claude_orchestrator_resolves_default_axes...` | Fixture |

## Defects found and closed in this phase

| ID | Defect | State |
|---|---|---|
| ORCH-001 | Codex app-server progress text swallowed the plan fence | Fixture |
| ORCH-002 | `timeout_ms=0` dispatched in-process with an instant deadline | Fixture |
| ORCH-003 | Fenced reviewer verdict refused as prose | Fixture |
| ORCH-004 | `item.updated` + `item.completed` duplicated agent text | Fixture |
| ORCH-005 | Failing step output hidden; non-zero exit shown as `ok` | Fixture |
| ORCH-006 | Worker shown running before evidence | Fixture |
| ORCH-007 | `json`-fenced plan spent both repair turns | Fixture |
| ORCH-008 | Native CLI targets refused the role profile's axes | Fixture |
| ORCH-011 | `ETXTBSY` could fail a dispatch spawn | Fixture |

## Mandatory final audit answers

- **What did the user want?** Reliable external-harness orchestration: plans
  parse, steps run, reviewers validate, agents are visible honestly, failures
  are visible.
- **Can the user do it?** Yes with the compiled `morpheus` binary for every
  fixture scenario above; live vendor CLIs were unavailable in this
  environment.
- **Tested through the user's interface?** CLI (`morpheus run`, `morpheus
  plan`) black-box and TUI state machine/unit tests in Phase One; PTY-driven
  TUI acceptance was added in Phase Two below.
- **Default settings?** Yes: default profiles now resolve to the target
  adapter; no hidden flags are needed by the operator.
- **Real subprocesses?** Yes: fake harnesses are executed as real child
  processes; the built-in loop uses a real local HTTP server.
- **Outside the happy path?** Malformed plans, fenced verdicts, non-zero exits,
  stale success JSON, silent workers, cancellation, missing targets, duplicate
  transcripts, ETXTBSY.
- **Agent failure / interrupt / restart?** Failure surfaces the child output and
  a non-zero exit; cancellation kills the child; durable runs resume completed
  steps.
- **Latency/tokens?** Release one-shot baseline: 26 ms first content / 26 ms
  turn / 9 MiB RSS with an isolated mock provider; no additional model turn for
  a `json`-fenced plan. Explicit axis relaxation is recorded, not silent.
- **Guarantee weakened?** Explicit CLI axes still refuse; the barricade still
  refuses prose; a plan-declared `read_only` external reviewer is serialized
  but not physically enforced (KI-9, pre-existing documented compromise).
- **What remains unverified?** Live Claude/Codex/Pi/OpenCode/ACP runs;
  multi-hour workers; real provider outages (PTY-driven TUI sessions were
  subsequently added in Phase Two below, and native toolset-name mapping was
  verified in fixtures in Phase Four).

## Phase Two / assurance evidence (2026-12-12)

The executable, machine-readable map of every tested capability is
`docs/acceptance.json`, enforced by `tests/registry.rs`. New PTY-driven
acceptance adds evidence that the Phase One table could not provide:

| Scenario | New evidence through the real terminal |
|---|---|
| Startup / responsiveness | `startup::the_pane_reaches_an_interactive_frame...` |
| Conversation persistence + content search | `conversation::a_conversation_survives_exit...` |
| Session scale / child separation | `session_discovery::...` (2,000 primaries + 300 children) |
| Session retrieval at 10k / exact id | `fault_matrix::ten_thousand_newer_sidechains...` (10,000 newer sidechains + oldest primary) |
| Large-content search / latest-message excerpt | `fault_matrix::content_search_spans_the_whole_large_session...` (850 KiB, middle/end + latest message) |
| Limit after filtering / explicit incompleteness | `fault_matrix::result_limits_apply_after_filtering...` |
| Plan card → accept → subprocesses | `tui_plan::...` |
| Live monitor + steering | `sub_agent_monitor::...` |
| Cancellation / cleanup | `cancel_cleanup::...` |
| Interrupted recovery | `recovery::...` (SIGKILL then `plan resume`) |
| Harness/model switching | `harness_switch::...` |
| Reviewer barricade | `reviewer_barricade::...` |
| Transport faults | `orchestration_transport::...` (valid, duplicate, partial, truncated, malformed+repair, delayed) |
| Diagnostics | `doctor::...` |

Audit, layer design, mutation evidence and honesty boundaries:
`docs/ASSURANCE.md`. Release numbers: `docs/PERFORMANCE.md`.

## Stabilization — feature freeze (2026-12-12)

Existing functionality audited through the compiled binary, real PTY and the
installed harness catalogs. Live provider turns remain unavailable in this
environment, so these are fixture/compiled-binary evidence unless stated.

| Defect | Reproduction | Fix | Evidence | State |
|---|---|---|---|---|
| STAB-001 harness rejected an auto-selected model | `run --role free --harness reasonix` sent `deepseek-v4.1-pro`; TUI started on `deepseek-flash/deepseek-v4-flash`; Reasonix: `unknown model` | live priority catalog + TUI reconciliation; CLI harness/model resolution; cached resolved catalog; model-failure hint | `cli::explicit_harness_uses_that_harnesses_model_catalog`, `cli::reasonix_corrects_a_model_its_live_catalog_does_not_offer`, `tui::tests::live_catalog_reconciliation_keeps_listed_models_and_adopts_the_default`, PTY startup | Fixture + installed-harness catalog |
| STAB-002 unreviewed plan claimed `pass` (KI-7) | implementer-only plan had `status=pass`, `verdict=null` | distinct `unverified` status; journal completed; exit 0 | `cli::a_plan_without_a_reviewer_reports_unverified_not_pass` | Fixture |
| STAB-003 malformed profile had no path | `invalid profile: … line 1, column 6` | error names the profile file | `profiles::tests::a_malformed_profile_error_names_the_file` | Fixture |
| STAB-004 doc/CLI drift | `verify cmd` README example missed `--artifact`; `gdr_ccs` rejected | README + help; accepting both spellings | `cli::edg_axis_accepts_the_spec_and_cli_spellings` | Fixture |
| STAB-005 fast quit lost the last turn | PTY resume-content search flaked under load | join transcript appends on exit/`/resume`; ordered prefs flush; partial checkpoint | `conversation::…` (10 consecutive runs), `tui::tests::flush_transcript_writes_waits_for_a_pending_append`, `flush_persist_queue_applies_earlier_writes` | Fixture |

The fixture suite is green; a live vendor/provider run is still required for
`VERIFIED_LIVE` (KI-11).

## Session retrieval and built-in performance — 2026-12-13

| Path | Checked behavior | Evidence |
|---|---|---|
| Filtered resume | Enter and a real mouse click resume the displayed reviewer. The CLI reports the effective child filter even for an empty result. | `session_discovery`, `session_resume` |
| Streamed sessions | An out-of-order refresh preserves the row lookup. Changing a harness filter invalidates stale body hits. Impossible dates remain searchable. | `tui::tests`, `sessions::tests` |
| Built-in tools | Mixed success and failure retain call order across the eight-call boundary. Grants and custom filters still apply. Both freehand previews retain their request hashes. | `builtin_loop::tests`, `tools::tests`, paired CLI dry runs |
| Dispatch and handoff | A supervisor receives a worker result, then the operator switches from Morpheus to Pi and sees a sealed packet. | `perf_release::worker_and_harness_switch` |
| Cancellation | The worker starts, its command appears in the monitor, Ctrl+C reaps the process and the monitor reports cancellation. | `cancel_cleanup` |

The locked workspace run passed 878 tests including the three Edelweiss
checks. Six tests were opt-in. The five performance reports ran separately
against release code. The authenticated Codex app-server test remains
unrun. See [release measurements](PERFORMANCE.md) for sample sizes, the
unchanged search budget and remaining live and long-duration checks.
