# Changelog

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
