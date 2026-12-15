# Known issues

Open, reproducible problems that are not fixed in this phase. Each entry says
what a user sees, the workaround, and what would make it done. A resolved entry
keeps its identifier and history and adds a **Resolved** record.

## KI-1 — Writing roles pass Morpheus toolset names to native allowlists (RESOLVED — VERIFIED_FIXTURE)

- **Resolved:** Phase Four (unreleased typed-capability work), fixture-verified.
  A writing role's toolsets are now translated by
  `map_toolsets_to_native_tools` into the harness's documented allowlist
  vocabulary before `--allowedTools` / `--allowed-tools` / `--tools` is built.
  Internal toolsets (`dispatch`, `skills`, `memory`, `marks`, `mcp`) are never
  forwarded, read-only planners still use `read_only_native_tools`, and a
  harness without a documented flag receives no names at all.
- **Symptom (historical):** an implementer on a native CLI could receive
  `--allowedTools file,search,terminal,skills` (Morpheus vocabulary) instead of
  the harness's own names (`Read`, `Edit`, `Bash`, …). A strict harness could
  reject the command or ignore the list.
- **Scope (historical):** writing roles on `claude`; read-only roles already
  used `read_only_native_tools`. `codex`/`opencode` have no allowlist flag and
  receive an empty list.
- **Evidence:** `adapters::tests::map_toolsets_to_native_tools_translates_morpheus_vocabulary`
  exercises the exact `claude`, `reasonix` and `pi` names, drops the internal
  toolsets, resolves the `builtin` alias, preserves already-native names, and
  asserts that `codex`, `opencode`, `agy`, `hashmal-py` and `morpheus` emit an
  empty list. `adapters::tests::harness_capabilities_covers_all_registered_harnesses`
  proves every registry entry and alias resolves to a declared matrix.
  `cli::claude_implementer_dry_run_maps_toolsets_to_native_names` asserts the
  compiled binary's dry-run argv is
  `Bash,Read,Grep,Glob,LS,Edit,Write,WebFetch,WebSearch` and contains none of
  `file`, `terminal` or `memory`; the `pi` dry-run expectation is
  `read,grep,find,ls,bash`.
- **Remaining harness-native tool-name gaps:**
  - Only `claude`, `reasonix` and `pi` publish a documented tool allowlist, so
    only those three have a typed map.
  - `codex`, `opencode`, `agy`, `hashmal-py` and custom manifests without
    `allowed_tools_flag` receive an empty list; Morpheus deliberately does not
    invent a flag or names for them.
  - `web` has no documented equivalent in the mapped `reasonix` and `pi`
    vocabularies and is dropped there; `claude` maps it to
    `WebFetch`/`WebSearch`.
  - A custom or newly registered manifest that uses its own tool names must
    supply already-native names; unknown names are preserved verbatim rather
    than translated.
  - ACP transports still expose no native tool allowlist (KI-9 covers their
    read-only posture).
- **Done when (historical acceptance):** a typed per-harness toolset map drives
  the flag and a fixture proves the exact argv. Owner: Phase Four.

## KI-2 — Cold start can be dominated by ambient discovery (RESOLVED — VERIFIED_FIXTURE)

- **Resolved:** bounded, incremental ambient discovery, fixture-verified.
  - `default_model_for_harness` / `default_model_fast` never spawn external
    live-discovery subprocesses (`opencode models`, `reasonix doctor`, `agy
    models`), skip local TCP probes whenever a non-local configured/keyed BYOK
    model already resolves, and strictly bound total local TCP reachability
    probes to `<= 150 ms` across all resolved addresses.
  - One-shot `morpheus run` resolves external harnesses from offline config and
    cached catalogs first (never spawning slow `opencode`/`agy` binaries, and
    only falling back to a single 2 s bounded Reasonix probe when no local
    config or cache exists), and skips built-in catalog loading when explicit
    `--provider`/`--base-url` routes have no `models.toml` override.
  - Ambient directory walks in `skills.rs` (`MAX_SKILL_DISCOVERY_DEPTH = 2`,
    `MAX_SKILL_ENTRIES_PER_ROOT = 256`, `MAX_SKILL_DISCOVERY_FILES = 1024`,
    `MAX_SKILL_PLUGIN_DIRS = 128`), `plugins.rs`
    (`MAX_PLUGIN_DISCOVERY_DEPTH = 1`, `MAX_PLUGIN_MANIFEST_FILES = 128`),
    `adapters.rs` (`MAX_HARNESS_DISCOVERY_DEPTH = 1`,
    `MAX_HARNESS_MANIFEST_FILES = 128`), `mcp.rs` (`MAX_MCP_PLUGIN_DIRS = 128`),
    and `models.rs` (`MAX_CLAUDE_CATALOG_FILES = 64`) enforce explicit entry,
    depth, and file-size caps and skip symlinks.
  - `MorpheusEngine::open` initializes MCP, skills, and plugins lazily
    (`OnceLock`), paying zero ambient scan cost when a command or role does not
    use them.
