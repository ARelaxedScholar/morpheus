//! Morpheus runtime: the thin imperative shell over the formally verified
//! `morpheus-core` gates.
//!
//! The runtime owns no policy logic. Every grant narrowing, sight decision,
//! Mark transition and barricade verdict is delegated to
//! [`morpheus_core::DefaultGrantPolicy`], [`morpheus_core::DefaultSightPolicy`],
//! [`morpheus_core::DefaultMarkPolicy`] or
//! [`morpheus_core::DefaultBarricadePolicy`].
//!
//! Content hashing is SHA-256 everywhere, fixed for v0.

pub mod acp;
pub mod adapters;
pub mod advisor;
pub mod agents;
pub mod ask;
pub mod atlas;
pub mod barricade;
pub mod builtin_loop;
pub mod codex;
pub mod compaction;
pub mod custom_commands;
pub mod diagnostics;
pub mod engine;
pub mod error;
pub mod failover;
pub mod git_safety;
pub mod handoff;
pub mod hash;
pub mod hashline;
pub mod hooks;
pub mod http;
pub mod instructions;
pub mod issues;
pub mod keybindings;
pub mod learn;
pub mod ledger;
pub mod lsp;
pub mod mark;
pub mod mcp;
pub mod memory;
pub mod memory_deriver;
pub mod memory_v2;
pub mod models;
pub mod plan;
pub mod plan_run;
pub mod plugins;
pub mod profiles;
pub mod providers;
pub mod review;
pub mod sandbox;
pub mod secrets;
pub mod self_exec;
pub mod session_recall;
pub mod sessions;
pub mod sim;
pub mod skill_dag;
pub mod skill_mine;
pub mod skills;
pub mod stash;
pub mod team;
pub mod tools;
pub mod trust;
pub mod turn_machine;
pub mod usage;
pub mod voice;

