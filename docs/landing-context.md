# Morpheus — context and decisions landed

Date: 2026-12-08. This is the working record of the session that produced
`contracts-spec.md`. It exists so the reasoning does not have to be re-derived.

Verification status is marked throughout:
  [V]   verified first-hand in this session (abstract or source read, or measured)
  [R]   reported by a research subagent, ID verified, body numbers not re-checked
  [M]   measured on this machine (sqlite / prompt-size / binary inspection)

---

## 1. What was actually being asked

It started as one task with four tracks (a literature hunt for zero-GPU
HarnessMinusMinus / Freehand-tier mechanisms to ablate inside Hashmal), and
turned into three separate projects that must not be conflated:

1. **Hashmal** — an offline single-line-diagram (SLD) and NERC protection
   verification compiler. Rust workspace, ~136k Rust LOC and ~252k Python LOC
   at `/home/user/Documents/hashmal`. Domain: electrical drawings. [M]
2. **Hermes** — the agent being used, which the user finds too bulky for their
   own machine while still wanting it on other machines. [V]
3. **Morpheus** — the new thing: a lean, terminal-resident control pane plus an
   overlay that shapes what models see, across harnesses that already exist.

Plus a standing ambition (the "ScientistTwo" thread): a self-improving research
partner, so that a session like this one compounds instead of repeating.

---

## 2. Research: what the literature actually says

21 arXiv IDs were verified first-hand against `arxiv.org/abs` (title and date).
Several full abstracts were read. Numbers marked [R] came from subagent full-text
reads and matched the abstracts wherever both existed.

### 2.1 The eviction / compaction line

| Paper | ID | The number that matters |
|---|---|---|
| Folio | 2611.16627 | L1 turn note / L2 runtime manifest / L3 captured record; fold is programmatic, median 0.6 s, 66/75 tasks vs 54 for model-written compaction, 2.4x cheaper [V abstract; 7.3x and 613 ms are body numbers, R] |
| transparent-compact | 2610.20116 | planted facts 99.3% vs 75.6%; commitments +10/+16/+4/-5 by model; interaction p=0.16 [V] |
| Agent-Controlled Forgetting | 2610.10590 | 231,951 vs 912,492 end-state prompt tokens; 50% fewer cumulative input tokens; but 17% slower and one degraded continuation [R] |
| Beyond Compaction (CWL) | 2606.11213 | "shed episodes whose effects are already persisted"; evidence is a single 89-task session [R] |
| Compaction Laundering | 2610.29869 | forged approvals survive compaction 87-100% in flattening harnesses, 0% in role-typed, up to ~908k window; code check catches 77%, demotes 2% [V] |
| What Should an Agent Remember | 2610.00366 | eviction, not ranking, is what causes bounded-memory failure [R] |
| git-harness / DTOC | 2611.40368 / 2609.26121 | ledger+handle over offloaded receipts; cheaper siblings of Folio [R] |
| SJC | 2610.20927 | drop summary entries not backed by environment output [R] |

### 2.2 The memory / harness line

| Paper | ID | The number that matters |
|---|---|---|
| Freehand | 2612.02442 | lower tier: Codex 34.9 vs 29.2, Claude Code 41.6 vs 34.9, DeepSeek Harness 28.9 vs 23.8. Frontier: Freehand 57.1 vs 54.6, 61.9 vs 54.9, 57.1 vs 49.5 [V] |
| Freehand A2 (tools -> bash) | 2612.02442 | static prefix 5.2K-15.1K tokens -> ~0.35K (-93% to -98%); cumulative input tokens -44% to -91% [V] |
| Remembering Is Not Being Right | 2612.11030 | compaction ends the missed-action failure and leaves the wrong-value failure; agents act on records they wrote themselves; 23/30 edited vs 3/90 control [V] |
| HarnessTax | 2612.05657 | harness barely moves success, hugely moves cost: Claude Code 2.1x Pi on TB4 with no success gap; Pi has 4 tools and is Pareto-optimal; Codex subagents 3.0x cost, no gain [V] |
| VISTA (LLM Agents Are Latent Context Managers) | 2606.30005 | 22.7 -> 50.7% on LOCA-Bench; ablating the dashboard alone costs 13.4 points [R] |
| UnderPar | 2612.07926 | delta conversations: uncached input 5,793 -> 175 tokens per call [R] |
| CORAL | 2610.40350 | 6-7x fewer input tokens than ReAct; 8B model 42.8% GAIA [R] |
| More Than Just a Model | 2612.09954 | harness choice shifts safety behaviour >=10 pp, up to 46 pp [R] |