- **Symptom (historical):** with the operator's real `HOME`, the first one-shot
  turn took 10,050 ms and ~144 MiB RSS; with an isolated `HOME` the same turn
  took 26 ms and ~9 MiB. The difference was harness/MCP/model discovery, not
  the loop.
- **Evidence:** `engine::tests::open_does_not_eagerly_scan_mcp_skills_or_plugins`,
  `skills::tests::ambient_skill_discovery_is_bounded_and_skips_symlinks`,
  `plugins::tests::ambient_plugin_discovery_is_bounded_and_skips_symlinks`,
  `adapters::tests::custom_harness_discovery_is_bounded_and_skips_symlinks`,
  `models::tests::default_model_fast_never_spawns_live_subprocesses`, and
  `cli::slow_hanging_harnesses_and_dense_home_do_not_stall_cold_start_dry_run`
  (compiled binary; hanging fake `opencode`/`agy`/`reasonix` on `PATH` plus a
  dense ambient `HOME` complete four cold-start `--dry-run` invocations quickly
  with zero invocations of the slow binaries).
- **Done when (historical acceptance):** discovery is incremental and bounded,
  and the cold-start budget is measured per configuration. Owner: Phase Zero
  follow-up.

## KI-3 — No harness-native structured plan output (RESOLVED — VERIFIED_FIXTURE)

- **Resolved:** Phase Four (native structured-output transport, §4.2 / §7),
  fixture-verified. Harnesses with an official documented CLI JSON-schema flag
  now receive typed JSON Schemas natively via
  `NativeCli::build_command_with_schema` (`claude --json-schema <json>` and
  `codex --output-schema <file>` backed by an RAII `0600` `SchemaFileGuard`
  that cleans up the temporary file on `Drop`):
  - **Barricaded reviewer runs** (`profile.barricade == true` with
    `artifact_schema = "reviewer_verdict"`) transport
    `reviewer_verdict_schema()` automatically on `claude` and `codex`.
  - **Plan-repair turns** (`run_plan_round_with_schema` when repairing a
    malformed or prose-wrapped `TeamPlan`) transport `plan_tool_schema()`
    natively on `claude` and `codex`, while initial open-ended orchestrator
    turns, synthesis turns, and degraded direct-answer turns stay unconstrained
    so direct prose answers continue to work identically.
  - Claude `stream-json` `result` envelopes carrying a non-null JSON
    Object/Array in `"structured_output"` are extracted authoritatively in
    `theme::extract_object`, `theme::native_artifact`,
    `theme::normalize_harness_output`, and `theme::StreamNormalizer`, replacing
    any earlier streamed commentary even when `"result"` is empty.
  - `harness_capabilities` now declares `structured_output: Support::Native`
    for `claude` and `codex`, while `supports_native_structured_output` returns
    `false` for harnesses without a documented CLI schema flag (`pi`,
    `opencode`, `reasonix`, `agy`, `morpheus`, `hashmal-py`, custom manifests)
    and for `codex exec resume`, never inventing undocumented flags.
- **Symptom (historical):** plans and reviewer verdicts traveled only as
  assistant text; harnesses with native JSON-schema CLI flags were not given
  typed schemas, and Claude `structured_output` result envelopes were not
  extracted when `"result"` was empty or preceded by commentary.
