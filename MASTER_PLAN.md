MORPHEUS — The Universal Agent Harness
0. Mission

Morpheus must become the default environment through which people communicate with, operate, coordinate, and supervise AI agents from the terminal.

A user who installs Morpheus should progressively lose every reason to invoke an individual harness directly.

Morpheus must preserve the capabilities of every integrated harness while introducing capabilities that none of them individually possess.

The product has three fundamental objectives.

    Universality. Every meaningful capability of every supported harness is accessible through Morpheus.
    Lightspeed. Morpheus introduces the minimum physically and computationally necessary overhead.
    Agency. Agents can coordinate, communicate, recover, delegate, inspect their environment and operate Morpheus itself through structured interfaces.

These objectives govern every architectural decision.
1. Non-negotiable engineering constitution
1.1 The Lightspeed Principle

Read and obey AGENTS.md before making changes.

Preserve the following properties.

    One process by default.
    No mandatory background daemon.
    No mandatory network service.
    No mandatory IPC for local operations.
    No unnecessary serialization.
    No redundant model calls.
    No polling when event-driven alternatives are practical.
    No unbounded memory growth.
    No unnecessary traversal of conversation history.
    No blocking filesystem or network operation on the rendering thread.
    No unnecessary duplication of agent context.
    No additional framework without demonstrated necessity.

Prefer, in order:

    Existing in-process functionality.
    Native Rust implementations.
    Operating-system primitives.
    Existing harness protocols.
    Additional subprocesses when genuinely necessary.
    Additional infrastructure only when justified by measurements.

Every optimization claim requires before-and-after measurements.

A reduction in correctness, security, observability or functionality cannot be presented as a performance improvement.
1.2 The Pareto Principle

For every supported harness HH and capability CC, Morpheus should aspire to satisfy:
Capabilities(M)⊇⋃iCapabilities(Hi)
Capabilities(M)⊇i⋃​Capabilities(Hi​)

Evaluate the cost of each capability across:
Cost=(latency,tokens,memory,processes,context loss,operator effort)
Cost=(latency,tokens,memory,processes,context loss,operator effort)

Every additional cost must be identified, measured and justified.

If the underlying harness supports something that Morpheus cannot expose, record it as a capability gap.

Never silently discard functionality to simplify an adapter.
1.3 The agent-shaped principle

Every significant operation should be available through a stable, machine-readable interface.

An agent must be able to:

    Discover available capabilities.
    Inspect its current execution state.
    Discover other authorized agents.
    Delegate tasks.
    Exchange structured messages.
    Retrieve artifacts.
    Inspect dependencies.
    Request clarification.
    Report failures.
    Resume interrupted work.
    Verify completed work.

Human interfaces should operate over the same underlying functionality.

Do not implement important functionality exclusively inside TUI event handlers.
1.4 The preservation principle

Never discard existing functionality merely because its implementation is inconvenient.

Before replacing a subsystem:

    Inventory its existing capabilities.
    Identify its defects.
    Identify its callers.
    Establish its current performance.
    Write regression tests.
    Implement the replacement incrementally.
    Demonstrate functional equivalence or improvement.
    Remove obsolete code only after verification.

Preserve existing user configuration, profiles, sessions, credentials, keybindings, workspaces, permissions, memory and verification guarantees.
2. Mandatory execution protocol

This section applies to every task in this document.
2.1 Never assume a feature works

The existence of any of the following is insufficient evidence of functionality.

    A Rust function.
    A struct.
    A configuration option.
    A keyboard shortcut.
    A rendered interface.
    A passing unit test.
    A successful compilation.
    A README entry.
    A previous agent's implementation report.

Trace the entire execution path.
User actionInput handlerRuntime operationActual harness or workerRuntime event or resultState updateVisible user outcomeIndependent verificationCorrect?Diagnose and repairCompleteNoYes

A feature is incomplete if any link is missing.
2.2 Reproduce before repairing