### 2.3 Speculative / rollback / visual anchors

| Paper | ID | The number that matters |
|---|---|---|
| SWAN | 2612.00940 | lossless by provable containment: hides 85.7 / 29.5 / 67.2% of serial tool time vs SPORK 55.2 / 10.8 / 37.5 [R] |
| Agent-Kernel | 2611.31727 | subgraph recovery 100% vs 55% at budget 3, formal state preservation [R] |
| Crab | 2604.28138 | OS-level checkpoint/restore: recovery 8% -> 100%, checkpoint traffic -87%, within 1.9% of fault-free time [R] |
| HiVe-Mem | 2611.12872 | grounded crop reuse: 0.658M/0.748M vs 7.812M/7.350M tokens (-91.6%/-89.8%), F1 35.94 vs 32.95 [R] |

Negative result worth keeping: **no paper called "HarnessMM-V" exists.** An arXiv
`all:"HarnessMM"` query returns only 2610.32813. Do not cite it.

---

## 3. The finding that decided the memory argument

The question was whether model-written memory is a win. It is conditionally a
win, and the condition is not model tier for the axis that matters most.

**Fact loss under summarization is tier-independent.** Model-written summary on
planted facts: 75.3% on Qwen (lightweight), 75.6% on Sol (frontier). The paper's
own words: it "lost about as much on the frontier model as on Qwen." Frontier
intelligence does not rescue fact retention. [V]

Tier changes two other things instead:
- **Commitments (stated rules)**: transparent compaction led by 10/16/4 points on
  the lightweight models and trailed by 5 on Sol (74.1 vs 69.1), p=0.16.
- **Ability to compensate**: identical lossy context gave pi-vcc 98% recall on
  Qwen and 46% on Luna. The loss was fixed; the recovery effort was not.

Therefore the settled rule:
- **facts** -> deterministic verbatim compaction, handle-addressed, recall proved
  by probe. Never trust the model's own summary, at any tier.
- **rules and intent** -> carried verbatim, never rewritten by a model or heuristic.
- **tool output** -> the only thing stripped, and every strip site marked with what
  left and how to recover it.

And: a frontier model losing a quarter of its facts looks exactly as confident as
one that did not. The probe is the only instrument that distinguishes them.

---

## 4. Caching: where memory lives decides the cost

Prompt caches are prefix-based. Measured on this provider: 401,024 of 425,350
prompt tokens were cache hits — 94%. [M]

| Placement | Cache cost | Who can ship it |
|---|---|---|
| Agent rewrites bytes in the prompt (transcript editing) | Highest — every edit invalidates the suffix | Only a harness that owns the loop (Freehand can; an overlay cannot) |
| Memory outside the prompt, addressed by handle `{handle, hash, bytes, summary}` | ~None — retrieval appends at the end | An overlay can |
| Append-only prompt assembly | Lowest | Either |

Settled: handles plus append-only assembly. The agent edits **data**; the runtime
renders the prefix deterministically. Never the reverse.

The same trick appears twice: HMM's EDG already lets an agent author its own
control flow as external data and then stops calling the model. That is
self-management with zero cache cost. Freehand's per-turn transcript rewriting is
the cache-hostile version of the same instinct.

**Structural constraint specific to an overlay:** at the wire you can grant the
model elision and retrieval requests. You cannot grant transcript editing, because
the transcript is the foreign harness' private state. Real transcript rewriting
means owning the loop, which is the thing we are not building.

---

## 5. Hashmal: what already exists (and must stay untouched)

Inspected source [M]:

- `crates/hashmal-perceptual/src/edg.rs` — 1,148 lines implementing
  EDG/GDR/CCS with the arXiv:2610.32813v3 section citations, compile-time DAG and
  literal-closure validation, guard evaluation over predecessor receipts, CCS
  receipts binding canonical graph hash + argument hash + tool receipt hash.