- **Evidence:** `barricade::tests::reviewer_verdict_schema_is_strict_and_matches_struct_contract`,
  `adapters::tests::supports_native_structured_output_matches_documented_flags_only`,
  `adapters::tests::build_command_with_schema_transports_native_flags_and_cleans_temp_files`,
  `adapters::tests::harness_capabilities_covers_all_registered_harnesses`,
  `theme::tests::claude_structured_output_result_is_authoritative_over_empty_result_and_prior_prose`,
  `plan_turn::tests::run_plan_round_with_schema_constrains_only_team_plan_repairs`,
  `cli::claude_reviewer_receives_json_schema_and_extracts_structured_output`,
  `cli::claude_orchestrator_plan_repair_uses_native_json_schema_and_structured_output`,
  and `cli::codex_reviewer_receives_output_schema_file_and_cleans_it_up`.
- **Remaining limitations:** initial open-ended orchestrator turns stay
  unconstrained so direct prose replies still work without forcing a plan;
  harnesses without a documented CLI JSON-schema flag (`pi`, `opencode`,
  `reasonix`, `agy`, custom manifests) and `codex exec resume` stay on
  prompt/parser handling; live vendor verification against authenticated
  `claude` and `codex` builds remains open under `KI-11`.
- **Done when (historical acceptance):** an adapter exposes a schema/tool for
  the plan and uses it when available. Owner: Phase Four.

## KI-4 - Steering is emulated on native CLIs (RESOLVED - VERIFIED_FIXTURE)

- **Resolved:** Phase Two / Batch 2 (`STEER-CLI-001`), fixture-verified.
  Resumable native CLIs (`claude`, `codex`, `pi`, `opencode`) now implement a
  verified interrupt/resume steering contract with explicit `SteeringState`
  receipts:
  - `supports_interrupt_resume_steering(harness)` and
    `extract_native_session_id(harness, line)` in
    `morpheus-runtime/src/adapters.rs` extract and validate documented native
    session/thread IDs (`claude`: `session_id`, `codex`: `thread_id`,
    `opencode`: `sessionID`, `pi`: `session.id` / `sessionId`), rejecting
    empty, whitespace, flag-injecting, or path-traversing values.
  - `AgentStore::record_native_session`, `AgentStore::native_session`,
    `AgentStore::steer_mode` (`native_mid_turn`, `interrupt_resume`, or
    `unsupported`), `AgentStore::take_queued_steers_for_interrupt`, and
    `AgentStore::mark_steers_applied` persist atomic `native_session.json`
    metadata (with symlink rejection) and enforce explicit `queued ->
    delivered -> applied` (or `rejected` on resume spawn failure) transitions.
    An external harness without an active recorded `native_session.json`, or a
    non-resumable harness, still returns `SteeringState::Unsupported`.
  - `NativeCli::run_streaming_steerable` (wired into `execute_run` for
    monitored resumable native CLIs) records the first observed native session
    ID, polls non-blockingly for queued steers during streaming, cleanly
    interrupts the running child process group, spawns the resumed turn via
    `build_command_with_schema(..., Some(&session_id), ...)` with the steering
    instruction, and records `Applied` only after the resumed child spawns.
  - `morpheus agents steer` reports explicit `"mode"` in
    `morpheus-agent-steer/v1` JSON and human output.
- **Symptom (historical):** `/steer` on external native CLIs returned
  `unsupported` or had no verified interrupt/resume receipt contract on the
  delegated streaming runner.
- **Evidence:** `adapters::tests::interrupt_resume_steering_support_and_session_id_extraction`,
  `agents::tests::external_steering_is_observably_unsupported`,
  `agents::tests::interrupt_resume_steering_contract_and_explicit_receipts`,
  and `cli::native_cli_interrupt_resume_steering_records_receipts_and_rejects_without_session_id`
  (compiled binary; proves `mode=interrupt_resume`, `state=queued`,
  `--resume <sid>` + redirect argv, `queued -> delivered -> applied` in
  `agents watch --jsonl --no-follow`, and negative `unsupported` without a
  recorded session ID).
