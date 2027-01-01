# Security Policy

## Supported Versions

| Version | Supported |
|---|---|
| `0.2.x` (beta) | Yes |
| `< 0.2.0` | No |

## Reporting a Vulnerability

**Do not open a public GitHub issue for security vulnerabilities.**

Please report security issues privately using GitHub Private Vulnerability Reporting:

- **Private advisory form:** <https://github.com/ARelaxedScholar/morpheus/security/advisories/new>

When reporting, please include:
- Morpheus version (`morpheus --version`), OS, and affected harness/subcommand.
- A minimal reproduction or proof of concept (with any real API keys or personal data removed).
- Impact assessment (e.g., workspace trust bypass, symlink escape, secret leakage, SSRF, or policy gate bypass).

We aim to acknowledge reports within 72 hours and provide a fix timeline or coordinated disclosure plan once confirmed.

---

## Scope & Trusted Computing Base (TCB) Boundary

Morpheus is explicit about what formal verification proves and what sits outside the proof:

```text
morpheus-cli      Terminal UI and CLI commands (unverified imperative shell)
      |
morpheus-runtime  I/O, ledger, adapters, MCP, skills, Git safety (unverified imperative shell)
      |
morpheus-core     Pure policy kernel (Verus + Edelweiss verified, zero I/O, zero unsafe)
```

### Formally Verified (`morpheus-core`)

`morpheus-core` (`morpheus-core/src/spec.rs`, locked by `morpheus-core/spec.edw.lock.json`) is verified in CI via Verus and Edelweiss (`0 assume`, `0 admit`, `0 unsafe`, no lint escapes) across its six policy modules:

1. **Grant monotonicity (`grant.rs`):** child role grants can only narrow parent permissions, never widen them.
2. **Deterministic sight refusals (`sight.rs`):** every policy check is total, returns from a closed 8-code refusal vocabulary, and never grows the shaped token prefix.
3. **Verified-only Mark promotion (`mark.rs`):** checkpoints reach verified status only through a passing deterministic verifier, never narrative prose.
4. **Structured artifact barricade (`barricade.rs`):** barricaded roles refuse raw prose at the boundary.
5. **Memory claim invariants (`memory.rs`):** bounded, deterministic claim/recall transitions and authority bounds.
6. **SIM / CRSI invariants (`sim.rs`):** split isolation, held-out evaluation integrity, and deterministic selection bounds.

### Unverified Imperative Shell

The imperative runtime and CLI (`morpheus-runtime` and `morpheus-cli`), covering HTTP/SSE/ACP networking, subprocess execution, filesystem I/O, SQLite/FTS5 indexing, Git checkpointing, terminal rendering, token heuristics, plus the Rust compiler, Verus/Z3/Edelweiss toolchain, and host OS, sit **outside** the formal proof.

This shell is defended by:
- Unit and integration test suites (`cargo test --workspace`) and `cargo clippy --all-targets -- -D warnings`.
- Workspace path canonicalization and symlink containment checks for workspace file reads/writes and `@path` command includes.
- Bounded I/O buffers and subprocess reaping on cancel, timeout, drop, and exit.
- Explicit workspace trust gating.

---

## Workspace Trust Model

A cloned repository is treated as **untrusted input** by default. Until you explicitly trust a workspace (`morpheus trust` or ephemeral `MORPHEUS_TRUST_WORKSPACE=1`), Morpheus ignores every repo-scoped file that can execute programs, register tools/harnesses/MCP servers, alter grants, or inject prompt instructions:

- `.morpheus/plugins/*.toml` (hooks, filters, and custom tools)
- `.morpheus/harnesses/*.toml`, `.morpheus/tiers.toml`, and workspace `reasonix.toml`
- `.morpheus/commands/**/*.md`
- `profiles/*.toml` and `.morpheus/profiles/*.toml`
- Workspace MCP declarations (`.morpheus/mcp.toml`, `.mcp.json`, and harness-specific workspace MCP configs)
- Workspace Agent Skills (`.agents/skills`, `.claude/skills`)
- Workspace instruction files (`AGENTS.md`, `CLAUDE.md`, `GEMINI.md`, `.cursorrules`, `.github/copilot-instructions.md`)

User-level configuration under `~/.config/morpheus/` is always trusted. `morpheus init` trusts the workspace it initializes, and `morpheus trust --revoke` revokes trust at any time.

---

## Secret Hygiene, Network Safety & Subprocess Authority

- **Local secret store:** Provider keys stored via `morpheus secrets` are written to a `0600`-permissioned `secrets.toml`. `${VAR}` references in MCP configs are expanded only at launch/connect time.
- **Plugin credential isolation:** Plugin subprocesses have Morpheus's provider credential environment variables (`OPENAI_API_KEY`, `ANTHROPIC_API_KEY`, etc.) stripped from their environment.
- **Built-in `webfetch` SSRF defense:** Only `http`/`https` schemes are allowed; loopback, private, link-local, and multicast addresses are blocked after DNS resolution (DNS failures fail closed as `blocked_host`); bodies are capped at 256 KiB after UTF-8 conversion; cross-origin credential forwarding is blocked.
- **Diagnostic redaction (`/bug`):** Diagnostic reports use deterministic, local, allowlisted snapshots that exclude conversation text, source code, raw tool arguments, credentials, environment variables, and personal paths.
- **External harness & MCP authority:** External coding harnesses (`claude`, `codex`, `agy`, `opencode`, `pi`, `reasonix`) and enabled MCP servers execute with your local user authority. Only enable MCP servers and trust workspaces you trust. Morpheus never modifies another harness's configuration files on disk.