- `harness_session.rs` — 6,365 lines; writes `commit_ledger.jsonl`, one row per
  attempt with `attempt_seq`, `attempt_id`, before/after graph revision,
  before/after sha256, claim tier, requested vs effective status, reason code,
  accepted flag, claims, evidence — including REJECTED rows.
- **No LLM loop.** `hashmal harness-init` creates a session dir;
  `hashmal harness-rpc <session_dir>` serves JSONL receipts over stdio. No
  messages array, no base64 images, no chat/completions call anywhere in the
  crates. The model's context is built by the outer agent.
- Consequently: eviction/compaction is genuinely unimplemented, and the prefill
  lever is entirely the size and stability of the JSON receipts Hashmal returns.

Boundary rule: Morpheus never writes `commit_ledger.jsonl`, never imports Hashmal
types, never learns its schema. If it needs a fact, it calls `harness-rpc` as an
ordinary tool.

---

## 6. Hermes measurements (the "too bulky" question)

Code: 3,240 Python files, 1,105,888 lines, essentially no tests inside the
package. [M]

Static prefix per call: [M]

| Part | Size |
|---|---|
| system prompt | 23,764 chars (~5,941 tk) |
| skills index | 8,950 chars (~2,238 tk) |
| memory + profile | 3,834 chars (~958 tk) |
| tool schemas | 32,898 bytes, 19 tools (~8,224 tk) |
| **total** | **57,145 bytes ~ 14,286 tokens** |

Freehand's measured first-party band is 5.2K-15.1K tokens, so Hermes sits at the
top of it — near-maximal headroom on the published table.

Prefix traffic dominates: 14,286 tokens x 4,072 tool results in stored history =
58.2M tokens of prefix, against 3.11M tokens of actual observations. Ratio 18.7x.

Observations by tool (8,020 messages, 4,072 tool results) [M]:

| Tool | Calls | Approx tokens | Share |
|---|---|---|---|
| web_search | 208 | 0.90M | 29.0% |
| terminal | 2,260 | 0.77M | 24.9% |
| read_file | 344 | 0.46M | 14.9% |
| web_extract | 84 | 0.39M | 12.5% |

Enabled toolsets never called once: image_gen, tts, computer_use, connections,
mobile_device — plus browser (2 calls, and broken on this host: chromium exits
127, missing libglib).

**RTK, assessed honestly.** RTK ("Reusable Token Kompressor") is a Rust CLI that
rewrites shell commands to condensed-output equivalents; its own docs say built-in
Read/Grep/Glob pass through untouched. It is not a tool replacement. On this
history it would attack the terminal bucket only: 0.77M tokens, and at 60-90%
compression that is 0.46-0.70M tokens saved — 15-22% of observations, roughly
0.8-1.2% of total prefix+observation traffic. Cheap, low-risk, not drastic.

**The correction that reframed the plan:** this machine's `deepseek-flash` *is*
`DeepSeek-V4.1-Flash` (confirmed from `api.deepseek.com/models`: name
"DeepSeek-V4.1-Flash", 1,048,576 ctx, text+image). [M] That is one of the three
lower-tier models where first-party harnesses beat Freehand by 5.1-6.7 points. So
a bash-first minimal Hermes on this model is the measured-losing configuration,
and the tool collapse must be a per-model profile validated on a frontier driver.

Also disabled this session: `antigravity-agy`. Its transport flattens the whole
conversation to text and rebuilds Hermes' system prompt as the agent's system
prompt (agy 1.5.14 rejects it in the body slot), so it pays the prompt on every
turn with no cacheable prefix — and flattening is exactly the failure mode
Compaction Laundering measures. Removing it dropped a context liability and a
provenance liability at once. `antigravity-subscription-directsdk` is still
enabled and is a different design (persistent worker with history diffing).

---

## 7. Octopus: what was taken

`miuuyy/Octopus-SI-OS`, Rust, MIT, 1,330 stars, v0.1.1 ships
`Octopus-0.1.1-linux-x64.tar.gz` — the macOS badge is only about the Swift client.

