<p align="center">
  <img src="docs/assets/morpheus-pentachoron.gif" alt="Morpheus 4D Pentachoron" width="520" />
</p>

<p align="center">
  <a href="https://github.com/ARelaxedScholar/morpheus/actions/workflows/ci.yml"><img src="https://github.com/ARelaxedScholar/morpheus/actions/workflows/ci.yml/badge.svg" alt="CI" /></a>
  <a href="morpheus-core/spec.edw.lock.json"><img src="https://img.shields.io/badge/Verus-Formally%20Verified-2dd4bf?style=flat&logo=rust" alt="Verus Formally Verified" /></a>
  <a href="https://github.com/ARelaxedScholar/edelweiss"><img src="https://img.shields.io/badge/Edelweiss-v0.3.0%20Verified%20(0%20assume%20%C2%B7%200%20unsafe)-34d399?style=flat" alt="Edelweiss Verified" /></a>
  <a href="flake.nix"><img src="https://img.shields.io/badge/NixOS-Flake-7aa2f7?style=flat&logo=nixos" alt="NixOS Flake" /></a>
  <a href="LICENSE"><img src="https://img.shields.io/badge/License-MIT-a78bfa?style=flat" alt="MIT License" /></a>
</p>

# Morpheus

**Morpheus: The Pareto-optimal harness that learns with you.**

Morpheus is a terminal-resident control pane and wire overlay for AI coding agents. It gives you maximum capability per token, formally verified policy boundaries, and durable memory that compounds across sessions. Use the built-in 4-tool loop (`read`, `write`, `edit`, `bash`) or Freehand A2 bash-only mode, or overlay Claude Code, Codex, Pi, OpenCode, Reasonix, or Antigravity without giving up the same chrome, ledger, grants, and Marks.

Morpheus is not another agent framework. Harnesses stay whatever they already are. Morpheus is the control plane around them: it narrows a child grant, gates what a model may see, records every sighting on a SHA-256 hash-chained Sight ledger, and issues a Mark only when a deterministic verifier passes.

## What is Morpheus?

Morpheus is an AI coding agent harness and control plane for developers who want frontier capability without uncontrolled token burn or unverifiable safety claims. It sits between a model and a harness, and it makes three decisions explicit: what the model may see (Sight), what a child may do (Grant), and what counts as done (Mark). The policy core is written in Verus and verified through Edelweiss against a frozen specification, so the safety boundary is a proof obligation rather than a prompt. Runtime state lives in handle-addressed receipts and SQLite FTS5 memory cards, so a session can learn and recall without replaying a transcript. The same chrome drives the built-in loop and external harnesses, which makes cost, refusals, and verification directly comparable across Claude Code, Codex, Pi, OpenCode, Reasonix, and Antigravity.

## Capabilities at a glance

| Capability | Built-in loop and Freehand | External harness overlay |
|---|---|---|
| Execution surface | Built-in `read`, `write`, `edit`, `bash`. Freehand A2 collapses to bash only plus handle recovery. | Official headless CLI or wire overlay for Claude Code, Codex, Pi, OpenCode, Reasonix, and Antigravity. |
| Token economy | Four tool schemas by default; Freehand A2 keeps the static prefix near 0.35K tokens. | The harness keeps its own prompt, with Morpheus shaping what crosses the boundary. |
| Policy enforcement | Verified grant narrowing and sight gates before any payload leaves. | Same gates; official CLI flags are used where documented, otherwise the request is refused. |
| Formal verification | Verus contracts in `morpheus-core/src/spec.rs`, checked by Edelweiss against `spec.edw.lock.json`. | The verified core is shared by every route; the runtime and CLI remain the unverified shell. |
| Audit trail | SHA-256 hash-chained Sight ledger; a refusal is a row, never a silent drop. | Same ledger and row vocabulary across every harness. |
| Deterministic Marks | Marks come only from exit codes, hashes, schema checks, or test results. | Same Mark policy; a model judging a model is an opinion, not a Mark. |
| Receipts | Handle-addressed elision with a retrievable SHA-256 handle. | Same receipt model at the overlay boundary. |
| Memory | SQLite FTS5 memory cards and durable handles. | Same memory store, shared across harness swaps. |

## Architecture: Functional Core, Imperative Shell

```
morpheus-cli      unverified terminal control pane
      |
morpheus-runtime  unverified imperative shell: IO, ledger, adapters, tools
      |
morpheus-core     verified functional core: grants, sight, marks, barricades
```

- `morpheus-core`: the formally verified decision core. Verus/Edelweiss prove the contracts in `spec.rs` against concrete implementations in `grant.rs`, `sight.rs`, `mark.rs`, and `barricade.rs`. No executable policy lives anywhere else.
- `morpheus-runtime`: the thin imperative shell. It owns the workspace, the append-only sight ledger, adapters, the built-in loop, the tool executor, memory, providers, and I/O. It delegates every policy decision to core.
- `morpheus-cli`: the control pane: `status`, `init`, `run`, `swap`, `verify`, `ledger`, `cards`, `handles`, and the interactive `pane`.