For every reported defect:

    Identify the expected behavior.
    Reproduce the actual behavior.
    Trace the relevant execution path.
    Identify the root cause.
    Write a failing regression test when practical.
    Implement the smallest complete correction.
    Demonstrate that the regression test passes.
    Verify the actual user workflow.
    Check adjacent functionality for regressions.

If reproduction requires an unavailable provider or credential, implement a faithful controllable fixture and explicitly record the remaining live verification requirement.
2.3 Never weaken tests to obtain success

Forbidden practices include:

    Disabling default permissions to make integration tests pass.
    Removing artifact validation to accept malformed output.
    Increasing a timeout to conceal a deadlock.
    Replacing an integration test with a unit test.
    Changing expected behavior to match broken behavior.
    Ignoring failing tests without a documented external dependency.
    Mocking the exact subsystem whose functionality is being tested.
    Declaring simulated provider execution equivalent to live provider execution.

Tests must exercise production code paths.
2.4 Completion requirements

Every task must produce evidence of:
Requirement	Required evidence
Implementation	Relevant files and functions
Correctness	Automated regression tests
Integration	Complete execution-path test
Usability	Actual terminal interaction
Failure handling	At least one realistic failure scenario
Performance	Measurements for affected performance-sensitive paths
Documentation	Updated behavior and controls
Compatibility	Existing functionality preserved

Use these completion states:

    TODO
    INVESTIGATING
    IMPLEMENTED
    VERIFIED_FIXTURE
    VERIFIED_LIVE
    BLOCKED
    REGRESSED

Never represent IMPLEMENTED as VERIFIED_LIVE.
3. Phase Zero — Establish ground truth

Do not begin large-scale feature development during this phase.
3.1 Inventory the repository

Inspect the entire repository, including:

    Core.
    Runtime.
    CLI.
    TUI.
    Adapters.
    Provider integrations.
    Orchestration.
    Dispatch.
    Permissions.
    Session discovery.
    Memory.
    Verification.
    Tool execution.
    Configuration.
    Authentication.
    Existing test infrastructure.

Review the current working tree, uncommitted modifications and any pending patches.

In particular, reconcile morpheus.patch with existing local work if the patch is present. Preserve local modifications.
3.2 Create a capability matrix

Create docs/CAPABILITIES.md.

For every supported harness, determine its actual support for each capability.
Capability	Built-in	Claude	Codex	Pi	OpenCode	Others
Streaming responses	Audit	Audit	Audit	Audit	Audit	Audit
Tool activity	Audit	Audit	Audit	Audit	Audit	Audit
Session resumption	Audit	Audit	Audit	Audit	Audit	Audit
Model switching	Audit	Audit	Audit	Audit	Audit	Audit
Mid-turn steering	Audit	Audit	Audit	Audit	Audit	Audit
Native commands	Audit	Audit	Audit	Audit	Audit	Audit
Permissions	Audit	Audit	Audit	Audit	Audit	Audit
Context accounting	Audit	Audit	Audit	Audit	Audit	Audit
Images	Audit	Audit	Audit	Audit	Audit	Audit
Skills	Audit	Audit	Audit	Audit	Audit	Audit
MCP	Audit	Audit	Audit	Audit	Audit	Audit
Sub-agents	Audit	Audit	Audit	Audit	Audit	Audit
Cancellation	Audit	Audit	Audit	Audit	Audit	Audit
Recovery	Audit	Audit	Audit	Audit	Audit	Audit

Extend this matrix as additional capabilities are discovered.

Classify every cell as:

    Native and verified.
    Emulated and verified.
    Partial.
    Broken.
    Unsupported upstream.
    Unknown.

Do not guess.
3.3 Establish performance baselines

