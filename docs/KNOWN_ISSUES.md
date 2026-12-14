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

## KI-2 — Cold start can be dominated by ambient discovery

- **Symptom:** with the operator's real `HOME`, the first one-shot turn took
  10,050 ms and ~144 MiB RSS; with an isolated `HOME` the same turn took 26 ms
  and ~9 MiB. The difference is harness/MCP/model discovery, not the loop.
- **Workaround:** the TUI discovers in the background; `MORPHEUS_DISABLE_LIVE_MODEL_DISCOVERY=1`
  and a minimal MCP config remove the cost.
- **Done when:** discovery is incremental and bounded, and the cold-start
  budget is measured per configuration. Owner: Phase Zero follow-up.

## KI-3 — No harness-native structured plan output

- **Symptom:** plans still travel as assistant text. The parser now handles
  bare JSON, `json` fences, `morpheus-plan` fences, whole-reply normalization,
  streaming fragments and duplicate finals, but a model that wraps the plan in
  prose still costs a repair turn.
- **Workaround:** the planner prompt requests a single block; the parser
  repairs prose-wrapped plans instead of executing an example.
- **Done when:** an adapter exposes a schema/tool for the plan and uses it when
  available. Owner: Phase Four.

## KI-4 — Steering is emulated on native CLIs

- **Symptom:** `/steer` cannot inject a message into a native CLI's current
  model turn. It interrupts and resumes (where the harness supports resume) or
  queues the text for the next dispatch. The TUI distinguishes queued,
  delivered and applied, but a native harness may finish before the next turn.
- **Workaround:** prefer the built-in loop or an ACP harness for interactive
  steering; a queued steer is never shown as applied.
- **Done when:** the harness exposes mid-turn steering, or the adapter has a
  verified interrupt/resume contract with a receipt. Owner: Phase Two.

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

## KI-6 — Native sub-agents are mostly invisible

- **Symptom:** a Claude/Codex/OpenCode harness may spawn its own child agents;
  Morpheus sees only the parent's tool activity, and sometimes nothing.
- **Workaround:** use Morpheus `dispatch`/plans for a monitorable team.
- **Done when:** each adapter forwards native child events into the universal
  event interface. Owner: Phase Two.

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

## KI-8 — Long-running provider turns still depend on transport health

- **Symptom:** the HTTP client allows 20 s to connect and 180 s per read/write.
  A streaming provider that stalls for more than 180 s between chunks fails
  even though the plan has no wall-clock deadline. A silent native CLI can
  block until cancelled.
- **Workaround:** cancel and retry; plan steps have no arbitrary deadline, but
  transport failures are reported honestly.
- **Done when:** a stall watchdog distinguishes a quiet agent from a dead
  transport, and reconnect/resume is verified. Owner: Phase One/Two.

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

Phase Three and Phase Eight still need a multi-hour CPU and RSS trace,
real provider latency and token accounting, and read batches on cold and
remote storage. A short sample cannot establish long-term memory stability.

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

## KI-12 — `doctor --deep` reachability is a TCP connect, not an auth check

- **Symptom:** `provider.reach` opens a TCP connection (3 s timeout) to each
  configured origin. A reachable endpoint with an expired key still reports
  `ok`; the key check is a separate, credential-name-only check that never
  makes a model call.
- **Workaround:** a real turn is still the only proof that a provider accepts
  the credential.
- **Done when:** a bounded, opt-in authenticated probe exists that costs no
  model tokens (for example a models list call) and is clearly labeled as
  network I/O.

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