- **Remaining limitation:** native CLIs still do not expose mid-turn injection
  without interrupting the active turn, so `harness_capabilities` keeps
  `steering: Support::Emulated`; live vendor verification remains under `KI-11`.
- **Done when (historical acceptance):** the harness exposes mid-turn steering,
  or the adapter has a verified interrupt/resume contract with a receipt.
  Owner: Phase Two.

## KI-5 — Native ACP session reload (RESOLVED — VERIFIED_FIXTURE)

- **Historical symptom.** Opening an ACP conversation always started a new
  session with a compact handoff, even when the server could restore it.
- **Resolved.** The `/resume` picker and interactive tab restart use
  `session/load` for a known id on the matching ACP harness when it advertises
  `loadSession`. The pane confirms native reload, keeps the local transcript
  visible and sends only the new prompt. Missing ids, unsupported servers
  and failed loads show the fallback reason and queue one sealed handoff
  for a fresh session.
- **Evidence.** `morpheus-cli/tests/acp_resume.rs` drives the compiled pane
  through a PTY with a recording ACP server. It checks Agy and Reasonix ids,
  restart, a prompt queued during load, the first two prompt bodies and
  fallback after rejection or disconnect. Runtime tests
  `acp_resume_only_attaches_on_a_confirmed_load` and
  `acp_resume_ids_are_bound_to_the_last_reply_and_matching_harness` cover
  malformed replies and stale or mismatched bindings.
- **Remaining live verification.** Reopen a real saved conversation in each
  authenticated `agy acp` and `reasonix acp` build. Record the advertised
  capability and confirm that the next turn recalls earlier context, or
  that the pane reports the expected handoff when reload is unavailable.

## KI-6 - Native sub-agents are mostly invisible (RESOLVED - VERIFIED_FIXTURE)

- **Resolved:** Phase Two / Batch 2 (`SUBAGENT-001`), fixture-verified.
  - Added pure, deterministic, bounded `NativeSubagentTracker` in
    `morpheus-runtime/src/agents.rs` (re-exported from `morpheus-runtime`)
    tracking up to `MAX_NATIVE_SUBAGENTS_PER_PARENT` (64) children per parent
    with deterministic sanitized IDs (`<parent_id>__sub_<short_hash>`) and
    UTF-8-safe truncated summaries/outputs:
    - `claude` (`stream-json`): detects `Task` / `Agent` `tool_use` blocks,
      forwards nested `parent_tool_use_id` tool and delta activity, and closes
      on matching `tool_result` (`Completed` or `Failed` from `is_error`).
    - `codex` (`exec --json`): detects `item.started` / `item.updated` /
      `item.completed` for `collab_tool_call`, `subagent`, `sub_agent`,
      `agent_call`, and `spawn_agent`.
    - `opencode` (`run --format json`): detects `tool_use` where `part.tool`
      is `task`, `subtask`, or `agent` (`running`, `completed`, `error`).
  - Added `AgentStore::record_native_subagent_event(parent_id, event)`
    persisting child events safely under `<profile>/agents/<child_id>/events.jsonl`
    with symlink rejection, `lineage.json` linking
    `parent_conversation_id = parent_id`, and `Log::locked` monotonic
    appends, so `morpheus agents list`, `inspect`, and `watch --jsonl` surface
    native sub-agents automatically.
  - Wired `NativeSubagentTracker` into `morpheus-cli/src/commands.rs`
    (`execute_run` / `run_live`) for live `claude`, `codex`, and `opencode`
    streaming turns.
- **Symptom (historical):** a Claude/Codex/OpenCode harness could spawn its
  own child agents while Morpheus saw only parent tool activity or nothing.
- **Evidence:** `agents::tests::native_subagent_tracker_parses_claude_codex_and_opencode_and_persists_to_store`,
  `fuzz_and_soak::adversarial_parser_fuzz_corpus_never_panics_or_executes_accidental_plans`,
  `fuzz_and_soak::deterministic_bounded_soak_enforces_caps_and_monotonic_sequences`,
  and `cli::claude_native_subagent_events_appear_in_agents_list_inspect_and_watch`
  (compiled binary verifying `agents list --json`, `inspect --json`, and
  `watch --jsonl --no-follow`).