Read `docs/contracts/` (LEDGER_INDEX, POLICY, VERIFIERS, ARTIFACTS,
MEMORY_AND_SKILLS). What it got right that we want:

- "The provider interface builds what the model sees" — the overlay seam as a
  first-class primitive.
- Movement ledger: append-only, and **a refusal is a row too**, typed, never a
  silent drop. Closed vocabulary: `no_binding`, `policy`, `verification_failed`,
  `unknown_interface`, `unknown_run`, `stale_epoch`, `checkpoint_spent`,
  `settled`, `malformed`.
- Grant formed from stored inputs and recomputed at every arrival, enforced
  outside the model; formation must be pure (no clock, no randomness) or replay
  is impossible.
- Mark: recorded only after a deterministic verifier passes. "Nothing emits
  marks — not the model, not the interface."
- Workers as two JSON files, not programs — which is how many harnesses attach
  without building many harnesses.

Correction to an earlier claim in conversation: Octopus **does** have memory and
skills (`MEMORY_AND_SKILLS.md`): memory is an artifact visible through bindings, a
memory change is a run, retrieval is binding-scoped rather than a global read, and
a `self-improvement` skill carries the guidance. The real distinction is narrower:
Octopus' learning is run-bound and binding-gated; Hermes' is ambient and
auto-loaded.

Refused from Octopus: its kernel/interface topology (an artifact round-trip per
hop, and Morpheus sits in front of harnesses it does not own) and its client.

---

## 8. Morpheus: the design landed on

**Name.** Morpheus, not Matrix. Matrix names the substrate; the interesting part is
the layer that decides what the perception is. Both names are taken on crates.io
and npm; the crates.io `morpheus` is a "totally broken matrix client," which is
either a warning or an omen.

**Shape.** Not a harness — harnesses stay whatever they already are. A control
pane plus an overlay, in the terminal.

**Three contracts** (full detail in `contracts-spec.md`):

1. **Sight** — `shape(request, policy) -> shaped` and `observe(response) ->
   delivered`. `shape` is pure and deterministic: no clock, no randomness, no
   model call. That purity is what makes cost attribution arithmetic instead of
   argument. Policy axes, each independently togglable per child: `freehand`,
   `toolsets`, `prompt_sections`, `receipts` (full|handle), `edg` (off|gdr_ccs),
   `budget_meter`.
2. **Grant** — `intersect(parent_grant, child_declaration, tier_policy,
   workspace_policy)`. Narrowing only; recomputed at arrival; enforced before the
   request leaves. Closed refusal vocabulary including `below_tier_crossover`.
3. **Mark** — recorded only after a deterministic check passes (exit code, hash,
   file existence, schema validity, test result). Promotion follows the mark, not
   the narrative. A model judging a model is an opinion.

**Where the prefix can be stripped** — three places, not interchangeable:

| Layer | Strippable without a fork? | Why |
|---|---|---|
| A Hermes child (`delegate_task`) | Yes, per task | `toolsets`, `provider`, `model`, `reasoning_effort` are core task fields; a `delegation.backend` may return a route with `request_overrides` |
| A foreign CLI (claude, codex, opencode, reasonix, pi) | Only at the HTTP wire | It builds its own prompt and schemas before any request leaves |
| A CLI on its own endpoint (agy, gemini) | No | Its traffic never passes a base URL you control |

Seven harnesses are already installed on this machine: claude, codex, opencode,
agy, reasonix, gemini, pi. [M]

**Isolation rule.** Three domains, three ledgers, three formats, no shared schema
and no shared file:
- Hashmal: mutates a graph it owns; invariant is revision monotonicity + hashes.
- Octopus: never mutates; invariant is that a refusal is still a row.
- Morpheus: owns no domain state; invariant is that every byte the model saw is
  attributable to a policy decision.

Same pattern, independent implementations. That is correct duplication.

**Ablation accounting.** Turns are cut by `edg`; tokens per turn are cut by
`toolsets` / `prompt_sections` / `freehand` / `receipts`. Never in the same arm,
or attribution is lost.

---

## 9. Edelweiss: what it can and cannot prove