Create reproducible benchmarks for:

    Cold startup.
    Warm startup.
    First interactive frame.
    Time from Enter to provider dispatch.
    Time from first provider token to screen.
    Tool invocation overhead.
    Tool batch execution.
    Session search.
    Conversation loading.
    Harness switching.
    Sub-agent creation.
    Idle CPU consumption.
    Idle memory consumption.
    Peak memory consumption.
    Rendering long conversations.
    Token overhead introduced by Morpheus.

Measure release builds.

Separate provider latency from Morpheus overhead.

Record median, p95 and p99 where meaningful.

Create docs/PERFORMANCE.md.
4. Phase One — Make orchestration reliable

Priority P0. All subsequent orchestration features depend on this phase.
4.1 Establish a single orchestration state machine

Every orchestrated operation must have an explicit lifecycle.
PlanningValidatingRepairingAwaitingApprovalExecutingReviewingSynthesizingCompletedBlockedCancelledFailed

Extend the state machine to cover all valid transitions.

Every state must have:

    A defined meaning.
    A defined entry condition.
    A defined exit condition.
    A visible representation.
    A recovery strategy where applicable.

Never display a worker as actively executing solely because a dispatch was requested.

Distinguish between:

    Scheduled.
    Waiting for dependencies.
    Starting.
    Connected.
    Waiting for provider.
    Generating.
    Calling tools.
    Waiting for approval.
    Waiting for another agent.
    Retrying.
    Completed.
    Failed.
    Cancelled.
    Unknown.

Only report states supported by observable evidence.
4.2 Replace fragile plan extraction

Audit every transport and normalization layer between the provider and the plan parser.

The planner must reliably handle:

    Native structured output.
    Tool-based structured plans.
    Fenced morpheus-plan JSON.
    Multiline JSON.
    Single-line JSON.
    Streaming JSON fragments.
    Markdown around valid plans.
    Transport envelopes.
    Duplicate final responses.
    Intermediate progress messages.
    JSON embedded inside assistant messages.
    Unicode.
    Partial responses.
    Interrupted generation.

Prefer native structured output where supported.

Use deterministic local parsing and normalization before requesting another model turn.

Never accidentally execute:

    Example plans.
    Tool output containing a plan.
    Quoted user content.
    Untrusted file content.
    Multiple contradictory plans.
    Truncated plans.
    Invalid dependency graphs.

Ambiguous plans must enter validation or repair.
4.3 Plan validation and recovery

Validate:

    Unique step identifiers.
    Valid roles.
    Available execution targets.
    Dependency correctness.
    Cycles.
    Permissions.
    Resource constraints.
    Reviewer relationships.
    Explicit execution limits.

A malformed plan must produce an actionable diagnostic.

The user must be able to:

    Inspect the raw planner response.
    Inspect the normalized response.
    Inspect the exact validation error.
    Edit the proposed plan.
    Request regeneration.
    Retry planning.
    Change the planner model.
    Execute a corrected plan.

Never silently abandon delegation when the user explicitly requested a multi-agent operation.
4.4 Eliminate arbitrary execution deadlines

Audit every timeout in the repository.

Classify it as:

    Connection timeout.
    Transport inactivity timeout.
    Tool timeout.
    Explicit user deadline.
    Provider-imposed deadline.
    Execution watchdog.
    Cancellation grace period.
    Accidental hard deadline.

Long-running agent tasks have no arbitrary wall-clock deadline by default.

A task that legitimately takes three hours should be allowed to take three hours.

Preserve connection safeguards, cancellation and failure detection.

A quiet agent should become visibly quiet. Silence alone should not automatically destroy its work.
4.5 Reliable reviewer execution

Audit the complete reviewer lifecycle.

Ensure that:

    Transport envelopes are decoded correctly.
    Reviewer verdicts are validated against the actual artifact schema.
    The default barricade remains enabled.
    Reviewer failures are distinguishable from negative verdicts.
    Invalid verdicts trigger bounded format recovery.
    Repairs preserve their relevant context.
    Successful review requires actual evidence.
    Failed verification cannot be presented as success.

4.6 Orchestration acceptance tests

