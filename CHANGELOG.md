# Changelog

## 0.2.0-beta.8 (2027-01-01)

### Added

- **In-process pure-Rust local voice STT (`tinyasr`).**
  Added `tinyasr` as the default local speech-to-text backend in `morpheus-runtime` so voice input runs in-process without external STT daemons or Python runtimes.
- **OpenCode harness absorption.**
  Absorbed OpenCode tool-call, output-block, ACP, subagent, and Markdown code-fence/wrap behavior across the runtime and TUI.
- **Memory v2 with Verus-verified epistemic kernel (`morpheus-core/src/memory.rs`).**
  Added `memory_v2` and `memory_deriver` with hardened SQLite concurrency, freshness ranking, manifest locking, and `morpheus memory` CLI subcommands, backed by a formally verified epistemic kernel in `morpheus-core`.
- **At-a-glance Session Focus UI (`focus_bar`) and Herdr/OSC 2 title sync.**
  Added the Session Focus bar for live multi-session visibility in the TUI alongside terminal title synchronization for Herdr and OSC 2 terminals.

### Changed

- **Removed the fuel mechanic across the workspace (`6d74b04`).**
  Removed fuel accounting and limits across `morpheus-core` (including the Verus/Edelweiss spec lockfile), `morpheus-runtime`, `morpheus-cli`, tests, and docs.
- **Removed the 4-action delegation cap in plan turns.**
  Plan turns now allow unbounded delegation actions while keeping collected evidence bounded.

### Fixed

- **Kitty/DA1 keyboard probe written to the active PTY instead of `/dev/tty` (`cdff6c8`).**
  Fixed terminal capability probing in `tty_input.rs` so non-controlling-TTY and multiplexer/harness PTY sessions receive Kitty/DA1 probes cleanly.
- **ACP MCP forwarding and offending-server isolation.**
  Fixed ACP MCP server forwarding, deduplication, and automatic exclusion/hinting when an MCP server fails.
- **Warm-session binary preflight on CI hosts without `agy`.**
  Fixed `warm_session.rs` binary preflight so warm-session tests and startup paths do not fail when optional external CLIs such as `agy` are absent.
- **Wave-1 workspace trust, secrets, docs, and verification hardening.**
  Hardened workspace trust checks (`trust.rs`), model/instruction/secret handling (`models.rs`, `instructions.rs`, `secrets.rs`), fail-closed `SkillGrantDecl` wire deserialization, `builtin_loop` TTSR and truncation termination handling, SQLite WAL concurrent initialization in session recall (with session recall/resume UI and diagnostics updates), and `registry` / `scripts/verify.sh` gates.

## 0.2.0-beta.7 (2026-12-27)

### Fixed

- **Eliminate false-positive failover banners on clean assistant replies.**
  Gated TUI `maybe_emit_failure_hint` on failed turn footers (`footer_failed`) so normal `ok · ...` assistant prose or code discussing HTTP 429, 5-hour/weekly quotas, or error constants never triggers the failover banner or `auto_failover`. Preserved exit-0 structured JSONL CLI errors (`is_error: true`, `error` / `turn.failed` / `api_error`, or non-`"success"` result envelopes) via `NativeCliResult::has_turn_error()` (`error · ...` footer), ignored non-fatal `stderr` noise on clean exit-0 turns, promoted `agy acp` `⚠ Individual quota reached` / network warning banners into real ACP turn errors, and replaced an `O(depth * |line|)` CommonMark thematic-break rescan in `detect_magic_thinking_effort` with a single `O(|line|)` right-to-left suffix-range pass.

## 0.2.0-beta.6 (2026-12-27)

### Fixed

- **Command palette and triage inbox clamp modal height on tiny viewports (`#1`).**
  Clamped `modal_h` to `area.height` and returned early on zero-area rects in `draw_command_palette` (`/palette`, `Ctrl+K`) and `draw_inbox_modal` (`/inbox`, `Alt+N`), preventing a Ratatui `Buffer` out-of-bounds panic when resizing a terminal or multiplexer split below 8 rows (`1x1` to `7x7`), with regression tests across tiny and zero-dimension viewports.

## 0.2.0-beta.5 (2026-12-26)

### Added