- **Remaining limitation:** visibility depends on the child events each vendor
  CLI emits on its JSONL stream (`harness_capabilities` keeps
  `subagents: Support::Partial`); live vendor verification remains under `KI-11`.
- **Done when (historical acceptance):** each adapter forwards native child
  events into the universal event interface. Owner: Phase Two.

## KI-7 — Plan without a reviewer reports `pass` (RESOLVED — VERIFIED_FIXTURE)

- **Resolved:** stabilization phase (feature freeze), fixture-verified. A plan
  whose steps all succeeded but that never ran a reviewer step now reports
  `plan.status="unverified"` with `verdict: null`. A reviewer verdict (or a
  reviewer step in the outcome) is required for `pass`. The durable journal
  records the run as `completed` (there is nothing to resume), and the CLI still
  exits `0` because execution succeeded; scripts that need proof of review must
  read the distinct status (or use `edelweiss_verify`/`morpheus verify`).
- **Symptom (historical):** a plan containing only implementer steps had no
  PASS verdict but `plan_status` returned `pass` because every dispatched step
  succeeded, so a script that only read `status` could mistake execution for
  verification.
- **Evidence:** `plan::tests::plan_status_treats_a_stopped_dispatch_as_failed`
  (unreviewed outcome), `plan_turn::tests::plan_exit_code_passes_executed_plans_and_fails_the_rest`,
  and `cli::a_plan_without_a_reviewer_reports_unverified_not_pass` (compiled
  binary; implementer-only plan → `unverified`, exit 0, synthesis still runs).
- **Remaining limitation:** `unverified` does not mean unverified work; it means
  no reviewer step reviewed it. A deterministic verifier Mark remains a
  separate, stronger signal.

## KI-8 — Long-running provider turns still depend on transport health (RESOLVED — VERIFIED_FIXTURE)

- **Resolved:** quiet-child watchdog and transport stall/disconnect
  classification, fixture-verified.
  - `DispatchEvent::Waiting { id, reason }` lifts cleanly into
    `AgentEventKind::Waiting { reason }` in `AgentEvent::from_dispatch` and is
    handled across `tools.rs`, `agents.rs`, `tui/mod.rs`, and `commands.rs`
    without altering running or terminal worker state.
  - `run_session_dispatch` tracks stdout/stderr activity timestamps across
    reader threads. While `child.try_wait() == Ok(None)` and silence exceeds
    `quiet_watchdog_threshold()` (default 30 s, overridable via
    `MORPHEUS_QUIET_WATCHDOG_MS` clamped `>= 50` ms), Morpheus emits backed-off
    `DispatchEvent::Waiting` heartbeats (describing elapsed quiet time and
    confirming the process is still alive) and records a diagnostic event,
    never killing a quiet alive child. Explicit `cancel` and positive
    `timeout_ms` semantics are unchanged.
  - `morpheus-runtime/src/providers.rs` explicitly distinguishes
    `transport stalled` (`TimedOut` / `WouldBlock`) from
    `transport disconnected` (`UnexpectedEof` / `ConnectionReset` /
    `ConnectionAborted` / `BrokenPipe` / `ConnectionFailed`) with actionable
    retry/resume guidance while preserving pre-delta transient retries.
- **Symptom (historical):** the HTTP client allows 20 s to connect and 180 s
  per read/write. A silent native CLI gave no heartbeat distinguishing a quiet
  alive child from a wedged transport, and socket timeouts/disconnects shared
  generic I/O error strings.
- **Evidence:** `tools::tests::quiet_watchdog_threshold_clamps_minimum_and_defaults_to_30s`,
  `tools::tests::quiet_alive_child_emits_waiting_and_completes_without_being_killed`,
  `providers::tests::stream_and_transport_errors_distinguish_stalled_from_disconnected`,
  and `cli::quiet_alive_delegated_child_emits_waiting_in_agents_watch_while_crashed_child_fails`
  (compiled binary; verifies `agents watch --jsonl --no-follow` records
  `waiting` followed by `completed` for a silent alive child, while a crashed
  child records `failed`).
- **Remaining limitation:** live vendor streaming disconnect verification
  remains covered under `KI-11`.
