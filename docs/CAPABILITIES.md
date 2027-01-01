# Capability matrix

Phase Zero audit. A cell describes the **bound adapter**, not the harness's
marketing claim. Symbols:

| Symbol | Meaning |
|---|---|
| **N** | Native mechanism, exercised by a fixture or black-box test in this repo |
| **E** | Emulated by Morpheus, fixture-verified |
| **P** | Partial; the limitation is named below |
| **U** | Unsupported upstream, or deliberately not exposed |
| **?** | Code path exists but live behaviour is unverified |

`N` never means "live-verified against today's vendor build". Only the tests
listed in `docs/ACCEPTANCE.md` establish that. ACP = `acp` transport;
CLI = official headless CLI.

## Matrix

| Capability | morpheus (built-in) | reasonix | claude | codex | pi | opencode | agy (ACP) | custom |
|---|---|---|---|---|---|---|---|---|
| Streaming responses | N | N (ACP) / P (CLI final-only) | N (`stream-json`) | N (app-server; `exec --json` item events) | N (`--mode json`) | N (`--format json`) | N (ACP chunks) | P (declared transport) |
| Tool activity | N | N (ACP) | N (`tool_use`) | N (items + approvals) | N | N | N (`tool_call`) | P |
| Session resumption | E (Morpheus tab/ledger) | P (ACP `session/load` when advertised) | N (`--resume`) | N (`exec resume`) | N (`--session-id`) | N (`--session`) | P (`session/load` when advertised) | P (`resume_flag`) |
| Model switching | N (`--model`) | N (`--model`) | N (`--model`) | N (`-m`) | N (`--model`) | N (`-m`) | N (`session/set_model`, best-effort fallback) | P |
| Mid-turn steering | N (mailbox at tool boundary) | E (cancel + resend) | E (interrupt + `--resume` with explicit receipts) | E (`turn/interrupt`; CLI kill+resume with explicit receipts) | E (interrupt + `--session-id` with receipts) | E (interrupt + `--session` with receipts) | E (`session/cancel` + resend) | E/U |
| Native commands | E (project commands) | P (ACP `available_commands_update`) | P (discovered, passthrough) | U | P | P | N (`available_commands_update`) | P |
| Permissions | N (verified core gate) | N (permission-mode / ACP) | N (plan mode / allowlist / flags) | N (sandbox + approvals; app-server cards) | P (harness default; no Morpheus flag) | P (`--auto` only) | N (`session/request_permission`) | P (manifest overrides) |
| Context accounting | N (token counts + prefix shaping) | P (final usage, where reported) | P (result usage) | N (`turn` usage; app-server `tokenUsage`) | P | P | P (`usage_update` mostly dropped) | P |
| Images | N (built-in loop) | P (`--add-dir` + path ref; ACP `image` when advertised) | N (`--input-format stream-json` multimodal + `--add-dir`) | N (`--image <path>` on `exec` & `exec resume`) | N (`@<path>` file attachment) | N (`--file <path>`) | N when `promptCapabilities.image` is advertised | P (materialized path ref) |
| Skills | N (discovery + tools) | E (discovery + prompt block) | E | E | E | E | E | E |
| MCP | N (built-in MCP tools) | P (own config; ACP `mcpServers` where used) | P (config discovery; harness owns the session) | P | P | P | P (`session/new` `mcpServers`) | P |
| Sub-agents | N (`dispatch`, in-process) | U | P (Task/Agent + nested `parent_tool_use_id` forwarded to `AgentStore`) | P (`collab_tool_call`/subagent items forwarded to `AgentStore`) | U | P (`task`/`subtask`/`agent` tool_use forwarded to `AgentStore`) | U | U |
| Cancellation | N (cooperative flag) | N (ACP cancel / kill) | P (process kill; no graceful protocol) | N (app-server interrupt; CLI kill) | P (kill) | P (kill) | N (`session/cancel`) | P |
| Recovery | P (durable plan runs; tab/ledger) | P (ACP reload or handoff) | N (native resume) | N (native resume) | N | N | P (ACP reload or handoff) | P |

