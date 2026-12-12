# Changelog

## Unreleased

### Fixed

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
- Full release gates are rerun for this build; see `docs/PROGRESS.md`.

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
  `docs/PROGRESS.md`.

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