`~/Documents/edelweiss`, binary `edw`, fail-closed formal verification gate for
AI-generated Rust. `edw freeze <spec>` checks a formal spec for contradictions and
vacuity, hashes it, writes an immutable lockfile; `edw verify <impl> --lock` stages
spec + candidate in an isolated tempdir, audits the AST for cheats, and runs a
pinned `verus --no-cheating`. 42 verified obligations in `edw-core`, 0
assume/admit/external_body/unsafe; 12 red-team fixtures all exit non-zero. Not yet
built on this machine (no `target/release/edw`). [M]

It verifies the **policy core**, not the natural-language spec. Its own design
constraint — functional core, imperative shell — is the same split Morpheus needs
anyway, so verification is not overhead added for its own sake.

Expressible as Verus obligations:

| Rule | Obligation |
|---|---|
| shape is pure | no `&mut`, no io, no clock in the signature, then proved |
| grant narrowing | `child_grant subset parent_grant` on every path |
| tier gate | `freehand == On and tier == Lower => Refused(BelowTierCrossover)` |
| elision safety | `elide(r) allowed => exists live bound handle for r` |
| monotone shrink | `prefix_tokens(shaped) <= prefix_tokens(input)` |
| closed refusals | `reason in {7 names}` and every refusal is a row |
| termination | each shaped request consumes fuel; loop terminates |

Not verifiable, and must not be claimed: the proxy/spawn shell, the spec's intent,
any Python, "a model judging a model is not a mark" (policy prose, not a theorem),
and the crossover point itself — that is an empirical constant from a paper, so it
gets **frozen into the lockfile**, meaning changing which models count as
lower-tier requires a new freeze and a visible version bump. That friction is the
point.

---

## 10. Order of work agreed

1. **Eval set first.** 10-20 fixed tasks, pass/fail plus tokens and cost,
   runnable offline, on both a lower-tier and a frontier model. Nothing after this
   is falsifiable without it. (HarnessTax: success barely moves with harness
   choice, so cost cuts are only safe if success is observable.)
2. **RTK** — plugin install, attacks the uncached term, cannot cost accuracy.
3. **Toolset diet** — retire the five zero-usage toolsets plus browser.
   Config-level, reversible, needs a session restart (a tool-list change
   mid-conversation breaks prompt caching).
4. **Bash-first / minimal profile** — per-model, validated on a frontier driver.
5. **HMM callback omission** — highest ceiling, needs a source clone plus a flake
   override, and only attempt once the eval can prove nothing broke.

Parallel track: build `edw`, transcribe the sight and grant contracts into frozen
Verus traits, split `morpheus-core` (pure) from `morpheus-shell` (proxy, spawn,
ledger append).

---

## 11. Corrections made during the session

Recording these so they are not re-introduced:

1. RTK is not a tool replacement; it compresses command output. The tool-collapse
   idea is Freehand's A2, a different lever.
2. "transparent-compact loses 5 points to frontier self-summarization" was wrong
   in framing. The -5 is on *commitments* against deterministic pi-vcc, p=0.16;
   on facts it wins everywhere, and on the frontier 99.3 vs 75.6 is decisive.
3. `hermes prompt-size` does not move when a model-provider plugin is disabled.
   The cost lives in the transport, not the agent's prompt. An unchanged reading
   is expected, not a failed disable.
4. Octopus does have memory and skills. Its difference from Hermes is binding
   scope, not absence.
5. "Lower-tier models lose facts" was imprecise: fact loss under summarization is
   across the board (75.3% vs 75.6%). Tier changes commitments and the ability to
   compensate, not baseline fact retention.
6. No HarnessMM-V paper exists.

---

## 12. Open questions

- Whether to re-enable an Antigravity path: Octopus reports that unsupervised,
  only recent Gemini 4 models (especially Gemini 4 Neon) sustained initiative;
  ChatGPT and Claude models "wait for human direction." If that replicates, the
  long-horizon experiments need that provider back.
- Whether Morpheus keeps a minimal skill/memory store (recommended: yes — the
  compounding half is the only part that improves without effort) or defers
  entirely to Hermes on other machines.
- Whether the canary probe set can be shared with Hashmal's EDG recall checks, or
  must be domain-specific to each harness' task family.