## Typed capabilities (Phase Four)

The matrix above is the Phase Zero audit, written by hand from the bound
adapter. Phase Four adds a machine-readable declaration for the interoperability
surface the adapter can enforce.
`morpheus-runtime/src/adapters.rs::HarnessCapabilities` carries one
`Support` value for each of `streaming`, `tool_events`, `native_resume`,
`steering`, `cancellation`, `images`, `permissions`, `structured_output`,
`context_usage`, `native_commands` and `subagents`.

| Typed value | Meaning |
|---|---|
| `native` | The harness exposes the mechanism; Morpheus drives it directly. |
| `emulated` | Morpheus supplies the behavior around a harness that lacks it. |
| `partial` | The mechanism exists but the limitation named in the audit applies. |
| `unsupported` | The harness does not expose it, or Morpheus deliberately does not. |
| `unknown` | No claim is made; the code path may exist but is unverified. |

| Harness | Streaming | Tool events | Native resume | Steering | Cancellation | Images | Permissions | Structured output | Context usage | Native commands | Subagents |
|---|---|---|---|---|---|---|---|---|---|---|---|
| morpheus (built-in) | native | native | emulated | native | native | native | native | partial | native | emulated | native |
| reasonix | partial | native | partial | emulated | native | partial | native | partial | partial | partial | unsupported |
| claude | native | native | native | emulated | partial | native | native | native | partial | partial | partial |
| codex | native | native | native | emulated | native | native | native | native | native | unsupported | partial |
| pi | native | native | native | emulated | partial | native | partial | partial | partial | partial | unsupported |
| omp | native | native | native | emulated | partial | native | partial | partial | partial | partial | unsupported |
| opencode | native | native | native | emulated | partial | native | partial | partial | partial | partial | partial |
| agy (ACP) | native | native | partial | emulated | native | partial | native | unsupported | partial | native | unsupported |
| hashmal-py | partial | partial | emulated | unsupported | partial | unsupported | partial | partial | partial | unsupported | unsupported |

`unknown` is not a soft `unsupported`: it means no claim is made. Custom or
newly registered harnesses resolve to `Support::Unknown` for every field until
they declare otherwise; the built-in registry is covered by
`adapters::tests::harness_capabilities_covers_all_registered_harnesses`. These
are adapter declarations, not live vendor runs (KI-11).

### `morpheus capabilities`

```sh
morpheus capabilities                       # Human-readable table
morpheus capabilities --harness builtin     # One harness, by name or alias
morpheus capabilities --json                # Machine-readable matrix
```

The command needs no `init` and no existing workspace. It prints `harness`,
`tier`, `found`, `streaming`, `steering`, `native_resume` and `subagents` in
human mode. `--harness` accepts a canonical name or alias (`builtin` resolves
to `morpheus`) and an unknown name exits non-zero. `--json` (a global flag)
emits schema `morpheus-capabilities/v1` with a `version` and a `harnesses`
array; each entry carries `name`, `aliases`, `builtin`, `found`, `path`,
`adapter_tier`, `official_cli`, `allowed_tools_flag`, the policy axes and the
typed `capabilities` object. `found` is install discovery (`PATH` lookup for the
official CLI; the built-in is always found), not a live run.

## Capability gaps that are real bugs, not disclaimers

1. ~~**Native-CLI tool names for writing roles.**~~ **Fixed (Phase Four,
   fixture-verified).** `map_toolsets_to_native_tools` now translates a writing
   role's toolsets into the harness's documented allowlist vocabulary;
   internal toolsets are dropped and a harness with no flag receives an empty
   list. Remaining gaps: only `claude`, `reasonix` and `pi` publish an
   allowlist, `web` is dropped on `reasonix`/`pi`, and custom manifests must
   supply their own native names. See KI-1 in `docs/KNOWN_ISSUES.md`.