- **Done when (historical acceptance):** a stall watchdog distinguishes a quiet
  agent from a dead transport, and reconnect/resume is verified. Owner: Phase
  One/Two.

## KI-9 — Read-only plan steps on external targets are not enforced (RESOLVED — VERIFIED_FIXTURE)

- **Resolved:** native read-only enforcement (unreleased), fixture-verified.
  `morpheus run --read-only` now accepts the built-in loop and the harnesses
  with a documented native read-only mode: `claude --permission-mode plan`,
  `codex --sandbox read-only --ask-for-approval never`, `opencode --agent
  plan` (clearing `--auto`), and `reasonix --permission-mode read-only`. For
  those targets `execute_run` sets `read_only_planner`, forces
  `PermissionPosture::Reject`, and narrows `allowed_tools` to
  `read_only_native_tools`, so a global `--permission allow` cannot widen the
  role. A sequential `read_only: true` reviewer step on a supported external
  target is dispatched as `morpheus run --read-only`;
  `PlanRunner::supports_step_read_only` gates that without weakening the
  parallel-wave rule.
- **Symptom (historical):** `"read_only": true` on a reviewer step made an
  external reviewer serialize (never run in a parallel wave) and disabled
  repair, but it did **not** physically prevent the harness from writing. The
  step still ran under the normal reviewer profile; the harness's own
  permission posture was the only write boundary.
- **Evidence:** `adapters::tests::supports_native_read_only_matches_the_documented_switches_only`,
  `adapters::tests::read_only_role_uses_the_harness_native_read_only_mode`
  (exact argv under `--permission allow`),
  `plan::tests::a_step_read_only_runner_serializes_but_enforces_its_sequential_reader`,
  `cli::read_only_external_harnesses_use_their_native_mode_even_under_allow`,
  `cli::external_read_only_plan_step_enforces_the_native_flag` (compiled binary;
  fake harness rejects a write under the flag and accepts a clean verdict),
  `cli::read_only_resolution_precedes_explicit_axes` (explicit `--receipts
  handle` still refuses; native plan mode and recorded relaxation otherwise),
  and `cli::unsupported_harnesses_refuse_read_only_instead_of_pretending`.
- **Remaining gaps:** `pi`, `agy` and custom manifests expose no native
  read-only mode, so `--read-only` is refused for them (never silently
  accepted) and a `read_only: true` reviewer step on those targets still
  serializes without the flag. Parallel read-only waves remain restricted to
  the built-in `morpheus` reviewer, the only target with a clone-wide grant
  guarantee.
- **Done when (historical acceptance):** each external adapter selects its
  native read-only mode for a read-only step and a fixture proves writes fail.
  Owner: Phase Four (typed capabilities).

## KI-10 — Long-running and live performance coverage remains open

The release tests now measure 10,000 primary conversations, 10,000 newer
sidechains, 3,000 replay rows, 1,000 recorded tool calls, a built-in worker
request and a sealed harness switch. Linux idle CPU covers only 1.5 seconds.
Use [the release measurements](PERFORMANCE.md) for these fixture results.

One of seven revised picker runs under load took 504 ms against the
500 ms budget. The median was 286 ms. Track cold index scanning and
rendering separately before calling the search budget reliable under load.

Phase Eight (`RELY-001`) now adds deterministic seeded property tests for plan
DAGs and `GraphMutation` sequences (`plan::tests::property_random_*`), an
adversarial parser-fuzz suite (`morpheus-runtime/tests/fuzz_and_soak.rs`,
`theme::tests::adversarial_fuzz_*`, and `fault_matrix::adversarial_harness_stream_fuzz_*`),
and deterministic bounded soak tests covering 12,000+ `DiagnosticBuffer`
events, 12,000+ `StreamNormalizer` chunks (with bounded dedup buffer), and
600+ `AgentStore` events/messages plus repeated receipt compactions (with an
`#[ignore]` extended multi-cycle variant).

Phase Three and Phase Eight still need a multi-hour live CPU and RSS trace,
real provider latency and token accounting, and read batches on cold and
remote storage. A short or fixture-only sample cannot establish multi-hour
live memory stability.