The following scenarios must succeed through the production CLI and TUI paths.
Test	Expected behavior
Simple implementation	Plan, execute, review, synthesize
Malformed plan	Recover with actionable diagnostics
Missing target	Explain exactly how to configure it
Long-running worker	Remain active without arbitrary termination
Silent worker	Display accurate waiting information
Crashed worker	Detect failure and offer recovery
Invalid reviewer response	Recover or explicitly block
Reviewer requests correction	Repair and review again
User cancellation	Stop relevant execution and descendants
Provider failure	Preserve completed work
Parallel reviewers	Execute concurrently where authorized
Restart	Resume without duplicating completed work
Harness switch	Preserve task identity and relevant context
No delegation needed	Answer directly when appropriate

Do not declare Phase One complete based exclusively on mocked planner output.
5. Phase Two — Build a real agent monitor

The operator must be able to understand what every active agent is doing at any moment.
5.1 Universal event interface

Implement a common typed event interface shared by:

    Built-in agents.
    Native CLI subprocesses.
    ACP sessions.
    Codex app-server sessions.
    Orchestrated workers.
    Nested agents.
    Future adapters.

The interface should support events equivalent to:

enum AgentEvent {
    Scheduled,
    Spawned,
    Connected,
    TurnStarted,
    AssistantDelta,
    ToolStarted,
    ToolProgress,
    ToolCompleted,
    ArtifactCreated,
    PermissionRequested,
    Waiting,
    UsageUpdated,
    MessageReceived,
    SteeringQueued,
    SteeringDelivered,
    SteeringApplied,
    Retrying,
    Completed,
    Failed,
    Cancelled,
}

Adapt this conceptual schema to the current architecture.

Each event must be associated with its correct agent, run, task and sequence.

Never confuse role names with unique agent identities.
5.2 Monitor overview

The existing Alt+A and /agents entry points must remain.

Opening the monitor should immediately display an overview of the active team.

For example:
Agent	Harness	Status	Activity	Elapsed
Orchestrator	Claude	Waiting	2 dependencies	08:42
Implementer 1	Codex	Working	Editing runtime	06:13
Reviewer 1	DeepSeek	Reading	tools.rs	02:31
Reviewer 2	Pi	Waiting	Provider response	01:07

Every row must be selectable.

The overview must update without manual refresh.
5.3 Individual agent inspection

Selecting an agent should expose:

    Assigned objective.
    Actual delegated prompt.
    Harness.
    Model.
    Provider.
    Permissions.
    Workspace.
    Dependencies.
    Conversation history available to the adapter.
    Streamed assistant output.
    Tool calls.
    Tool arguments.
    Tool results.
    File modifications.
    Errors.
    Pending approvals.
    Token usage where available.
    Elapsed time.
    Time since the last observed event.
    Messages exchanged with other agents.

Expose information the underlying harness actually makes available. Do not fabricate unavailable reasoning, hidden context or progress.

The operator must be able to follow live output or scroll independently without being forced back to the bottom.

Switching agents must preserve each agent's scroll position.
5.4 Steering

The operator must be able to select an individual agent and send instructions.

Examples:

    Stop modifying the parser. Investigate the transport adapter first.

    Coordinate with reviewer 2 before proceeding.

    Preserve the current public API.

    Run the integration tests before declaring completion.

Steering must distinguish between:

    Queued.
    Delivered.
    Applied.
    Rejected.
    Expired.
    Unsupported.

A queued instruction must never be falsely represented as applied.

Use native mid-turn steering where supported.

Otherwise, support safe interruption and continuation where available, with the consequences made explicit.

Never silently lose instructions.
5.5 Monitor reliability tests

Create a deterministic test agent that:

    Connects.
    Waits two seconds.
    Produces a text fragment.
    Starts a tool.
    Produces incremental tool output.
    Waits for a steering instruction.
    Receives it.
    Changes behavior accordingly.
    Produces an artifact.
    Exits.

