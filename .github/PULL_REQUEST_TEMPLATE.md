## Summary

<!-- Describe what this PR changes and why in 2-4 concise bullet points. -->

- 

## Crate Scope

- [ ] `morpheus-cli` (CLI / TUI)
- [ ] `morpheus-runtime` (adapters / MCP / skills / Git safety / ledger)
- [ ] `morpheus-core` (frozen Verus policy kernel, requires `edw verify` + explicit justification)
- [ ] `docs/` or `site/`

## Verification Evidence

<!-- Paste exact commands run and observed pass/fail counts. -->

- [ ] `cargo clippy -p morpheus-runtime -p morpheus-cli --all-targets --no-deps -- -D warnings`
- [ ] `cargo test --workspace`
- [ ] `cargo check --locked --workspace`
- [ ] `edw verify morpheus-core --lock morpheus-core/spec.edw.lock.json --json` (if `morpheus-core` touched)

## Invariants Checklist

- [ ] Untrusted repo configs cannot spawn processes, grant permissions, or inject prompts without `morpheus trust`.
- [ ] No raw API keys, env secrets, or auth headers are logged or leaked in display output/errors.
- [ ] Spawned subprocesses and streams are bounded and cleanly reaped on timeout, cancel, or exit.
- [ ] No blocking I/O or unbounded work added on the TUI render/input thread.
- [ ] New behavior and bug fixes are covered by offline unit/integration tests.