pub use acp::{
    run_acp_logout, run_acp_prompt, AcpCancelHandle, AcpEvent, AcpPermissionAnswer,
    AcpPermissionOption, AcpPermissionRequest, AcpRunResult, AcpSession, ContextUsage,
    ACP_READ_ONLY_DENIAL_RECOVERY_PROMPT,
};
pub use adapters::{
    acp_command_for, acp_permission_args, acp_permission_args_for, adapter_for, all_harness_specs,
    cli_permission_args, cli_permission_args_for, custom_harness_manifest,
    discover_custom_harnesses, extract_native_session_id, harness_capabilities, harness_names,
    harness_spec, is_acp_harness, map_toolsets_to_native_tools, read_only_native_tools,
    register_custom_harness_manifest, reload_custom_harnesses, resolve_unenforced_axes,
    save_user_harness_manifest, strip_herdr_env, supports_interrupt_resume_steering,
    supports_native_read_only, supports_native_structured_output, user_harnesses_dir, CallContext,
    CliPrompt, HarnessCapabilities, HarnessManifest, HarnessPermissionsManifest, HarnessSpec,
    NativeCli, NativeCliPreview, NativeCliResult, NativeCliSpec, ObservedResponse,
    PermissionPosture, ResolvedAxes, SchemaFileGuard, ShapedRequest, StructuredOutputSpec, Support,
    WireOverlay, HARNESS_REGISTRY, RECEIPT_ELISION_THRESHOLD_BYTES,
};
pub use advisor::{
    format_advisor_steer, parse_advisor_verdict, AdvisorConfig, AdvisorVerdict, AdvisorWatcher,
    MAX_ADVISOR_MESSAGE_CHARS,
};
pub use agents::{
    Agent, AgentMessage, AgentMessageDraft, AgentMessageKind, AgentStore, NativeSubagentTracker,
    AGENT_MESSAGE_INBOX_LIMIT, AGENT_MESSAGE_INLINE_LIMIT_BYTES, AGENT_MESSAGE_MAX_ARTIFACT_REFS,
    AGENT_MESSAGE_MAX_BODY_BYTES, AGENT_MESSAGE_MAX_REF_BYTES, AGENT_MESSAGE_MAX_SUMMARY_BYTES,
    MAX_NATIVE_SUBAGENTS_PER_PARENT,
};
pub use ask::{
    build_ask_prompt, build_fix_worker_args, build_fix_worker_prompt,
    build_fix_worker_prompt_with_sim, ensure_morpheus_git_checkout,
    ensure_morpheus_source_checkout, extract_ask_search_terms, format_fix_next_steps,
    format_keybindings_summary, gather_ask_source_excerpts, is_valid_morpheus_checkout,
    morpheus_source_cache_dir, parse_bug_proposal, prepare_fix_worktree, read_morpheus_source_file,
    read_morpheus_source_window, record_ask_fix_to_sim, resolve_morpheus_source,
    run_ask_fix_worker, search_morpheus_source, AskDiagnosticEvent, AskFixWorkerConfig,
    AskFixWorkerResult, AskPromptInput, AskRuntimeMeta, AskSessionSnapshot, AskSourceExcerpt,
    AskTurnExcerpt, BugFixProposal, BuildInfo, FixWorktreePrep, MorpheusSearchHit, MorpheusSource,
    MorpheusSourceKind, SelfKnowledge, DEFAULT_FIX_WORKER_MAX_OUTPUT_BYTES,
    DEFAULT_FIX_WORKER_TIMEOUT, DEFAULT_MORPHEUS_SOURCE_REPO, DEFAULT_SOURCE_CLONE_TIMEOUT,
    MAX_ASK_DIAGNOSTIC_EVENTS, MAX_ASK_HISTORY_TURNS, MAX_ASK_PROMPT_BYTES, MAX_ASK_RECENT_TURNS,
    MAX_ASK_TIER2_EXCERPTS, MAX_ASK_TIER2_EXCERPT_BYTES, MAX_ASK_TURNS_TOTAL_BYTES,
    MAX_ASK_TURN_EXCERPT_BYTES, MAX_PROPOSAL_AREA_CHARS, MAX_PROPOSAL_FILES,
    MAX_PROPOSAL_REPRO_CHARS, MAX_PROPOSAL_SUMMARY_CHARS, MAX_PROPOSAL_TITLE_CHARS,
    MAX_SOURCE_FILE_BYTES, MAX_SOURCE_SEARCH_HITS,
};
pub use atlas::{AtlasFile, AtlasLang, AtlasSymbol, RepoAtlas, DEFAULT_ATLAS_BUDGET_CHARS};
pub use barricade::{
    ranked_reviewer_verdict_schema, reviewer_verdict_schema, BarricadeOutcome, ReviewerFinding,
    ReviewerVerdict,
};
pub use builtin_loop::{
    detect_magic_thinking_effort, CompactionDecision, CompactionKind, DEDUP_TOOL_OUTPUT_MIN_BYTES,
};
pub use codex::{CodexCancelHandle, CodexSession};
pub use compaction::{
    compact_blackhole, compact_deterministic, compact_messages_blackhole, compact_with_provider,
    infer_context_window, should_auto_compact, BlackholeCompactionOutput, BlackholeOptions,
    BlackholeTombstone, CompactionInput, CompactionOutput, AUTO_COMPACT_THRESHOLD_PCT,
    COMPACTION_MAX_OUTPUT_TOKENS, DEFAULT_BLACKHOLE_TAIL_BUDGET_BYTES,
    DEFAULT_BLACKHOLE_TAIL_TURNS, DEFAULT_BLACKHOLE_TOOL_COLLAPSE_THRESHOLD_BYTES,
    MAX_COMPACTION_TRANSCRIPT_BYTES,
};
pub use custom_commands::{
    discover as discover_custom_commands, expand as expand_custom_command,
    find as find_custom_command, CustomCommand, MAX_COMMAND_FILE_BYTES, MAX_EXPANDED_PROMPT_BYTES,
    MAX_INCLUDE_FILE_BYTES, MAX_TOTAL_INCLUDE_BYTES,
};
pub use diagnostics::{
    build_report, build_report_with_snapshot, error_class, payload_digest, record, record_error,
    record_runtime_error, redact_secrets_preserving_paths, sanitize_text, BufferSnapshot,
    DiagnosticBuffer, DiagnosticContext, DiagnosticEnvironment, DiagnosticEventKind,
    DiagnosticReport, IssueDraft, IssueKind, RecordedEvent, DIAGNOSTIC_SCHEMA_VERSION,
    MAX_DIAGNOSTIC_EVENTS, MAX_EVENT_DETAIL_CHARS, MAX_ISSUE_BODY_BYTES,
};
pub use engine::MorpheusEngine;
pub use error::{Result, RuntimeError};
pub use failover::{
    canonical_harness, detect_failover_trigger, extract_http_status, suggest_failover,
    suggest_failover_with, FailoverCandidate, FailoverPlan, FailoverReason, FailoverSuggestion,
    FAILOVER_PRIORITY,
};
pub use git_safety::{
    checkpoint_label, create_checkpoint, create_worktree, git_branch_label, git_diff,
    git_repo_root, has_git_head, list_checkpoints, list_worktrees, read_git_head_fast,
    remove_worktree, rename_checkpoints, resolve_worktree, restore_checkpoint, summarize_git_dirty,
    DiffMode, DiffReport, GitCheckpoint, GitDirtySummary, GitHeadFast, RestoreOutcome,
    WorktreeInfo, WorktreeIntegrationOutcome, WorktreeWave,
};
pub use handoff::{HandoffAudit, HandoffMessage, HandoffPacket};
pub use hash::{parse_handle, sha256_file, sha256_handle, sha256_hex};
pub use hashline::{
    apply_hashline_edits, compute_line_hash, format_hashlines, line_hash_str, parse_anchor,
    strip_echoed_hashline_prefixes, HashlineEditResult, HashlineOp, LineAnchor, HASHLINE_ALPHABET,
};
pub use hooks::{
    is_hook_stripped_env, shallow_merge_object, HookDefinition, HookEvent, HookInfo, HookRegistry,
    HookSource, PostInvocationInput, PostInvocationOutcome, PostToolUseInput, PostToolUseOutcome,
    PreInvocationInput, PreInvocationOutcome, PreToolDecision, PreToolUseInput, PreToolUseOutcome,
    Regex, RegexScratch, SessionStartInput, SessionStartOutcome, StopInput, StopOutcome,
    DEFAULT_HOOK_TIMEOUT_MS, MAX_HOOKS_CONFIG_BYTES, MAX_HOOK_TIMEOUT_MS,
};
pub use http::{http_get, HttpGetResponse, DEFAULT_MAX_HTTP_BYTES};
pub use instructions::{
    compile_ttsr_rules, discover_all_instructions, discover_all_instructions_for,
    discover_global_instructions, discover_project_instructions, glob_matches,
    render_all_instructions_block, render_instructions_for, render_project_instructions_block,
    CompiledTtsrRule, ProjectInstruction, RuleTrigger, MAX_INSTRUCTION_FILE_BYTES,
    MAX_TOTAL_INSTRUCTIONS_BYTES,
};
pub use issues::{
    auth_status, comment_report, find_duplicate_reports, parse_diagnostic_fingerprint,
    resolve_token, submit_report, valid_repo, AuthStatus, AuthToken, CreatedComment, CreatedIssue,
    GitHubClient, IssueError, IssueTarget, RemoteIssue, RepoVisibility, DEFAULT_GITHUB_API,
    DEFAULT_GITHUB_WEB, DEFAULT_ISSUE_REPO,
};
pub use learn::{card_text, distill, marked_row, pick_distiller, DistilledCard};
pub use ledger::{
    ChainReport, ElidedRef, LedgerRow, MarkRow, PolicySnapshot, RowKind, ShapeAccounting,
    SightLedger,
};
pub use lsp::{
    format_lsp_diagnostics, format_lsp_locations, format_lsp_symbols, LazyLspManager, LspConfig,
    LspDiagnostic, LspLanguage, LspLocation, LspRenameResult, LspSymbol, MAX_LSP_FRAME_BYTES,
    MAX_LSP_MESSAGE_CHARS,
};
pub use mark::{verify_command, verify_edelweiss, verify_file_hash, Mark, VerificationReport};
pub use mcp::{
    clear_mcp_caches, clear_mcp_disk_cache, McpCallResult, McpConfigFile, McpManager, McpRegistry,
    McpServer, McpSurface, McpToolInfo, McpToolMatch, McpTransport, DEFAULT_MCP_CALL_TIMEOUT_MS,
    DEFAULT_MCP_STARTUP_TIMEOUT_MS, LAZY_MCP_TOOL_THRESHOLD, MAX_MCP_TIMEOUT_MS,
    MCP_PROTOCOL_VERSION,
};
pub use memory::{
    now_unix_s, sanitize_origin, single_line, Card, CardDraft, CardSearchHit, MemoryStore,
    ReceiptHandle,
};
pub use memory_deriver::{
    consolidate_memory, derive_from_session_exchanges, derive_from_turn_messages,
    extract_coedit_clusters, extract_extinguished_error_fixes, extract_operator_corrections,
    ConsolidationOptions, ConsolidationReport, Gear1Report,
};
pub use memory_v2::{
    act_r_base_level, check_anchors_staleness, compute_synthesized_authority, i8_cosine_sim,
    live_file_anchor, normalize_workspace_rel_path, parse_relative_time_cue,
    resolve_workspace_identity, simhash64, AnchorStaleness, ClaimDraft, ClaimEvent, ClaimScope,
    CompactReceipt, FileAnchor, HybridQueryOptions, HybridRecallHit, ImportReport,
    MaterializedClaim, MemoryBundle, MemoryManifest, MigrationReceipt, PeerCard,
    PromptMemoryBlocks, RecallItemKind, ReplayedClaims, StoreCompatStatus, WorkspaceIdentity,
    CURRENT_MEMORY_STORE_VERSION, CURRENT_TOKENIZER_VERSION, DEFAULT_EMBEDDING_SPACE_ID,
    PEER_CARD_MAX_CHARS,
};
pub use models::{
    default_model_for_harness, discover_models_for_harness, discover_models_for_harness_in,
    infer_model_tier, resolve_model_tier, DiscoveredModel,
};
pub use plan::{
    apply_mutation, execute_plan, extract_plan, parse_structured_plan_args, plan_has_error,
    plan_tool_schema, render_results_block, step_timeout_ms, strip_plan_blocks, validate_mutation,
    validate_plan, verdict_repair_suffix, GraphMutation, GraphSnapshot, GraphState, PlanOutcome,
    PlanParse, PlanRunner, PlanStep, StepOutcome, TeamPlan, DEFAULT_PLAN_MAX_PARALLEL,
    DEFAULT_PLAN_STEP_TIMEOUT_MS, MAX_PLAN_GOAL_BYTES, MAX_PLAN_MUTATIONS, MAX_PLAN_PARALLEL,
    MAX_PLAN_RESULT_BYTES, MAX_PLAN_STEPS, MAX_PLAN_STEP_TIMEOUT_MS, MAX_PLAN_TASK_BYTES,
    MAX_VERDICT_REPAIRS, PLAN_PROTOCOL_PROMPT, READ_ONLY_REPAIR_STOP,
};
pub use plan_run::{
    normalize_workspace, OrchestrationPhase, PlanAttempt, PlanJournal, PlanRun, PlanRunRoster,
    PlanRunStatus, PlanRunStep, PlanRunSummary, PlanRunTarget, PLAN_RUN_VERSION,
};
pub use plugins::{
    active_plugin_tools, discover_plugins, discover_plugins_for_profile, invoke_plugin_json,
    notify_hooks, plugin_tool_active, run_plugin_verifier, PluginFilterChain, PluginHookResult,
    PluginKind, PluginManifest, DEFAULT_PLUGIN_TIMEOUT_MS, MAX_PLUGIN_TIMEOUT_MS,
};
pub use profiles::{
    default_profiles, detect_default_builtin_provider, detect_default_builtin_provider_with,
    detect_default_harness_and_provider, detect_default_harness_and_provider_with, find_profile,
    load_profile, load_profiles, prompt_section_granted, prompt_section_names,
    write_default_profiles, DetectedDefault, PolicyConfig, RoleProfile,
};
pub use providers::{
    decode_base64, detect_image_media_type, encode_base64, image_extension_for_mime,
    origin_from_url, prewarm_provider_origin, probe_provider_auth, shared_http_agent,
    AuthProbeOutcome, ContentBlock, ImagePart, Message, MessageRole, ProviderKind,
    MAX_IMAGE_ATTACHMENT_BYTES,
};
pub use review::{
    build_review_prompt, collect_review_diff, render_ranked_review_report,
    sanitize_multiline_display, sort_findings_ranked, suggest_atomic_commit_groups,
    AtomicCommitGroup, ReviewBundle, ReviewTarget, DEFAULT_REVIEW_MAX_BYTES,
};
pub use sandbox::{
    build_bwrap_args, command_allowed_by_rules, command_matches_allow_rule, default_denied_paths,
    default_read_only_paths, generate_sbpl_profile, wrap_bash_command,
    wrap_bash_command_with_probe, SandboxBackend, SandboxMode, SandboxPolicy, SandboxProbe,
    SandboxedCommand,
};
pub use secrets::{has_key, SecretStore, SecretString};
pub use self_exec::{
    resolve_self_executable, sanitize_deleted_exe_path, strip_deleted_exe_suffix, SelfExecutable,
};
pub use session_recall::{
    format_sessions_summary, get_session_turns, list_sessions_summary, recall_sessions,
    recall_sessions_in_memory, scan_session, search_session_snippets, sessions_fts_index_path,
    sketch_session, RecallHit, RecallOptions, RecallResponse, RecallScope, SessionExchange,
    SessionScanMatch, SessionScanResult, SessionSketch, SessionSummary, SessionTurnsView,
    SketchMilestone,
};
pub use sessions::{
    append_morpheus_transcript_turn, append_morpheus_transcript_turn_rich,
    copy_morpheus_transcript_for_fork, default_tab_for_workspace,
    discover_resumable_sessions_streaming, discover_resumable_sessions_streaming_with_cache,
    discover_resumable_sessions_streaming_with_home,
    discover_resumable_sessions_streaming_with_home_and_cache, extract_conversation_preview,
    extract_conversation_replay, extract_verbatim_intent, morpheus_ledger_path,
    morpheus_tab_exists, morpheus_transcript_path, parse_since_unix_ms,
    record_morpheus_session_workspace, record_session_lineage, rename_morpheus_tab,
    resolve_resumable_session, resume_foreign_session, search_resumable_sessions,
    search_resumable_sessions_with_home, search_session_content, seed_morpheus_transcript,
    seed_morpheus_transcript_with_workspace, session_matches_workspace, session_metadata_matches,
    session_search_text, strip_morpheus_wrappers, ContentSearch, ConversationPreview,
    ConversationReplay, ParsedSessionQuery, PreviewMessage, PreviewRole, ReplayToolCall,
    ResumableSession, SessionLineage, SessionLineageRecord, SessionResolution, SessionSearchQuery,
    SessionSearchReport, SessionSearchStop, SessionSource, TabRenameReport, WorkspaceMatcher,
    HANDOFF_MAX_USER_MESSAGES,
};
pub use sim::{
    collect_editable_harness_files, deterministic_key64, normalize_root_cause, parse_sim_condition,
    partition_tasks_deterministic, reconcile_task_predictions_verified, render_sim_ask_context,
    render_sim_handoff_summary, render_sim_prompt_block, run_crsi, score_percentage_2dp,
    sim_condition_label, sim_document_json, sim_projection_summary, validate_editable_harness_path,
    CandidateProposal, CommandTaskEvaluator, CrsiOptimizer, CrsiProposeContext, CrsiRoundRecord,
    CrsiRunConfig, CrsiRunReport, CrsiScreenContext, CrsiSelectContext, CrsiSplitTag,
    CrsiSuiteManifest, CrsiTaskEvaluator, CrsiTaskSpec, EvaluatedCandidate, EvolveFeedback,
    EvolveTaskFeedback, HarnessFileEdit, HarnessSnapshot, HeldOutScoreOnly, ProviderCrsiOptimizer,
    RolloutOutcome, SimAttempt, SimDocument, SimProblemEntry, SimRecordInput, SimStore,
    DEFAULT_CRSI_CANDIDATES, DEFAULT_CRSI_ROUNDS, DEFAULT_TASK_VERIFY_TIMEOUT_MS,
    MAX_ROLLOUT_TRACE_BYTES, MAX_SIM_ASK_CONTEXT_CHARS, MAX_SIM_HANDOFF_SUMMARY_CHARS,
    SIM_SCHEMA_VERSION,
};
pub use skill_dag::{
    evaluate_guard, execute_compiled_skill, parse_compiled_skill, parse_step_out, render_template,
    validate_compiled_skill, CompiledSkill, EdgeGuard, ExecResult, LlmNodeResult, LocalSkillRunner,
    PlanRunnerSkillAdapter, SkillGrantDecl, SkillNode, SkillNodeOutcome, SkillRunOutcome,
    SkillRunner, StepKind, VerifyResult, COMPILED_SKILL_VERSION, DEFAULT_SKILL_MAX_ROUNDS,
    HARD_MAX_SKILL_ROUNDS, MAX_ESCALATION_EXCERPT_BYTES, MAX_EXEC_OUTPUT_BYTES, MAX_SKILL_NODES,
    STEP_OUT_MARKER,
};
pub use skill_mine::{
    extract_safe_commands, mine_skills_from_sequences, mine_skills_from_state_dir, parse_safe_argv,
    MinedSkillCandidate, MAX_MINED_STEPS, MIN_MINED_STEPS,
};
pub use skills::{Skill, SkillRegistry, COMPILED_SKILL_FILE, DEFAULT_PROMPT_INDEX_MAX_BYTES};
pub use stash::{
    default_stash_db_path, StashAction, StashDraft, StashFilter, StashItem, StashSource,
    StashState, StashStore, StashTargetMode, STASH_DB_ENV,
};
pub use team::{
    load as load_team, load_intent_roles, promote_to_workspace as promote_team_to_workspace,
    save as save_team, save_intent_roles, save_target as team_save_target,
    save_user as save_user_team, save_with_intent as save_team_with_intent,
    save_workspace as save_workspace_team, user_team_path, workspace_team_path, IntentRole,
    IntentRolesConfig, IntentRolesLoad, TeamConfig, TeamLoad, TeamMember, TeamSlot, TEAM_FILE_NAME,
};
pub use tools::{
    ask_user_tool, quiet_watchdog_threshold, slice_receipt_text, AgentEvent, AgentEventKind,
    AgentSteerMap, AskUserAnswer, AskUserHandler, AskUserOption, AskUserQuestion, AskUserRequest,
    DispatchConfig, DispatchEvent, DispatchMonitor, DispatchTarget, InProcessDispatchResult,
    ReceiptSlice, ReceiptSliceOptions, SteeringState, DEFAULT_QUIET_WATCHDOG_MS,
    DEFAULT_RECEIPT_SLICE_MAX_MATCHES, MAX_RECEIPT_SLICE_MATCHES, MIN_QUIET_WATCHDOG_MS,
};
pub use trust::{
    is_workspace_trusted, trust_workspace, trusted_workspaces, untrust_workspace, TrustedWorkspace,
};
pub use usage::{
    format_compact_tokens, format_grouped, input_accounting_for_harness, thread_total_delta,
    HandoffAccountingRecord, HarnessUsageBucket, InputTokenAccounting, SessionUsageLedger,
    TokenTotals, TurnUsage, TurnUsageAccumulator,
};
pub use voice::{
    analyze_pcm_frame, discover_local_tinyasr_models, discover_local_whisper_model,
    normalize_pcm_s16le, pcm_s16le_to_wav, prewarm_local_stt, resolve_stt_endpoint,
    snap_and_parse_intent, tinyasr_status_hint, transcribe_wav, transcribe_wav_with_raw,
    wav_s16le_to_f32, wav_stats, AtomicVoiceMetrics, AudioCapture, LocalTinyAsrFiles, RepoLexicon,
    SttEndpoint, VoiceDeform, VoiceIntent, DEFAULT_TINYASR_PACK, MAX_CAPTURE_PCM_BYTES,
    TINYASR_ENDPOINT_LABEL, TINYASR_ENDPOINT_URL, TINYASR_SILERO_VAD_FILE, VOICE_SAMPLE_RATE,
};

use std::time::{SystemTime, UNIX_EPOCH};

/// Unix epoch milliseconds.
pub fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0)
}

#[cfg(test)]
pub(crate) mod test_support {
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Mutex, MutexGuard, OnceLock};

    static COUNTER: AtomicU64 = AtomicU64::new(0);

    pub fn env_lock() -> MutexGuard<'static, ()> {
        static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
        LOCK.get_or_init(|| Mutex::new(()))
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    }

    /// A unique directory under the process temp dir. Tests clean it up.
    pub fn temp_dir(label: &str) -> PathBuf {
        let unique = format!(
            "morpheus-runtime-{label}-{}-{}-{}",
            std::process::id(),
            super::now_unix_ms(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        );
        let dir = std::env::temp_dir().join(unique);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }
}