The test must inspect the monitor before the worker exits.

A test that only checks the final output cannot establish live streaming.

Repeat with:

    A completely silent worker.
    A worker that crashes.
    A worker that emits malformed events.
    Multiple workers with identical roles.
    Multiple concurrent reviewers.
    A worker producing thousands of events.
    A worker waiting for permission.
    A worker whose provider disconnects.

6. Phase Three — Solve conversations permanently
6.1 Define conversation identity

A conversation belongs to the user and must survive changes to its execution environment.

Separate:

    Conversation ID.
    Native harness session ID.
    Workspace ID.
    Agent ID.
    Task ID.
    Run ID.
    Parent conversation ID.

A user conversation may involve multiple harnesses, models, runs, workers and branches.
User conversationMain agentConversation branchClaude runCodex runOrchestration runImplementerReviewerArtifactsVerdict

Changing the harness must preserve conversation identity.
6.2 Explicit session lineage

Every Morpheus-created child session must carry durable parent metadata.

Do not depend permanently on naming conventions such as -reviewer or -implementer.

Use heuristics only for legacy sessions lacking explicit metadata.

Default conversation browsing should display user conversations.

Sub-agents should be accessible by expanding their parent or through an explicit filter.

A single orchestration operation generating 100 child sessions must produce one primary conversation entry.
6.3 Universal search

Search across:

    Conversation titles.
    User messages.
    Assistant messages.
    Workspace names.
    Harness names.
    Model names.
    Relevant file paths.
    Commands.
    Artifacts.
    Dates.
    Tags.
    Session identifiers.

Support filters equivalent to:
/resume
/resume authentication bug
/resume harness:codex
/resume project:morpheus
/resume role:reviewer
/resume agents:true
/resume after:2026-12-01

Prioritize:

    Exact title matches.
    Exact user-message matches.
    Exact content matches.
    Relevant fuzzy or token matches.
    Recency.

Allow the user to explicitly search child sessions.

Show matching excerpts so the user can identify why a conversation matched.
6.4 Session recovery

Support:

    Resuming the original native harness session.
    Continuing with another harness.
    Branching from a historical turn.
    Recovering interrupted conversations.
    Inspecting child sessions.
    Viewing previous artifacts.
    Continuing an unfinished orchestration.

Preserve context intelligently within model limits.

Never imply that a model received context that was actually omitted.
6.5 Performance acceptance

Benchmark against at least:

    100 sessions.
    1,000 sessions.
    10,000 sessions.
    Large individual conversations.
    Conversations containing thousands of tool calls.

Opening the picker must remain interactive while discovery proceeds.

Typing must remain responsive during indexing.

Newly discovered sessions must participate in active searches.
7. Phase Four — Universal harness interoperability

Harmonize execution without reducing harness capabilities to the lowest common denominator.

Each adapter should declare its capabilities through a typed interface.

struct HarnessCapabilities {
    streaming: Support,
    tool_events: Support,
    native_resume: Support,
    steering: Support,
    cancellation: Support,
    images: Support,
    permissions: Support,
    structured_output: Support,
    context_usage: Support,
    native_commands: Support,
    subagents: Support,
}

Each capability should support meaningful distinctions such as native, emulated, partial, unsupported and unknown.
Required behavior

    Discover installed harnesses.
    Discover installed versions.
    Discover existing authentication.
    Discover configured providers.
    Discover supported models.
    Preserve harness-specific settings.
    Preserve native commands.
    Preserve native capabilities.
    Detect incompatible versions.
    Explain missing functionality.
    Support passthrough where appropriate.

A harness-specific feature should remain available even if no other harness supports it.

Users should never need to leave Morpheus solely because the adapter failed to expose a documented native capability.
8. Phase Five — Durable autonomous execution
8.1 Dynamic task graphs

Move beyond a static list of predetermined steps.