## Trusted Computing Base (TCB) and Refinement Boundary

The TCB is intentionally small. The formal contract surface is
[morpheus-core/src/spec.rs](morpheus-core/src/spec.rs). Its frozen hash and the
verifier version live in
[morpheus-core/spec.edw.lock.json](morpheus-core/spec.edw.lock.json). The domain
semantics are in [docs/contracts-spec.md](docs/contracts-spec.md).

Every invariant below is proved by Verus through Edelweiss with zero
`assume(...)`, zero `admit()`, zero `assume_specification`, zero
`#[verifier::external*]` or `external_body`, zero `unsafe`, zero `extern`, zero
`macro_rules!`, zero `include*!`, zero `#[path = ...]`, and no lint escapes
inside `morpheus-core`:

1. **Grant narrowing.** `narrowed_grant` intersects parent, declaration, tier
   policy, and workspace policy. `grant_subset(child, parent)` holds on every
   mask, boolean axis, epoch, and fuel ceiling, so no child grant widens
   authority. Boolean axes are pinned bidirectionally.
2. **Sight deterministic shaping.** `sight_decision` is a total pure function
   of the request, grant, adapter, epoch, and fuel. The refusal vocabulary is
   closed at exactly nine codes, and the first applicable reason is fixed by
   priority order.
3. **Stale request and grant epoch gate.** A request is refused with
   `StalePolicy` when either `req.policy_epoch != current_epoch` or
   `grant.policy_epoch != current_epoch`. A fresh request riding a stale grant
   is refused.
4. **Self-enforced fuel ceiling and termination.** A request is refused with
   `BudgetExhausted` when `remaining_fuel == 0` or
   `remaining_fuel > grant.max_fuel`. An allowed sighting consumes exactly one
   fuel unit (`next_fuel == remaining_fuel - 1` when fuel remains), so the
   built-in loop terminates.
5. **Tier crossover gate.** `freehand: on` on a `Lower` tier is refused with
   `BelowTierCrossover`. It is never silently allowed or degraded.
6. **Adapter gate.** An axis the bound adapter cannot enforce natively, or that
   the grant withholds, is refused with `UnsupportedAdapterAxis`. No transport
   interception is assumed.
7. **Handle-bound receipt elision.** Receipt elision, including
   `receipts: handle`, requires a bound, verifiable handle. Otherwise the
   request is refused with `UnboundReceipt`.
8. **Monotone prefix shrink.** For every request and fuel level, the shaped
   prefix never exceeds the input prefix. Token removal is saturating and
   total.
9. **Mark absorbing states and mark-only promotion.** `Marked` and
   `VerificationFailed` are absorbing. `Pending` reaches `Marked` only through a
   deterministic, passing, fully identified verifier outcome. Promotion follows
   the Mark, never the narrative.
10. **Barricade structured-only gating.** With the barricade enabled, only a
    schema-valid, prose-free structured artifact crosses. Everything else is
    refused at the artifact edge with `MalformedBarricadeArtifact`.

### Outside the proof

The following are explicitly **outside** the verified boundary. They are
trusted to be correct implementations, or they are environmental assumptions:

- `morpheus-runtime` and `morpheus-cli` (the unverified imperative shell).
- String-to-bitmask catalog mapping from profile names to toolset and
  prompt-section masks.
- Token counting heuristics and byte-size estimates.
- HTTP, subprocess, filesystem, and SQLite I/O.
- The Verus, Z3, and Edelweiss verifier toolchain.
- The operating system, kernel, and hardware.

The refinement boundary is the `morpheus-core::spec` trait surface. The runtime
passes concrete values across that boundary and never reapplies or bypasses the
policy logic.

## Installation

### NixOS and Nix flakes

The repository ships `flake.nix` with `x86_64-linux`, `aarch64-linux`, `x86_64-darwin`, and `aarch64-darwin` outputs. It builds the `morpheus` binary with `rustPlatform.buildRustPackage`, and `doCheck = false` because Verus and Edelweiss live outside the nixpkgs sandbox.

```sh
# From a local checkout.
nix build .#morpheus
./result/bin/morpheus --version

# Install into your profile.
nix profile install .#morpheus

# Run without installing.
nix run .#morpheus -- status
```

Use Morpheus as a flake input:

```nix
{
  inputs.morpheus.url = "path:/path/to/morpheus";
  # Or point at a published repository URL.

  outputs = { self, nixpkgs, morpheus, ... }: {
    # morpheus.packages.${system}.default
  };
}
```

The dev shell provides `rustc`, `cargo`, `clippy`, `rustfmt`, `pkg-config`, `sqlite`, and `openssl`:

```sh
nix develop
```

### Cargo

```sh
# From a checkout of this repository.
cargo install --path morpheus-cli

# Or build in place.
cargo build -p morpheus-cli
./target/debug/morpheus --version
```

## Quick start