- **OMP Waves 1-3 (`omp` / `oh-my-pi` absorption, hashlines, TTSR, `/review`, GitView, advisor, lazy LSP).**
  Added hash-anchored file edits (`hashline.rs`), gitignore-aware directory reads, zero-dep linear NFA regex/context search, TTSR `stream_regex` guardrails with SHA-256 sticky compaction, read-only `omp` (`oh-my-pi`) harness wrapping and `~/.omp/agent` session/model/skill absorption, zero-schema-tax `conflict://`/`issue://`/`pr://` virtual URIs, round-robin multi-key 429 cooldown pool, structured `/review` verdict ranking + isolated review flow, hardened `/gitview` inline diff modal, trust-gated `ask_user` modal, background read-only AdvisorWatcher, and opt-in trust-gated `LazyLspManager`.

- **Phase 1-3 Day-0 & Terminal Safety.**
  Added read-only `morpheus absorb` and Welcome Absorption Receipt, `morpheus bench`, Day-0 `/onboard` guided setup + continuous 60 FPS off-frame-culled 4D pentachoron emblem, inline `429`/`529`/`403` auto-failover banner, deterministic zero-LLM blackhole `/compact` (`sha256:` recallable handles), lazy on-demand MCP tool search (`>12` tools), native multimodal CLI image forwarding, 6-event `hooks.json` lifecycle hooks, `/goal` verification loops, `/ask` ephemeral read-only side-thread, OS bash sandboxing (`bwrap` on Linux, `sandbox-exec` SBPL on macOS), and opt-in `morpheus plan --parallel-writers` isolated Git worktree waves.

- **Self-Improvement Memory (SIM) and Continual Recursive Self-Improvement (`arXiv:2611.18856v2`).**
  Added pure Verus-verified SIM and CRSI invariants in `morpheus-core/src/sim.rs`
  (leaving frozen `spec.rs` and `spec.edw.lock.json` untouched), proving
  `evolve`/`held_out` split disjointness and held-out non-interference, exact
  prediction partitioning, overflow-safe integer cross-product score ordering,
  lossless identical-root-cause merging, four-condition memory projections, and
  fuel-bounded Equation (3) round transitions. Added `morpheus-runtime/src/sim.rs`
  (`SimStore`, `SimDocument`, Appendix B.2 odd-split partitioning, editable
  harness surface containment with byte-exact snapshot rollback, Appendix D.2
  prompt rendering, `ProviderCrsiOptimizer`, `CommandTaskEvaluator`, and
  `run_crsi`), CLI `morpheus sim` (`status`, `list`, `show`, `record`, `render`,
  `import`, `export`, `clear`, `evolve`) and `morpheus evolve`, TUI `/sim` and
  `/status` reporting, automatic `/swap` `HandoffPacket` SIM provenance and
  receipt handles when SIM is non-empty, and `/ask` fix-worker SIM conditioning
  and backfill.

- **`morpheus update` installs release binaries and local builds in-process.**
  The default path fetches release metadata from GitHub, selects
  `morpheus-<target>.tar.gz` for the host triple, verifies the published
  `morpheus-<target>.tar.gz.sha256` when present (failing closed on a
  mismatch), extracts only the `morpheus` member, and atomically renames it
  into place without ever writing over the running binary. `--check` reports
  the available version without modifying disk, `--version <TAG>` pins a
  release, and `--dest <PATH>` overrides the install target. `--local` builds
  the workspace with the new fast `[profile.local]` and installs
  `target/local/morpheus`, sharing the existing `target/` cache. Every mode
  supports `--json` under the `morpheus-update/v1` schema.
- **Release tarballs ship a SHA-256 sidecar.** The release workflow now
  publishes `morpheus-<target>.tar.gz.sha256` (`sha256sum` on Linux,
  `shasum -a 256` on macOS) alongside each archive for verified self-updates.

### Fixed

- **Multi-step narration no longer poisons a reviewer artifact.** A
  barricaded reviewer running under a multi-turn harness (`opencode`, `codex`,
  `claude`, `pi`) narrates before each tool call. `native_artifact` now tracks
  only the terminal assistant turn: a new step or tool boundary clears the
  prior turn's text, whole-message events replace the prior message, and
  streamed text parts inside the final turn still concatenate. Final turns that
  put prose around the JSON are returned intact, so the barricade still refuses
  them.
- **`--read-only` is enforced natively on supported external harnesses
  (KI-9).** `morpheus run --read-only` now runs `claude` under
  `--permission-mode plan`, `codex` under `--sandbox read-only
  --ask-for-approval never`, `opencode` under `--agent plan` (clearing
  `--auto`), and `reasonix` under `--permission-mode read-only`. The flag sets
  `read_only_planner`, forces the `reject` posture, and narrows
  `--allowedTools`/`--allowed-tools` to the harness's read-only tools even when
  the operator passed a global `--permission allow`. A sequential
  `read_only: true` reviewer step on those targets is dispatched with
  `--read-only`; a harness with no native mode (`pi`, `agy`, custom manifests)
  is refused with a clear error instead of being asked not to write. The
  read-only posture is resolved before explicit axis overrides, so
  `--receipts handle` (or any axis the target cannot enforce) still reaches the
  verified sight gate and refuses; the built-in loop's read-only grant cannot be
  widened by `--freehand on`. Parallel read-only waves remain built-in-only.