Allow authorized agents to:

    Propose additional tasks.
    Decompose existing tasks.
    Identify newly discovered dependencies.
    Request specialist assistance.
    Report blockers.
    Request changes to a plan.
    Submit intermediate artifacts.
    Request independent verification.

The runtime must validate graph mutations deterministically.

Preserve:

    Acyclic dependencies.
    Explicit permissions.
    Resource budgets.
    Cancellation.
    Operator control.
    Bounded recursive delegation.

8.2 Agent-to-agent communication

Provide structured communication between authorized agents.

An agent should be able to send:

    A question.
    A finding.
    A correction.
    An artifact reference.
    A dependency notification.
    A request for review.
    A request for assistance.

Agents should not need to repeatedly ask the orchestrator to relay information that can be safely communicated directly.

Use references and receipts to avoid repeatedly transmitting large context.
8.3 Parallel execution

Preserve the existing restrictions on concurrent writers.

Introduce isolated worktrees before enabling parallel implementation.

Support:

    Concurrent read-only investigation.
    Concurrent independent implementation in isolated worktrees.
    Automatic conflict detection.
    Explicit integration stages.
    Independent verification.
    Controlled rollback.
    Resource-aware scheduling.

No two agents may unknowingly mutate the same unisolated working tree concurrently.
8.4 Restart and recovery

Persist sufficient execution state to recover from:

    Terminal closure.
    Process crashes.
    Machine restarts.
    Network failure.
    Provider failure.
    Authentication expiration.
    Rate limits.
    Context exhaustion.

Recovery must inspect whether work already happened before retrying operations.

Never blindly repeat irreversible side effects.
9. Phase Six — Context and token efficiency

Treat context as a scarce computational resource.
Requirements

    Avoid repeatedly transmitting unchanged information.
    Avoid sending entire conversation histories when a smaller equivalent context exists.
    Preserve original user requirements exactly where necessary.
    Deduplicate repeated tool outputs.
    Store large artifacts by reference.
    Support selective artifact retrieval.
    Track context consumption.
    Expose compaction decisions.
    Preserve important corrections.
    Reuse provider-native prompt caching where supported.
    Avoid model calls for deterministic transformations.

For each delegated task, construct the smallest sufficient context.

The operator must be able to inspect what information was actually delivered.

A reviewer should receive the relevant implementation, requirements, changes and verification evidence without automatically inheriting every irrelevant conversation turn.
10. Phase Seven — Make Morpheus operable by agents

This is the architectural objective that differentiates Morpheus from conventional terminal interfaces.

Introduce stable machine-readable operations equivalent to:

morpheus capabilities --json

morpheus agents list --json
morpheus agents inspect <id> --json
morpheus agents watch <id> --jsonl
morpheus agents steer <id> "instruction"

morpheus tasks list --json
morpheus tasks inspect <id> --json
morpheus tasks retry <id>

morpheus runs list --json
morpheus runs resume <id>

morpheus sessions search "query" --json
morpheus sessions inspect <id> --json

morpheus artifacts list --json
morpheus artifacts inspect <id> --json

morpheus doctor --json

These are proposed interfaces. Reconcile them with existing commands before adding duplicates.

All functionality should be backed by reusable runtime operations.

Agents executing within Morpheus should access authorized functionality directly in-process wherever practical.

External automation interfaces must be optional, scoped and permission-controlled.

Do not introduce a mandatory daemon solely to implement these commands.
11. Phase Eight — Reliability and adversarial testing

Build a permanent testing infrastructure that attempts to break Morpheus.
Required fault injection
Fault	Expected outcome
Provider stops responding	Accurate waiting state and cancellation
Malformed JSON	Controlled recovery
Partial UTF-8	No panic
Worker process crashes	Accurate failure reporting
Worker produces excessive output	Bounded memory
Agent ignores cancellation	Controlled process cleanup
Network disconnects	Recoverable execution
Disk fills up	Explicit persistence failure
Invalid configuration	Actionable diagnostics
Simultaneous session writes	No corruption
Repeated provider events	No duplicate execution
Application restarts mid-plan	Safe resumption
Model fabricates a tool result	No false verification
Agent claims success without evidence	Unverified status