2. ~~**Native structured plans.**~~ **Fixed for `claude` and `codex` (Phase
   Four, fixture-verified; see `KI-3` in `docs/KNOWN_ISSUES.md`).**
   `NativeCli::build_command_with_schema` now transports `reviewer_verdict_schema()`
   for barricaded reviewer runs and `plan_tool_schema()` for `TeamPlan`
   plan-repair turns via `claude --json-schema <json>` and
   `codex --output-schema <file>` (with RAII `0600` temp-file cleanup), and
   `theme.rs` extracts Claude `structured_output` result envelopes
   authoritatively. Remaining gaps: initial open-ended orchestrator turns stay
   unconstrained so direct prose answers work identically; harnesses without a
   documented CLI schema flag (`pi`, `opencode`, `reasonix`, `agy`, custom
   manifests) and `codex exec resume` do not emit schema flags; live vendor
   verification remains open under `KI-11`.
3. ~~**Images on native CLIs.**~~ **Fixed for `claude`, `codex`, `opencode`, and `pi` (fixture-verified).**
   `materialize_image_attachments` writes validated `ImagePart`s (`png|jpg|webp|gif`, bounded size, atomic writes, deterministic dedup) under `<state_dir>/attachments/<sha256>.<ext>`. `NativeCli::build_command_with_images` and `NativeCli::run_streaming_with_images` deliver them through each CLI's documented interface: `codex --image <path>` (fresh `exec` and `exec resume`), `opencode --file <path>`, `pi @<path>`, and `claude --input-format stream-json` multimodal base64 image blocks on stdin plus `--add-dir <attachments_dir>`. `reasonix` documents no dedicated CLI image flag, so it receives `--add-dir <attachments_dir>` plus a materialized path reference (honestly declared `Support::Partial`, alongside ACP `image` blocks when advertised). Live vendor verification remains open under `KI-11`.
4. **ACP native session reload.** Fixed in fixtures (KI-5). The picker and
   interactive restart load a known session on a matching ACP harness.
   A missing id, unsupported capability or load failure triggers a sealed
   handoff with a visible reason. Live vendor verification remains open.
5. ~~**Harness sub-agents.**~~ **Fixed in fixtures (`KI-6` / `SUBAGENT-001`).**
   `NativeSubagentTracker` and `AgentStore::record_native_subagent_event`
   forward native child agent lifecycles from `claude` (`Task`/`Agent` +
   `parent_tool_use_id`), `codex` (`collab_tool_call`/`subagent`/`spawn_agent`),
   and `opencode` (`task`/`subtask`/`agent`) into `<profile>/agents/<child_id>/`
   so `morpheus agents list`, `inspect`, and `watch --jsonl` surface them live.
   Visibility remains bounded by what each upstream CLI emits on its JSONL
   stream (`Support::Partial`), and live vendor verification remains open
   under `KI-11`.

## Evidence used

- Adapter declarations: `morpheus-runtime/src/adapters.rs::HARNESS_REGISTRY`.
- Native CLI build, flags, and image attachments: `NativeCli::build_command_with_options`, `NativeCli::build_command_with_images`, `materialize_image_attachments`.
- ACP lifecycle, permissions, commands, images: `morpheus-runtime/src/acp.rs`.
- Codex app-server lifecycle, approvals, usage: `morpheus-runtime/src/codex.rs`.
- Session discovery and resume use `morpheus-runtime/src/sessions.rs`.
  `morpheus-cli/tests/session_discovery.rs` verifies structured filters,
  the effective child scope in CLI JSON, and keyboard and mouse selection
  in the real picker. These fixtures use local session files.
- `morpheus-cli/tests/perf_release.rs` times a built-in worker request and
  a subsequent `/swap pi` through the sealed handoff. The timer stops before
  invoking the destination model.
- Built-in loop: `morpheus-runtime/src/builtin_loop.rs` and its tests.
- Black-box harness fixtures: `morpheus-cli/tests/cli.rs`,
  `morpheus-runtime/tests/native_delivery.rs`.
