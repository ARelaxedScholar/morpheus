# Known issues

Open, reproducible problems that are not fixed in this phase. Each entry says
what a user sees, the workaround, and what would make it done.

## KI-1 — Writing roles pass Morpheus toolset names to native allowlists

- **Symptom:** an implementer on a native CLI can receive `--allowedTools
  file,search,terminal,skills` (Morpheus vocabulary) instead of the harness's
  own names (`Read`, `Edit`, `Bash`, …). A strict harness may reject the
  command or ignore the list.
- **Scope:** writing roles on `claude`; read-only roles already use
  `read_only_native_tools`. `codex`/`opencode` have no allowlist flag and now
  receive an empty list.
- **Workaround:** use the built-in harness, reasonix/pi (their allowlists are
  mapped), or a profile whose toolset list matches the harness.
- **Done when:** a typed per-harness toolset map drives the flag and a fixture
  proves the exact argv. Owner: Phase Four.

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

## KI-5 — ACP resume is a handoff, not a native session reload

- **Symptom:** `/resume` of an ACP (`agy`, `reasonix acp`) conversation builds a
  compact handoff packet and starts a fresh session; it does not call a native
  `session/load`.
- **Workaround:** the handoff preserves user intent, rules, handles and recent
  turns; the operator is told what was carried.
- **Done when:** ACP `session/load` is implemented and verified. Owner: Phase
  Three/Four.

## KI-6 — Native sub-agents are mostly invisible

- **Symptom:** a Claude/Codex/OpenCode harness may spawn its own child agents;
  Morpheus sees only the parent's tool activity, and sometimes nothing.
- **Workaround:** use Morpheus `dispatch`/plans for a monitorable team.
- **Done when:** each adapter forwards native child events into the universal
  event interface. Owner: Phase Two.

## KI-7 — Plan without a reviewer reports `pass`

- **Symptom:** a plan containing only implementer steps has no PASS verdict but
  `plan_status` returns `pass` because every dispatched step succeeded.
- **Interpretation:** the plan ran; it was not reviewed. The status does not
  claim a verified review (verdict is `null`), but a script that only reads
  `status` can mistake execution for verification.
- **Workaround:** require a reviewer step in plans that need verification; use
  `edelweiss_verify`/`morpheus verify` for a deterministic Mark.
- **Done when:** a distinct `unverified` status (or a required-reviewer policy)
  is added. Owner: Phase One follow-up.

## KI-8 — Long-running provider turns still depend on transport health

- **Symptom:** the HTTP client allows 20 s to connect and 180 s per read/write.
  A streaming provider that stalls for more than 180 s between chunks fails
  even though the plan has no wall-clock deadline. A silent native CLI can
  block until cancelled.
- **Workaround:** cancel and retry; plan steps have no arbitrary deadline, but
  transport failures are reported honestly.
- **Done when:** a stall watchdog distinguishes a quiet agent from a dead
  transport, and reconnect/resume is verified. Owner: Phase One/Two.

## KI-9 — Read-only plan steps on external targets are not enforced

- **Symptom:** `"read_only": true` on a reviewer step makes an external
  reviewer serialize (never run in a parallel wave) and disables repair, but it
  does **not** physically prevent the harness from writing. The step still runs
  under the normal reviewer profile; the harness's own permission posture is
  the only write boundary. This is the documented AGENTS.md compromise ("an
  external reviewer target cannot be constrained and therefore serializes"),
  but the flag reads stronger than it is.
- **Workaround:** use the built-in `morpheus` reviewer when a pure reader is a
  guarantee; otherwise rely on the reviewer profile's `repo_read` grant and the
  harness's own sandbox/permission mode.
- **Done when:** each external adapter selects its native read-only mode for a
  read-only step (`claude --permission-mode plan`, `codex --sandbox
  read-only`, `opencode --agent plan`) and a fixture proves writes fail. Owner:
  Phase Four (typed capabilities).

## KI-10 — Performance coverage is incomplete

- **Symptom:** the release baseline covers cold/warm one-shot turns, status,
  deterministic learning and RSS. It does not cover first TUI frame,
  Enter-to-dispatch, session search at 1k/10k, long-conversation rendering,
  harness switching, sub-agent creation, or token overhead.
- **Workaround:** treat `docs/PERFORMANCE.md` as the current measured surface,
  not a complete budget.
- **Done when:** the missing rows have reproducible PTY/live harnesses. Owner:
  Phase Two/Three.
