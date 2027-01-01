# Morpheus — contract spec (v0)

Status: active v0 contract (core gates verified in `morpheus-core`; imperative shell in `morpheus-runtime`). Derived from a structural comparison of three systems that
must stay separate. Nothing here is code shared with Hashmal or Octopus.

## 0. Three domains, three ledgers, no sharing

| System | Domain | Atomic unit | Ledger answers |
|---|---|---|---|
| Hashmal | Single-line-diagram verification compiler (offline, NERC protection) | a **claim** about a drawing element | "what is true about this diagram, and on what evidence?" |
| Octopus | Agentic OS runtime (long-horizon autonomy) | a **movement** of an artifact across an interface boundary | "what crossed a boundary, and was it allowed?" |
| Morpheus | Control pane + overlay over foreign agent harnesses | a **sighting**: one request the model saw, plus the policy that shaped it | "what did the model see, what was withheld, and what did it do?" |

Binding rule: **no shared schema, no shared code, no shared file.** The three
ledgers are three independent implementations of one *pattern* (append-only,
typed refusals, hash-chained, verifier-gated). That is deliberate duplication,
because the semantics differ:

- Hashmal's ledger mutates a graph it owns. Its invariant is graph revision
  monotonicity and a before/after sha256 per attempt.
- Octopus' ledger never mutates anything. Its invariant is that a refusal is
  still a row.
- Morpheus' ledger never mutates anything and owns no domain state at all. Its
  invariant is that every byte the model saw is attributable to a policy
  decision.

Hashmal stays exactly as it is. Morpheus must never write to
`commit_ledger.jsonl`, never import Hashmal types, and never learn Hashmal's
schema. If Morpheus needs a fact from Hashmal, it calls `hashmal harness-rpc`
as an ordinary tool and treats the reply as an observation like any other.

## 1. Sight contract — what the model sees

The single seam. Every harness (Hermes child, claude, codex, reasonix, opencode,
pi) is reduced to two calls:

```
shape(request) -> (shaped_request, sight_record)
observe(response) -> (delivered_response, effect_record)
```

`shape` is deterministic and pure. Given the same request and the same policy
snapshot, it produces byte-identical output. No clock, no randomness, no model
call. This is what makes the whole overlay replayable and what makes an A/B
attributable: a difference in cost can only come from the policy snapshot.

Policy axes, each independently togglable per child:

| Axis | Values | Effect |
|---|---|---|
| `freehand` | `off` \| `on` | minimise prompt + tool surface |
| `toolsets` | explicit list | which tool schemas ship at all |
| `prompt_sections` | explicit list | which system-prompt sections survive |
| `receipts` | `full` \| `handle` | return handle+hash instead of payload |
| `edg` | `off` \| `gdr_ccs` | guarded reuse + callback omission (HMM) |
| `budget_meter` | `off` \| `visible` | expose remaining budget to the model |

Tier gate. `freehand: on` is only admissible when the routed model is above the
capability crossover. Measured evidence: on Terminal-Bench 4, first-party
harnesses beat Freehand on all three lower-tier models (+5.1 to +6.7 pp) and
lose to it on all three frontier models (-2.5 to -7.6 pp). A child routed to
DeepSeek-V4.1-Flash with `freehand: on` must be refused with
`below_tier_crossover`, not silently allowed. Tier is read from the resolved
route, never guessed.

### 1.1 Adapter tiers & ToS-safe hotswap

Morpheus does not intercept or MITM closed subscription CLIs. Every harness is
bound to one of two explicit adapter tiers:

| Tier | Harnesses | Mechanism & admissible axes |
|---|---|---|
| `adapter: wire_overlay` | Open/BYOK & OpenAI-compatible harnesses (`pi`, Hashmal's Python harness, `reasonix`, direct API routes) | Full deterministic `shape(request)` / `observe(response)` wire shaping: `freehand: on`, Folio `receipts: handle`, `edg: gdr_ccs`, `budget_meter: visible`. |
| `adapter: native_cli` | Closed subscription CLIs (`agy`, `claude`, `codex`) | Official documented headless/streaming interfaces only (`agy acp`, `claude -p --output-format stream-json`, `codex exec`), official tool-restriction flags (e.g., `claude --allowedTools Bash`), and MCP/hooks. Zero unofficial wire MITM or ToS-violating transport hijacking. |

Adapter gate. Requesting an axis that the bound adapter cannot enforce natively
(for example, `freehand: on` on a `native_cli` harness without an official
tool-restriction flag) must be refused cleanly with `unsupported_adapter_axis`,
never silently degraded or worked around by transport interception.

Turn end. A one-shot CLI turn ends when the harness reports the turn is over,
not when its process happens to die. `pi -p --mode json` prints
`{"type": "agent_settled"}` and then parks with its stdout pipe open
indefinitely; an EOF-only reader therefore never returns, and the pane shows
`streaming · ◌ wait Ns` forever after a complete answer. The adapter treats a
documented terminal event as the end of the turn, gives the child a short grace
to exit on its own (a well behaved harness keeps its real exit code), then kills
the lingerer and reports the turn as `ok`. Invariant: a completed turn reaches
the ledger and the TUI within seconds of its last event, whatever the child
process does afterwards. Regression test:
`morpheus-runtime/tests/native_delivery.rs::a_terminal_event_ends_the_turn_even_when_the_child_lingers`.

Steering. `/steer` redirects a turn already in flight. The built-in loop owns a
step boundary: a mailbox is drained after the current tool batch is committed
and before the next model call, so the steer lands without interrupting. An
external harness owns its whole turn and ACP has no steering message, so the
adapter interrupts at the current step (`session/cancel`), keeps the partial
output as an assistant entry, and sends the steer on the same warm session with
a `[MORPHEUS STEER]` marker. A harness that ignores cancel is terminated by the
existing fallback; the steer still goes out, on a cold session if necessary.

ACP text. Only `session/update` notifications whose `sessionUpdate` is
`agent_message_chunk` are assistant output; every other documented kind
(thoughts, tool calls, plans, usage, session info) is routed elsewhere or
dropped. An agent that resends the message as a cumulative snapshot rather than
a delta contributes only the new suffix, and a replay of the whole message
contributes nothing. Invariant: the reply streams once, in order, and a
snapshot-style update never restarts it from the top. Regression tests:
`morpheus-runtime/src/acp.rs::non_message_session_updates_never_become_assistant_text`,
`::snapshot_chunks_do_not_restream_the_reply`.

Mid-thread agent hotswap. Morpheus owns the canonical thread, external
handle-addressed memory, and deterministic Mark verifiers outside all child
CLIs. Swapping agents mid-thread (`agy` -> `claude` -> `pi`) passes a compact,
role-typed handoff packet instead of a flattened transcript dump:

```
handoff := (verbatim_user_intent_and_rules, memory_and_artifact_handles, latest_mark_state)
           + trailing turns within a bounded wire budget
```

The newest turns travel verbatim up to a fixed character budget; everything
older folds into the packet's reference document, which the receiving agent can
retrieve with `read_handle`. No turn is dropped from the receipt, and the wire
block stays bounded. A handoff is queued whenever the receiving substrate
cannot continue the thread: a harness change, an ACP/codex model respawn, or a
role switch that lands on a different harness. A same-harness model switch on a
CLI harness keeps its native session (`--resume` + `--model`) and costs no
context.

Passing handles and verified state rather than re-serialized prose preserves
prefix caches across swaps and honors Compaction Laundering (`2610.29869`).

## 2. Grant contract — what a child may do

Adapted in shape, not in code, from Octopus' grant formation. Morpheus' grant is
narrower than Octopus': it governs the *model boundary*, not the filesystem.

A grant is formed per child at spawn, from stored inputs, and enforced outside
the model:

```
grant = intersect(
    parent_grant,          # never widened, only narrowed
    child_declaration,     # what the task asked for
    tier_policy,           # which axes are admissible for this model
    workspace_policy       # which repos/paths/dirs this project allows
)
```

Properties that are non-negotiable:

1. **Narrowing only.** A child grant is a subset of its parent's. No path
   widens authority.
2. **Recomputed at arrival.** The grant is not cached as authority. The stored
   snapshot is evidence of what happened, not permission to do it again.
3. **Enforced outside the model.** A refusal is produced by the runtime before
   the request leaves, never by instructing the model to decline.
4. **Typed refusals, closed vocabulary:**
   `below_tier_crossover`, `toolset_not_granted`, `prompt_section_not_granted`,
   `unbound_receipt`, `stale_policy`, `unknown_harness`,
   `unsupported_adapter_axis`, `malformed_barricade_artifact`.

## 3. Mark contract — what counts as done

The anti-vibe gate. A mark is recorded only after a deterministic check passes.
Nothing emits marks: not the model, not the harness, not the overlay.

```
mark := (task_id, claim, verifier, verifier_params, artifact_ref, passed_at)
```

Rules:

- A failed verdict never becomes a mark. The attempt is still a ledger row
  (`VerificationFailed`), and the caller decides whether to retry.
- The verifier runs on the artifact edge: the check happens between the child
  producing something and the parent consuming it. Deterministic only — exit
  codes, hashes, file existence, schema validity, test results. A model judging
  a model is not a mark, it is an opinion.
- Promotion follows the mark, not the narrative. A skill is written, a cost
  profile is adopted, or a task is reported complete only after its mark exists.

This is the same shape as Theorem Factory's rule that a project only moves to
verified through its own gate — same pattern, separate implementation.

### 3.1 Memory substrate

Durable truth is separated from disposable search indexes so multi-machine
operation stays conflict-free and deterministic:

- **Per-host, per-tab append-only logs:** each profile appends only to
  `profiles/<profile>/logs/<host>-<tab>.jsonl`. Appends hold an exclusive file
  lock, so tabs — even in different workspaces sharing the same `default`
  profile — keep one valid hash chain instead of interleaving rows.
- **Mark-promoted immutable cards:** only facts and skills backed by a passing
  deterministic Mark (Section 3) are promoted into `cards/<slug>.md` with YAML
  frontmatter (`handle`, `sha256`, `scope`, `mark_ref`, `summary`). No
  LLM-summarized overwrites.
- **Sync and viewing:** plain Git (or Syncthing) syncs `logs/` and `cards/`
  across machines. Obsidian, if used at all, is strictly an optional read-only
  human viewer over `cards/`.
- **Disposable local index:** each host builds a local SQLite `FTS5` (and
  optional `sqlite-vec`) index purely as a derived cache from `cards/`. The
  index is never synced and can be deleted and rebuilt deterministically at any
  time.

### 3.2 Deterministic role profiles & artifact barricades

**Declarative role profiles (`profiles/*.toml`).** Roles map deterministically
to `(harness, model, grant, policy_axes)` rather than letting an LLM invent
ad-hoc subagents (avoiding the 3.0x unstructured subagent overhead measured in
HarnessTax, `2612.05657`). Swapping a backend (e.g., API DeepSeek to local
hardware) or adding custom profiles is a single-line config change. Default
roles:

| Role | Boundary & responsibility |
|---|---|
| `orchestrator` | Read-only planning and dispatch over handles and Marks (prevents context rot). Delegates implementation and review through the bounded `dispatch` tool, which runs the configured implementer/reviewer as child `morpheus run` processes under their own grants. |
| `implementer` | Scoped write and test grant, bounded by spec, verifier, and reviewer. |
| `reviewer` | Read-only adversarial audit on the diff/artifact edge (`PASS` / `NEEDS_FIX`); cannot edit files or emit Marks. |
| `verifier` | Deterministic non-LLM checks only; sole issuer of Marks. |

**Artifact barricades (`barricade: bool`, default `false`).** When
`barricade = true` on a role, zero raw conversational prose from that role
crosses to other agents:

- The barricaded role may emit only a schema-validated structured artifact
  (e.g., `{ verdict, findings: [{ file, line, severity, invariant, repro }] }`).
  Downstream roles consume only the validated artifact handle.
- Blocking free-form prose prevents cross-model persona/tone contagion and
  reinforces Compaction Laundering (`2610.29869`) by stopping rhetoric from
  bypassing schema validation.
- Output that fails the role's declared `artifact_schema` is rejected at the
  artifact edge with typed refusal `malformed_barricade_artifact`.

## 4. Sight ledger row

Append-only JSONL, one row per shaped request and one per observed response,
linked by `request_id`. Content hashes are BLAKE3 or SHA-256; whichever is
chosen is fixed for v0 and never mixed.

```json
{
  "seq": 41,
  "recorded_at_unix_ms": 1791528512739,
  "kind": "RequestShaped",
  "request_id": "req_7f3a",
  "run": { "id": "run_morpheus_0007", "child": "child_2", "parent_grant": "g_11" },
  "harness": "reasonix",
  "route": { "provider": "deepseek", "model": "deepseek-flash", "tier": "lower" },
  "policy": {
    "freehand": "off",
    "toolsets": ["terminal", "file"],
    "prompt_sections": ["identity", "tool_contract", "safety"],
    "receipts": "handle",
    "edg": "gdr_ccs",
    "budget_meter": "visible"
  },
  "shape": {
    "prefix_bytes": 9120,
    "prefix_tokens": 2280,
    "tools_count": 4,
    "tools_bytes": 6900,
    "request_sha256": "…"
  },
  "elided": [
    { "receipt_id": "r_0091", "handle": "sha256:…", "bytes": 48120, "retrievable_by": "read_handle" }
  ],
  "refusals": []
}
```

Refusal example, same shape, `kind: "DeliveryRefused"`:

```json
{ "seq": 42, "kind": "DeliveryRefused", "request_id": "req_7f3b",
  "reason": "below_tier_crossover",
  "detail": "freehand=on with model deepseek-flash (tier=lower); measured loss 5.1pp" }
```

## 5. Ablation accounting

Because `shape` is pure, attribution is arithmetic, not argument:

- turns are cut by `edg` (callback omission) — a *turn* effect.
- tokens per turn are cut by `toolsets`, `prompt_sections`, `freehand`,
  `receipts` — a *prefix and receipt* effect.

Never put both in one arm. Record `prefix_tokens`, `tools_bytes`, `elided.bytes`
and per-child turn counts on every row so any run can be decomposed after the
fact without re-running it.

## 6. What was taken from where, and what was refused

Taken as pattern, reimplemented:

- append-only ledger where a refusal is a row, not a silent drop (Octopus)
- typed, closed reason vocabularies (Octopus)
- grant formed from stored inputs and enforced outside the model (Octopus)
- verifier-gated mark as the only path to promotion (Octopus)
- two-question grant: what can I do, what do I need to do (Octopus)
- callback omission and guarded reuse (HarnessMinusMinus EDG/GDR/CCS)
- minimal surface + budget meter (Freehand), with the tier gate honoured
- handle-based receipt offloading with recoverable source (Folio)

Refused:

- Octopus' kernel/interface topology. Worth reading, wrong shape here: it costs
  an artifact round-trip per hop and Morpheus has to sit in front of harnesses
  it does not own.
- Octopus' macOS/Swift client.
- Any reuse of Hashmal's ledger schema, types, or files. Different domain.
- Model-judged verification. Deterministic or it is not a mark.

## 7. Correction to an earlier claim

Octopus does have memory and skills (`docs/contracts/MEMORY_AND_SKILLS.md`):
memory is an artifact made visible through bindings, a memory change is a run,
retrieval is binding-scoped rather than a global read, and a `self-improvement`
skill carries the guidance. So it is not "OS primitives with no learning" as
stated earlier in conversation. The real distinction is narrower and still worth
making: Octopus' learning is bound to runs and gated by bindings, while Hermes'
skills and memory are ambient and load automatically. Morpheus should take
Octopus' *binding* discipline for what a child may recall, and Hermes' ambient
compounding for what the operator has already learned.