- **A harness-selected model is now one that harness actually offers.** The
  TUI's startup default and `morpheus run`'s model selection could come from a
  config-only catalog. Reasonix drops config entries it does not resolve and
  validates the rest in `session/new`, so a first prompt could fail with
  `unknown model "deepseek-flash/deepseek-v4-flash"`. The TUI now resolves the
  active harness's live catalog first (without blocking the first frame) and
  reconciles an automatically selected model against it; the CLI resolves a
  model for an explicit `--harness`, and corrects a Reasonix id its live
  catalog does not list. A rejected-model failure now shows an actionable
  “press Ctrl+P” hint instead of only the vendor message.
- **A fast quit no longer loses the last turn.** Visual-transcript appends ran
  on detached threads and `/quit`/Ctrl+C could exit first, so a rendered
  assistant answer was sometimes not yet on disk (the resume content search
  flaked under load). Appends now register their handles; exit joins them,
  flushed prefs/prompt-history writes are ordered, and a turn still streaming
  at exit persists its visible partial text marked `interrupted`.
- **`morpheus doctor` shows the effective team model.** The team check now
  reports the model a delegated child will actually receive, instead of a stale
  profile id that dispatch would replace.
- **Reasonix availability follows `reasonix doctor`.** `provider.key_present:
  false` now marks every model on that provider unavailable with the missing
  key named, instead of showing `ok` for a model the harness cannot
  authenticate.
- **A plan without a reviewer reports `unverified`, not `pass` (KI-7).** The
  status requires a reviewer verdict or a reviewer step; the durable journal
  still records the run as completed, and the CLI still exits `0` because the
  work executed. Scripts that need proof of review should read the distinct
  status.
- **A malformed profile error names the file.** `invalid profile: parse profile
  ./profiles/x.toml: …` instead of a bare TOML line/column, so the broken file
  is obvious in a multi-profile workspace.