## KI-11 — Every acceptance claim is fixture-verified, not live-verified

- **Symptom:** the deterministic suite drives the real binary, real PTY, real
  HTTP client and real child processes, but every harness and provider is a
  controllable fake. That is sufficient to prove Morpheus' side of the
  contract, not a vendor build's wire behavior.
- **Boundary:** `docs/acceptance.json` records `live: false` for every
  capability; `VERIFIED_LIVE` requires a real vendor CLI/provider run and must
  not be inferred from these tests.
- **Done when:** a live run is recorded per harness/provider, with its version
  and date, without weakening the deterministic suite.

## KI-12 — `doctor --deep` reachability is a TCP connect, not an auth check (RESOLVED — VERIFIED_FIXTURE)

- **Resolved:** opt-in zero-token authenticated probe (`morpheus doctor --auth`),
  fixture-verified.
  - `morpheus_runtime::probe_provider_auth` and `AuthProbeOutcome`
    (`Authenticated`, `Unauthorized`, `Unsupported`, `Unreachable`) issue a
    bounded `GET {base_url}/models` using `Authorization: Bearer <key>` for
    OpenAI-compatible endpoints or `x-api-key` + `anthropic-version: 2023-06-01`
    for Anthropic, consuming 0 model tokens (never calling `/chat/completions`
    or `/messages`), returning `Unauthorized` (status 0) when a required key is
    missing, and scrubbing any API key value from every error or detail string.
  - `morpheus doctor` adds `--auth` (and `"auth": bool` in `--json`). Default
    and `--deep` runs emit `provider.auth` with `status: "skip"` and perform
    zero extra HTTP calls. With `--auth`, configured built-in providers
    (including custom `base_url`/`api_key_env` from user `models.toml`, trusted
    workspace `models.toml`, and presets; untrusted workspace `models.toml` is
    ignored so it cannot redirect credentials) are probed when a credential is
    present (keyless configured providers are skipped and noted in the detail
    because `provider.keys` already warns about them) and reported as `ok`
    (2xx), `fail` (401/403 `Unauthorized` responses or invalid provider config
    -> exit 1), `warn` (404/405/501 `Unsupported` or unreachable/5xx), or
    `skip` when no built-in provider is configured or probed, labeled clearly
    as `network I/O, 0 tokens`.
- **Symptom (historical):** `provider.reach` opened only a TCP connection (3 s
  timeout) to each configured origin, so an expired or rejected key could still
  report `ok`.
- **Evidence:** `providers::tests::probe_provider_auth_verifies_200_401_redaction_404_and_anthropic_headers`,
  `doctor::doctor_auth_is_opt_in_and_probes_200_401_redacted_and_404`, and
  `doctor::doctor_auth_ignores_untrusted_workspace_models_toml_and_never_sends_credentials`
  (compiled binary against a local TCP HTTP mock verifying default zero-HTTP
  skip, 200 model list, 401 exit 1 + key redaction, 404 warn, keyless/unconfigured
  skip, and untrusted workspace zero-HTTP isolation).
- **Remaining limitation:** live vendor endpoint verification remains under
  `KI-11`.
- **Done when (historical acceptance):** a bounded, opt-in authenticated probe
  exists that costs no model tokens (for example a models list call) and is
  clearly labeled as network I/O.

## KI-13 — Diagnostic issue reporting is fixture-verified

- **Symptom:** `/bug` and `/git_issue` are driven end-to-end through the
  compiled TUI against a real TCP mock of the GitHub API, but no live GitHub
  submission or live vendor-harness run is recorded yet.
- **Scope:** the request shape, authentication resolution, exact approved ->
  submitted payload correspondence, redaction, duplicate detection, linking,
  commenting, cancellation, network/permission/auth failures, and active-agent
  reporting are covered deterministically.
- **Workaround:** export the reviewed Markdown with `w` and inspect it before
  submitting; use a private test repository for the first live run.
- **Done when:** a live submission against a private test repository and a
  live vendor-harness report are recorded with date and version, and the
  acceptance registry moves `CAP-17` to `verified_live`. Owner: Phase Nine /
  release verification.