```sh
# Initialize workspace layout and default role profiles.
morpheus init

# Unified dashboard: workspace, harnesses, profiles, ledger, marks.
morpheus status

# Gate and preview the built-in harness without spawning anything.
morpheus run --role implementer --harness morpheus --dry-run "inspect the tree"

# Freehand off exposes four tools: read, write, edit, bash.
morpheus run --role implementer --harness morpheus --dry-run --freehand off "inspect the tree"

# Freehand on collapses to bash only (and is refused on a lower tier).
morpheus run --role implementer --harness morpheus --dry-run --freehand on "inspect the tree"

# Preview the official headless command for Pi.
morpheus run --role reviewer --harness pi --dry-run "review the diff"

# OpenCode's official CLI has no tool-allowlist flag. A tool-restricted
# profile is refused with unsupported_adapter_axis instead of silently
# dropping the restriction. Point --role at a profile with empty toolsets
# and prompt_sections to preview the exact documented command.

# agy speaks ACP (newline-delimited JSON-RPC over stdio). ACP carries only
# cwd and mcpServers in session/new and has no official toolset or
# prompt-section restriction surface, so a restricted profile is likewise
# refused with unsupported_adapter_axis. Use a profile with empty toolsets
# and prompt_sections for a live `agy acp` turn; Morpheus answers any
# headless permission request with a cancelled outcome rather than hanging.

# Verify the frozen core in process, and record a Mark only on success.
morpheus verify edelweiss morpheus-core \
  --lock morpheus-core/spec.edw.lock.json \
  --task task_1 --claim "core matches the frozen v0.2 spec"

# Inspect the hash-chained sight ledger.
morpheus ledger verify
morpheus ledger stats

# Swap harnesses mid-thread with a compact handoff packet.
morpheus swap --from agy --to claude --intent "keep the gates exactly as specified"

# Drive the same chrome interactively.
morpheus pane --role implementer
```

## Frequently asked questions

### How does Morpheus compare with Pi, Claude Code, Codex, OpenCode, or Reasonix?

Those are harnesses. Morpheus is the control pane and overlay around them. You can keep the harness you already use, or run the built-in 4-tool loop with zero external installs. The difference is that Morpheus adds verified grant narrowing, a sight gate, a hash-chained ledger, deterministic Marks, and durable memory across sessions. It is not a replacement model and it does not reimplement each harness's prompt.

### What does Pareto-optimal mean here?

It is an empirical claim, not a slogan. HarnessTax measured that Pi's 4-tool surface is Pareto-optimal on Terminal-Bench 4, and Freehand A2 measured a static prefix of roughly 0.35K tokens versus 5.2K to 15.1K for first-party tool surfaces, with cumulative input tokens down 44% to 91%. Morpheus's built-in loop matches the 4-tool surface, and Freehand A2 collapses to bash only. Pareto-optimal means more capability per token than the measured alternatives, not that every workload is cheaper.

### What does formally verified mean in practice?

The policy core is written in Verus and checked by Edelweiss against a frozen spec hash. The proofs cover grant narrowing, deterministic sight decisions, stale-policy refusal, fuel termination, tier crossover, adapter gates, handle-bound receipt elision, monotone prefix shrink, Mark absorbing states, and barricade gating. The repository contains zero `assume(...)`, zero `admit()`, zero `unsafe`, and zero lint escapes inside `morpheus-core`. This does not prove the runtime, the operating system, or that a model's answer is correct. Those are explicitly outside the TCB.

### How does BYOK work?

The built-in loop supports BYOK providers directly. Presets resolve a base URL and read the API key from the provider's environment variable, and the loop speaks both OpenAI-compatible and Anthropic-compatible protocols. External harnesses keep their own authentication and subscription model. Morpheus never intercepts or MITMs a closed subscription CLI.

### Can I use my existing Claude Code or Codex subscription?

Yes, through the official headless interfaces. Morpheus builds the documented command and reads its output. Examples include `claude -p --output-format stream-json` and `codex exec`. If a harness does not document a flag for a requested axis, Morpheus refuses with `UnsupportedAdapterAxis` rather than emulating the flag.

### Where does memory live?

Receipts are stored as SHA-256 addressed blobs under `handles/`, elided payloads are represented by handles in the ledger, and promoted knowledge lives in Markdown cards under `cards/` with a disposable SQLite FTS5 index under `.morpheus/`. The ledger is append-only JSONL, and a refusal is a row.

## Verification

```sh
# 1. Frozen-spec verification (anti-cheat audit + pinned verus --no-cheating).
edw verify morpheus-core --lock morpheus-core/spec.edw.lock.json --json

# 2. Entire workspace test suite.
cargo test --workspace

# 3. Lints for the unverified shell.
cargo clippy -p morpheus-runtime -p morpheus-cli --all-targets --no-deps -- -D warnings

# 4. Native NixOS package.
nix build path:. --no-link
```

Content hashing is SHA-256 everywhere, fixed for v0. The ledger is append-only JSONL and a refusal is a row, never a silent drop.