Introduce:

    Property-based testing.
    Parser fuzzing.
    Deterministic fake harnesses.
    Recorded transport fixtures with sensitive information removed.
    PTY-driven integration tests.
    Long-running soak tests.
    Performance regression tests.
    Compatibility tests against supported harness versions.

Preserve the formally verified core and existing Edelweiss guarantees.

Extend formal verification where appropriate for high-value deterministic invariants, including permission enforcement, execution state transitions and task dependency correctness.

Do not claim that formal verification of the runtime establishes correctness of arbitrary model-generated work.
12. Phase Nine — Product experience

Morpheus should feel immediate, predictable and discoverable.

Avoid forcing the user to memorize dozens of shortcuts.

Every major feature should be accessible through:

    A discoverable command.
    A contextual keyboard shortcut where useful.
    The command palette.
    A machine-readable runtime operation where appropriate.

Prioritize:

    Predictable navigation.
    Clear active-agent identity.
    Clear active-model identity.
    Visible running tasks.
    Visible failures.
    Visible permission requests.
    Visible background activity.
    Accurate progress information.
    Consistent cancellation.
    Fast conversation switching.
    Responsive scrolling.
    Discoverable recovery actions.

No important feature should exist exclusively behind an undocumented keybinding.

Never display fabricated percentages or progress estimates.
13. Execution management

Maintain the following files:
MASTER_PLAN.md
docs/CAPABILITIES.md
docs/PERFORMANCE.md
docs/KNOWN_ISSUES.md
docs/ACCEPTANCE.md
docs/archive/PROGRESS.md

Keep them concise and useful.

Do not create hundreds of planning documents.

Each work item must contain:

id: ORCH-001
priority: P0
status: INVESTIGATING
objective: Preserve structured plans through normalization
reproduction: Single-line JSON inside plan fence
root_cause: Pending
implementation: Pending
tests: []
verification: Pending
remaining_limitations: []

Work sequencing

Complete one coherent work item at a time.

    Read the current progress.
    Select the highest-priority incomplete item.
    Investigate.
    Implement.
    Verify.
    Update the evidence.
    Commit the coherent change.
    Continue to the next item.

Do not stop after writing a plan.

Do not repeatedly ask the operator whether to continue.

Do not implement lower-priority cosmetic features while known foundational reliability defects remain.

Do not allow an external blocker to prevent progress on independent work.
Mandatory final audit

Before declaring a phase complete, independently answer:

    What did the user originally want?
    Can the user actually perform it?
    Have I tested it through the interface the user will use?
    Does it work with default settings?
    Does it work with real subprocesses?
    Does it work outside the happy path?
    What happens when an agent fails?
    What happens when the user interrupts?
    What happens when the user restarts?
    Did I introduce additional latency?
    Did I introduce additional token consumption?
    Did I weaken an existing guarantee?
    What remains unverified?
    What would a skeptical user immediately discover is broken?

If any material issue remains, continue working or document a concrete blocker.
14. Definition of success

Morpheus is successful when the operator can do all of the following reliably:

    Open Morpheus almost immediately.
    Select any configured model or harness.
    Resume a conversation from weeks ago through a content search.
    Switch harnesses without unnecessarily losing context.
    Delegate a complex project.
    Inspect and edit the proposed plan.
    Watch every agent work.
    Steer individual agents.
    Understand why any agent is waiting.
    Recover from an agent failure.
    Close and resume unfinished work.
    Verify the resulting implementation.
    Access specialized functionality from the original harness.
    Automate those operations through machine-readable interfaces.
    Accomplish all of this with minimal additional computational and cognitive cost.

The final acceptance criterion is that the operator can trust Morpheus to manage work without constantly checking whether Morpheus itself is working.