- **`--edg gdr_ccs` is accepted.** The spec/profile spelling and the CLI's
  `gdr-ccs` now select the same axis (the CLI's own value name was `gdr_ccs`).
- **`morpheus verify cmd` documentation matches the CLI.** The README example
  now includes the required `--artifact`, and `--help` explains that the Mark
  binds that file's SHA-256.
- **Session retrieval no longer stops at 200 collected sessions.** The CLI used
  a recency-ordered collection cap before child/harness/content filtering, so
  an older primary conversation behind 200+ newer sidechains disappeared from
  both `sessions search` and `sessions inspect`. Discovery now streams
  semantically filtered candidates and applies the `--limit` only after
  filtering. Exact id/full-label resolution walks the whole metadata index, so
  recency cannot hide a session.
- **CLI content search covers the whole session body.** The previous 256 KiB
  prefix read missed text in the middle and end of a large conversation. The
  reusable runtime search (`search_session_content`) streams the file in fixed
  chunks with needle overlap, polls a cancellation flag, and returns
  `matched/scanned_bytes/complete/cancelled/read_error`. The CLI and TUI both
  call it.
- **Search completeness is explicit.** `sessions search --json` now emits
  `scanned`, `complete`, `truncated`, `stop_reason` and `read_errors`; human
  output prints the same warning. The TUI picker shows `partial search` when a
  body scan could not read a candidate.
- **Excerpts keep the newest turn.** Reverse scanning now walks complete JSONL
  records instead of discarding a split 16 KiB tail; a newest user message
  larger than the excerpt budget contributes its ending, and older turns are
  prepended only while room remains. Excerpt scanning is bounded to 1 MiB of
  trailing records so a multi-hundred-MiB journal cannot slow discovery; full
  content search remains uncapped.

### Verification

- `tests/cli.rs::read_only_external_harnesses_use_their_native_mode_even_under_allow`
  asserts the exact dry-run argv for `claude`, `codex`, `opencode` and
  `reasonix` under a global `--permission allow`;
  `::external_read_only_plan_step_enforces_the_native_flag` drives a compiled
  plan whose `read_only: true` reviewer step reaches a fake Claude with
  `--permission-mode plan`, rejects a write attempt, and accepts a clean PASS;
  `::unsupported_harnesses_refuse_read_only_instead_of_pretending` covers `pi`.
  Runtime units are
  `adapters::tests::supports_native_read_only_matches_the_documented_switches_only`,
  `adapters::tests::read_only_role_uses_the_harness_native_read_only_mode`, and
  `plan::tests::a_step_read_only_runner_serializes_but_enforces_its_sequential_reader`.
- `tests/cli.rs::explicit_harness_uses_that_harnesses_model_catalog` and
  `::reasonix_corrects_a_model_its_live_catalog_does_not_offer` drive the
  compiled binary; the TUI catalog/reconciliation units are
  `tui::tests::live_catalog_reconciliation_keeps_listed_models_and_adopts_the_default`
  and `tui::tests::priority_catalog_replaces_only_that_harness`.
- `plan::tests::plan_status_treats_a_stopped_dispatch_as_failed` covers the
  unreviewed outcome and `tests/cli.rs::a_plan_without_a_reviewer_reports_unverified_not_pass`
  drives the compiled plan protocol end to end.
- `profiles::tests::a_malformed_profile_error_names_the_file`,
  `models::tests::reasonix_doctor_models_are_the_resolved_catalog`, and
  `tests/cli.rs::edg_axis_accepts_the_spec_and_cli_spellings` cover the smaller
  corrections.
- `fault_matrix::ten_thousand_newer_sidechains_never_hide_the_oldest_primary_session`
  drives the compiled binary over 10,001 sessions and resolves the oldest
  primary by id and content.
- `fault_matrix::content_search_spans_the_whole_large_session_and_excerpt_keeps_the_latest_message`
  and `fault_matrix::result_limits_apply_after_filtering_and_incomplete_searches_say_so`
  cover the 850 KiB body, the latest-message excerpt and explicit incompleteness.
- Runtime tests cover chunk-boundary matches, cancellation, oversized records,
  and limit-after-filter reports. Release measurements are recorded in
  `docs/PERFORMANCE.md` (10,001 candidates: 20 ms inspect / 20 ms filtered
  search without a huge body; 220 ms and ~10.5 MiB peak when streaming a
  128 MiB body).

## 0.2.0-beta.3 — 2026-12-12

### Added

- **Typed harness capabilities.** `HarnessCapabilities` declares a `Support`
  value (`native`, `emulated`, `partial`, `unsupported`, `unknown`) for
  `streaming`, `tool_events`, `native_resume`, `steering`, `cancellation`,
  `images`, `permissions`, `structured_output`, `context_usage`,
  `native_commands` and `subagents`. Lookup accepts canonical names and
  aliases; unregistered harnesses resolve to all-`unknown` rather than a
  fabricated native guarantee. The declarations are exported from
  `morpheus-runtime` and documented in `docs/CAPABILITIES.md`.
- **Native toolset mapping (KI-1).** A writing role's Morpheus toolsets are
  translated into the harness's documented allowlist vocabulary before the
  flag is built (`claude`: `Read`/`Edit`/`Bash`/…; `reasonix`:
  `read_file`/`write_file`/`bash`/…; `pi`: `read`/`edit`/`bash`/…). Internal
  toolsets (`dispatch`, `skills`, `memory`, `marks`, `mcp`) are dropped, and
  harnesses without a documented allowlist receive an empty list instead of
  invented names.
- **`morpheus capabilities [--harness NAME] [--json]`.** A human-readable
  matrix of harness, tier, install discovery and typed support, or a
  `morpheus-capabilities/v1` JSON document for agents. Alias filtering
  (`builtin` -> `morpheus`) is supported; the command needs no `init`.
- **`morpheus sessions search|inspect [--json]`.** Search and inspect the
  resumable conversations already discovered from every harness
  (`morpheus-sessions/v1` and `morpheus-session-inspect/v1`). Search matches
  title, excerpt, label, id and transcript body; `--include-children` (alias
  `--agents`) adds sub-agent sessions, `--harness` filters by source prefix,
  and `--limit` bounds the result. Inspect resolves a full label, id or unique
  prefix and returns bounded recent messages.

### Changed

- **Sub-agent monitor.** Each sub-agent now keeps its own scroll offset and
  follow mode, so switching tabs preserves every agent's reading position;
  `Home`/`End`/`f` and the mouse wheel act on the selected agent only. Output
  Markdown is cached per (output version, width), the cache is bounded to the
  wrapped equivalent of the raw output cap, and a palette change invalidates
  it. Wide shells render a roster beside a wrapped-row inspector; narrow shells
  fall back to a compact tab bar. A restart resets only the restarted agent's
  view.

### Verification

- `adapters::tests::map_toolsets_to_native_tools_translates_morpheus_vocabulary`
  and `adapters::tests::harness_capabilities_covers_all_registered_harnesses`
  pass in `morpheus-runtime`.
- `cli::claude_implementer_dry_run_maps_toolsets_to_native_names` asserts the
  compiled binary's `--allowedTools` argv;
  `cli::capabilities_json_exposes_typed_harness_matrix_and_filters_by_alias`
  drives `--json`, alias filtering and the unknown-harness error.
- `cli::sessions_search_and_inspect_json_expose_primary_conversations_and_messages`
  covers search filtering, child inclusion, inspect output and the
  not-found error.
- `tui::tests` covers per-agent scroll/follow across tab switches, the
  wrapped-row tail, render-cache reuse/invalidation and the compact shell.
- **Adversarial fault matrix (CAP-18).** `morpheus-cli/tests/fault_matrix.rs`
  drives the compiled binary through malformed SSE and abrupt provider
  disconnects, invalid UTF-8 from an external harness, a ~2 MiB output flood,
  six concurrent ledger writers, and a plan worker killed mid-run (exit 137).
- CI-equivalent workspace suite: **747 passed, 0 failed**; `tests/registry.rs`
  3 passed; release performance budgets pass.
- All of the above are fixture-verified. No live vendor-harness run is
  claimed (KI-11).

## 0.2.0-beta.2 — 2026-12-12

### Fixed

- **Bash cancellation now kills the whole process group.** A `sh -c` tool can
  fork a descendant before blocking; killing only the shell left the descendant
  alive. The bash tool now starts in its own process group and cancellation,
  timeout, and wait errors kill the group before reaping the direct child.
  This closes the intermittent orphan failure in
  `cancel_cleanup::ctrl_c_stops_the_running_tool_and_leaves_no_orphans`.

### Verification

- `cancel_cleanup` passed five consecutive local runs after the fix.
- Full release gates are rerun for this build; see `docs/archive/PROGRESS.md`.

## 0.2.0-beta.1 — 2026-12-12

First beta prepared for experienced terminal users and early adopters. The
deterministic fixture suite is green; live vendor-harness/provider verification
is still in progress, so this release is explicitly **beta**.

### Added

- **`/bug <description>` and `/git_issue <description>`** diagnostic reporting.
  - Bounded 256-event in-memory capture of allowlisted operational state:
    version, platform, role, harness, model, execution phase, worker lifecycle,
    error classifications, timings, and event-delivery counts.
  - Deterministic local redaction of credentials, bearer headers, sensitive
    key/value assignments, URL userinfo, emails, and personal absolute paths.
  - Editable TUI review pane showing the exact title/body, target repository,
    visibility, and public-repository warning.
  - Explicit confirmation with payload-digest validation; any edit invalidates
    the prior approval.
  - Offline Markdown export (`w`), versioned
    `morpheus-diagnostic/v1` machine-readable section, and bounded body size.
  - GitHub submission through `GH_TOKEN` / `GITHUB_TOKEN` or the existing
    `gh auth token` login, with bounded timeouts and graceful auth, network,
    permission, and rate-limit failures.
  - Read-only duplicate detection by local fingerprint; optional issue linking
    and explicitly confirmed commenting.
  - Reporting remains usable while an agent is running.
- Acceptance registry entry `CAP-17` and `REPORT-001` evidence in
  `docs/archive/PROGRESS.md`.

### Verification

- `tests/issue_report.rs`: 15 PTY-driven acceptance cases against the compiled
  binary and a real TCP GitHub mock.
- Runtime unit tests for buffer bounds, detail clamping, deterministic
  sanitization, stable fingerprints, marker parsing, and body caps.
- `cargo fmt --check`, clippy with `-D warnings`, and the workspace test suite
  pass in the release-preparation environment.

### Known boundaries

- All harness/provider compatibility remains fixture-verified, not live-
  verified (KI-11). The GitHub client is exercised against a deterministic
  mock endpoint; a live private-repository submission remains to be recorded.
- Duplicate scanning reads one page (100 issues).
- Repository visibility is configured/assumed, not queried before review.
- The pre-existing known-issue list in `docs/KNOWN_ISSUES.md` still applies,
  including ambient cold-start cost, native toolset-name mapping, external
  read-only enforcement, and live-provider soak/performance coverage.
