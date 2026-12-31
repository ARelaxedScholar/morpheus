//! Command implementations. Every decision presented here comes from a typed
//! `morpheus-core` verdict carried by `morpheus-runtime`; this module only
//! narrows inputs, calls the runtime, and renders the unified chrome.

use crate::cli::{
    AgentsCmd, ArtifactsCmd, AtlasArgs, CardsCmd, Command, HandlesCmd, LearnArgs, LedgerCmd,
    McpAddArgs, McpCmd, ModelsCmd, PlanCmd, ProfilesCmd, PromoteArgs, ReviewArgs, RunArgs, RunsCmd,
    SecretsCmd, SwapArgs, TasksCmd, UnlearnArgs, UpdateArgs, VerifyCmd,
};
use crate::pane;
use crate::plan_turn::{
    is_builtin_harness, operator_reason, orchestrator_preamble, plan_exit_code,
    run_plan_round_with_schema, team_overrides, NativeTurn, OrchestrationResult, PlanMode,
    SubprocessPlanRunner,
};
use crate::theme::{self, Cell, MarkCard, Ribbon, Tone};
use crate::App;
use morpheus_core::{
    AdapterTier, BudgetMeterMode, DefaultGrantPolicy, EdgMode, FreehandMode, Grant, GrantPolicy,
    ModelTier, PolicyAxes, ReceiptsMode, RefusalReason,
};
use morpheus_runtime::builtin_loop::{
    preview_builtin_turn, run_builtin_loop, BuiltinEvent, BuiltinLoopRequest, EventSink,
};
use morpheus_runtime::plan::{
    execute_plan_with_options, plan_status, render_results_block, validate_plan, PlanRunOptions,
};
use morpheus_runtime::profiles::{
    default_profiles, prompt_section_names, toolset_names, workspace_mask, workspace_names,
};
use morpheus_runtime::providers::{provider_for, ProviderConfig};
use morpheus_runtime::{
    adapter_for, all_harness_specs, discover_models_for_harness_in, map_toolsets_to_native_tools,
    now_unix_ms, read_only_native_tools, resolve_unenforced_axes, reviewer_verdict_schema,
    sha256_hex, supports_native_read_only, supports_native_structured_output, CardDraft,
    DispatchConfig, DispatchTarget, HandoffMessage, HandoffPacket, LedgerRow, McpConfigFile,
    McpManager, McpRegistry, McpServer, McpTransport, MorpheusEngine, PermissionPosture,
    PlanJournal, PlanRunStatus, PlanRunner, PolicySnapshot, RoleProfile, RowKind, RuntimeError,
    StructuredOutputSpec, VerificationReport, DEFAULT_PLAN_STEP_TIMEOUT_MS,
};
use serde_json::{json, Value};
use std::fmt::Display;
use std::fmt::Write as _;
use std::io::IsTerminal;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Instant;

/// Preferred display order for the harnesses the pane advertises. Harnesses
/// registered later (built-in manifests such as `qwen-code`, or user
/// manifests) are appended after these.
const HARNESS_ORDER: &[&str] = &[
    "reasonix",
    "morpheus",
    "claude",
    "codex",
    "agy",
    "pi",
    "opencode",
    "hashmal-py",
];

/// Every name handled by the built-in slash dispatcher, including aliases.
///
/// The palette filters project commands with this full set rather than the
/// shorter display table, so a command named `exit`, `q`, `config`, `mem`, and
/// so on can never shadow a built-in alias.
pub(crate) fn is_builtin_slash_name(name: &str) -> bool {
    const NAMES: &[&str] = &[
        "quit",
        "exit",
        "q",
        "new",
        "fork",
        "tree",
        "settings",
        "config",
        "keybindings",
        "keys",
        "mouse",
        "permission",
        "profile",
        "mem",
        "dream",
        "team",
        "skills",
        "mcp",
        "rules",
        "diff",
        "review",
        "annotate",
        "undo",
        "rewind",
        "worktree",
        "wt",
        "copy",
        "image",
        "attach",
        "export",
        "ask",
        "btw",
        "bug",
        "git_issue",
        "name",
        "rename",
        "compact",
        "reload",
        "auth",
        "login",
        "logout",
        "switch-account",
        "switch_account",
        "account",
        "clear",
        "inspect",
        "inspector",
        "agents",
        "plan",
        "view",
        "context-view",
        "steer",
        "force",
        "send",
        "dry-run",
        "dry",
        "theme",
        "resume",
        "model",
        "models",
        "role",
        "swap",
        "harness",
        "thinking",
        "think",
        "effort",
        "freehand",
        "hashlines",
        "advisor",
        "lsp",
        "naked",
        "tier",
        "provider",
        "base-url",
        "base_url",
        "status",
        "profiles",
        "ledger",
        "cards",
        "learn",
        "unlearn",
        "marks",
        "verify",
        "stash",
        "voice",
        "gitview",
        "git",
        "atlas",
        "map",
        "genome",
        "autocheck",
        "hooks",
        "goal",
        "sim",
        "evolve",
        "onboard",
        "setup",
        "quickstart",
        "welcome",
        "tour",
        "trust",
        "help",
        "?",
    ];
    NAMES.contains(&name.trim_start_matches('/'))
}

#[derive(Debug, thiserror::Error)]
pub enum CliError {
    #[error(transparent)]
    Runtime(#[from] RuntimeError),
    #[error("{0}")]
    Message(String),
    #[error("i/o error: {0}")]
    Io(#[from] std::io::Error),
    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),
}

/// Run the parsed command and return the process exit code.
pub fn dispatch(app: &App, command: Option<Command>) -> Result<i32, CliError> {
    // A typo in `--dir` must not silently invent a workspace and a fresh
    // session. Only `init` is allowed to create the directory.
    if !matches!(
        &command,
        Some(
            Command::Init
                | Command::Capabilities { .. }
                | Command::Completions(_)
                | Command::Update(_)
        )
    ) && !app.dir.is_dir()
    {
        return Err(CliError::Message(format!(
            "workspace {} does not exist (create it with `morpheus --dir {} init`)",
            app.dir.display(),
            app.dir.display()
        )));
    }
    match command {
        None => {
            // Bare `morpheus` on an interactive terminal drops straight into
            // the pane. Piped output (and `--json`) keeps the compact overview
            // so scripted use and the CLI integration tests stay stable.
            if !app.json && std::io::stdin().is_terminal() && std::io::stdout().is_terminal() {
                pane::run(app, None, None, None, None)
            } else {
                overview(app)
            }
        }
        Some(Command::Init) => cmd_init(app),
        Some(Command::Status) => cmd_status(app),
        Some(Command::Profiles { action }) => cmd_profiles(app, action),
        Some(Command::Models { action }) => cmd_models(app, action),
        Some(Command::Mcp { action }) => cmd_mcp(app, action),
        Some(Command::Secrets { action }) => cmd_secrets(app, action),
        Some(Command::Trust { path, revoke, list }) => cmd_trust(app, path, revoke, list),
        Some(Command::Run(args)) => cmd_run(app, args),
        Some(Command::Review(args)) => cmd_review(app, args),
        Some(Command::Plan {
            parallel_writers,
            action,
        }) => cmd_plan(app, action, parallel_writers),
        Some(Command::Runs {
            parallel_writers,
            action,
        }) => cmd_runs(app, action, parallel_writers),
        Some(Command::Agents { action }) => cmd_agents(app, action),
        Some(Command::Tasks { action }) => cmd_tasks(app, action),
        Some(Command::Artifacts { action }) => cmd_artifacts(app, action),
        Some(Command::Swap(args)) => cmd_swap(app, args),
        Some(Command::Verify { action }) => cmd_verify(app, action),
        Some(Command::Learn(args)) => cmd_learn(app, args),
        Some(Command::Unlearn(args)) => cmd_unlearn(app, args),
        Some(Command::Memory { action }) => crate::memory_cmd::cmd_memory(app, action),
        Some(Command::Ledger { action }) => cmd_ledger(app, action),
        Some(Command::Cards { action }) => cmd_cards(app, action),
        Some(Command::Handles { action }) => cmd_handles(app, action),
        Some(Command::Sessions { action }) => cmd_sessions(app, action),
        Some(Command::Skills { action }) => cmd_skills(app, action),
        Some(Command::Plugins { action }) => cmd_plugins(app, action),
        Some(Command::Hooks) => cmd_hooks(app),
        Some(Command::Sim { sim_file, action }) => crate::sim_cmd::cmd_sim(app, sim_file, action),
        Some(Command::Evolve(args)) => crate::sim_cmd::cmd_evolve(app, args),
        Some(Command::Stash { action }) => cmd_stash(app, action),
        Some(Command::Remote(args)) => crate::remote::run_remote_bridge(app, args),
        Some(Command::Capabilities { harness }) => cmd_capabilities(app, harness),
        Some(Command::Atlas(args)) => cmd_atlas(app, args),
        Some(Command::Absorb) => crate::bench::cmd_absorb(app),
        Some(Command::Onboard(args)) => crate::onboard::cmd_onboard(app, args),
        Some(Command::Completions(args)) => crate::onboard::cmd_completions(app, args),
        Some(Command::Bench(args)) => crate::bench::cmd_bench(app, args),
        Some(Command::Doctor { deep, auth }) => crate::doctor::run(app, deep, auth),
        Some(Command::Update(args)) => cmd_update(app, args),
        Some(Command::Pane {
            role,
            harness,
            provider,
            base_url,
        }) => pane::run(app, role, harness, provider, base_url),
    }
}

fn cmd_atlas(app: &App, args: AtlasArgs) -> Result<i32, CliError> {
    let atlas = morpheus_runtime::RepoAtlas::build(&app.dir);
    let (mode, output) = if let Some(target) = args.impact.as_deref() {
        ("impact", atlas.render_impact(target))
    } else if let Some(file) = args.file.as_deref() {
        ("file", atlas.render_file_outline(file))
    } else if let Some(symbol) = args.symbol.as_deref() {
        ("symbol", atlas.render_symbol_search(symbol))
    } else {
        ("overview", atlas.render_overview(args.budget))
    };

    if app.json {
        let top_files: Vec<Value> = atlas
            .files
            .iter()
            .take(40)
            .map(|f| {
                json!({
                    "path": morpheus_runtime::advisor::sanitize_single_line(&f.path, 256),
                    "lang": f.lang,
                    "lines": f.lines,
                    "rank": f.rank,
                    "churn": f.churn,
                    "dirty": f.dirty,
                    "symbols": f.symbols.len(),
                    "imports": f.imports.len(),
                    "dependents": f.dependents.len(),
                })
            })
            .collect();
        let payload = json!({
            "mode": mode,
            "root": morpheus_runtime::advisor::sanitize_single_line(
                &atlas.root.display().to_string(),
                256
            ),
            "build_ms": atlas.build_ms,
            "cached": atlas.cached,
            "files_indexed": atlas.files.len(),
            "total_symbols": atlas.total_symbols,
            "total_edges": atlas.total_edges,
            "output": output,
            "top_files": top_files,
        });
        println!("{}", serde_json::to_string_pretty(&payload)?);
    } else {
        print!("{output}");
        if !output.ends_with('\n') {
            println!();
        }
    }
    Ok(0)
}

pub(crate) fn format_hooks_report(registry: &morpheus_runtime::HookRegistry) -> String {
    let hooks = registry.list_hooks();
    let trusted = registry.workspace_trusted();
    let skipped = registry.skipped_workspace_sources();
    let mut out = String::new();
    let trust_label = if trusted { "trusted" } else { "untrusted" };
    let _ = writeln!(
        out,
        "workspace trust: {trust_label} · {} hook(s) active",
        hooks.len()
    );
    if hooks.is_empty() {
        out.push_str(
            "\nNo lifecycle hooks discovered.\nChecked: .agents/hooks.json, .morpheus/hooks.json, .claude/settings.json, ~/.config/morpheus/hooks.json, ~/.gemini/config/hooks.json, ~/.claude/settings.json",
        );
    } else {
        for hook in &hooks {
            let matcher = hook.matcher.as_deref().unwrap_or("*");
            let cmd = if hook.args.is_empty() {
                hook.command.clone()
            } else {
                format!("{} {}", hook.command, hook.args.join(" "))
            };
            let policy = if hook.fail_closed {
                "fail-closed"
            } else {
                "fail-open"
            };
            let name_prefix = hook
                .name
                .as_deref()
                .map(|n| format!("{n} · "))
                .unwrap_or_default();
            let _ = write!(
                out,
                "\n- [{}] {} ({}) · {}matcher={} · cmd=`{}` · {}ms · {}",
                hook.source.label(),
                hook.event.as_str(),
                if hook.workspace_trusted {
                    "trusted"
                } else {
                    "user/untrusted"
                },
                name_prefix,
                matcher,
                cmd,
                hook.timeout_ms,
                policy,
            );
        }
    }
    if !skipped.is_empty() {
        out.push_str(
            "\n\nSkipped untrusted workspace hook file(s) (run `morpheus trust` to enable):",
        );
        for path in skipped {
            let _ = write!(out, "\n- {}", path.display());
        }
    }
    out
}

fn sandbox_preview_json(applies_to_harness: bool) -> Value {
    let mode = crate::cli::effective_sandbox_mode();
    let probe = morpheus_runtime::SandboxProbe::detect();
    json!({
        "mode": mode.as_str(),
        "backend": probe.backend.as_str(),
        "supported": probe.is_supported(),
        "applies_to_harness": applies_to_harness,
    })
}

fn cmd_hooks(app: &App) -> Result<i32, CliError> {
    let registry = morpheus_runtime::HookRegistry::discover(&app.dir);
    let hooks = registry.list_hooks();
    let skipped: Vec<String> = registry
        .skipped_workspace_sources()
        .iter()
        .map(|p| p.display().to_string())
        .collect();
    let human = format_hooks_report(&registry);
    let value = json!({
        "version": "morpheus-hooks/v1",
        "status": "ok",
        "workspace": app.dir.display().to_string(),
        "workspace_trusted": registry.workspace_trusted(),
        "count": hooks.len(),
        "hooks": hooks,
        "skipped_workspace_sources": skipped,
    });
    app.emit(&human, value);
    Ok(0)
}

fn cmd_stash(app: &App, action: Option<crate::cli::StashCmd>) -> Result<i32, CliError> {
    use crate::cli::StashCmd;
    use morpheus_runtime::{
        snap_and_parse_intent, RepoLexicon, StashDraft, StashFilter, StashSource, StashStore,
        StashTargetMode,
    };

    let action = action.unwrap_or(StashCmd::List {
        all: false,
        include_done: false,
    });
    let mut store = StashStore::open_default()?;
    let _ = store.reap_stale_claims();

    match action {
        StashCmd::Add {
            prompt,
            repo,
            new_worktree,
            harness,
            spawn,
        } => {
            let target_repo = repo.unwrap_or_else(|| app.dir.clone());
            let lexicon = RepoLexicon::build(&target_repo, &[]);
            let intent = snap_and_parse_intent(&prompt, &lexicon);
            let target_mode = if new_worktree.is_some()
                || intent.target_mode_override == Some(StashTargetMode::NewWorktree)
            {
                StashTargetMode::NewWorktree
            } else {
                StashTargetMode::CurrentSession
            };
            let draft = StashDraft {
                source: StashSource::Cli,
                target_repo: target_repo.clone(),
                target_mode,
                target_worktree: new_worktree.or(intent.worktree_name),
                target_harness: harness.or(intent.harness_override),
                spawn_headless: spawn,
                raw_text: intent.raw_text,
                cleaned_text: intent.cleaned_text,
                actions: intent.actions,
            };
            let item = store.enqueue(draft)?;
            if spawn {
                crate::remote::spawn_headless_stash_item(item.id.clone(), target_repo);
            }
            let human = format!(
                "stashed {} [{} · {:?}] -> {}",
                &item.id[..item.id.len().min(10)],
                item.target_repo
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("repo"),
                item.target_mode,
                item.cleaned_text
            );
            app.emit(human, json!({ "ok": true, "item": item }));
            Ok(0)
        }
        StashCmd::List { all, include_done } => {
            let items = store.list(&StashFilter {
                repo: if all { None } else { Some(app.dir.clone()) },
                include_terminal: include_done,
                limit: Some(100),
            })?;
            let human = if items.is_empty() {
                "stash is empty".to_string()
            } else {
                items
                    .iter()
                    .map(|it| {
                        let repo_name = it
                            .target_repo
                            .file_name()
                            .and_then(|n| n.to_str())
                            .unwrap_or("repo");
                        format!(
                            "{}  [{:<7}]  {} ({})  {}",
                            &it.id[..it.id.len().min(10)],
                            it.state.as_str(),
                            repo_name,
                            it.target_mode.encode(),
                            it.cleaned_text
                        )
                    })
                    .collect::<Vec<_>>()
                    .join("\n")
            };
            app.emit(human, json!({ "ok": true, "items": items }));
            Ok(0)
        }
        StashCmd::Drain { once, all } => {
            let repos = if all {
                store.recent_repos(32)?
            } else {
                vec![app.dir.clone()]
            };
            let mut processed = Vec::new();
            'outer: for repo in repos {
                while let Some(item) = store.claim_next(&repo, None, true, true)? {
                    store.mark_running(&item.id)?;
                    match crate::remote::execute_stash_item_headless(&item) {
                        Ok(summary) => {
                            store.mark_done(&item.id, &summary)?;
                            processed.push(json!({
                                "id": item.id,
                                "state": "done",
                                "summary": summary,
                            }));
                        }
                        Err(reason) => {
                            let paused = store.mark_failed(&item.id, &reason, true)?;
                            processed.push(json!({
                                "id": item.id,
                                "state": "failed",
                                "reason": reason,
                                "paused_following": paused,
                            }));
                        }
                    }
                    if once {
                        break 'outer;
                    }
                }
            }
            let human = format!("drained {} stash item(s)", processed.len());
            app.emit(human, json!({ "ok": true, "processed": processed }));
            Ok(0)
        }
        StashCmd::Resume { id } => {
            let count = if let Some(ref id) = id {
                usize::from(store.resume(id)?)
            } else {
                store.resume_all(Some(&app.dir))?
            };
            app.emit(
                format!("resumed {count} stash item(s)"),
                json!({ "ok": true, "resumed": count }),
            );
            Ok(0)
        }
        StashCmd::Cancel { id } => {
            let ok = store.cancel(&id)?;
            app.emit(
                if ok {
                    format!("canceled {id}")
                } else {
                    format!("item {id} not queued/paused")
                },
                json!({ "ok": ok, "id": id }),
            );
            Ok(if ok { 0 } else { 1 })
        }
        StashCmd::Promote { id } => {
            let ok = store.promote(&id)?;
            app.emit(
                if ok {
                    format!("promoted {id}")
                } else {
                    format!("item {id} not queued/paused")
                },
                json!({ "ok": ok, "id": id }),
            );
            Ok(if ok { 0 } else { 1 })
        }
    }
}

fn cmd_skills(app: &App, action: Option<crate::cli::SkillsCmd>) -> Result<i32, CliError> {
    use crate::cli::SkillsCmd;
    use morpheus_runtime::{
        execute_compiled_skill, load_team, mine_skills_from_state_dir, LocalSkillRunner,
        PlanRunnerSkillAdapter, SkillRegistry, COMPILED_SKILL_FILE,
    };
    use std::collections::BTreeMap;

    let action = action.unwrap_or(SkillsCmd::List {
        query: None,
        compiled: false,
    });
    let registry = SkillRegistry::discover_for(Some(&app.dir));

    match action {
        SkillsCmd::List { query, compiled } => {
            let needle = query.as_deref().unwrap_or("").trim().to_ascii_lowercase();
            let items: Vec<_> = registry
                .skills()
                .iter()
                .filter(|s| !compiled || s.is_compiled())
                .filter(|s| {
                    needle.is_empty()
                        || s.name.to_ascii_lowercase().contains(&needle)
                        || s.description.to_ascii_lowercase().contains(&needle)
                        || s.source.to_ascii_lowercase().contains(&needle)
                })
                .collect();

            let mut lines = Vec::with_capacity(items.len() + 1);
            for s in &items {
                let kind = if s.is_compiled() { "compiled" } else { "prose" };
                let desc = if s.description.is_empty() {
                    "(no description)"
                } else {
                    s.description.as_str()
                };
                lines.push(format!("{} [{} · {}] · {}", s.name, s.source, kind, desc));
            }
            if lines.is_empty() {
                lines.push("no matching skills discovered".to_string());
            }
            let json_items: Vec<_> = items
                .iter()
                .map(|s| {
                    serde_json::json!({
                        "name": s.name,
                        "source": s.source,
                        "kind": if s.is_compiled() { "compiled" } else { "prose" },
                        "description": s.description,
                        "sha256": s.sha256,
                        "dag_sha256": s.dag_sha256,
                        "path": s.path.display().to_string(),
                    })
                })
                .collect();
            app.emit(
                lines.join("\n"),
                serde_json::json!({
                    "count": json_items.len(),
                    "skills": json_items,
                }),
            );
            Ok(0)
        }
        SkillsCmd::Run {
            name,
            args,
            timeout_ms,
        } => {
            let Some(skill) = registry.get(&name) else {
                return Err(CliError::Message(format!(
                    "unknown skill {name:?}; run `morpheus skills list` to see discovered skills"
                )));
            };
            let (Some(dag), Some(dag_hash)) = (&skill.compiled, &skill.dag_sha256) else {
                return Err(CliError::Message(format!(
                    "skill {:?} is prose-only (SKILL.md) and has no compiled skill.dag.json",
                    skill.name
                )));
            };

            let mut inputs = BTreeMap::new();
            for raw in args {
                let Some((k, v)) = raw.split_once('=') else {
                    return Err(CliError::Message(format!(
                        "invalid --arg {raw:?}; expected KEY=VALUE"
                    )));
                };
                inputs.insert(k.trim().to_string(), v.to_string());
            }

            let has_llm_nodes =
                dag.nodes.iter().any(|n| n.kind.is_llm()) || dag.on_unhandled_error.is_some();
            let team_config = match load_team(&app.dir) {
                Ok(loaded) => {
                    if has_llm_nodes && loaded.workspace_ignored_untrusted {
                        let ws_team = app.dir.join(".morpheus/team.toml");
                        if let Ok(raw) = std::fs::read_to_string(&ws_team) {
                            if let Err(err) = morpheus_runtime::TeamConfig::from_toml(&raw) {
                                return Err(CliError::Message(format!(
                                    "failed to parse {} for skill {:?}: {err}",
                                    ws_team.display(),
                                    skill.name
                                )));
                            }
                        }
                    }
                    Some(team_overrides(
                        DispatchConfig {
                            tab: app.tab.clone(),
                            permission: app.permission,
                            timeout_ms,
                            ..DispatchConfig::default()
                        },
                        &loaded.config,
                    ))
                    .filter(|cfg| cfg.implementer.is_some() || cfg.reviewer.is_some())
                }
                Err(err) => {
                    if has_llm_nodes {
                        return Err(CliError::Message(format!(
                            "failed to parse .morpheus/team.toml for skill {:?}: {err}",
                            skill.name
                        )));
                    }
                    None
                }
            };

            let sandbox_mode = crate::cli::effective_sandbox_mode();
            let outcome = if let Some(config) = team_config {
                let state_dir = app
                    .engine()
                    .ok()
                    .map(|engine| engine.state_dir().to_path_buf());
                let plan_runner = SubprocessPlanRunner {
                    workspace: app.dir.clone(),
                    config,
                    progress: None,
                    cancel: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
                    dispatched: std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0)),
                    total_steps: dag.nodes.len(),
                    state_dir,
                    journal: None,
                    worktree_wave: std::sync::Arc::new(std::sync::Mutex::new(None)),
                    sandbox_mode,
                };
                let mut runner = PlanRunnerSkillAdapter::new(&app.dir, plan_runner)
                    .with_sandbox_mode(sandbox_mode);
                execute_compiled_skill(dag, dag_hash, &inputs, &mut runner, timeout_ms)
            } else {
                let mut runner =
                    LocalSkillRunner::deterministic_only(&app.dir).with_sandbox_mode(sandbox_mode);
                execute_compiled_skill(dag, dag_hash, &inputs, &mut runner, timeout_ms)
            };
            let mut human = vec![format!(
                "skill {} · {} · exec:{} verify:{} llm:{} omitted_llm:{} · {}ms",
                outcome.skill_name,
                if outcome.succeeded() { "ok" } else { "stopped" },
                outcome.exec_calls,
                outcome.verify_calls,
                outcome.llm_calls,
                outcome.omitted_llm_calls,
                outcome.total_duration_ms,
            )];
            for node in &outcome.nodes {
                let detail = if node.skipped {
                    format!(
                        "skipped ({})",
                        node.omission_reason.as_deref().unwrap_or("guard_false")
                    )
                } else if let Some(code) = node.exit_code {
                    format!("{} (exit {})", node.status, code)
                } else {
                    node.status.clone()
                };
                human.push(format!("  - {} [{}]: {}", node.id, node.kind, detail));
                if node.is_error {
                    let trimmed = node.output.trim();
                    if !trimmed.is_empty() {
                        let excerpt: String = trimmed.chars().take(512).collect();
                        for line in excerpt.lines() {
                            human.push(format!("      {line}"));
                        }
                    }
                }
            }
            if let Some(reason) = &outcome.stopped {
                human.push(format!("stopped: {reason}"));
            }
            let code = if outcome.succeeded() { 0 } else { 1 };
            app.emit(human.join("\n"), serde_json::to_value(&outcome)?);
            Ok(code)
        }
        SkillsCmd::Mine { min_count, write } => {
            let engine = app.engine()?;
            let candidates = mine_skills_from_state_dir(engine.state_dir(), min_count);

            if let Some(target_name) = write {
                let target_name = target_name.trim();
                if target_name.is_empty()
                    || target_name.contains('/')
                    || target_name.contains('\\')
                    || target_name == "."
                    || target_name == ".."
                {
                    return Err(CliError::Message(format!(
                        "invalid skill name {target_name:?}"
                    )));
                }
                let Some(top) = candidates.first() else {
                    return Err(CliError::Message(format!(
                        "no repeated workflows found with at least {min_count} occurrences"
                    )));
                };
                let mut skill = top.skill.clone();
                skill.name = target_name.to_string();
                let dir = app.dir.join(".agents/skills").join(target_name);
                std::fs::create_dir_all(&dir)?;
                let dest = dir.join(COMPILED_SKILL_FILE);
                let json_bytes = serde_json::to_string_pretty(&skill)?;
                std::fs::write(&dest, format!("{json_bytes}\n"))?;
                app.emit(
                    format!(
                        "wrote compiled skill {:?} ({} steps, mined from {} runs) -> {}",
                        target_name,
                        top.step_count,
                        top.occurrences,
                        dest.display()
                    ),
                    serde_json::json!({
                        "status": "written",
                        "name": target_name,
                        "path": dest.display().to_string(),
                        "occurrences": top.occurrences,
                        "step_count": top.step_count,
                        "input_names": top.input_names,
                    }),
                );
                return Ok(0);
            }

            let mut lines = Vec::new();
            if candidates.is_empty() {
                lines.push(format!(
                    "no repeated command workflows found (min_count={min_count})"
                ));
            } else {
                for (idx, cand) in candidates.iter().enumerate() {
                    lines.push(format!(
                        "{}. {} · {}x · {} steps · inputs:[{}] · {}",
                        idx + 1,
                        cand.suggested_name,
                        cand.occurrences,
                        cand.step_count,
                        cand.input_names.join(", "),
                        cand.sample_commands.join(" -> "),
                    ));
                }
            }
            app.emit(
                lines.join("\n"),
                serde_json::json!({
                    "count": candidates.len(),
                    "candidates": candidates,
                }),
            );
            Ok(0)
        }
        SkillsCmd::Install {
            source,
            name,
            local,
        } => cmd_skills_install(app, &source, name.as_deref(), local),
        SkillsCmd::Remove { name, local } => cmd_skills_remove(app, &name, local),
    }
}

fn is_safe_install_slug(slug: &str) -> bool {
    !slug.is_empty()
        && slug.len() <= 64
        && !slug.starts_with('.')
        && !slug.starts_with('-')
        && slug
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn user_home_dir() -> Result<PathBuf, CliError> {
    std::env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .ok_or_else(|| CliError::Message("HOME environment variable is not set".into()))
}

fn user_plugins_dir() -> Result<PathBuf, CliError> {
    if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME").filter(|v| !v.is_empty()) {
        return Ok(PathBuf::from(xdg).join("morpheus/plugins"));
    }
    Ok(user_home_dir()?.join(".config/morpheus/plugins"))
}

fn resolve_git_clone_url(source: &str) -> Option<String> {
    let trimmed = source.trim();
    if trimmed.starts_with("https://")
        || trimmed.starts_with("http://")
        || trimmed.starts_with("git@")
    {
        return Some(trimmed.to_string());
    }
    let parts: Vec<&str> = trimmed.split('/').collect();
    if parts.len() == 2
        && !parts[0].is_empty()
        && !parts[1].is_empty()
        && !parts[0].starts_with('.')
        && parts[0]
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_' || b == b'.')
        && parts[1]
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_' || b == b'.')
    {
        return Some(format!("https://github.com/{}/{}.git", parts[0], parts[1]));
    }
    None
}

const MAX_PLUGIN_MANIFEST_BYTES: u64 = 256 * 1024;

fn is_non_symlink_file(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_file())
}

fn is_non_symlink_dir(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_dir())
}

fn clone_source_to_temp(url: &str) -> Result<PathBuf, CliError> {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let tmp = std::env::temp_dir().join(format!("morpheus-install-{}-{nanos}", std::process::id()));
    let status = std::process::Command::new("git")
        .args([
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "core.fsmonitor=false",
            "-c",
            "protocol.ext.allow=never",
            "clone",
            "--depth",
            "1",
            "--quiet",
            "--",
            url,
        ])
        .arg(&tmp)
        .stdin(std::process::Stdio::null())
        .output()?;
    if !status.status.success() {
        let _ = std::fs::remove_dir_all(&tmp);
        let stderr = String::from_utf8_lossy(&status.stderr).trim().to_string();
        return Err(CliError::Message(format!(
            "git clone {url:?} failed: {stderr}"
        )));
    }
    Ok(tmp)
}

fn copy_dir_bounded(src: &Path, dst: &Path, depth: usize) -> Result<(), CliError> {
    if depth > 4 {
        return Ok(());
    }
    std::fs::create_dir_all(dst)?;
    for entry in std::fs::read_dir(src)? {
        let entry = entry?;
        let name = entry.file_name();
        if name == ".git" {
            continue;
        }
        let ft = entry.file_type()?;
        if ft.is_symlink() {
            continue;
        }
        let src_path = entry.path();
        let dst_path = dst.join(&name);
        if ft.is_dir() {
            copy_dir_bounded(&src_path, &dst_path, depth + 1)?;
        } else if ft.is_file() {
            std::fs::copy(&src_path, &dst_path)?;
        }
    }
    Ok(())
}

fn derive_slug_from_source(source: &str) -> String {
    let clean = source
        .trim()
        .trim_end_matches('/')
        .trim_end_matches(".git")
        .trim_end_matches(".toml")
        .trim_end_matches("SKILL.md")
        .trim_end_matches('/');
    let tail = clean.rsplit('/').next().unwrap_or("skill");
    let slug: String = tail
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect();
    let slug = slug.trim_matches(['-', '_']).to_string();
    if slug.is_empty() {
        "installed".into()
    } else {
        slug
    }
}

fn cmd_skills_install(
    app: &App,
    source: &str,
    name_override: Option<&str>,
    local: bool,
) -> Result<i32, CliError> {
    let base_dir = if local {
        app.dir.join(".agents/skills")
    } else {
        user_home_dir()?.join(".agents/skills")
    };

    let local_path = PathBuf::from(source);
    let (src_root, cleanup_tmp) = if local_path.exists() {
        (local_path, None)
    } else if let Some(url) = resolve_git_clone_url(source) {
        let tmp = clone_source_to_temp(&url)?;
        (tmp.clone(), Some(tmp))
    } else {
        return Err(CliError::Message(format!(
            "source {source:?} is not an existing path, `owner/repo`, or git URL"
        )));
    };

    let res = (|| -> Result<Vec<(String, PathBuf)>, CliError> {
        let root_meta = std::fs::symlink_metadata(&src_root)?;
        if root_meta.file_type().is_symlink() {
            return Err(CliError::Message(format!(
                "refusing to install skill from symlinked source {}",
                src_root.display()
            )));
        }
        let mut installed = Vec::new();
        if root_meta.file_type().is_file() {
            let slug = name_override
                .map(str::to_string)
                .unwrap_or_else(|| derive_slug_from_source(source));
            if !is_safe_install_slug(&slug) {
                return Err(CliError::Message(format!("invalid skill name {slug:?}")));
            }
            let dest_dir = base_dir.join(&slug);
            std::fs::create_dir_all(&dest_dir)?;
            let dest_file = dest_dir.join("SKILL.md");
            std::fs::copy(&src_root, &dest_file)?;
            installed.push((slug, dest_dir));
        } else if is_non_symlink_file(&src_root.join("SKILL.md"))
            || is_non_symlink_file(&src_root.join(morpheus_runtime::COMPILED_SKILL_FILE))
        {
            let slug = name_override
                .map(str::to_string)
                .unwrap_or_else(|| derive_slug_from_source(source));
            if !is_safe_install_slug(&slug) {
                return Err(CliError::Message(format!("invalid skill name {slug:?}")));
            }
            let dest_dir = base_dir.join(&slug);
            copy_dir_bounded(&src_root, &dest_dir, 0)?;
            installed.push((slug, dest_dir));
        } else {
            let skills_sub = src_root.join("skills");
            let search_dir = if is_non_symlink_dir(&skills_sub) {
                skills_sub
            } else {
                src_root.clone()
            };
            for entry in std::fs::read_dir(&search_dir)? {
                let entry = entry?;
                let ft = entry.file_type()?;
                if ft.is_symlink() || !ft.is_dir() {
                    continue;
                }
                let p = entry.path();
                if is_non_symlink_file(&p.join("SKILL.md"))
                    || is_non_symlink_file(&p.join(morpheus_runtime::COMPILED_SKILL_FILE))
                {
                    let raw_name = entry.file_name().to_string_lossy().into_owned();
                    let slug = derive_slug_from_source(&raw_name);
                    if !is_safe_install_slug(&slug) {
                        continue;
                    }
                    let dest_dir = base_dir.join(&slug);
                    copy_dir_bounded(&p, &dest_dir, 0)?;
                    installed.push((slug, dest_dir));
                }
            }
        }
        if installed.is_empty() {
            return Err(CliError::Message(format!(
                "no SKILL.md or skill.dag.json found in {source:?}"
            )));
        }
        Ok(installed)
    })();

    if let Some(tmp) = cleanup_tmp {
        let _ = std::fs::remove_dir_all(tmp);
    }

    let installed = res?;
    let human: Vec<String> = installed
        .iter()
        .map(|(n, p)| format!("installed skill {n:?} -> {}", p.display()))
        .collect();
    let json_items: Vec<serde_json::Value> = installed
        .iter()
        .map(|(n, p)| serde_json::json!({ "name": n, "path": p.display().to_string() }))
        .collect();
    app.emit(
        human.join("\n"),
        serde_json::json!({ "installed": json_items }),
    );
    Ok(0)
}

fn cmd_skills_remove(app: &App, name: &str, local: bool) -> Result<i32, CliError> {
    if !is_safe_install_slug(name) {
        return Err(CliError::Message(format!("invalid skill name {name:?}")));
    }
    let dir = if local {
        app.dir.join(".agents/skills").join(name)
    } else {
        user_home_dir()?.join(".agents/skills").join(name)
    };
    if !dir.exists() {
        return Err(CliError::Message(format!(
            "skill {name:?} not found at {}",
            dir.display()
        )));
    }
    std::fs::remove_dir_all(&dir)?;
    app.emit(
        format!("removed skill {name:?} ({})", dir.display()),
        serde_json::json!({ "removed": name, "path": dir.display().to_string() }),
    );
    Ok(0)
}

fn cmd_plugins(app: &App, action: Option<crate::cli::PluginsCmd>) -> Result<i32, CliError> {
    use crate::cli::PluginsCmd;
    use morpheus_runtime::{discover_plugins, PluginManifest};

    let action = action.unwrap_or(PluginsCmd::List);
    match action {
        PluginsCmd::List => {
            let plugins = discover_plugins(&app.dir);
            let mut lines = Vec::new();
            let mut items = Vec::new();
            for p in &plugins {
                lines.push(format!(
                    "{:<18} [{:?}]  {}  ({})",
                    p.name, p.kind, p.description, p.command
                ));
                items.push(serde_json::json!({
                    "name": p.name,
                    "kind": p.kind,
                    "command": p.command,
                    "description": p.description,
                }));
            }
            if lines.is_empty() {
                lines.push(
                    "no plugins installed · install one with `morpheus plugin install <owner/repo|path.toml>`"
                        .into(),
                );
            }
            app.emit(
                lines.join("\n"),
                serde_json::json!({ "count": items.len(), "plugins": items }),
            );
            Ok(0)
        }
        PluginsCmd::Install { source, local } => {
            let dest_dir = if local {
                app.dir.join(".morpheus/plugins")
            } else {
                user_plugins_dir()?
            };
            let local_path = PathBuf::from(&source);
            let (src_root, cleanup_tmp) = if local_path.exists() {
                (local_path, None)
            } else if let Some(url) = resolve_git_clone_url(&source) {
                let tmp = clone_source_to_temp(&url)?;
                (tmp.clone(), Some(tmp))
            } else {
                return Err(CliError::Message(format!(
                    "source {source:?} is not an existing path, `owner/repo`, or git URL"
                )));
            };

            let res = (|| -> Result<Vec<(String, PathBuf)>, CliError> {
                let root_meta = std::fs::symlink_metadata(&src_root)?;
                if root_meta.file_type().is_symlink() {
                    return Err(CliError::Message(format!(
                        "refusing to install plugin from symlinked source {}",
                        src_root.display()
                    )));
                }
                let mut candidates = Vec::new();
                if root_meta.file_type().is_file() {
                    candidates.push(src_root.clone());
                } else {
                    for dir in [src_root.clone(), src_root.join("plugins")] {
                        if !is_non_symlink_dir(&dir) {
                            continue;
                        }
                        if let Ok(entries) = std::fs::read_dir(&dir) {
                            for e in entries.flatten() {
                                let Ok(ft) = e.file_type() else {
                                    continue;
                                };
                                if ft.is_symlink() || !ft.is_file() {
                                    continue;
                                }
                                let p = e.path();
                                if p.extension().and_then(|s| s.to_str()) == Some("toml") {
                                    candidates.push(p);
                                }
                            }
                        }
                    }
                }
                let mut installed = Vec::new();
                std::fs::create_dir_all(&dest_dir)?;
                for path in candidates {
                    let meta = std::fs::symlink_metadata(&path)?;
                    if meta.file_type().is_symlink() || !meta.file_type().is_file() {
                        continue;
                    }
                    if meta.len() > MAX_PLUGIN_MANIFEST_BYTES {
                        return Err(CliError::Message(format!(
                            "plugin manifest {} exceeds {} byte limit ({} bytes)",
                            path.display(),
                            MAX_PLUGIN_MANIFEST_BYTES,
                            meta.len()
                        )));
                    }
                    let raw = std::fs::read_to_string(&path)?;
                    let manifest: PluginManifest = match toml::from_str(&raw) {
                        Ok(m) => m,
                        Err(_) if root_meta.file_type().is_dir() => continue,
                        Err(e) => {
                            return Err(CliError::Message(format!(
                                "invalid plugin manifest {}: {e}",
                                path.display()
                            )));
                        }
                    };
                    let slug = derive_slug_from_source(&manifest.name);
                    if !is_safe_install_slug(&slug) {
                        return Err(CliError::Message(format!(
                            "invalid plugin name {:?}",
                            manifest.name
                        )));
                    }
                    let dest = dest_dir.join(format!("{slug}.toml"));
                    std::fs::write(&dest, raw)?;
                    installed.push((manifest.name, dest));
                }
                if installed.is_empty() {
                    return Err(CliError::Message(format!(
                        "no valid Morpheus plugin TOML manifest found in {source:?}"
                    )));
                }
                Ok(installed)
            })();

            if let Some(tmp) = cleanup_tmp {
                let _ = std::fs::remove_dir_all(tmp);
            }

            let installed = res?;
            let human: Vec<String> = installed
                .iter()
                .map(|(n, p)| format!("installed plugin {n:?} -> {}", p.display()))
                .collect();
            let json_items: Vec<serde_json::Value> = installed
                .iter()
                .map(|(n, p)| serde_json::json!({ "name": n, "path": p.display().to_string() }))
                .collect();
            app.emit(
                human.join("\n"),
                serde_json::json!({ "installed": json_items }),
            );
            Ok(0)
        }
        PluginsCmd::Remove { name, local } => {
            let slug = name.trim_end_matches(".toml");
            if !is_safe_install_slug(slug) {
                return Err(CliError::Message(format!("invalid plugin name {name:?}")));
            }
            let dir = if local {
                app.dir.join(".morpheus/plugins")
            } else {
                user_plugins_dir()?
            };
            let target = dir.join(format!("{slug}.toml"));
            if !target.is_file() {
                return Err(CliError::Message(format!(
                    "plugin {slug:?} not found at {}",
                    target.display()
                )));
            }
            std::fs::remove_file(&target)?;
            app.emit(
                format!("removed plugin {slug:?} ({})", target.display()),
                serde_json::json!({ "removed": slug, "path": target.display().to_string() }),
            );
            Ok(0)
        }
    }
}

fn cmd_update(app: &App, args: UpdateArgs) -> Result<i32, CliError> {
    match crate::update::run(app, &args) {
        Ok(report) => {
            app.emit(report.human(), report.json());
            Ok(0)
        }
        // `--json` keeps the update schema even on failure; the generic
        // dispatcher error shape is for commands without their own contract.
        Err(error) if app.json => {
            app.emit("", error.json());
            Ok(1)
        }
        Err(error) => Err(CliError::Message(error.to_string())),
    }
}

// ---------------------------------------------------------------------------
// mcp
// ---------------------------------------------------------------------------

fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME").map(PathBuf::from)
}

fn discover_mcp(app: &App) -> McpRegistry {
    let trusted = morpheus_runtime::is_workspace_trusted(&app.dir);
    McpRegistry::discover(Some(&app.dir), home_dir().as_deref(), trusted)
}

fn mcp_config_path(app: &App, workspace: bool) -> Result<PathBuf, CliError> {
    if workspace {
        Ok(morpheus_runtime::mcp::workspace_mcp_config_path(&app.dir))
    } else {
        morpheus_runtime::mcp::user_mcp_config_path(home_dir().as_deref())
            .ok_or_else(|| CliError::Message("cannot resolve HOME for the MCP config".into()))
    }
}

fn parse_pairs(
    values: &[String],
    label: &str,
) -> Result<std::collections::BTreeMap<String, String>, CliError> {
    let mut out = std::collections::BTreeMap::new();
    for value in values {
        let (key, value) = value.split_once('=').ok_or_else(|| {
            CliError::Message(format!("{label} must be KEY=VALUE, got {value:?}"))
        })?;
        if key.trim().is_empty() {
            return Err(CliError::Message(format!(
                "{label} has an empty key: {value:?}"
            )));
        }
        out.insert(key.trim().to_string(), value.to_string());
    }
    Ok(out)
}

fn mcp_server_json(server: &McpServer) -> Value {
    json!({
        "name": server.name,
        "transport": server.effective_transport().label(),
        "endpoint": server.display_endpoint(),
        "enabled": server.enabled,
        "source": server.source,
        "sources": server.sources,
        "path": server.source_path.display().to_string(),
        "command": server.command,
        "args": server.display_args(),
        "url": server.display_url(),
        "cwd": server.cwd.as_ref().map(|path| path.display().to_string()),
        "startup_timeout_ms": server.startup_timeout_ms,
        "call_timeout_ms": server.call_timeout_ms,
        "env_keys": server.env.keys().collect::<Vec<_>>(),
        "header_keys": server.headers.keys().collect::<Vec<_>>(),
    })
}

fn cmd_mcp(app: &App, action: Option<McpCmd>) -> Result<i32, CliError> {
    match action.unwrap_or(McpCmd::List) {
        McpCmd::List => cmd_mcp_list(app),
        McpCmd::Show { name } => cmd_mcp_show(app, &name),
        McpCmd::Tools { server } => cmd_mcp_tools(app, server.as_deref()),
        McpCmd::Call { server, tool, args } => cmd_mcp_call(app, &server, &tool, &args),
        McpCmd::Add(args) => cmd_mcp_add(app, args),
        McpCmd::Remove { name, workspace } => cmd_mcp_remove(app, &name, workspace),
        McpCmd::Import { name, workspace } => cmd_mcp_import(app, &name, workspace),
        McpCmd::Enable { name, workspace } => cmd_mcp_toggle(app, &name, true, workspace),
        McpCmd::Disable { name, workspace } => cmd_mcp_toggle(app, &name, false, workspace),
    }
}

fn cmd_mcp_list(app: &App) -> Result<i32, CliError> {
    let registry = discover_mcp(app);
    let enabled = registry.enabled().count();
    let mut out = String::new();
    let _ = writeln!(
        out,
        "{} {}",
        app.theme.bold(app.theme.teal("[MCP]")),
        app.theme.bold(format!(
            "{} server(s) discovered · {enabled} enabled",
            registry.len()
        ))
    );
    if registry.is_empty() {
        let _ = writeln!(out);
        let _ = writeln!(
            out,
            "{}",
            app.theme.dim(
                "No MCP servers found in ~/.config/morpheus, Claude Code, Codex, OpenCode, Pi, Antigravity, Reasonix, Copilot, Cursor, Windsurf, or the workspace."
            )
        );
    } else {
        let _ = writeln!(out);
        for line in registry.catalog("") {
            let _ = writeln!(out, "  {line}");
        }
        let _ = writeln!(out);
        if !morpheus_runtime::is_workspace_trusted(&app.dir) {
            let _ = writeln!(
                out,
                "{}",
                app.theme.amber(
                    "workspace is untrusted: workspace MCP configs are ignored (run `morpheus trust`)"
                )
            );
        }
        let _ = writeln!(
            out,
            "{}",
            app.theme.dim(
                "The default `free` role grants the `mcp` toolset. Add `mcp` to another role's toolsets in profiles/<role>.toml to expose these tools there."
            )
        );
    }
    let value = json!({
        "status": "ok",
        "workspace": display_path(&app.dir),
        "workspace_trusted": morpheus_runtime::is_workspace_trusted(&app.dir),
        "count": registry.len(),
        "enabled": enabled,
        "disabled": registry.disabled_names(),
        "servers": registry.servers().iter().map(mcp_server_json).collect::<Vec<_>>(),
    });
    app.emit(out.trim_end(), value);
    Ok(0)
}

fn cmd_mcp_show(app: &App, name: &str) -> Result<i32, CliError> {
    let registry = discover_mcp(app);
    let server = registry
        .get(name)
        .ok_or_else(|| CliError::Message(format!("unknown MCP server {name:?}")))?;
    let mut out = String::new();
    let _ = writeln!(
        out,
        "{} {}",
        app.theme.bold(app.theme.teal("[MCP]")),
        app.theme.bold(&server.name)
    );
    let _ = writeln!(
        out,
        "{}",
        kv(
            &app.theme,
            "transport",
            server.effective_transport().label()
        )
    );
    let _ = writeln!(
        out,
        "{}",
        kv(&app.theme, "endpoint", server.display_endpoint())
    );
    let _ = writeln!(
        out,
        "{}",
        kv(&app.theme, "enabled", yes_no(&app.theme, server.enabled))
    );
    let _ = writeln!(out, "{}", kv(&app.theme, "sources", server.source_label()));
    let _ = writeln!(
        out,
        "{}",
        kv(&app.theme, "config", server.source_path.display())
    );
    if let Some(command) = &server.command {
        let _ = writeln!(out, "{}", kv(&app.theme, "command", command));
    }
    if !server.args.is_empty() {
        let _ = writeln!(
            out,
            "{}",
            kv(&app.theme, "args", server.display_args().join(" "))
        );
    }
    if server.url.is_some() {
        let _ = writeln!(out, "{}", kv(&app.theme, "url", server.display_url()));
    }
    if let Some(cwd) = &server.cwd {
        let _ = writeln!(out, "{}", kv(&app.theme, "cwd", cwd.display()));
    }
    if !server.env.is_empty() {
        let keys = server.env.keys().cloned().collect::<Vec<_>>().join(", ");
        let _ = writeln!(out, "{}", kv(&app.theme, "env", keys));
    }
    if !server.headers.is_empty() {
        let keys = server
            .headers
            .keys()
            .cloned()
            .collect::<Vec<_>>()
            .join(", ");
        let _ = writeln!(out, "{}", kv(&app.theme, "headers", keys));
    }
    let value = json!({"status": "ok", "server": mcp_server_json(server)});
    app.emit(out.trim_end(), value);
    Ok(0)
}

fn cmd_mcp_tools(app: &App, server: Option<&str>) -> Result<i32, CliError> {
    let manager = McpManager::new(discover_mcp(app));
    let mut out = String::new();
    let _ = writeln!(
        out,
        "{} {}",
        app.theme.bold(app.theme.teal("[MCP]")),
        app.theme.bold("live tools")
    );
    let mut rows = Vec::new();
    let mut errors = Vec::new();
    if let Some(server) = server {
        let tools = manager.list_server_tools(server)?;
        for tool in &tools {
            rows.push((server.to_string(), tool.clone()));
        }
    } else {
        for (server, result) in manager.probe_tools() {
            match result {
                Ok(tools) => rows.extend(tools.into_iter().map(|tool| (server.clone(), tool))),
                Err(error) => {
                    let _ = writeln!(out, "  {} {}: {}", app.theme.red("!"), server, error);
                    errors.push(json!({"server": server, "error": error.to_string()}));
                }
            }
        }
    }
    if rows.is_empty() {
        let _ = writeln!(out, "\n{}", app.theme.dim("No live tools returned."));
    } else {
        let _ = writeln!(out);
        for (server, tool) in &rows {
            let mark = if tool.read_only { "read-only" } else { "write" };
            let description = if tool.description.trim().is_empty() {
                "(no description)".to_string()
            } else {
                tool.description
                    .trim()
                    .chars()
                    .take(160)
                    .collect::<String>()
            };
            let _ = writeln!(
                out,
                "  {:<28} {:<18} {:<9} {}",
                format!("{}:{}", server, tool.name),
                mark,
                tool.name,
                description
            );
        }
    }
    let value = json!({
        "status": if errors.is_empty() { "ok" } else { "partial" },
        "tools": rows.iter().map(|(server, tool)| json!({
            "server": server,
            "name": tool.name,
            "description": tool.description,
            "read_only": tool.read_only,
            "input_schema": tool.input_schema,
        })).collect::<Vec<_>>(),
        "errors": errors,
    });
    app.emit(out.trim_end(), value);
    Ok(0)
}

fn cmd_mcp_call(app: &App, server: &str, tool: &str, args: &str) -> Result<i32, CliError> {
    let arguments: Value = serde_json::from_str(args)
        .map_err(|error| CliError::Message(format!("--args must be JSON: {error}")))?;
    if !arguments.is_object() {
        return Err(CliError::Message("--args must be a JSON object".into()));
    }
    let manager = McpManager::new(discover_mcp(app));
    let result = manager.call_raw(server, tool, arguments)?;
    let mut out = result.content.clone();
    if result.is_error {
        out = format!(
            "{} (tool reported an error)\n{out}",
            app.theme.red("[error]")
        );
    }
    if !result.images.is_empty() {
        out.push_str(&format!("\n[{} image(s) returned]", result.images.len()));
    }
    let value = json!({
        "status": if result.is_error { "error" } else { "ok" },
        "server": server,
        "tool": tool,
        "is_error": result.is_error,
        "content": result.content,
        "images": result.images.len(),
    });
    app.emit(out, value);
    Ok(if result.is_error { 1 } else { 0 })
}

fn cmd_mcp_add(app: &App, args: McpAddArgs) -> Result<i32, CliError> {
    if args.url.is_none() && args.command.is_empty() {
        return Err(CliError::Message(
            "provide a command after `--` (stdio) or a --url (http/sse)".into(),
        ));
    }
    let transport = args.transport.map(McpTransport::from).or_else(|| {
        if args.url.is_some() {
            Some(McpTransport::Http)
        } else if !args.command.is_empty() {
            Some(McpTransport::Stdio)
        } else {
            None
        }
    });
    let mut command = args.command.into_iter();
    let server = McpServer {
        name: args.name,
        transport,
        command: command.next(),
        args: command.collect(),
        env: parse_pairs(&args.env, "--env")?,
        cwd: None,
        url: args.url,
        headers: parse_pairs(&args.header, "--header")?,
        enabled: true,
        startup_timeout_ms: None,
        call_timeout_ms: None,
        source: String::new(),
        sources: Vec::new(),
        source_path: PathBuf::new(),
    };
    if !server.is_reachable_definition() {
        return Err(CliError::Message("server needs a command or a url".into()));
    }
    let path = mcp_config_path(app, args.workspace)?;
    let mut config = McpConfigFile::load(&path)?;
    let name = server.name.clone();
    config.upsert(server);
    config.save(&path)?;
    if args.workspace && !morpheus_runtime::is_workspace_trusted(&app.dir) {
        eprintln!(
            "warning: workspace is not trusted; run `morpheus trust` before this server will be loaded"
        );
    }
    let mut out = String::new();
    let _ = writeln!(
        out,
        "{} {} {}",
        app.theme.bold(app.theme.teal("[MCP]")),
        app.theme.bold("saved"),
        name
    );
    let _ = writeln!(out, "{}", kv(&app.theme, "config", path.display()));
    let value = json!({"status": "saved", "name": name, "path": path.display().to_string()});
    app.emit(out.trim_end(), value);
    Ok(0)
}

fn cmd_mcp_remove(app: &App, name: &str, workspace: bool) -> Result<i32, CliError> {
    let path = mcp_config_path(app, workspace)?;
    let mut config = McpConfigFile::load(&path)?;
    let removed = config.remove(name);
    if !removed {
        return Err(CliError::Message(format!(
            "{name:?} is not declared in {}; foreign harness configs are read-only",
            path.display()
        )));
    }
    config.save(&path)?;
    let mut out = String::new();
    let _ = writeln!(
        out,
        "{} {} {}",
        app.theme.bold(app.theme.teal("[MCP]")),
        app.theme.bold("removed"),
        name
    );
    let value = json!({"status": "removed", "name": name, "path": path.display().to_string()});
    app.emit(out.trim_end(), value);
    Ok(0)
}

fn cmd_mcp_import(app: &App, name: &str, workspace: bool) -> Result<i32, CliError> {
    let registry = discover_mcp(app);
    let server = registry
        .get(name)
        .ok_or_else(|| CliError::Message(format!("unknown MCP server {name:?}")))?
        .clone();
    let path = mcp_config_path(app, workspace)?;
    let mut config = McpConfigFile::load(&path)?;
    let imported = server.name.clone();
    config.upsert(server);
    config.save(&path)?;
    if workspace && !morpheus_runtime::is_workspace_trusted(&app.dir) {
        eprintln!(
            "warning: workspace is not trusted; run `morpheus trust` before this server will be loaded"
        );
    }
    let mut out = String::new();
    let _ = writeln!(
        out,
        "{} {} {}",
        app.theme.bold(app.theme.teal("[MCP]")),
        app.theme.bold("imported"),
        imported
    );
    let _ = writeln!(out, "{}", kv(&app.theme, "config", path.display()));
    let value = json!({"status": "imported", "name": imported, "path": path.display().to_string()});
    app.emit(out.trim_end(), value);
    Ok(0)
}

fn cmd_mcp_toggle(app: &App, name: &str, enabled: bool, workspace: bool) -> Result<i32, CliError> {
    if discover_mcp(app).get(name).is_none() {
        return Err(CliError::Message(format!("unknown MCP server {name:?}")));
    }
    let path = mcp_config_path(app, workspace)?;
    let mut config = McpConfigFile::load(&path)?;
    config.set_enabled(name, enabled);
    config.save(&path)?;
    morpheus_runtime::clear_mcp_caches();
    morpheus_runtime::clear_mcp_disk_cache();
    let mut out = String::new();
    let _ = writeln!(
        out,
        "{} {} {}",
        app.theme.bold(app.theme.teal("[MCP]")),
        app.theme.bold(if enabled { "enabled" } else { "disabled" }),
        name
    );
    let _ = writeln!(out, "{}", kv(&app.theme, "config", path.display()));
    let value = json!({
        "status": if enabled { "enabled" } else { "disabled" },
        "name": name,
        "path": path.display().to_string(),
    });
    app.emit(out.trim_end(), value);
    Ok(0)
}

// ---------------------------------------------------------------------------
// init
// ---------------------------------------------------------------------------

fn cmd_init(app: &App) -> Result<i32, CliError> {
    let engine = app.engine()?;
    let workspace = display_path(engine.workspace());
    let state_dir = display_path(engine.state_dir());
    let profiles_dir = engine.workspace().join(".morpheus").join("profiles");
    let legacy_profiles_dir = engine.workspace().join("profiles");
    let had_dot_profiles = dir_has_toml(&profiles_dir);
    let had_legacy_profiles = !had_dot_profiles && dir_has_toml(&legacy_profiles_dir);
    let had_profiles = had_dot_profiles || had_legacy_profiles;

    let written: Vec<PathBuf> = if had_profiles {
        Vec::new()
    } else {
        engine.write_default_profiles()?
    };

    let profile_count = if had_dot_profiles {
        count_toml(&profiles_dir)
    } else if had_legacy_profiles {
        count_toml(&legacy_profiles_dir)
    } else {
        written.len()
    };

    let mut out = String::new();
    let _ = writeln!(
        out,
        "{} {}",
        app.theme.bold(app.theme.teal("[MORPHEUS]")),
        app.theme.bold("initialized")
    );
    let _ = writeln!(out);
    let _ = writeln!(out, "{}", app.theme.section("workspace"));
    let _ = writeln!(out, "{}", kv(&app.theme, "path", &workspace));
    let _ = writeln!(out, "{}", kv(&app.theme, "state", &state_dir));
    let _ = writeln!(out, "{}", kv(&app.theme, "tab", engine.tab()));
    let _ = writeln!(
        out,
        "{}",
        kv(
            &app.theme,
            "profiles",
            format!(
                "{profile_count} {}",
                if had_profiles {
                    app.theme.dim("(existing profiles kept)")
                } else {
                    app.theme.green("(written)")
                }
            )
        )
    );
    for name in ["logs", "cards", "handles", ".morpheus"] {
        let path = engine.state_dir().join(name);
        let marker = if path.exists() {
            app.theme.green("ready")
        } else {
            app.theme.red("missing")
        };
        let _ = writeln!(out, "{}", kv(&app.theme, name, marker));
    }
    let _ = writeln!(out);
    let _ = writeln!(out, "{}", app.theme.section("next"));
    let _ = writeln!(out, "  {} status", app.theme.cyan("morpheus"));
    let _ = writeln!(out, "  {} profiles list", app.theme.cyan("morpheus"));
    let _ = writeln!(
        out,
        "  {} run --role implementer --dry-run \"your prompt\"",
        app.theme.cyan("morpheus")
    );
    let _ = writeln!(out, "  {} pane", app.theme.cyan("morpheus"));
    if had_profiles {
        let existing_dir = if had_dot_profiles {
            ".morpheus/profiles/"
        } else {
            "profiles/"
        };
        let _ = writeln!(
            out,
            "\n{}",
            app.theme.dim(format!(
                "{existing_dir} already existed; delete it if you want the defaults regenerated."
            ))
        );
    }

    let trusted = morpheus_runtime::trust_workspace(engine.workspace()).ok();
    if let Some(config) = trusted.as_ref() {
        let _ = writeln!(out, "{}", kv(&app.theme, "trusted", display_path(config)));
    } else {
        let _ = writeln!(
            out,
            "{}",
            kv(
                &app.theme,
                "trusted",
                app.theme
                    .amber("could not persist trust; repo config will be ignored")
            )
        );
    }

    let written_paths: Vec<String> = written.iter().map(display_path).collect();
    let value = json!({
        "status": "initialized",
        "workspace": workspace,
        "state_dir": state_dir,
        "profile": engine.profile_name(),
        "tab": engine.tab(),
        "profiles": {
            "count": profile_count,
            "written": written_paths,
            "kept_existing": had_profiles,
        },
        "directories": {
            "logs": display_path(engine.state_dir().join("logs")),
            "cards": display_path(engine.state_dir().join("cards")),
            "handles": display_path(engine.state_dir().join("handles")),
            "index": display_path(engine.memory().index_path()),
        }
    });
    app.emit(out.trim_end(), value);
    Ok(0)
}

// ---------------------------------------------------------------------------
// bare invocation
// ---------------------------------------------------------------------------

fn overview(app: &App) -> Result<i32, CliError> {
    let workspace = display_path(&app.dir);
    let (profile, state_dir) = crate::tui::resolve_cli_profile_state_dir(&app.dir);
    let dot_profiles_dir = app.dir.join(".morpheus").join("profiles");
    let legacy_profiles_dir = app.dir.join("profiles");
    let dot_count = count_toml(&dot_profiles_dir);
    let profile_count = if dot_count > 0 {
        dot_count
    } else {
        count_toml(&legacy_profiles_dir)
    };
    let builtin_profile_count = default_profiles().len();
    let initialized = state_dir.join("logs").is_dir()
        || state_dir.join("cards").is_dir()
        || dot_profiles_dir.is_dir()
        || legacy_profiles_dir.is_dir()
        // Pre-profile Morpheus wrote state beside the repo; keep reporting
        // those workspaces as initialized so an upgrade does not look empty.
        || app.dir.join("logs").is_dir()
        || app.dir.join(".morpheus").is_dir();
    let cards = count_files(&state_dir.join("cards"), "md");
    let tab = crate::sanitize_segment(&app.tab, "main");
    let ledger_path = state_dir.join("logs").join(format!(
        "{}-{}.jsonl",
        crate::sanitize_segment(&crate::host_name(), "local"),
        tab
    ));
    let ledger_rows = std::fs::read_to_string(&ledger_path)
        .map(|text| text.lines().filter(|line| !line.trim().is_empty()).count())
        .unwrap_or(0);

    let harnesses = detect_harnesses();
    let found = harnesses.iter().filter(|h| h.found).count();

    let mut out = String::new();
    let _ = writeln!(
        out,
        "{} {}",
        app.theme.bold(app.theme.teal("[MORPHEUS]")),
        app.theme.bold("control pane")
    );
    let _ = writeln!(
        out,
        "{}",
        app.theme
            .dim("one chrome over claude, codex, agy, opencode, pi and built-in morpheus")
    );
    let _ = writeln!(out);
    let _ = writeln!(out, "{}", app.theme.section("workspace"));
    let _ = writeln!(out, "{}", kv(&app.theme, "path", &workspace));
    let _ = writeln!(out, "{}", kv(&app.theme, "tab", &tab));
    let _ = writeln!(
        out,
        "{}",
        kv(
            &app.theme,
            "state",
            if initialized {
                app.theme.green("initialized")
            } else {
                app.theme.amber("not initialized — run `morpheus init`")
            }
        )
    );
    let _ = writeln!(out, "{}", kv(&app.theme, "store", display_path(&state_dir)));
    let _ = writeln!(
        out,
        "{}",
        kv(
            &app.theme,
            "profiles",
            if profile_count == 0 {
                app.theme.dim(format!("{builtin_profile_count} built in"))
            } else {
                format!("{profile_count} on disk")
            }
        )
    );
    let _ = writeln!(out, "{}", kv(&app.theme, "cards", format!("{cards}")));
    let _ = writeln!(
        out,
        "{}",
        kv(
            &app.theme,
            "ledger",
            format!("{ledger_rows} rows on tab {tab}")
        )
    );
    let _ = writeln!(
        out,
        "{}",
        kv(
            &app.theme,
            "harnesses",
            format!("{found}/{} on PATH", harnesses.len())
        )
    );
    let _ = writeln!(out);
    let _ = writeln!(out, "{}", app.theme.section("quick start"));
    let _ = writeln!(out, "  {} onboard", app.theme.cyan("morpheus"));
    let _ = writeln!(out, "  {} init", app.theme.cyan("morpheus"));
    let _ = writeln!(out, "  {} status", app.theme.cyan("morpheus"));
    let _ = writeln!(
        out,
        "  {} run --role implementer --dry-run \"your prompt\"",
        app.theme.cyan("morpheus")
    );
    let _ = writeln!(out, "  {} pane", app.theme.cyan("morpheus"));
    let _ = writeln!(
        out,
        "\n  {}",
        app.theme.dim("run `morpheus --help` for every subcommand")
    );

    let value = json!({
        "status": "overview",
        "workspace": workspace,
        "state_dir": display_path(&state_dir),
        "profile": profile,
        "tab": tab,
        "initialized": initialized,
        "profiles": if profile_count == 0 { builtin_profile_count } else { profile_count },
        "profiles_on_disk": profile_count,
        "cards": cards,
        "ledger_rows": ledger_rows,
        "harnesses": harnesses_json(&harnesses),
    });
    app.emit(out.trim_end(), value);
    Ok(0)
}

// ---------------------------------------------------------------------------
// status
// ---------------------------------------------------------------------------

fn cmd_status(app: &App) -> Result<i32, CliError> {
    let engine = app.engine()?;
    let workspace = display_path(engine.workspace());
    let state_dir = display_path(engine.state_dir());
    let profile_name = engine.profile_name().unwrap_or("default").to_string();
    let rows = engine.ledger().rows()?;
    let chain = engine.ledger().verify_chain();
    // One unreadable card must not make the diagnostic command fail; report
    // the count of readable cards and how many files were skipped.
    let (cards, skipped_cards) = engine.memory().scan_cards()?;
    let latest_mark = engine.latest_mark_state()?;
    let harnesses = detect_harnesses();
    let workspace_trusted = morpheus_runtime::is_workspace_trusted(engine.workspace());

    let refusals = rows
        .iter()
        .filter(|row| row.kind == RowKind::DeliveryRefused)
        .count();
    let marks = rows
        .iter()
        .filter(|row| row.kind == RowKind::MarkRecorded)
        .count();
    let failures = rows
        .iter()
        .filter(|row| row.kind == RowKind::VerificationFailed)
        .count();

    let (chain_ok, chain_text, head) = match &chain {
        Ok(report) => (
            true,
            app.theme.green(format!("ok · {} rows", report.rows)),
            report.head_sha256.clone(),
        ),
        Err(err) => (
            false,
            app.theme.red(format!("BROKEN · {err}")),
            String::new(),
        ),
    };

    let mut out = String::new();
    let _ = writeln!(
        out,
        "{} {}",
        app.theme.bold(app.theme.teal("[MORPHEUS]")),
        app.theme.bold("status")
    );
    let _ = writeln!(out);
    let _ = writeln!(out, "{}", app.theme.section("workspace"));
    let _ = writeln!(out, "{}", kv(&app.theme, "path", &workspace));
    let _ = writeln!(out, "{}", kv(&app.theme, "state", &state_dir));
    let _ = writeln!(
        out,
        "{}",
        kv(
            &app.theme,
            "trusted",
            if workspace_trusted {
                app.theme.green("yes")
            } else {
                app.theme
                    .amber("no · run `morpheus trust` to load repo plugins/profiles")
            }
        )
    );
    let _ = writeln!(out, "{}", kv(&app.theme, "profile", &profile_name));
    let _ = writeln!(out, "{}", kv(&app.theme, "tab", engine.tab()));
    let _ = writeln!(out, "{}", kv(&app.theme, "host", engine.host()));
    let _ = writeln!(
        out,
        "{}",
        kv(
            &app.theme,
            "profiles",
            format!("{} loaded", engine.profiles().len())
        )
    );

    let _ = writeln!(out);
    let _ = writeln!(out, "{}", app.theme.section("harnesses"));
    let mut harness_rows = Vec::new();
    for harness in &harnesses {
        let state = if harness.builtin {
            Cell::toned("built-in", Tone::Verified)
        } else if harness.found {
            Cell::toned("found", Tone::Verified)
        } else {
            Cell::dim("missing")
        };
        let name = if harness.builtin {
            format!("{} (built-in)", harness.name)
        } else {
            harness.name.to_string()
        };
        harness_rows.push(vec![
            Cell::new(name),
            state,
            Cell::toned(
                theme::adapter_tier_label(harness.tier),
                harness_tier_tone(harness.tier),
            ),
            Cell::dim(if harness.builtin {
                "native loop"
            } else if harness.has_cli {
                "official cli"
            } else {
                "wire only"
            }),
            Cell::dim(
                harness
                    .path
                    .as_ref()
                    .map(|p| p.display().to_string())
                    .unwrap_or_else(|| {
                        if harness.builtin {
                            "in-process".to_string()
                        } else {
                            String::new()
                        }
                    }),
            ),
        ]);
    }
    let _ = writeln!(
        out,
        "{}",
        theme::render_table(
            &app.theme,
            &["NAME", "STATE", "ADAPTER", "TRANSPORT", "PATH"],
            &harness_rows
        )
    );

    let _ = writeln!(out);
    let _ = writeln!(out, "{}", app.theme.section("profiles"));
    let mut profile_rows = Vec::new();
    for profile in engine.profiles() {
        profile_rows.push(vec![
            Cell::toned(&profile.role, Tone::Chrome),
            Cell::new(&profile.harness),
            Cell::new(format!(
                "{} ({})",
                profile.model,
                theme::model_tier_label(profile.model_tier())
            )),
            Cell::dim(theme::adapter_tier_label(profile.adapter_tier())),
        ]);
    }
    let _ = writeln!(
        out,
        "{}",
        theme::render_table(
            &app.theme,
            &["ROLE", "HARNESS", "MODEL", "ADAPTER"],
            &profile_rows
        )
    );

    let _ = writeln!(out);
    let _ = writeln!(out, "{}", app.theme.section("ledger"));
    let _ = writeln!(
        out,
        "{}",
        kv(&app.theme, "file", display_path(engine.ledger().path()))
    );
    let _ = writeln!(out, "{}", kv(&app.theme, "rows", format!("{}", rows.len())));
    let _ = writeln!(out, "{}", kv(&app.theme, "chain", chain_text));
    if chain_ok {
        let _ = writeln!(
            out,
            "{}",
            kv(
                &app.theme,
                "head",
                app.theme
                    .dim(format!("sha256:{}", theme::short_hash(&head)))
            )
        );
    }
    let _ = writeln!(out, "{}", kv(&app.theme, "refusals", format!("{refusals}")));

    let _ = writeln!(out);
    let _ = writeln!(out, "{}", app.theme.section("memory & marks"));
    let _ = writeln!(
        out,
        "{}",
        kv(&app.theme, "cards", format!("{}", cards.len()))
    );
    if !skipped_cards.is_empty() {
        let _ = writeln!(
            out,
            "{}",
            kv(
                &app.theme,
                "unreadable",
                app.theme.amber(format!(
                    "{} card file(s) · {}",
                    skipped_cards.len(),
                    skipped_cards[0]
                ))
            )
        );
    }
    let _ = writeln!(
        out,
        "{}",
        kv(
            &app.theme,
            "latest mark",
            app.theme.tone(
                theme::mark_tone(latest_mark),
                theme::mark_label(latest_mark)
            )
        )
    );
    let _ = writeln!(out, "{}", kv(&app.theme, "marks", format!("{marks}")));
    let _ = writeln!(
        out,
        "{}",
        kv(&app.theme, "verification failed", format!("{failures}"))
    );

    let value = json!({
        "status": if chain_ok { "ok" } else { "broken" },
        "workspace": workspace,
        "state_dir": state_dir,
        "workspace_trusted": workspace_trusted,
        "profile": profile_name,
        "tab": engine.tab(),
        "host": engine.host(),
        "profiles": engine.profiles().iter().map(profile_json).collect::<Vec<_>>(),
        "harnesses": harnesses_json(&harnesses),
        "ledger": {
            "path": display_path(engine.ledger().path()),
            "rows": rows.len(),
            "chain_ok": chain_ok,
            "head_sha256": head,
            "refusals": refusals,
            "marks": marks,
            "verification_failed": failures,
        },
        "cards": cards.len(),
        "skipped_cards": skipped_cards.len(),
        "latest_mark": theme::mark_label(latest_mark),
    });
    app.emit(out.trim_end(), value);
    Ok(if chain_ok { 0 } else { 1 })
}

// ---------------------------------------------------------------------------
// profiles
// ---------------------------------------------------------------------------

fn cmd_profiles(app: &App, action: Option<ProfilesCmd>) -> Result<i32, CliError> {
    match action.unwrap_or(ProfilesCmd::List) {
        ProfilesCmd::List => profiles_list(app),
        ProfilesCmd::Show { role } => profiles_show(app, &role),
    }
}

// ---------------------------------------------------------------------------
// trust
// ---------------------------------------------------------------------------

fn cmd_trust(app: &App, path: Option<PathBuf>, revoke: bool, list: bool) -> Result<i32, CliError> {
    if list {
        let workspaces = morpheus_runtime::trusted_workspaces();
        let mut human = String::new();
        if workspaces.is_empty() {
            human.push_str("no trusted workspaces");
        } else {
            for workspace in &workspaces {
                human.push_str(&format!("{}\n", workspace.display()));
            }
        }
        let rows: Vec<Value> = workspaces
            .iter()
            .map(|workspace| json!(workspace.display().to_string()))
            .collect();
        app.emit(
            human.trim_end(),
            json!({"status": "ok", "trusted_workspaces": rows}),
        );
        return Ok(0);
    }

    let target = path.unwrap_or_else(|| app.dir.clone());
    if revoke {
        let removed = morpheus_runtime::untrust_workspace(&target)?;
        let human = if removed {
            format!(
                "untrusted {}\nrepo-scoped plugins, harnesses, and profiles are now ignored",
                target.display()
            )
        } else {
            format!("{} was not trusted", target.display())
        };
        app.emit(
            &human,
            json!({
                "status": "ok",
                "workspace": target.display().to_string(),
                "trusted": false,
                "changed": removed,
            }),
        );
        return Ok(0);
    }

    let config_path = morpheus_runtime::trust_workspace(&target)?;
    let human = format!(
        "trusted {}\nrepo-scoped plugins, harnesses, and profiles are now active\nconfig  {}",
        target.display(),
        config_path.display()
    );
    app.emit(
        &human,
        json!({
            "status": "ok",
            "workspace": target.display().to_string(),
            "trusted": true,
            "config": config_path.display().to_string(),
        }),
    );
    Ok(0)
}

// ---------------------------------------------------------------------------
// models
// ---------------------------------------------------------------------------

fn cmd_secrets(app: &App, action: SecretsCmd) -> Result<i32, CliError> {
    use std::io::Read;
    match action {
        SecretsCmd::List => {
            let store = morpheus_runtime::SecretStore::load()?;
            let names = store.names();
            let path = morpheus_runtime::secrets::path()
                .map(|path| path.display().to_string())
                .unwrap_or_else(|| "(no config dir)".into());
            let insecure = morpheus_runtime::secrets::insecure_permissions();
            let mut human = format!("[MORPHEUS] secrets\npath  {path}\nkeys  {}", names.len());
            if !names.is_empty() {
                human.push('\n');
                human.push_str(&names.join("\n"));
            }
            if insecure {
                human.push_str(
                    "\nwarning: file permissions are wider than 0600; rewrite any key to tighten them",
                );
            }
            app.emit(
                &human,
                json!({
                    "status": "ok",
                    "path": path,
                    "keys": names,
                    "insecure_permissions": insecure,
                }),
            );
            Ok(0)
        }
        SecretsCmd::Set { env } => {
            let mut raw = String::new();
            std::io::stdin().read_to_string(&mut raw)?;
            let value = raw.trim_end_matches(['\r', '\n']).to_string();
            let mut store = morpheus_runtime::SecretStore::load()?;
            store.set(&env, &value)?;
            let path = store.save()?;
            let human = format!(
                "[MORPHEUS] stored {env}\npath  {}\nThe value was read from stdin and is never printed.",
                path.display()
            );
            app.emit(
                &human,
                json!({"status": "ok", "env": env, "path": path.display().to_string()}),
            );
            Ok(0)
        }
        SecretsCmd::Remove { env } => {
            let mut store = morpheus_runtime::SecretStore::load()?;
            let removed = store.remove(&env);
            let path = store.save()?;
            let human = if removed {
                format!("[MORPHEUS] removed {env}\npath  {}", path.display())
            } else {
                format!("[MORPHEUS] no key named {env}\npath  {}", path.display())
            };
            app.emit(
                &human,
                json!({
                    "status": "ok",
                    "env": env,
                    "removed": removed,
                    "path": path.display().to_string(),
                }),
            );
            Ok(0)
        }
    }
}

fn cmd_models(app: &App, action: Option<ModelsCmd>) -> Result<i32, CliError> {
    match action.unwrap_or(ModelsCmd::List {
        harness: None,
        fresh: false,
    }) {
        ModelsCmd::List { harness, fresh } => models_list(app, harness.as_deref(), fresh),
        ModelsCmd::Add {
            provider,
            model,
            label,
            tier,
            base_url,
            api_key_env,
            workspace,
        } => models_add(
            app,
            &provider,
            &model,
            label.as_deref(),
            tier.as_deref(),
            base_url.as_deref(),
            api_key_env.as_deref(),
            workspace,
        ),
    }
}

fn harness_installed(name: &str) -> bool {
    if name == "morpheus" {
        return true;
    }
    let Some(spec) = adapter_for(name).ok() else {
        return false;
    };
    let Some(cli) = spec.cli.as_ref() else {
        return false;
    };
    std::env::var_os("PATH")
        .map(|paths| std::env::split_paths(&paths).any(|dir| dir.join(cli.program).is_file()))
        .unwrap_or(false)
}

fn models_list(app: &App, harness: Option<&str>, fresh: bool) -> Result<i32, CliError> {
    if fresh {
        morpheus_runtime::models::clear_live_model_cache();
    }
    let engine = app.engine()?;
    let names: Vec<String> = if let Some(harness) = harness {
        let spec = adapter_for(harness)?;
        if !harness_installed(spec.name) {
            return Err(CliError::Message(format!(
                "{} is not installed (no `{}` on PATH)",
                spec.name,
                spec.cli
                    .as_ref()
                    .map(|cli| cli.program)
                    .unwrap_or(spec.name)
            )));
        }
        vec![spec.name.to_string()]
    } else {
        all_harness_specs()
            .iter()
            .filter(|spec| harness_installed(spec.name))
            .map(|spec| spec.name.to_string())
            .collect()
    };

    let mut rows = Vec::new();
    let mut human = String::new();
    for name in names {
        let models = discover_models_for_harness_in(&name, Some(engine.workspace()));
        if models.is_empty() {
            continue;
        }
        if !human.is_empty() {
            human.push('\n');
        }
        human.push_str(&format!("{}\n", app.theme.bold(&name)));
        for model in &models {
            rows.push(json!({
                "harness": name,
                "id": model.id,
                "provider": model.provider,
                "tier": theme::model_tier_label(model.tier),
                "default": model.is_default,
                "available": model.available,
                "display_name": model.display_name,
                "note": model.note,
                "source": model.source,
                "base_url": model.base_url,
                "api_key_env": model.api_key_env,
            }));
            let marker = if model.is_default { "*" } else { " " };
            let status = if model.available {
                "ok".to_string()
            } else {
                model
                    .note
                    .clone()
                    .unwrap_or_else(|| "unavailable".to_string())
            };
            let label = model.display_name.as_deref().unwrap_or("");
            let source_marker = if model.source == "fallback" {
                "  [fallback]"
            } else {
                ""
            };
            let endpoint = model
                .base_url
                .as_deref()
                .map(|url| format!("  @{url}"))
                .unwrap_or_default();
            human.push_str(&format!(
                "  {marker} {:<34} {:<8} {:<28} {label}{source_marker}{endpoint}\n",
                model.id,
                theme::model_tier_label(model.tier),
                status
            ));
        }
    }

    if rows.is_empty() {
        human = "no models discovered for the installed harnesses".to_string();
    } else {
        human.push_str("\nadd a built-in model: morpheus models add <provider> <model>");
    }
    let value = json!({"status": "ok", "models": rows});
    app.emit(&human, value);
    Ok(0)
}

#[allow(clippy::too_many_arguments)]
fn models_add(
    app: &App,
    provider: &str,
    model: &str,
    label: Option<&str>,
    tier: Option<&str>,
    base_url: Option<&str>,
    api_key_env: Option<&str>,
    workspace: bool,
) -> Result<i32, CliError> {
    let provider = provider.trim().to_ascii_lowercase();
    let model = model.trim();
    let base_url = base_url.map(str::trim).filter(|url| !url.is_empty());
    let api_key_env = api_key_env.map(str::trim).filter(|env| !env.is_empty());
    if provider.is_empty() || model.is_empty() {
        return Err(CliError::Message(
            "provider and model must both be non-empty".into(),
        ));
    }
    // A custom provider is only routable with an explicit endpoint; this is
    // also what validates an arbitrary local server URL.
    ProviderConfig::resolve(&provider, base_url)?;
    let tier = match tier.map(str::trim) {
        None | Some("") => None,
        Some(label) => match label.to_ascii_lowercase().as_str() {
            "frontier" => Some("frontier"),
            "lower" => Some("lower"),
            other => {
                return Err(CliError::Message(format!(
                    "unknown tier {other:?}; use frontier or lower"
                )))
            }
        },
    };

    let engine = app.engine()?;
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let paths =
        morpheus_runtime::models::user_model_paths(Some(engine.workspace()), home.as_deref());
    let path = if workspace {
        paths.last()
    } else {
        paths.first()
    }
    .cloned()
    .ok_or_else(|| {
        CliError::Message("cannot resolve a models.toml path; set HOME or pass --workspace".into())
    })?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }

    let mut block = String::new();
    block.push_str("\n[[models]]\n");
    block.push_str(&format!("id = {model:?}\n"));
    block.push_str(&format!("provider = {provider:?}\n"));
    if let Some(label) = label.map(str::trim).filter(|label| !label.is_empty()) {
        block.push_str(&format!("label = {label:?}\n"));
    }
    if let Some(tier) = tier {
        block.push_str(&format!("tier = {tier:?}\n"));
    }
    if let Some(base_url) = base_url {
        block.push_str(&format!("base_url = {base_url:?}\n"));
    }
    if let Some(api_key_env) = api_key_env {
        block.push_str(&format!("api_key_env = {api_key_env:?}\n"));
    }
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)?
        .write_all(block.as_bytes())?;
    if workspace {
        // Explicit operator `models add --workspace` authors workspace config;
        // trust the workspace (matching `morpheus init`) so the added model is
        // discoverable immediately, while untrusted cloned repos remain gated.
        let _ = morpheus_runtime::trust_workspace(engine.workspace());
    }

    let (key_set, note) =
        morpheus_runtime::models::model_availability_with(&provider, base_url, api_key_env, true);
    let human = format!(
        "[MORPHEUS] added {provider}/{model}\npath  {}\n{}",
        path.display(),
        note.as_deref()
            .map(|note| format!("status {note}; the model is listed but not selectable until the provider is reachable"))
            .unwrap_or_else(|| "status ok; restart the TUI or run /reload to refresh the picker".into())
    );
    let value = json!({
        "status": "ok",
        "path": path.display().to_string(),
        "provider": provider,
        "model": model,
        "base_url": base_url,
        "api_key_env": api_key_env,
        "available": key_set,
        "note": note,
    });
    app.emit(&human, value);
    Ok(0)
}

fn profiles_list(app: &App) -> Result<i32, CliError> {
    let engine = app.engine()?;
    let mut rows = Vec::new();
    for profile in engine.profiles() {
        rows.push(vec![
            Cell::toned(&profile.role, Tone::Chrome),
            Cell::new(&profile.harness),
            Cell::toned(
                theme::adapter_tier_label(profile.adapter_tier()),
                harness_tier_tone(profile.adapter_tier()),
            ),
            Cell::new(&profile.model),
            Cell::toned(
                theme::model_tier_label(profile.model_tier()),
                model_tier_tone(profile.model_tier()),
            ),
            Cell::new(format!("{:?}", profile.policy.freehand).to_lowercase()),
            Cell::toned(
                if profile.barricade { "yes" } else { "no" },
                if profile.barricade {
                    Tone::Pending
                } else {
                    Tone::Dim
                },
            ),
        ]);
    }

    let mut out = String::new();
    let _ = writeln!(
        out,
        "{} {}",
        app.theme.bold(app.theme.teal("[MORPHEUS]")),
        app.theme.bold("profiles")
    );
    let _ = writeln!(out);
    let _ = writeln!(
        out,
        "{}",
        theme::render_table(
            &app.theme,
            &[
                "ROLE",
                "HARNESS",
                "ADAPTER",
                "MODEL",
                "TIER",
                "FREEHAND",
                "BARRICADE",
            ],
            &rows
        )
    );

    let value = json!({
        "status": "ok",
        "profiles": engine.profiles().iter().map(profile_json).collect::<Vec<_>>(),
    });
    app.emit(out.trim_end(), value);
    Ok(0)
}

fn profiles_show(app: &App, role: &str) -> Result<i32, CliError> {
    let engine = app.engine()?;
    let profile = engine.profile(role)?;
    let axes = profile.policy_axes()?;
    let grant = engine.grant_for_role(
        engine.operator_grant(),
        role,
        profile.model_tier(),
        workspace_mask(&profile.workspaces)?,
    )?;

    let mut out = String::new();
    let _ = writeln!(
        out,
        "{} {} {}",
        app.theme.bold(app.theme.teal("[MORPHEUS]")),
        app.theme.bold("profile"),
        app.theme.cyan(role)
    );
    let _ = writeln!(out);
    let _ = writeln!(out, "{}", app.theme.section("role"));
    let _ = writeln!(
        out,
        "{}",
        kv(
            &app.theme,
            "harness",
            format!(
                "{} ({})",
                profile.harness,
                theme::adapter_tier_label(profile.adapter_tier())
            )
        )
    );
    let _ = writeln!(out, "{}", kv(&app.theme, "provider", &profile.provider));
    let _ = writeln!(
        out,
        "{}",
        kv(
            &app.theme,
            "model",
            format!(
                "{} ({})",
                profile.model,
                theme::model_tier_label(profile.model_tier())
            )
        )
    );
    let _ = writeln!(
        out,
        "{}",
        kv(
            &app.theme,
            "barricade",
            if profile.barricade {
                app.theme.amber(format!(
                    "on · schema {}",
                    profile.artifact_schema.as_deref().unwrap_or("default")
                ))
            } else {
                app.theme.dim("off")
            }
        )
    );
    let _ = writeln!(out);
    let _ = writeln!(out, "{}", app.theme.section("policy axes"));
    let _ = writeln!(
        out,
        "{}",
        kv(
            &app.theme,
            "freehand",
            format!("{:?}", axes.freehand).to_lowercase()
        )
    );
    let _ = writeln!(
        out,
        "{}",
        kv(
            &app.theme,
            "toolsets",
            join_names(&toolset_names(axes.toolsets))
        )
    );
    let _ = writeln!(
        out,
        "{}",
        kv(
            &app.theme,
            "sections",
            join_names(&prompt_section_names(axes.prompt_sections))
        )
    );
    let _ = writeln!(
        out,
        "{}",
        kv(
            &app.theme,
            "receipts",
            format!("{:?}", axes.receipts).to_lowercase()
        )
    );
    let _ = writeln!(
        out,
        "{}",
        kv(&app.theme, "edg", format!("{:?}", axes.edg).to_lowercase())
    );
    let _ = writeln!(
        out,
        "{}",
        kv(
            &app.theme,
            "budget meter",
            format!("{:?}", axes.budget_meter).to_lowercase()
        )
    );

    let _ = writeln!(out);
    let _ = writeln!(out, "{}", app.theme.section("narrowed grant"));
    let _ = writeln!(
        out,
        "{}",
        kv(
            &app.theme,
            "toolsets",
            join_names(&toolset_names(grant.toolsets))
        )
    );
    let _ = writeln!(
        out,
        "{}",
        kv(
            &app.theme,
            "sections",
            join_names(&prompt_section_names(grant.prompt_sections))
        )
    );
    let _ = writeln!(
        out,
        "{}",
        kv(
            &app.theme,
            "workspaces",
            join_names(&workspace_names(grant.workspaces))
        )
    );
    let _ = writeln!(
        out,
        "{}",
        kv(
            &app.theme,
            "freehand",
            yes_no(&app.theme, grant.allow_freehand)
        )
    );
    let _ = writeln!(
        out,
        "{}",
        kv(
            &app.theme,
            "handles",
            yes_no(&app.theme, grant.allow_handle_receipts)
        )
    );
    let _ = writeln!(
        out,
        "{}",
        kv(&app.theme, "edg", yes_no(&app.theme, grant.allow_edg))
    );
    let _ = writeln!(
        out,
        "{}",
        kv(
            &app.theme,
            "budget meter",
            yes_no(&app.theme, grant.allow_budget_meter)
        )
    );
    let _ = writeln!(
        out,
        "{}",
        kv(&app.theme, "policy epoch", grant.policy_epoch)
    );

    let mut value = profile_json(profile);
    if let Some(object) = value.as_object_mut() {
        object.insert("policy_axes".into(), policy_json(&axes));
        object.insert("narrowed_grant".into(), grant_json(&grant));
    }
    app.emit(out.trim_end(), json!({"status": "ok", "profile": value}));
    Ok(0)
}

// ---------------------------------------------------------------------------
// run
// ---------------------------------------------------------------------------

/// A run request independent of the command-line spelling, shared with the pane.
pub struct RunSpec {
    pub role: String,
    pub harness: Option<String>,
    pub provider: Option<String>,
    pub base_url: Option<String>,
    pub api_key_env: Option<String>,
    pub model: Option<String>,
    pub tier: Option<ModelTier>,
    pub freehand: Option<FreehandMode>,
    pub receipts: Option<ReceiptsMode>,
    pub edg: Option<EdgMode>,
    pub budget_meter: Option<BudgetMeterMode>,
    pub max_output_tokens: Option<u64>,
    pub read_only: bool,
    /// Delegated-child posture: resolve the role profile's policy against the
    /// target adapter and record any axis it cannot enforce.
    pub relax_unenforced_axes: bool,
    pub dry_run: bool,
    pub prompt: String,
    /// A trusted handoff block prepended after project-command expansion. The
    /// pane sets this instead of concatenating it into `prompt`, so a leading
    /// `/name` is still recognised and expanded exactly once.
    pub prompt_prefix: Option<String>,
    /// Pane turns render quiet: assistant text plus one muted footer, with no
    /// repeated ribbon or `── output ──` banner.
    pub interactive: bool,
    /// Optional JSON Schema to transport natively when the bound harness
    /// supports structured-output CLI flags (`claude`, `codex`).
    pub output_schema: Option<Value>,
}

impl RunSpec {
    fn from_args(args: RunArgs) -> Self {
        Self {
            role: args.role,
            harness: args.harness,
            provider: args.provider,
            base_url: args.base_url,
            api_key_env: args.api_key_env,
            model: args.model,
            tier: args.tier.map(Into::into),
            freehand: args.freehand.map(Into::into),
            receipts: args.receipts.map(Into::into),
            edg: args.edg.map(Into::into),
            budget_meter: args.budget_meter.map(Into::into),
            max_output_tokens: args.max_output_tokens,
            read_only: args.read_only,
            relax_unenforced_axes: args.relax_unenforced_axes,
            dry_run: args.dry_run,
            prompt: args.prompt.join(" "),
            prompt_prefix: None,
            interactive: false,
            output_schema: None,
        }
    }
}

fn cmd_run(app: &App, args: RunArgs) -> Result<i32, CliError> {
    let engine = app.engine()?;
    if let Some(raw) = &args.session_lineage {
        if !args.dry_run && std::env::var("MORPHEUS_DISPATCH_DEPTH").as_deref() == Ok("1") {
            if let Ok(lineage) = serde_json::from_str::<morpheus_runtime::SessionLineageRecord>(raw)
            {
                lineage.record_child(&engine, &args.role)?;
            }
        }
    }
    execute_run(app, &engine, &RunSpec::from_args(args))
}

fn cmd_plan(app: &App, action: Option<PlanCmd>, parallel_writers: bool) -> Result<i32, CliError> {
    let engine = app.engine()?;
    match action.unwrap_or(PlanCmd::List) {
        PlanCmd::List => {
            let runs = PlanJournal::list(engine.state_dir())?;
            if app.json {
                let value = json!({
                    "status": "ok",
                    "runs": runs,
                });
                app.emit("", value);
            } else if runs.is_empty() {
                println!("no durable plan runs");
            } else {
                for run in runs {
                    println!(
                        "{}  {:<11} {}/{} steps  {} attempt(s)  {}",
                        run.id,
                        run.status.label(),
                        run.completed,
                        run.steps,
                        run.attempts,
                        run.goal.lines().next().unwrap_or("")
                    );
                }
            }
            Ok(0)
        }
        PlanCmd::Mutate { id, mutation } => cmd_mutate(app, &engine, &id, &mutation),
        PlanCmd::Show { id } => {
            let run = PlanJournal::read(engine.state_dir(), &id)?;
            if app.json {
                app.emit(
                    "",
                    json!({
                        "status": "ok",
                        "run": run,
                    }),
                );
            } else {
                println!("run       {}", run.id);
                println!("status    {}", run.status.label());
                println!("workspace {}", run.workspace);
                println!("goal      {}", run.plan.goal);
                for step in &run.steps {
                    println!(
                        "- {:<12} {:<12} {:<10} {} attempt(s)",
                        step.id,
                        step.role,
                        step.status,
                        step.attempts.len()
                    );
                    if let Some(reason) = run.graph.blockers.get(&step.id) {
                        println!("    blocked: {reason}");
                    }
                    if let Some(last) = step.attempts.last() {
                        println!(
                            "    last: {} · {} ms{}",
                            last.status,
                            last.duration_ms,
                            if last.is_error { " · error" } else { "" }
                        );
                    }
                }
                if let Some(outcome) = run.outcome.as_ref() {
                    println!("\n{}", render_results_block(&run.plan, outcome));
                }
            }
            Ok(0)
        }
        PlanCmd::Resume { id } => cmd_plan_resume(
            app,
            &engine,
            id.as_deref(),
            PlanRunOptions {
                isolated_worktrees: parallel_writers,
            },
        ),
    }
}

fn cmd_agents(app: &App, action: Option<AgentsCmd>) -> Result<i32, CliError> {
    use morpheus_runtime::{AgentMessageDraft, AgentStore, SteeringState};

    let (_, profile) = crate::tui::resolve_cli_profile_state_dir(&app.dir);
    let store = AgentStore::new(profile);
    match action.unwrap_or(AgentsCmd::List) {
        AgentsCmd::List => {
            let agents = store.list()?;
            if app.json {
                app.emit(
                    "",
                    json!({
                        "version": "morpheus-agents/v1",
                        "status": "ok",
                        "agents": agents,
                    }),
                );
            } else if agents.is_empty() {
                println!("no agents recorded");
            } else {
                for agent in agents {
                    println!(
                        "{}  {:<12} {:<12} {}  {}",
                        agent.id,
                        agent.role,
                        agent.status,
                        agent.harness,
                        agent.task_id.as_deref().unwrap_or_default()
                    );
                }
            }
        }
        AgentsCmd::Inspect { id } => {
            let agent = store.inspect(&id)?;
            if app.json {
                app.emit(
                    "",
                    json!({
                        "version": "morpheus-agent-inspect/v1",
                        "status": "ok",
                        "agent": agent,
                    }),
                );
            } else {
                println!("agent    {}", agent.id);
                println!("status   {}", agent.status);
                println!("role     {}", agent.role);
                println!("harness  {} / {}", agent.harness, agent.model);
                if let (Some(run), Some(step)) = (agent.run_id, agent.task_id) {
                    println!("step     {run}:{step}");
                }
                if let Some(state) = agent.steering {
                    println!("steering {state:?}");
                }
                if !agent.messages.is_empty() {
                    let unread = agent
                        .messages
                        .iter()
                        .filter(|m| m.delivered_at_unix_ms.is_none())
                        .count();
                    println!("messages {} ({unread} unread)", agent.messages.len());
                    for msg in &agent.messages {
                        let state = if msg.delivered_at_unix_ms.is_some() {
                            "delivered"
                        } else {
                            "unread"
                        };
                        let receipt = msg
                            .body_handle
                            .as_deref()
                            .map(|h| format!(" [receipt {h}]"))
                            .unwrap_or_default();
                        println!(
                            "  - {} {} from {} ({state}): {}{receipt}",
                            msg.id,
                            msg.kind.as_str(),
                            msg.from_agent,
                            msg.summary
                        );
                    }
                }
                if let Some(task) = agent.task {
                    println!("task     {task}");
                }
                if let Some(output) = agent.output {
                    println!("output   {output}");
                }
            }
        }
        AgentsCmd::Watch {
            id,
            jsonl,
            no_follow,
        } => {
            let mut out = std::io::stdout().lock();
            let result = store.watch(&id, !no_follow, |event| {
                if jsonl || app.json {
                    writeln!(out, "{}", serde_json::to_string(&event)?)?;
                } else {
                    writeln!(out, "{:>5}  {:?}", event.sequence, event.kind)?;
                }
                out.flush()?;
                Ok(())
            });
            if let Err(RuntimeError::Io(e)) = &result {
                if e.kind() == std::io::ErrorKind::BrokenPipe {
                    return Ok(0);
                }
            }
            result?;
        }
        AgentsCmd::Steer { id, instruction } => {
            let state = store.steer(&id, &instruction)?;
            let unsupported = state == SteeringState::Unsupported;
            let mode = if unsupported {
                "unsupported"
            } else {
                store.steer_mode(&id).unwrap_or("native_mid_turn")
            };
            let message = if unsupported {
                format!("live steering is unsupported for {id}; no instruction queued")
            } else if mode == "interrupt_resume" {
                format!(
                    "steer queued for {id} (mode: interrupt_resume; active turn will be interrupted and resumed)"
                )
            } else {
                format!("steer queued for {id} (mode: native_mid_turn)")
            };
            app.emit(
                message,
                json!({
                    "version": "morpheus-agent-steer/v1",
                    "status": if unsupported { "unsupported" } else { "ok" },
                    "agent_id": id,
                    "mode": mode,
                    "state": state,
                }),
            );
            return Ok(i32::from(unsupported));
        }
        AgentsCmd::Send {
            id,
            kind,
            summary,
            body,
            from,
            artifacts,
            reply_to,
        } => {
            let from_agent = from
                .or_else(|| {
                    std::env::var("MORPHEUS_AGENT_ID")
                        .ok()
                        .map(|value| value.trim().to_string())
                        .filter(|value| !value.is_empty())
                })
                .unwrap_or_else(|| "operator".to_string());
            let message = store.send_message(AgentMessageDraft {
                from_agent,
                to_agent: id,
                kind: kind.into(),
                summary,
                body,
                artifact_refs: artifacts,
                reply_to,
            })?;
            let human = match &message.body_handle {
                Some(handle) => format!(
                    "sent {} {} to {} (receipt {}, {} bytes)",
                    message.id,
                    message.kind.as_str(),
                    message.to_agent,
                    handle,
                    message.body_bytes
                ),
                None => format!(
                    "sent {} {} to {}",
                    message.id,
                    message.kind.as_str(),
                    message.to_agent
                ),
            };
            app.emit(
                human,
                json!({
                    "version": "morpheus-agent-message/v1",
                    "status": "ok",
                    "message": message,
                }),
            );
        }
        AgentsCmd::Messages { id, unread } => {
            let messages = store.messages(&id, unread)?;
            if app.json {
                app.emit(
                    "",
                    json!({
                        "version": "morpheus-agent-messages/v1",
                        "status": "ok",
                        "agent_id": id,
                        "unread_only": unread,
                        "messages": messages,
                    }),
                );
            } else if messages.is_empty() {
                println!(
                    "{}",
                    if unread {
                        "no unread messages"
                    } else {
                        "no messages recorded"
                    }
                );
            } else {
                for msg in messages {
                    let state = if msg.delivered_at_unix_ms.is_some() {
                        "delivered"
                    } else {
                        "unread"
                    };
                    let receipt = msg
                        .body_handle
                        .as_deref()
                        .map(|h| format!("  receipt={h}"))
                        .unwrap_or_default();
                    println!(
                        "{}  {:<23} {:<10} from={}  {}{receipt}",
                        msg.id,
                        msg.kind.as_str(),
                        state,
                        msg.from_agent,
                        msg.summary
                    );
                }
            }
        }
    }
    Ok(0)
}

fn cmd_runs(app: &App, action: Option<RunsCmd>, parallel_writers: bool) -> Result<i32, CliError> {
    let engine = app.engine()?;
    match action.unwrap_or(RunsCmd::List) {
        RunsCmd::List => {
            let runs = PlanJournal::list(engine.state_dir())?;
            if app.json {
                app.emit(
                    "",
                    json!({
                        "version": "morpheus-runs/v1",
                        "status": "ok",
                        "runs": runs,
                    }),
                );
            } else if runs.is_empty() {
                println!("no durable runs");
            } else {
                for run in runs {
                    println!(
                        "{}  {:<11} {}/{} steps  {} attempt(s)  {}",
                        run.id,
                        run.status.label(),
                        run.completed,
                        run.steps,
                        run.attempts,
                        run.goal.lines().next().unwrap_or("")
                    );
                }
            }
            Ok(0)
        }
        RunsCmd::Inspect { id } => {
            let run = PlanJournal::read(engine.state_dir(), &id)?;
            if app.json {
                app.emit(
                    "",
                    json!({
                        "version": "morpheus-run-inspect/v1",
                        "status": "ok",
                        "run": run,
                    }),
                );
            } else {
                println!("run       {}", run.id);
                println!("status    {}", run.status.label());
                println!("workspace {}", run.workspace);
                println!("goal      {}", run.plan.goal);
                for step in &run.steps {
                    println!(
                        "- {:<12} {:<12} {:<10} {} attempt(s)",
                        step.id,
                        step.role,
                        step.status,
                        step.attempts.len()
                    );
                }
            }
            Ok(0)
        }
        RunsCmd::Resume { id } => cmd_plan_resume(
            app,
            &engine,
            id.as_deref(),
            PlanRunOptions {
                isolated_worktrees: parallel_writers,
            },
        ),
    }
}

/// Resolve a task reference (`<run_id>:<step_id>` or `<step_id>` + optional `--run`)
/// against durable plan journals under `state_dir`.
fn resolve_task_journal(
    state_dir: &Path,
    raw_id: &str,
    explicit_run: Option<&str>,
) -> Result<(PlanJournal, String), CliError> {
    if let Some((run_id, step_id)) = raw_id.split_once(':') {
        let journal = PlanJournal::open(state_dir, run_id)?;
        let snap = journal.snapshot();
        if !snap.plan.steps.iter().any(|s| s.id == step_id) {
            return Err(CliError::Message(format!(
                "task {step_id:?} not found in run {run_id}"
            )));
        }
        return Ok((journal, step_id.to_string()));
    }
    if let Some(run_id) = explicit_run {
        let journal = PlanJournal::open(state_dir, run_id)?;
        let snap = journal.snapshot();
        if !snap.plan.steps.iter().any(|s| s.id == raw_id) {
            return Err(CliError::Message(format!(
                "task {raw_id:?} not found in run {run_id}"
            )));
        }
        return Ok((journal, raw_id.to_string()));
    }
    let runs = PlanJournal::list(state_dir)?;
    let mut matches = Vec::new();
    for summary in runs {
        if let Ok(journal) = PlanJournal::open(state_dir, &summary.id) {
            if journal
                .snapshot()
                .plan
                .steps
                .iter()
                .any(|step| step.id == raw_id)
            {
                matches.push(journal);
            }
        }
    }
    let mut iter = matches.into_iter();
    match (iter.next(), iter.len()) {
        (None, _) => Err(CliError::Message(format!(
            "task {raw_id:?} not found in any durable run"
        ))),
        (Some(journal), 0) => Ok((journal, raw_id.to_string())),
        (Some(_), rest) => Err(CliError::Message(format!(
            "task {raw_id:?} matches {} runs; qualify as <run_id>:{raw_id} or pass --run <run_id>",
            rest + 1
        ))),
    }
}

fn cmd_mutate(app: &App, engine: &MorpheusEngine, id: &str, input: &str) -> Result<i32, CliError> {
    let mutation = if input == "-" {
        serde_json::from_reader(std::io::stdin().lock())?
    } else {
        serde_json::from_str(input)?
    };
    let journal = PlanJournal::open(engine.state_dir(), id)?;
    if journal.snapshot().workspace != morpheus_runtime::normalize_workspace(engine.workspace()) {
        return Err(CliError::Message(format!(
            "open the workspace for run {id} to change it"
        )));
    }
    journal.apply_mutation(mutation)?;
    let run = journal.snapshot();
    let revision = run.graph.mutations.len();
    if app.json {
        app.emit(
            "",
            json!({
                "version": "morpheus-graph-mutation/v1",
                "status": "ok",
                "run_id": run.id,
                "revision": revision,
                "plan": run.plan,
                "blockers": run.graph.blockers,
            }),
        );
    } else {
        println!(
            "run {id} · graph revision {revision} · {} steps · {} blocked",
            run.plan.steps.len(),
            run.graph.blockers.len()
        );
    }
    Ok(0)
}

fn cmd_tasks(app: &App, action: Option<TasksCmd>) -> Result<i32, CliError> {
    let engine = app.engine()?;
    match action.unwrap_or(TasksCmd::List { run: None }) {
        TasksCmd::Mutate { run, mutation } => cmd_mutate(app, &engine, &run, &mutation),
        TasksCmd::List { run } => {
            let journals: Vec<PlanJournal> = if let Some(ref run_id) = run {
                vec![PlanJournal::open(engine.state_dir(), run_id)?]
            } else {
                PlanJournal::list(engine.state_dir())?
                    .into_iter()
                    .filter_map(|summary| PlanJournal::open(engine.state_dir(), &summary.id).ok())
                    .collect()
            };
            let mut tasks = Vec::new();
            for journal in journals {
                let snap = journal.snapshot();
                for step in &snap.plan.steps {
                    let run_step = snap.step(&step.id);
                    let status = run_step
                        .map(|s| s.status.as_str())
                        .unwrap_or("pending")
                        .to_string();
                    let attempts = run_step.map(|s| s.attempts.len()).unwrap_or(0);
                    let last = run_step.and_then(|s| s.attempts.last());
                    tasks.push(json!({
                        "id": format!("{}:{}", snap.id, step.id),
                        "run_id": snap.id,
                        "step_id": step.id,
                        "role": step.role,
                        "status": status,
                        "blocker": snap.graph.blockers.get(&step.id),
                        "read_only": step.read_only,
                        "depends_on": step.depends_on,
                        "attempts": attempts,
                        "last_duration_ms": last.map(|a| a.duration_ms),
                        "last_is_error": last.map(|a| a.is_error),
                    }));
                }
            }
            if app.json {
                app.emit(
                    "",
                    json!({
                        "version": "morpheus-tasks/v1",
                        "status": "ok",
                        "tasks": tasks,
                    }),
                );
            } else if tasks.is_empty() {
                println!("no tasks recorded");
            } else {
                for task in &tasks {
                    println!(
                        "{}  {:<12} {:<10} {} attempt(s)",
                        task["id"].as_str().unwrap_or(""),
                        task["role"].as_str().unwrap_or(""),
                        task["status"].as_str().unwrap_or(""),
                        task["attempts"].as_u64().unwrap_or(0),
                    );
                }
            }
            Ok(0)
        }
        TasksCmd::Inspect { id, run } => {
            let (journal, step_id) = resolve_task_journal(engine.state_dir(), &id, run.as_deref())?;
            let snap = journal.snapshot();
            let def = snap
                .plan
                .steps
                .iter()
                .find(|s| s.id == step_id)
                .ok_or_else(|| {
                    CliError::Message(format!("step {step_id:?} not found in run {}", snap.id))
                })?;
            let state = snap.step(&step_id).cloned();
            let completed = snap.completed_outcome(&step_id);
            if app.json {
                app.emit(
                    "",
                    json!({
                        "version": "morpheus-task-inspect/v1",
                        "status": "ok",
                        "id": format!("{}:{}", snap.id, step_id),
                        "run_id": snap.id,
                        "run_status": snap.status.label(),
                        "step": def,
                        "state": state,
                        "blocker": snap.graph.blockers.get(&step_id),
                        "completed_outcome": completed,
                    }),
                );
            } else {
                println!("task   {}:{}", snap.id, step_id);
                println!("role   {}", def.role);
                println!(
                    "status {}",
                    state
                        .as_ref()
                        .map(|s| s.status.as_str())
                        .unwrap_or("pending")
                );
                if let Some(reason) = snap.graph.blockers.get(&step_id) {
                    println!("blocker {reason}");
                }
                if !def.depends_on.is_empty() {
                    println!("deps   {}", def.depends_on.join(", "));
                }
                println!("prompt {}", def.task);
                if let Some(ref st) = state {
                    println!("attempts {}", st.attempts.len());
                }
            }
            Ok(0)
        }
        TasksCmd::Retry { id, run } => {
            let (journal, step_id) = resolve_task_journal(engine.state_dir(), &id, run.as_deref())?;
            let run_id = journal.run_id();
            let _reset = journal.reset_step_for_retry(&step_id)?;
            cmd_plan_resume(app, &engine, Some(&run_id), PlanRunOptions::default())
        }
    }
}

fn cmd_artifacts(app: &App, action: Option<ArtifactsCmd>) -> Result<i32, CliError> {
    let engine = app.engine()?;
    match action.unwrap_or(ArtifactsCmd::List { kind: None }) {
        ArtifactsCmd::List { kind } => {
            let kind_filter = kind.as_deref().map(str::to_ascii_lowercase);
            let want = |k: &str| kind_filter.as_deref().is_none_or(|f| f == k);
            let mut items: Vec<Value> = Vec::new();

            if want("handle") {
                let dir = engine.memory().handles_dir();
                if dir.is_dir() {
                    let mut blobs = Vec::new();
                    for entry in std::fs::read_dir(&dir)? {
                        let path = entry?.path();
                        if path.extension().and_then(|e| e.to_str()) != Some("blob") {
                            continue;
                        }
                        if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
                            let bytes = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
                            blobs.push((format!("sha256:{stem}"), bytes, path));
                        }
                    }
                    blobs.sort_by(|a, b| a.0.cmp(&b.0));
                    for (handle, bytes, path) in blobs {
                        items.push(json!({
                            "id": handle,
                            "kind": "handle",
                            "bytes": bytes,
                            "preview": preview_blob(&path),
                        }));
                    }
                }
            }

            if want("mark") {
                if let Ok(rows) = engine.ledger().rows() {
                    for row in rows {
                        if let Some(mark) = row.mark {
                            items.push(json!({
                                "id": row.row_sha256,
                                "kind": "mark",
                                "task_id": mark.task_id,
                                "artifact_ref": mark.artifact_ref,
                                "artifact_sha256": mark.artifact_sha256,
                                "verifier": mark.verifier,
                                "mark_state": mark.mark_state,
                                "claim": mark.claim,
                            }));
                        }
                    }
                }
            }

            if want("step_output") {
                if let Ok(runs) = PlanJournal::list(engine.state_dir()) {
                    for summary in runs {
                        if let Ok(journal) = PlanJournal::open(engine.state_dir(), &summary.id) {
                            let snap = journal.snapshot();
                            for done in &snap.completed_steps {
                                items.push(json!({
                                    "id": format!("{}:{}", snap.id, done.id),
                                    "kind": "step_output",
                                    "run_id": snap.id,
                                    "step_id": done.id,
                                    "role": done.role,
                                    "status": done.status,
                                    "bytes": done.output.len(),
                                }));
                            }
                        }
                    }
                }
            }

            if app.json {
                app.emit(
                    "",
                    json!({
                        "version": "morpheus-artifacts/v1",
                        "status": "ok",
                        "artifacts": items,
                    }),
                );
            } else if items.is_empty() {
                println!("no artifacts stored");
            } else {
                for item in &items {
                    println!(
                        "{:<12}  {}",
                        item["kind"].as_str().unwrap_or(""),
                        item["id"].as_str().unwrap_or("")
                    );
                }
            }
            Ok(0)
        }
        ArtifactsCmd::Inspect { id } => {
            // 1. Receipt handle (`sha256:...`).
            if id.starts_with("sha256:") {
                if let Ok(bytes) = engine.memory().read_handle(&id) {
                    let content = String::from_utf8_lossy(&bytes).into_owned();
                    if app.json {
                        app.emit(
                            "",
                            json!({
                                "version": "morpheus-artifact-inspect/v1",
                                "status": "ok",
                                "id": id,
                                "kind": "handle",
                                "bytes": bytes.len(),
                                "content": content,
                            }),
                        );
                    } else {
                        print!("{content}");
                    }
                    return Ok(0);
                }
            }
            // 2. Plan step output (`<run_id>:<step_id>`).
            if let Some((run_id, step_id)) = id.split_once(':') {
                if let Ok(journal) = PlanJournal::open(engine.state_dir(), run_id) {
                    let snap = journal.snapshot();
                    if let Some(done) = snap.completed_outcome(step_id) {
                        if app.json {
                            app.emit(
                                "",
                                json!({
                                    "version": "morpheus-artifact-inspect/v1",
                                    "status": "ok",
                                    "id": id,
                                    "kind": "step_output",
                                    "run_id": run_id,
                                    "step_id": step_id,
                                    "role": done.role,
                                    "step_status": done.status,
                                    "bytes": done.output.len(),
                                    "content": done.output,
                                }),
                            );
                        } else {
                            println!("{}", done.output);
                        }
                        return Ok(0);
                    }
                }
            }
            // 3. Verified Mark by ledger row hash, artifact hash, or task id.
            if let Ok(rows) = engine.ledger().rows() {
                if let Some((row_sha256, mark)) = rows.into_iter().find_map(|r| {
                    let row_sha256 = r.row_sha256;
                    let mark = r.mark?;
                    if row_sha256 == id || mark.artifact_sha256 == id || mark.task_id == id {
                        Some((row_sha256, mark))
                    } else {
                        None
                    }
                }) {
                    if app.json {
                        app.emit(
                            "",
                            json!({
                                "version": "morpheus-artifact-inspect/v1",
                                "status": "ok",
                                "id": row_sha256,
                                "kind": "mark",
                                "task_id": mark.task_id,
                                "artifact_ref": mark.artifact_ref,
                                "artifact_sha256": mark.artifact_sha256,
                                "verifier": mark.verifier,
                                "mark_state": mark.mark_state,
                                "claim": mark.claim,
                            }),
                        );
                    } else {
                        println!("mark     {row_sha256}");
                        println!("task     {}", mark.task_id);
                        println!("artifact {} ({})", mark.artifact_ref, mark.artifact_sha256);
                        println!("verifier {}", mark.verifier);
                        println!("claim    {}", mark.claim);
                    }
                    return Ok(0);
                }
            }
            Err(CliError::Message(format!("artifact {id:?} not found")))
        }
    }
}

fn cmd_plan_resume(
    app: &App,
    engine: &MorpheusEngine,
    id: Option<&str>,
    options: PlanRunOptions,
) -> Result<i32, CliError> {
    let id = match id.map(str::trim).filter(|id| !id.is_empty()) {
        Some(id) => id.to_string(),
        None => {
            PlanJournal::latest_resumable(engine.state_dir(), engine.workspace())
                .ok_or_else(|| {
                    CliError::Message("no resumable plan run for this workspace".into())
                })?
                .id
        }
    };
    let journal = PlanJournal::load(engine.state_dir(), &id)?;
    let run = journal.snapshot();
    if run.status == PlanRunStatus::Completed {
        if app.json {
            app.emit(
                "",
                json!({"status": "ok", "run": id, "already_complete": true}),
            );
        } else {
            println!("plan run {id} is already complete");
        }
        return Ok(0);
    }
    if run.workspace != morpheus_runtime::plan_run::normalize_workspace(engine.workspace()) {
        return Err(CliError::Message(format!(
            "run {id} belongs to {}; open that workspace to resume it",
            run.workspace
        )));
    }
    let config = run.roster.to_dispatch();
    let sandbox_mode = crate::cli::effective_sandbox_mode().strictest(run.roster.sandbox_mode);
    validate_plan(&run.plan, |role| config.target(role).is_some()).map_err(CliError::Message)?;
    let mut runner = SubprocessPlanRunner {
        workspace: engine.workspace().to_path_buf(),
        config,
        progress: None,
        cancel: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        dispatched: std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        total_steps: run.plan.steps.len(),
        state_dir: Some(engine.state_dir().to_path_buf()),
        journal: None,
        worktree_wave: std::sync::Arc::new(std::sync::Mutex::new(None)),
        sandbox_mode,
    };
    runner.attach_journal(journal)?;
    let outcome = execute_plan_with_options(
        &run.plan,
        &mut runner,
        DEFAULT_PLAN_STEP_TIMEOUT_MS,
        &options,
    );
    let cancelled = runner.is_cancelled();
    runner.finish_run(&outcome, cancelled)?;
    let status = plan_status(&outcome);
    if app.json {
        app.emit(
            "",
            json!({
                "status": status,
                "run": id,
                "outcome": outcome,
                "result": render_results_block(&run.plan, &outcome),
            }),
        );
    } else {
        println!("run {} · status={status}", id);
        println!("{}", render_results_block(&run.plan, &outcome));
    }
    Ok(plan_exit_code(status))
}

fn cmd_review(app: &App, args: ReviewArgs) -> Result<i32, CliError> {
    let raw_target = args.target.join(" ");
    let target = morpheus_runtime::ReviewTarget::parse(&raw_target)?;
    let bundle = morpheus_runtime::collect_review_diff(
        &app.dir,
        &target,
        morpheus_runtime::DEFAULT_REVIEW_MAX_BYTES,
    )?;
    let groups = morpheus_runtime::suggest_atomic_commit_groups(&bundle.files);

    if bundle.is_empty() {
        let safe_label = morpheus_runtime::advisor::sanitize_single_line(&bundle.target_label, 256);
        app.emit(
            format!("review ({safe_label}) · working tree clean (no diff)"),
            json!({
                "status": "clean",
                "target": bundle.target_label,
                "files": bundle.files,
                "groups": groups,
            }),
        );
        return Ok(0);
    }

    if args.dry_run || args.groups {
        let human = render_review_preview_human(&bundle, &groups);
        app.emit(
            human,
            json!({
                "status": "preview",
                "target": bundle.target_label,
                "files": bundle.files,
                "stat": bundle.stat,
                "truncated": bundle.truncated,
                "diff_bytes": bundle.diff.len(),
                "groups": groups,
                "prompt": morpheus_runtime::build_review_prompt(&bundle),
            }),
        );
        return Ok(0);
    }

    let prompt = morpheus_runtime::build_review_prompt(&bundle);
    let run_args = RunArgs {
        role: "reviewer".into(),
        harness: args.harness,
        provider: None,
        base_url: None,
        api_key_env: None,
        model: args.model,
        tier: None,
        freehand: None,
        receipts: None,
        edg: None,
        budget_meter: None,
        max_output_tokens: None,
        read_only: true,
        relax_unenforced_axes: false,
        session_lineage: None,
        dry_run: false,
        prompt: vec![prompt],
    };
    let engine = app.engine()?;
    let mut spec = RunSpec::from_args(run_args);
    spec.output_schema = Some(morpheus_runtime::ranked_reviewer_verdict_schema());
    execute_run(app, &engine, &spec)
}

fn render_review_preview_human(
    bundle: &morpheus_runtime::ReviewBundle,
    groups: &[morpheus_runtime::AtomicCommitGroup],
) -> String {
    let safe_label = morpheus_runtime::advisor::sanitize_single_line(&bundle.target_label, 256);
    let mut human = format!(
        "review ({}) · {} file(s){}\n",
        safe_label,
        bundle.files.len(),
        if bundle.truncated {
            " (diff truncated)"
        } else {
            ""
        }
    );
    if !bundle.stat.is_empty() {
        let safe_stat = morpheus_runtime::sanitize_multiline_display(&bundle.stat, 16 * 1024);
        if !safe_stat.is_empty() {
            human.push_str(&format!("\n{safe_stat}\n"));
        }
    }
    if !groups.is_empty() {
        human.push_str("\nAtomic commit groups:\n");
        for g in groups {
            let safe_prefix =
                morpheus_runtime::advisor::sanitize_single_line(&g.suggested_prefix, 64);
            let safe_name = morpheus_runtime::advisor::sanitize_single_line(&g.name, 128);
            human.push_str(&format!(
                "  {}. {} {} ({} file(s))\n",
                g.order,
                safe_prefix,
                safe_name,
                g.files.len()
            ));
            for f in &g.files {
                let safe_file = morpheus_runtime::advisor::sanitize_single_line(f, 512);
                human.push_str(&format!("     - {safe_file}\n"));
            }
        }
    }
    human
}

fn format_ranked_review_verdict(raw: &str) -> Option<(String, Value)> {
    let outcome =
        morpheus_runtime::barricade::evaluate_artifact(raw, Some("reviewer_verdict"), true).ok()?;
    let value = outcome.value?;
    let mut verdict: morpheus_runtime::ReviewerVerdict = serde_json::from_value(value).ok()?;
    morpheus_runtime::sort_findings_ranked(&mut verdict.findings);
    let report = morpheus_runtime::render_ranked_review_report(&verdict);
    let sorted_json = serde_json::to_value(&verdict).ok()?;
    Some((report, sorted_json))
}

/// Expand a leading `/name args` through the project command catalog.
///
/// A prompt whose first token is not a discovered command is left untouched:
/// `/unknown` stays an ordinary prompt, matching how external harnesses treat
/// unrecognised slash text. Expansion errors are surfaced rather than silently
/// downgraded to the raw template.
fn expand_prompt_from_commands(
    app: &App,
    cmds: &[morpheus_runtime::CustomCommand],
    prompt: &str,
) -> Result<Option<String>, CliError> {
    let Some(rest) = prompt.strip_prefix('/') else {
        return Ok(None);
    };
    let rest = rest.trim_start();
    if rest.is_empty() {
        return Ok(None);
    }
    let (name, args) = match rest.split_once(char::is_whitespace) {
        Some((name, args)) => (name, args.trim_start()),
        None => (rest, ""),
    };
    let Some(command) = morpheus_runtime::custom_commands::find(cmds, name) else {
        return Ok(None);
    };
    morpheus_runtime::custom_commands::expand(command, args, &app.dir)
        .map(Some)
        .map_err(|error| CliError::Message(format!("/{name}: {error}")))
}

/// Return the slash-command body (without the leading `/`) only when the first
/// whitespace-delimited token is a plausible command name rather than an
/// absolute filesystem path (such as `/home/user/file.zip`, `/Users/...`,
/// `/tmp/...`, `/var/...`, `/etc/...`, or any token containing a second `/`).
pub(crate) fn strip_slash_command(input: &str) -> Option<&str> {
    let rest = input.strip_prefix('/')?;
    if rest.is_empty() || rest.starts_with(char::is_whitespace) {
        return None;
    }
    let first_token = rest.split_whitespace().next()?;
    if first_token.contains('/') || first_token.contains('\\') || first_token.starts_with('.') {
        return None;
    }
    if matches!(
        first_token,
        "home"
            | "Users"
            | "tmp"
            | "var"
            | "etc"
            | "usr"
            | "opt"
            | "bin"
            | "sbin"
            | "lib"
            | "dev"
            | "proc"
            | "sys"
            | "root"
            | "mnt"
            | "srv"
            | "run"
            | "boot"
    ) {
        return None;
    }
    if first_token != "?"
        && !first_token
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | ':'))
    {
        return None;
    }
    Some(rest)
}

/// Expand a leading project command first, then prepend any handoff prefix.
///
/// Ordering matters: `resumed_context` used to be prepended before
/// `execute_run`, which hid a leading `/name` from the expander. Expansion must
/// see the raw prompt, and the prefix must not be scanned for placeholders.
pub(crate) fn prepare_run_prompt(
    app: &App,
    prompt: &str,
    prompt_prefix: Option<&str>,
) -> Result<String, CliError> {
    // Do not touch the filesystem for an ordinary prompt or filesystem path.
    if strip_slash_command(prompt).is_none() {
        return Ok(with_prompt_prefix(prompt.to_string(), prompt_prefix));
    }
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let cmds = morpheus_runtime::custom_commands::discover(
        &app.dir,
        home.as_deref(),
        morpheus_runtime::is_workspace_trusted(&app.dir),
    );
    prepare_prompt_from_commands(app, &cmds, prompt, prompt_prefix)
}

/// Pure ordering core shared with tests: expand first, prepend second.
pub(crate) fn prepare_prompt_from_commands(
    app: &App,
    cmds: &[morpheus_runtime::CustomCommand],
    prompt: &str,
    prompt_prefix: Option<&str>,
) -> Result<String, CliError> {
    let expanded = match expand_prompt_from_commands(app, cmds, prompt)? {
        Some(expanded) => expanded,
        None => prompt.to_string(),
    };
    Ok(with_prompt_prefix(expanded, prompt_prefix))
}

fn with_prompt_prefix(prompt: String, prompt_prefix: Option<&str>) -> String {
    match prompt_prefix {
        Some(prefix) => format!("{prefix}{prompt}"),
        None => prompt,
    }
}

/// Narrow the role grant, evaluate the sight gate, then preview or dispatch.
pub fn execute_run(app: &App, engine: &MorpheusEngine, spec: &RunSpec) -> Result<i32, CliError> {
    let prompt = prepare_run_prompt(app, &spec.prompt, spec.prompt_prefix.as_deref())?;
    let expanded_spec = (prompt != spec.prompt).then(|| RunSpec {
        role: spec.role.clone(),
        harness: spec.harness.clone(),
        provider: spec.provider.clone(),
        base_url: spec.base_url.clone(),
        api_key_env: spec.api_key_env.clone(),
        model: spec.model.clone(),
        tier: spec.tier,
        freehand: spec.freehand,
        receipts: spec.receipts,
        edg: spec.edg,
        budget_meter: spec.budget_meter,
        max_output_tokens: spec.max_output_tokens,
        read_only: spec.read_only,
        relax_unenforced_axes: spec.relax_unenforced_axes,
        dry_run: spec.dry_run,
        prompt,
        prompt_prefix: None,
        interactive: spec.interactive,
        output_schema: spec.output_schema.clone(),
    });
    let spec = expanded_spec.as_ref().unwrap_or(spec);

    let mut profile = engine.profile(&spec.role)?.clone();
    if spec.read_only {
        profile = profile.read_only();
    }
    let profile_harness = profile.harness.clone();
    let mut ctx = engine.context_for_role(new_request_id(), &spec.role)?;

    if let Some(harness) = &spec.harness {
        let resolved = adapter_for(harness)?;
        // Aliases resolve to the canonical name, which is what the ledger sees.
        ctx.harness = resolved.name.to_string();
    }
    let harness = adapter_for(&ctx.harness)?;
    let builtin_harness = matches!(ctx.harness.as_str(), "morpheus" | "builtin");
    // `--read-only` is enforced differently by target. The built-in loop already
    // narrows the grant and removes write/shell toolsets. A supported external
    // harness instead runs under its own native read-only mode
    // (`claude --permission-mode plan`, `codex --sandbox read-only`,
    // `opencode --agent plan`, `reasonix --permission-mode read-only`): the flag
    // is not a prompt hint, so never accept it for a harness that has no such
    // mode. Refuse before any policy resolution so an explicit axis override
    // cannot make an unenforceable posture look acceptable.
    if spec.read_only && !builtin_harness && !supports_native_read_only(&ctx.harness) {
        return Err(CliError::Message(format!(
            "--read-only cannot be enforced on harness {}: it has no native read-only mode; use morpheus, claude, codex, opencode or reasonix, or drop --read-only",
            ctx.harness
        )));
    }
    // An explicit `--harness` chooses a different agent; the profile's model
    // belongs to the profile's harness and may not exist there at all (for
    // example a Reasonix model id handed to Claude). Unless the operator named
    // a model, resolve the target harness's own default instead of forwarding
    // a foreign id. Reasonix publishes an authoritative live catalog and
    // validates it in `session/new`, so ask it rather than reading a config
    // whose unknown entries it silently drops; a configured id it does not
    // list is corrected even without a `--harness` override.
    if spec.model.is_none() && !builtin_harness {
        let overridden = spec.harness.is_some() && ctx.harness != profile_harness;
        let authoritative = ctx.harness == "reasonix";
        let home = std::env::var_os("HOME").map(PathBuf::from);
        // Resolve from local configs/cache first so one-shot cold starts
        // never spawn slow external live-discovery subprocesses when a
        // config or cache already resolves the harness.
        let offline_models = morpheus_runtime::models::discover_models_with(
            &ctx.harness,
            Some(engine.workspace()),
            home.as_deref(),
            false,
        );
        let has_offline_config = offline_models
            .iter()
            .any(|model| model.source != "fallback");
        if overridden || authoritative || has_offline_config {
            let models = if authoritative && !has_offline_config {
                morpheus_runtime::models::discover_reasonix_bounded(
                    Some(engine.workspace()),
                    home.as_deref(),
                    std::time::Duration::from_secs(2),
                )
            } else {
                offline_models
            };
            let unnamed_model = overridden || !models.iter().any(|model| model.id == ctx.model);
            if unnamed_model {
                if let Some(picked) = morpheus_runtime::models::pick_default_model(&models) {
                    ctx.model = picked.id;
                    ctx.tier = picked.tier;
                }
            }
        }
    }
    if spec.read_only {
        // The grant below is the enforced boundary; this keeps the shaped
        // policy honest too (no terminal, dispatch, mcp, or freehand collapse).
        // It must happen before the relaxation below so a harness that cannot
        // enforce `toolsets` (codex, opencode) still resolves that axis
        // cleanly instead of carrying an unenforceable mask into the sight gate.
        ctx.policy.toolsets = profile.policy_axes()?.toolsets;
        ctx.policy.freehand = FreehandMode::Off;
    }
    // A delegated child, the plan protocol's own planner turn, and a read-only
    // run carry a Morpheus-generated policy. Resolve it against the adapter
    // that will run it before an explicit operator override is applied: an axis
    // the adapter cannot enforce must not make every plan step fail, but the
    // relaxation is recorded on the shaped row and surfaced to the operator.
    // A direct operator run of any other role still refuses (explicit
    // overrides below are gated exactly as before).
    let plan_planner = spec.role == "orchestrator" && !builtin_harness && harness.cli.is_some();
    let free_role = spec.role == "free";
    if (spec.relax_unenforced_axes || plan_planner || spec.read_only || free_role)
        && !builtin_harness
    {
        let resolved = resolve_unenforced_axes(harness.capabilities, ctx.policy);
        ctx.policy = resolved.policy;
        if resolved.is_relaxed() {
            ctx.relaxed_axes = resolved.relaxed;
        }
    }
    if let Some(provider) = &spec.provider {
        ctx.provider = provider.clone();
    }
    if let Some(model) = &spec.model {
        ctx.model = model.clone();
    }
    if let Some(tier) = spec.tier {
        ctx.tier = tier;
    }
    // Explicit operator flags win over the profile defaults resolved above. If
    // one names an axis the adapter cannot enforce, the verified sight gate
    // refuses it.
    if let Some(freehand) = spec.freehand {
        ctx.policy.freehand = freehand;
        ctx.relaxed_axes.retain(|axis| axis != "freehand");
    }
    if let Some(receipts) = spec.receipts {
        ctx.policy.receipts = receipts;
        ctx.relaxed_axes.retain(|axis| axis != "receipts");
    }
    if let Some(edg) = spec.edg {
        ctx.policy.edg = edg;
        ctx.relaxed_axes.retain(|axis| axis != "edg");
    }
    if let Some(budget_meter) = spec.budget_meter {
        ctx.policy.budget_meter = budget_meter;
        ctx.relaxed_axes.retain(|axis| axis != "budget_meter");
    }
    if spec.read_only && builtin_harness {
        // The built-in loop enforces `--read-only` through its grant; never let
        // an explicit `--freehand on` widen that boundary. External harnesses
        // do not get this pass: an explicit freehand request either reaches
        // their native mode (`reasonix`, `pi`) or the sight gate refuses it.
        ctx.policy.freehand = FreehandMode::Off;
        ctx.relaxed_axes.retain(|axis| axis != "freehand");
    }
    // The CLI owns the receipt store and can bind a handle for any payload the
    // adapter elides; that is what makes handle-mode receipts attributable.
    ctx.receipt_handle_bound = ctx.policy.receipts == ReceiptsMode::Handle;
    ctx.input_prefix_tokens = estimate_tokens(&spec.prompt);
    ctx.permission = app.permission.unwrap_or_default();

    // The read-only posture's axes were resolved above, before explicit
    // overrides. Select the harness's native mode and force the strict
    // permission posture so a global `--permission allow` cannot widen it.
    if spec.read_only && !builtin_harness {
        ctx.read_only_planner = true;
        ctx.permission = PermissionPosture::Reject;
    }

    let grant = DefaultGrantPolicy::narrow_grant(
        engine.operator_grant(),
        profile.declaration_grant(engine.policy_epoch())?,
        ctx.tier,
        workspace_mask(&profile.workspaces)?,
    );
    // `dispatch` is a Morpheus-internal tool (it runs a child `morpheus run`);
    // never leak it into an external harness's `--allowed-tools` list. Native
    // `file` tools are read-plus-write, so a shell-less read-only role (the
    // orchestrator/planner) is narrowed to the harness's own read-only
    // filesystem tools instead of the `file` toolset: `read`, `grep`, `glob`,
    // and `ls`, never write/edit/shell. A harness with no documented allowlist
    // gets no tool flag; its adapter may still select a native read-only mode
    // (opencode's `plan` agent, codex's `read-only` sandbox). Reviewer/verifier
    // roles keep `file` because they already hold `terminal` for test
    // reproduction.
    let role_may_write = profile
        .workspaces
        .iter()
        .any(|workspace| workspace == "repo_write");
    let role_can_run_shell = profile
        .effective_toolset_names()
        .iter()
        .any(|tool| tool == "terminal");
    let read_only_role = ctx.read_only_planner && !builtin_harness;
    // A harness with no documented allowlist flag can only be given an empty
    // tool list. Naming tools would ask Morpheus to emulate a flag the CLI
    // does not have (and codex/opencode would fail the command build).
    let has_native_tool_flag = harness.cli.and_then(|cli| cli.allowed_tools_flag).is_some();
    let allowed_tools: Vec<String> = if !builtin_harness && !has_native_tool_flag {
        Vec::new()
    } else if read_only_role {
        read_only_native_tools(&ctx.harness)
            .iter()
            .map(|tool| (*tool).to_string())
            .collect()
    } else if !builtin_harness {
        let filtered: Vec<String> = profile
            .effective_toolset_names()
            .iter()
            .filter(|tool| !matches!(tool.as_str(), "dispatch" | "skills"))
            .filter(|tool| role_may_write || role_can_run_shell || tool.as_str() != "file")
            .cloned()
            .collect();
        map_toolsets_to_native_tools(&ctx.harness, &filtered, role_may_write)
    } else {
        profile
            .effective_toolset_names()
            .iter()
            .filter(|tool| !matches!(tool.as_str(), "dispatch" | "skills"))
            .cloned()
            .collect()
    };
    let mark = engine.latest_mark_state()?;
    let harness_label = theme::harness_display(&ctx.harness);
    let ribbon = theme::render_ribbon(
        &app.theme,
        &Ribbon {
            role: &spec.role,
            harness: &harness_label,
            adapter_tier: harness.tier,
            model: &ctx.model,
            model_tier: ctx.tier,
            policy: ctx.policy,
            mark,
            tab: engine.tab(),
        },
    );
    let ribbon = if ctx.relaxed_axes.is_empty() {
        ribbon
    } else {
        format!(
            "{ribbon}\n{} {}",
            app.theme.amber("adapter limitation ·"),
            app.theme.dim(format!(
                "unenforced axes: {} (recorded in the ledger)",
                ctx.relaxed_axes.join(", ")
            ))
        )
    };

    // Transport a structured JSON Schema natively when the bound harness
    // exposes a documented CLI flag (`claude --json-schema`,
    // `codex --output-schema`). Barricaded reviewer runs request
    // `reviewer_verdict_schema()` automatically unless an explicit schema was
    // already supplied on `RunSpec`.
    if !builtin_harness && supports_native_structured_output(&ctx.harness) {
        if let Some(schema) = spec.output_schema.clone() {
            ctx.output_schema = Some(StructuredOutputSpec::new(
                profile.artifact_schema.as_deref().unwrap_or(&spec.role),
                schema,
            ));
        } else if profile.barricade
            && profile.artifact_schema.as_deref() == Some("reviewer_verdict")
        {
            ctx.output_schema = Some(StructuredOutputSpec::new(
                "reviewer_verdict",
                reviewer_verdict_schema(),
            ));
        }
    }

    // The built-in loop owns its own transport, so it never goes through the
    // wire-overlay shape-only path or the native CLI path.
    if harness.name == "morpheus" {
        return run_builtin(
            app,
            engine,
            &profile,
            &ctx,
            grant,
            harness.tier,
            &ribbon,
            spec,
        );
    }

    if spec.dry_run {
        // Preview the route a live run would actually take. A harness with an
        // official headless CLI (including wire-overlay harnesses such as
        // reasonix, pi and opencode) previews the exact command; a pure wire
        // harness previews the shaped request.
        if harness.cli.is_some() {
            run_dry_native(
                app,
                engine,
                &profile,
                &ctx,
                grant,
                harness.tier,
                &ribbon,
                &allowed_tools,
                spec,
            )
        } else {
            run_dry_wire(
                app,
                engine,
                &profile,
                &ctx,
                grant,
                harness.tier,
                &ribbon,
                spec,
            )
        }
    } else {
        run_live(
            app,
            engine,
            &profile,
            &ctx,
            grant,
            harness.tier,
            &ribbon,
            &allowed_tools,
            spec,
        )
    }
}

#[allow(clippy::too_many_arguments)]
fn run_dry_wire(
    app: &App,
    engine: &MorpheusEngine,
    profile: &RoleProfile,
    ctx: &morpheus_runtime::CallContext,
    grant: Grant,
    adapter_tier: AdapterTier,
    ribbon: &str,
    spec: &RunSpec,
) -> Result<i32, CliError> {
    let body = request_body(profile, &ctx.model, &spec.prompt);
    let shaped = match engine.shape(ctx, grant, &ctx.harness, body) {
        Ok(shaped) => shaped,
        Err(error) => return refuse_run(app, engine, ctx, error),
    };
    let row = last_ledger_row(engine)?;
    let point = row.as_ref().map(|row| (row.seq, row.row_sha256.clone()));
    let request_sha = row
        .as_ref()
        .and_then(|row| row.shape.as_ref())
        .map(|shape| shape.request_sha256.clone())
        .unwrap_or_default();
    let request_text = if request_sha.is_empty() {
        "—".to_string()
    } else {
        format!("sha256:{}", theme::short_hash(&request_sha))
    };

    let card = theme::render_card(
        &app.theme,
        "SHAPED REQUEST · wire_overlay",
        Tone::Chrome,
        &[
            theme::CardRow::new("role", &spec.role),
            theme::CardRow::new("harness", &ctx.harness),
            theme::CardRow::new(
                "model",
                format!("{} ({})", ctx.model, theme::model_tier_label(ctx.tier)),
            ),
            theme::CardRow::new("policy", policy_text(&shaped.policy)),
            theme::CardRow::toned(
                "prefix",
                format!("{} tokens", shaped.metrics.output_prefix_tokens),
                Tone::Dim,
            ),
            theme::CardRow::toned("request", request_text, Tone::Dim),
            theme::CardRow::toned("ledger", ledger_point_text(point.as_ref()), Tone::Dim),
        ],
    );
    let body_text = serde_json::to_string_pretty(&shaped.body)?;

    let human = if spec.interactive {
        format!(
            "{card}\n\n{}\n{body_text}",
            app.theme.section("shaped body")
        )
    } else {
        format!(
            "{ribbon}\n\n{card}\n\n{}\n{body_text}",
            app.theme.section("shaped body")
        )
    };
    let value = json!({
        "status": "preview",
        "ok": true,
        "mode": "shaped_request",
        "role": spec.role,
        "request_id": shaped.request_id,
        "harness": ctx.harness,
        "adapter_tier": theme::adapter_tier_label(adapter_tier),
        "model": ctx.model,
        "tier": theme::model_tier_label(ctx.tier),
        "policy": policy_json(&shaped.policy),
        "sandbox": sandbox_preview_json(false),
        "relaxed_axes": ctx.relaxed_axes,
        "grant": grant_json(&shaped.grant),
        "metrics": {
            "output_prefix_tokens": shaped.metrics.output_prefix_tokens,
            "elided_tokens": shaped.metrics.elided_tokens,
        },
        "request_sha256": request_sha,
        "body": shaped.body,
        "elided": shaped.elided,
        "ledger": ledger_point_json(point.as_ref()),
    });
    app.emit(&human, value);
    Ok(0)
}

#[allow(clippy::too_many_arguments)]
fn run_dry_native(
    app: &App,
    engine: &MorpheusEngine,
    _profile: &RoleProfile,
    ctx: &morpheus_runtime::CallContext,
    grant: Grant,
    adapter_tier: AdapterTier,
    ribbon: &str,
    allowed_tools: &[String],
    spec: &RunSpec,
) -> Result<i32, CliError> {
    let preview = match engine.preview_native_cli(
        ctx,
        grant,
        &ctx.harness,
        &spec.prompt,
        allowed_tools,
        engine.workspace(),
    ) {
        Ok(preview) => preview,
        Err(error) => return refuse_run(app, engine, ctx, error),
    };
    let point = last_row_point(engine)?;
    let command_line = command_line(&preview.program, &preview.args);

    let card = theme::render_card(
        &app.theme,
        "COMMAND PREVIEW · official CLI",
        Tone::Pending,
        &[
            theme::CardRow::new("role", &spec.role),
            theme::CardRow::new("harness", &ctx.harness),
            theme::CardRow::new(
                "model",
                format!("{} ({})", ctx.model, theme::model_tier_label(ctx.tier)),
            ),
            theme::CardRow::new("policy", policy_text(&ctx.policy)),
            theme::CardRow::new("command", command_line.clone()),
            theme::CardRow::toned("ledger", ledger_point_text(point.as_ref()), Tone::Dim),
        ],
    );

    let human = if spec.interactive {
        format!("{card}\n\n{} {command_line}", app.theme.dim("$"))
    } else {
        format!(
            "{ribbon}\n\n{card}\n\n{} {command_line}",
            app.theme.dim("$")
        )
    };
    let value = json!({
        "status": "preview",
        "ok": true,
        "mode": "native_cli",
        "role": spec.role,
        "request_id": preview.request_id,
        "harness": ctx.harness,
        "adapter_tier": theme::adapter_tier_label(adapter_tier),
        "model": ctx.model,
        "tier": theme::model_tier_label(ctx.tier),
        "policy": policy_json(&ctx.policy),
        "sandbox": sandbox_preview_json(false),
        "relaxed_axes": ctx.relaxed_axes,
        "grant": grant_json(&grant),
        "command": {"program": preview.program, "args": preview.args},
        "ledger": ledger_point_json(point.as_ref()),
    });
    app.emit(&human, value);
    Ok(0)
}

/// Default delegation targets for a CLI orchestrator run. The TUI supplies its
/// user-configured /team bindings instead; the CLI falls back to the role
/// profiles so `morpheus run --role orchestrator` still has a working team.
pub(crate) fn dispatch_config_for(
    engine: &MorpheusEngine,
    tab: &str,
    permission: PermissionPosture,
) -> DispatchConfig {
    let workspace_trusted = morpheus_runtime::is_workspace_trusted(engine.workspace());
    dispatch_config_for_with_trust(engine, tab, permission, workspace_trusted)
}

fn dispatch_config_for_with_trust(
    engine: &MorpheusEngine,
    tab: &str,
    permission: PermissionPosture,
    workspace_trusted: bool,
) -> DispatchConfig {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let trusted_workspace = workspace_trusted.then_some(engine.workspace());
    let target = |role: &str| {
        let profile = engine.profile(role).ok()?;
        let picked = morpheus_runtime::models::default_model_with(
            &profile.harness,
            trusted_workspace,
            home.as_deref(),
            false,
        );
        let model = picked
            .as_ref()
            .map(|model| model.id.clone())
            .unwrap_or_else(|| profile.model.clone());
        let provider = picked
            .as_ref()
            .and_then(|model| model.provider.clone())
            .or_else(|| (!profile.provider.trim().is_empty()).then(|| profile.provider.clone()));
        let base_url = profile
            .base_url
            .clone()
            .filter(|url| !url.trim().is_empty())
            .or_else(|| picked.as_ref().and_then(|model| model.base_url.clone()));
        let api_key_env = profile
            .api_key_env
            .clone()
            .filter(|env| !env.trim().is_empty())
            .or_else(|| picked.and_then(|model| model.api_key_env));
        Some(DispatchTarget {
            harness: profile.harness.clone(),
            model,
            provider,
            base_url,
            api_key_env,
        })
    };
    DispatchConfig {
        implementer: target("implementer"),
        reviewer: target("reviewer"),
        tab: tab.to_string(),
        permission: Some(permission),
        ..DispatchConfig::default()
    }
}

/// Headless plan targets: the same precedence the TUI uses. A trusted
/// workspace/user `/team` roster wins slot-by-slot; empty slots fall back to
/// role profiles. Built-in `dispatch` keeps [`dispatch_config_for`] unchanged.
fn plan_dispatch_config_for(
    engine: &MorpheusEngine,
    tab: &str,
    permission: PermissionPosture,
) -> DispatchConfig {
    let fallback = dispatch_config_for(engine, tab, permission);
    match morpheus_runtime::team::load(engine.workspace()) {
        Ok(load) => team_overrides(fallback, &load.config),
        Err(_) => fallback,
    }
}

fn emit_child_event(event: morpheus_runtime::tools::DispatchEvent) {
    if let Ok(line) = serde_json::to_string(&event) {
        let _ = writeln!(std::io::stderr().lock(), "MORPHEUS_EVENT {line}");
    }
}

fn human_dispatch_monitor() -> morpheus_runtime::tools::DispatchMonitor {
    use morpheus_runtime::tools::DispatchEvent;
    Arc::new(|event: DispatchEvent| {
        let line = match event {
            DispatchEvent::Started {
                id,
                role,
                harness,
                model,
                ..
            } => {
                let target = if model.is_empty() {
                    harness
                } else {
                    format!("{harness}/{model}")
                };
                format!("[sub-agent:{id}] started {role} ({target})")
            }
            DispatchEvent::Tool {
                id,
                tool,
                summary,
                is_error: None,
            } => {
                let compact = summary.lines().next().unwrap_or("").trim();
                let short: String = compact.chars().take(72).collect();
                if short.is_empty() {
                    format!("[sub-agent:{id}] -> {tool}")
                } else {
                    format!("[sub-agent:{id}] -> {tool} {short}")
                }
            }
            DispatchEvent::Tool {
                id,
                tool,
                is_error: Some(true),
                ..
            } => format!("[sub-agent:{id}] ! {tool} failed"),
            DispatchEvent::Waiting { id, reason } => {
                format!("[sub-agent:{id}] waiting: {reason}")
            }
            DispatchEvent::Finished {
                id,
                status,
                duration_ms,
                ..
            } => format!("[sub-agent:{id}] done ({status}, {duration_ms}ms)"),
            DispatchEvent::Connected { .. }
            | DispatchEvent::Text { .. }
            | DispatchEvent::Tool { .. } => return,
        };
        let _ = writeln!(std::io::stderr().lock(), "{line}");
    })
}

fn resolve_builtin_provider_config(
    profile: &RoleProfile,
    ctx: &morpheus_runtime::CallContext,
    spec: &RunSpec,
    trusted_workspace: Option<&Path>,
    home: Option<&Path>,
) -> Result<ProviderConfig, CliError> {
    let explicit_api_key_env = match spec.api_key_env.as_deref() {
        Some(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return Err(CliError::Message(
                    "invalid --api-key-env: must be a non-empty ASCII alphanumeric/underscore env var name"
                        .into(),
                ));
            }
            if !morpheus_runtime::tools::is_valid_api_key_env_name(trimmed) {
                return Err(CliError::Message(format!(
                    "invalid --api-key-env {raw:?}: must contain only ASCII letters, digits, or underscores and must not start with '-'"
                )));
            }
            Some(trimmed.to_string())
        }
        None => None,
    };
    let explicit_base_url = spec
        .base_url
        .as_deref()
        .map(str::trim)
        .filter(|url| !url.is_empty())
        .map(str::to_string);
    // When explicit --provider and --base-url are supplied and no user/workspace
    // models.toml exists, skip ambient catalog scanning entirely.
    let explicit_route = spec.provider.is_some() && explicit_base_url.is_some();
    let has_user_models_file = morpheus_runtime::models::user_model_paths(trusted_workspace, home)
        .into_iter()
        .any(|path| path.is_file());
    let routed = if explicit_route && !has_user_models_file {
        None
    } else {
        let catalog = morpheus_runtime::models::discover_models_with(
            "morpheus",
            trusted_workspace,
            home,
            false,
        );
        let provider_hint = spec
            .provider
            .as_deref()
            .map(str::trim)
            .filter(|p| !p.is_empty())
            .or_else(|| {
                let p = ctx.provider.trim();
                (!p.is_empty()).then_some(p)
            });
        provider_hint
            .and_then(|prov| {
                catalog
                    .iter()
                    .find(|model| model.id == ctx.model && model.provider.as_deref() == Some(prov))
            })
            .or_else(|| catalog.iter().find(|model| model.id == ctx.model))
            .cloned()
    };
    let provider_name = spec
        .provider
        .as_deref()
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .map(str::to_string)
        .or_else(|| routed.as_ref().and_then(|model| model.provider.clone()))
        .unwrap_or_else(|| ctx.provider.clone());
    let same_provider = provider_name.eq_ignore_ascii_case(profile.provider.trim());
    let same_model = ctx.model.trim() == profile.model.trim();
    let profile_matches_target = same_provider && same_model;

    let base_url = explicit_base_url
        .or_else(|| {
            routed
                .as_ref()
                .and_then(|model| model.base_url.as_deref())
                .map(str::trim)
                .filter(|url| !url.is_empty())
                .map(str::to_string)
        })
        .or_else(|| {
            profile_matches_target
                .then(|| {
                    profile
                        .base_url
                        .as_deref()
                        .map(str::trim)
                        .filter(|url| !url.is_empty())
                        .map(str::to_string)
                })
                .flatten()
        });
    let api_key_env = explicit_api_key_env
        .or_else(|| {
            routed
                .as_ref()
                .and_then(|model| model.api_key_env.as_deref())
                .map(str::trim)
                .filter(|env| !env.is_empty())
                .map(str::to_string)
        })
        .or_else(|| {
            profile_matches_target
                .then(|| {
                    profile
                        .api_key_env
                        .as_deref()
                        .map(str::trim)
                        .filter(|env| !env.is_empty())
                        .map(str::to_string)
                })
                .flatten()
        });
    let mut config = ProviderConfig::resolve(&provider_name, base_url.as_deref())?;
    if let Some(env) = api_key_env {
        config.api_key_env = env;
    }
    Ok(config)
}

#[allow(clippy::too_many_arguments)]
fn run_builtin(
    app: &App,
    engine: &MorpheusEngine,
    profile: &RoleProfile,
    ctx: &morpheus_runtime::CallContext,
    grant: Grant,
    adapter_tier: AdapterTier,
    ribbon: &str,
    spec: &RunSpec,
) -> Result<i32, CliError> {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    // Gate workspace-scoped `.morpheus/models.toml` on workspace trust so an
    // untrusted repository cannot redirect API keys to a malicious `base_url`.
    let trusted_workspace =
        morpheus_runtime::is_workspace_trusted(engine.workspace()).then_some(engine.workspace());
    let config =
        resolve_builtin_provider_config(profile, ctx, spec, trusted_workspace, home.as_deref())?;
    let mut builtin_ctx = ctx.clone();
    builtin_ctx.provider = config.name.clone();
    builtin_ctx.harness = "morpheus".into();
    let sandbox_mode = crate::cli::effective_sandbox_mode();
    let mut request = BuiltinLoopRequest::new(profile, builtin_ctx, grant, spec.prompt.clone())
        .with_read_only(spec.read_only)
        .with_sandbox_mode(sandbox_mode)
        .with_hashlines(app.hashlines)
        .with_lsp_enabled(app.lsp && trusted_workspace.is_some());
    if !spec.read_only {
        let mut dispatch_cfg = dispatch_config_for(engine, engine.tab(), ctx.permission);
        if !app.json && std::env::var_os("MORPHEUS_LIVE_CHILD").is_none() {
            dispatch_cfg.monitor = Some(human_dispatch_monitor());
        }
        request = request.with_dispatch(Some(dispatch_cfg));
    }
    if let Some(max_tokens) = spec.max_output_tokens {
        request = request.with_max_output_tokens(max_tokens);
    }

    if spec.dry_run {
        let preview = match preview_builtin_turn(engine, request) {
            Ok(preview) => preview,
            Err(error) => return refuse_run(app, engine, ctx, error),
        };
        return render_builtin_preview(
            app,
            engine,
            ctx,
            &config,
            grant,
            adapter_tier,
            ribbon,
            spec,
            &preview,
        );
    }

    let provider = provider_for(&config)?;
    let start_seq = engine.ledger().last_row()?.map(|row| row.seq).unwrap_or(0);
    let live = std::env::var("MORPHEUS_LIVE_CHILD").unwrap_or_default();
    if app.json && live == "1" {
        use std::io::BufRead;
        let mailbox = Arc::new(std::sync::Mutex::new(Vec::new()));
        request = request.with_steer(Arc::clone(&mailbox));
        std::thread::spawn(move || {
            for line in std::io::stdin().lock().lines().map_while(Result::ok) {
                if let Ok(messages) = serde_json::from_str::<Vec<String>>(&line) {
                    if let Ok(mut pending) = mailbox.lock() {
                        pending.extend(messages);
                    }
                }
            }
        });
    }
    let monitor = if app.json && matches!(live.as_str(), "1" | "events") {
        Some(morpheus_runtime::builtin_loop::MonitorSink::new(
            Arc::new(emit_child_event),
            String::new(),
        ))
    } else {
        None
    };
    let mut sink = BuiltinCliSink {
        monitor,
        app,
        enabled: !app.json,
        turns: 0,
        input_tokens: 0,
        output_tokens: 0,
        elided_bytes: 0,
        elided_handles: Vec::new(),
    };
    let started = Instant::now();
    let result = match run_builtin_loop(engine, request, provider.as_ref(), &mut sink) {
        Ok(result) => result,
        Err(error) => {
            if error.refusal_reason().is_some() {
                return refuse_builtin_run(app, engine, ctx, &sink, start_seq, error);
            }
            return render_builtin_error(
                app,
                engine,
                ctx,
                &config,
                spec,
                &sink,
                start_seq,
                started.elapsed().as_millis() as u64,
                error,
            );
        }
    };
    render_builtin_result(
        app,
        engine,
        ctx,
        &config,
        adapter_tier,
        ribbon,
        spec,
        &result,
        started.elapsed().as_millis() as u64,
    )
}

#[allow(clippy::too_many_arguments)]
fn render_builtin_error(
    app: &App,
    engine: &MorpheusEngine,
    ctx: &morpheus_runtime::CallContext,
    config: &ProviderConfig,
    spec: &RunSpec,
    sink: &BuiltinCliSink<'_>,
    start_seq: u64,
    elapsed_ms: u64,
    error: RuntimeError,
) -> Result<i32, CliError> {
    let point = last_row_point(engine)?;
    let turn_prefix = format!("{}/t", ctx.request_id);
    let mut elided_bytes: u64 = 0;
    let mut handles: Vec<String> = Vec::new();
    if let Ok(rows) = engine.ledger().rows() {
        for row in rows.into_iter().filter(|row| {
            row.seq > start_seq
                && (row.request_id == ctx.request_id || row.request_id.starts_with(&turn_prefix))
        }) {
            for reference in row.elided {
                elided_bytes = elided_bytes.saturating_add(reference.bytes);
                if !handles.contains(&reference.handle) {
                    handles.push(reference.handle);
                }
            }
        }
    }
    if app.json {
        let value = json!({
            "status": "error",
            "ok": false,
            "mode": "builtin_loop",
            "error": error.to_string(),
            "role": spec.role,
            "request_id": ctx.request_id,
            "harness": "morpheus",
            "provider": config.name,
            "base_url": config.base_url,
            "model": ctx.model,
            "turns": sink.turns,
            "input_tokens": sink.input_tokens,
            "output_tokens": sink.output_tokens,
            "elided_bytes": elided_bytes,
            "elided_handles": handles,
            "elapsed_ms": elapsed_ms,
            "ledger": ledger_point_json(point.as_ref()),
        });
        app.emit("", value);
    } else {
        eprintln!(
            "{} {} (turns={}, tokens={} in / {} out, elided={} bytes)",
            app.theme.red("error:"),
            error,
            sink.turns,
            sink.input_tokens,
            sink.output_tokens,
            elided_bytes,
        );
    }
    Ok(1)
}

/// Live turn renderer. In JSON mode it stays silent so stdout remains one
/// machine-readable document, while still accumulating partial telemetry so
/// errors never lose turn or token accounting.
struct BuiltinCliSink<'a> {
    monitor: Option<morpheus_runtime::builtin_loop::MonitorSink>,
    app: &'a App,
    enabled: bool,
    turns: u64,
    input_tokens: u64,
    output_tokens: u64,
    elided_bytes: u64,
    elided_handles: Vec<String>,
}

impl EventSink for BuiltinCliSink<'_> {
    fn emit(&mut self, event: &BuiltinEvent) {
        if let Some(sink) = &mut self.monitor {
            sink.emit(event);
        }
        match event {
            BuiltinEvent::TurnStarted { turn } => {
                self.turns = self.turns.max(*turn);
            }
            BuiltinEvent::AssistantText {
                turn,
                input_tokens,
                output_tokens,
                ..
            } => {
                self.turns = self.turns.max(*turn);
                self.input_tokens = self.input_tokens.saturating_add(*input_tokens);
                self.output_tokens = self.output_tokens.saturating_add(*output_tokens);
            }
            BuiltinEvent::ToolResult {
                bytes,
                elided: Some(handle),
                ..
            } if !self.elided_handles.contains(handle) => {
                self.elided_handles.push(handle.clone());
                self.elided_bytes = self.elided_bytes.saturating_add(*bytes as u64);
            }
            _ => {}
        }
        if !self.enabled {
            return;
        }
        let theme = &self.app.theme;
        match event {
            BuiltinEvent::TurnStarted { turn } => {
                println!("\n{}", theme.dim(format!("turn {turn}")));
            }
            BuiltinEvent::ToolCall {
                tool, arguments, ..
            } => {
                println!(
                    "  {} {} {}",
                    theme.teal("·"),
                    theme.cyan(tool),
                    theme.dim(compact_json(arguments)),
                );
            }
            BuiltinEvent::ToolResult {
                tool,
                bytes,
                is_error,
                elided,
                preview,
                ..
            } => match elided {
                Some(handle) => println!(
                    "  {} {} · {bytes} bytes {} {}",
                    theme.dim("receipt elided"),
                    theme.cyan(tool),
                    theme.dim("→"),
                    theme.dim(format!("sha256:{}", theme::short_hash(handle))),
                ),
                None if *is_error => println!(
                    "  {} {} · {} · {}",
                    theme.red("tool failed"),
                    theme.cyan(tool),
                    bytes,
                    theme.dim(preview),
                ),
                None => println!("  {} {} · {}", theme.green("ok"), theme.cyan(tool), bytes),
            },
            BuiltinEvent::AssistantText { .. }
            | BuiltinEvent::AssistantDelta { .. }
            | BuiltinEvent::ThinkingDelta { .. } => {}
            BuiltinEvent::Truncated {
                stop_reason,
                retry,
                max_retries,
                ..
            } => {
                println!(
                    "  {} {} {}",
                    theme.amber("truncated"),
                    theme.dim(format!("stop_reason={stop_reason}")),
                    theme.dim(format!("continuing ({retry}/{max_retries})")),
                );
            }
            BuiltinEvent::Refused { reason, detail, .. } => {
                println!(
                    "  {} {} {}",
                    theme.red("refused"),
                    theme.dim(morpheus_runtime::ledger::refusal_reason_str(*reason)),
                    theme.dim(detail),
                );
            }
            BuiltinEvent::Steered {
                preempted_stream,
                skipped_tools,
                ..
            } => {
                let detail = if *preempted_stream {
                    "pivoted mid-stream".to_string()
                } else if *skipped_tools > 0 {
                    format!("skipped {skipped_tools} queued tool(s)")
                } else {
                    "applied before next step".to_string()
                };
                println!("  {} {}", theme.amber("steered"), theme.dim(detail));
            }
            BuiltinEvent::Compacted(decision) => {
                let label = match decision.kind {
                    morpheus_runtime::CompactionKind::ImmediateReceiptElision => {
                        "compacted (immediate)"
                    }
                    morpheus_runtime::CompactionKind::StaleReceiptElision => "compacted (stale)",
                    morpheus_runtime::CompactionKind::DuplicateToolOutput => "deduped",
                    morpheus_runtime::CompactionKind::StaleImageEviction => "image evicted",
                    morpheus_runtime::CompactionKind::ContextWindowAutoCompaction => {
                        "auto-compacted"
                    }
                };
                let target = decision.tool.as_deref().unwrap_or(decision.ref_id.as_str());
                println!(
                    "  {} {} · {} → {} bytes (~{} tok saved) {} {}",
                    theme.dim(label),
                    theme.cyan(target),
                    decision.original_bytes,
                    decision.retained_bytes,
                    decision.saved_tokens,
                    theme.dim("→"),
                    theme.dim(format!("sha256:{}", theme::short_hash(&decision.handle))),
                );
            }
            BuiltinEvent::TtsrTriggered {
                turn,
                rule_path,
                pattern,
                ..
            } => {
                println!(
                    "  {} turn {turn} · {} {}",
                    theme.amber("ttsr"),
                    theme.cyan(rule_path),
                    theme.dim(format!("(matched `{pattern}`, draft rewound)")),
                );
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn render_builtin_preview(
    app: &App,
    engine: &MorpheusEngine,
    ctx: &morpheus_runtime::CallContext,
    config: &ProviderConfig,
    grant: Grant,
    adapter_tier: AdapterTier,
    ribbon: &str,
    spec: &RunSpec,
    preview: &morpheus_runtime::builtin_loop::BuiltinPreview,
) -> Result<i32, CliError> {
    let point = last_row_point(engine)?;
    let request_sha = format!("sha256:{}", theme::short_hash(&preview.request_sha256));
    let tools_text = join_names(&preview.tools);
    let sandbox_mode = crate::cli::effective_sandbox_mode();
    let sandbox_probe = morpheus_runtime::SandboxProbe::detect();
    let sandbox_text = if sandbox_mode.is_enabled() {
        format!(
            "{} ({})",
            sandbox_mode.as_str(),
            sandbox_probe.backend.as_str()
        )
    } else {
        sandbox_mode.as_str().to_string()
    };
    let card = theme::render_card(
        &app.theme,
        "SHAPED REQUEST · built-in loop",
        Tone::Chrome,
        &[
            theme::CardRow::new("role", &spec.role),
            theme::CardRow::new("harness", "morpheus (built-in)"),
            theme::CardRow::new("provider", format!("{} · {}", config.name, config.base_url)),
            theme::CardRow::new(
                "model",
                format!("{} ({})", ctx.model, theme::model_tier_label(ctx.tier)),
            ),
            theme::CardRow::new("policy", policy_text(&ctx.policy)),
            theme::CardRow::new("sandbox", sandbox_text),
            theme::CardRow::toned(
                "tools",
                format!("{tools_text} ({} tools)", preview.tools_count),
                Tone::Chrome,
            ),
            theme::CardRow::toned("tools bytes", format!("{}", preview.tools_bytes), Tone::Dim),
            theme::CardRow::toned(
                "prefix",
                format!(
                    "{} tokens · {} bytes",
                    preview.prefix_tokens, preview.prefix_bytes
                ),
                Tone::Dim,
            ),
            theme::CardRow::toned("grant", grant_text(&grant), Tone::Dim),
            theme::CardRow::toned("request", request_sha.clone(), Tone::Dim),
            theme::CardRow::toned("ledger", ledger_point_text(point.as_ref()), Tone::Dim),
        ],
    );

    let human = if spec.interactive {
        card
    } else {
        format!("{ribbon}\n\n{card}")
    };
    let value = json!({
        "status": "preview",
        "ok": true,
        "mode": "builtin_loop",
        "role": spec.role,
        "request_id": ctx.request_id,
        "harness": "morpheus",
        "adapter_tier": theme::adapter_tier_label(adapter_tier),
        "provider": config.name,
        "base_url": config.base_url,
        "model": ctx.model,
        "tier": theme::model_tier_label(ctx.tier),
        "policy": policy_json(&ctx.policy),
        "sandbox": sandbox_preview_json(true),
        "grant": grant_json(&grant),
        "tools": preview.tools,
        "tools_count": preview.tools_count,
        "tools_bytes": preview.tools_bytes,
        "prefix_bytes": preview.prefix_bytes,
        "prefix_tokens": preview.prefix_tokens,
        "input_prefix_tokens": preview.input_prefix_tokens,
        "request_sha256": preview.request_sha256,
        "request": serde_json::to_value(&preview.request)?,
        "ledger": ledger_point_json(point.as_ref()),
    });
    app.emit(&human, value);
    Ok(0)
}

#[allow(clippy::too_many_arguments)]
fn render_builtin_result(
    app: &App,
    engine: &MorpheusEngine,
    ctx: &morpheus_runtime::CallContext,
    config: &ProviderConfig,
    _adapter_tier: AdapterTier,
    ribbon: &str,
    spec: &RunSpec,
    result: &morpheus_runtime::builtin_loop::BuiltinRunResult,
    elapsed_ms: u64,
) -> Result<i32, CliError> {
    let point = last_row_point(engine)?;
    let builtin_accounting = match config.kind {
        morpheus_runtime::ProviderKind::Anthropic => {
            morpheus_runtime::InputTokenAccounting::UncachedOnly
        }
        _ => morpheus_runtime::InputTokenAccounting::CacheInclusive,
    };
    let footer = theme::render_run_footer(
        &app.theme,
        &theme::RunFooter {
            status: "ok",
            duration_ms: Some(elapsed_ms),
            stats: Some(theme::RunStats::with_usage(
                result.total_input_tokens,
                result.total_output_tokens,
                result.total_cache_read_tokens,
                result.total_cache_creation_tokens,
                builtin_accounting,
            )),
            seq: point.as_ref().map(|(seq, _)| *seq),
        },
    );
    let mut handles: Vec<String> = Vec::new();
    for row in &result.ledger_rows {
        for reference in &row.elided {
            if !handles.contains(&reference.handle) {
                handles.push(reference.handle.clone());
            }
        }
    }
    let mut rows = vec![
        theme::CardRow::new("role", &spec.role),
        theme::CardRow::new("harness", "morpheus (built-in)"),
        theme::CardRow::new("provider", format!("{} · {}", config.name, config.base_url)),
        theme::CardRow::new("model", &ctx.model),
        theme::CardRow::new("turns", result.turns.to_string()),
        theme::CardRow::new(
            "tokens",
            format!(
                "{} in · {} out",
                result.total_input_tokens, result.total_output_tokens
            ),
        ),
        theme::CardRow::new("elided", format!("{} bytes", result.elided_bytes)),
        theme::CardRow::new("tools", join_names(&result.tools)),
    ];
    if result.deduped_tool_outputs > 0 {
        rows.push(theme::CardRow::toned(
            "deduped",
            format!("{} tool outputs", result.deduped_tool_outputs),
            Tone::Dim,
        ));
    }
    if result.total_cache_read_tokens > 0 || result.total_cache_creation_tokens > 0 {
        rows.push(theme::CardRow::toned(
            "prompt cache",
            format!(
                "{} read · {} created",
                result.total_cache_read_tokens, result.total_cache_creation_tokens
            ),
            Tone::Dim,
        ));
    }
    if !handles.is_empty() {
        rows.push(theme::CardRow::toned(
            "handles",
            handles.join(", "),
            Tone::Dim,
        ));
    }
    rows.push(theme::CardRow::toned(
        "ledger",
        ledger_point_text(point.as_ref()),
        Tone::Dim,
    ));
    let card = theme::render_card(
        &app.theme,
        "BUILT-IN LOOP · complete",
        Tone::Verified,
        &rows,
    );

    let is_ranked_review = spec.role == "reviewer" && spec.output_schema.is_some();
    let ranked_review = if is_ranked_review {
        format_ranked_review_verdict(&result.final_text)
    } else {
        None
    };
    let sanitized_fallback;
    let rendered_body = if let Some((report, _)) = ranked_review.as_ref() {
        report.as_str()
    } else if is_ranked_review {
        sanitized_fallback = morpheus_runtime::sanitize_multiline_display(
            result.final_text.trim_end(),
            morpheus_runtime::DEFAULT_REVIEW_MAX_BYTES,
        );
        sanitized_fallback.as_str()
    } else {
        result.final_text.trim_end()
    };

    let human = if spec.interactive {
        let mut out = String::new();
        let _ = writeln!(out, "{}", rendered_body.trim_end());
        if !handles.is_empty() {
            let _ = writeln!(out);
            for handle in &handles {
                let _ = writeln!(out, "  {}", app.theme.dim(handle));
            }
        }
        let _ = writeln!(out);
        let _ = writeln!(out, "{footer}");
        out
    } else {
        let mut out = String::new();
        let _ = writeln!(out, "{ribbon}");
        let _ = writeln!(out);
        let _ = writeln!(out, "{}", app.theme.section("output · morpheus (built-in)"));
        let _ = writeln!(out, "{}", rendered_body.trim_end());
        if !handles.is_empty() {
            let _ = writeln!(out);
            let _ = writeln!(out, "{}", app.theme.section("receipt handles"));
            for handle in &handles {
                let _ = writeln!(out, "  {}", app.theme.dim(handle));
            }
        }
        let _ = writeln!(out);
        let _ = writeln!(out, "{}", footer);
        let _ = writeln!(out);
        let _ = writeln!(out, "{card}");
        out
    };

    let json_output_text = ranked_review
        .as_ref()
        .and_then(|(_, val)| serde_json::to_string_pretty(val).ok())
        .unwrap_or_else(|| result.final_text.clone());
    let mut value = json!({
        "status": "ok",
        "ok": true,
        "mode": "builtin_loop",
        "role": spec.role,
        "request_id": result.request_id,
        "harness": "morpheus",
        "adapter_tier": theme::adapter_tier_label(_adapter_tier),
        "provider": config.name,
        "base_url": config.base_url,
        "model": result.model,
        "tier": theme::model_tier_label(ctx.tier),
        "turns": result.turns,
        "input_tokens": result.total_input_tokens,
        "output_tokens": result.total_output_tokens,
        "elided_bytes": result.elided_bytes,
        "elided_handles": handles,
        "context_efficiency": {
            "elided_bytes": result.elided_bytes,
            "deduped_tool_outputs": result.deduped_tool_outputs,
            "cache_read_input_tokens": result.total_cache_read_tokens,
            "cache_creation_input_tokens": result.total_cache_creation_tokens,
            "compaction_decisions": result.compaction_decisions,
        },
        "tools": result.tools,
        "barricaded": result.barricaded,
        "output": json_output_text,
        "ledger": ledger_point_json(point.as_ref()),
    });
    if let Some((_, sorted_verdict)) = ranked_review {
        if let Some(obj) = value.as_object_mut() {
            obj.insert("verdict".into(), sorted_verdict);
        }
    }
    app.emit(human.trim_end(), value);
    Ok(0)
}

fn compact_json(value: &Value) -> String {
    let text = serde_json::to_string(value).unwrap_or_else(|_| "{}".into());
    if text.chars().count() <= 120 {
        text
    } else {
        let head: String = text.chars().take(119).collect();
        format!("{head}…")
    }
}

fn grant_text(grant: &Grant) -> String {
    format!(
        "toolsets={} sections={} workspaces={} freehand={} handles={}",
        join_names(&toolset_names(grant.toolsets)),
        join_names(&prompt_section_names(grant.prompt_sections)),
        join_names(&workspace_names(grant.workspaces)),
        if grant.allow_freehand { "yes" } else { "no" },
        if grant.allow_handle_receipts {
            "yes"
        } else {
            "no"
        },
    )
}

#[allow(clippy::too_many_arguments)]
fn run_live(
    app: &App,
    engine: &MorpheusEngine,
    profile: &RoleProfile,
    ctx: &morpheus_runtime::CallContext,
    grant: Grant,
    adapter_tier: AdapterTier,
    ribbon: &str,
    allowed_tools: &[String],
    spec: &RunSpec,
) -> Result<i32, CliError> {
    let harness = adapter_for(&ctx.harness)?;

    if harness.cli.is_none() {
        // A pure wire harness has no live transport in this phase. Shape it so
        // the gate and ledger are honest, then say exactly what happened.
        let body = request_body(profile, &ctx.model, &spec.prompt);
        let shaped = match engine.shape(ctx, grant, &ctx.harness, body) {
            Ok(shaped) => shaped,
            Err(error) => return refuse_run(app, engine, ctx, error),
        };
        let point = last_row_point(engine)?;
        let body_text = serde_json::to_string_pretty(&shaped.body)?;
        let note = format!(
            "{} {}",
            app.theme.amber("shape-only ·"),
            app.theme.dim(format!(
                "no official CLI or wire endpoint is bound for {}; the shaped request is recorded",
                ctx.harness
            ))
        );
        let human = if spec.interactive {
            format!(
                "{note}\n\n{}\n{body_text}",
                app.theme.section("shaped body")
            )
        } else {
            format!(
                "{ribbon}\n\n{note}\n\n{}\n{body_text}",
                app.theme.section("shaped body")
            )
        };
        let value = json!({
            "status": "shaped",
            "ok": true,
            "mode": "wire_no_transport",
            "role": spec.role,
            "request_id": shaped.request_id,
            "harness": ctx.harness,
            "adapter_tier": theme::adapter_tier_label(adapter_tier),
            "model": ctx.model,
            "tier": theme::model_tier_label(ctx.tier),
            "policy": policy_json(&ctx.policy),
            "grant": grant_json(&grant),
            "body": shaped.body,
            "elided": shaped.elided,
            "ledger": ledger_point_json(point.as_ref()),
        });
        app.emit(&human, value);
        return Ok(0);
    }

    // An external orchestrator is that harness's own model: it has no
    // `dispatch` tool. Ask it for a plan, run the plan as bounded child
    // processes, then feed the deterministic result back for a synthesis
    // turn. The built-in harness and every other role stay on the one-shot
    // path.
    if should_run_plan_protocol(spec, &ctx.harness, harness) {
        return run_plan_live(
            app,
            engine,
            profile,
            ctx,
            grant,
            adapter_tier,
            ribbon,
            allowed_tools,
            spec,
        );
    }

    let started = Instant::now();
    let monitored = app.json && std::env::var("MORPHEUS_LIVE_CHILD").as_deref() == Ok("1");
    if monitored {
        emit_child_event(morpheus_runtime::tools::DispatchEvent::Connected { id: String::new() });
    }
    let mut normalizer = theme::StreamNormalizer::new();
    let agent_store = morpheus_runtime::AgentStore::new(engine.state_dir());
    let parent_agent_id = engine.tab().to_string();
    let mut subagent_tracker = matches!(ctx.harness.as_str(), "claude" | "codex" | "opencode")
        .then(|| {
            morpheus_runtime::NativeSubagentTracker::new(&parent_agent_id, &ctx.harness, &ctx.model)
        });
    let steerable = monitored && morpheus_runtime::supports_interrupt_resume_steering(&ctx.harness);
    let raw_result = {
        let mut on_line = |line: &str| {
            if monitored {
                crate::tui::monitor_cli_line(&mut normalizer, line, emit_child_event);
            }
            if let Some(tracker) = subagent_tracker.as_mut() {
                for child_event in tracker.observe_line(line) {
                    if let Err(err) =
                        agent_store.record_native_subagent_event(&parent_agent_id, child_event)
                    {
                        morpheus_runtime::diagnostics::record_runtime_error(
                            Some("native subagent"),
                            &err,
                        );
                    }
                }
            }
        };
        if steerable {
            engine.run_native_cli_streaming_steerable(
                ctx,
                grant,
                &ctx.harness,
                &spec.prompt,
                allowed_tools,
                engine.workspace(),
                None,
                &agent_store,
                &parent_agent_id,
                &mut on_line,
            )
        } else {
            engine.run_native_cli_streaming(
                ctx,
                grant,
                &ctx.harness,
                &spec.prompt,
                allowed_tools,
                engine.workspace(),
                None,
                &mut on_line,
            )
        }
    };
    let result = match raw_result {
        Ok(result) => {
            if let Some(tracker) = subagent_tracker.as_mut() {
                let exit_ok = result.status_code == Some(0);
                let (status, msg, is_err) = if exit_ok {
                    ("completed", "parent turn completed", false)
                } else {
                    ("failed", "parent turn exited non-zero", true)
                };
                for child_event in tracker.finish_open_children(status, msg, is_err) {
                    let _ = agent_store.record_native_subagent_event(&parent_agent_id, child_event);
                }
            }
            result
        }
        Err(error) => {
            if let Some(tracker) = subagent_tracker.as_mut() {
                for child_event in tracker.finish_open_children("failed", &error.to_string(), true)
                {
                    let _ = agent_store.record_native_subagent_event(&parent_agent_id, child_event);
                }
            }
            return refuse_run(app, engine, ctx, error);
        }
    };
    emit_native_turn(
        app,
        engine,
        profile,
        ctx,
        adapter_tier,
        ribbon,
        spec,
        result.into(),
        started,
    )
}

/// The headless plan protocol is only for an external orchestrator on a live
/// CLI. The shape-only path, the built-in loop, and every other role are
/// untouched.
fn should_run_plan_protocol(
    spec: &RunSpec,
    harness_name: &str,
    harness: &morpheus_runtime::HarnessSpec,
) -> bool {
    spec.role == "orchestrator"
        && !is_builtin_harness(harness_name)
        && !spec.dry_run
        && harness.cli.is_some()
}

/// Render exactly one native turn. Shared by the ordinary one-shot path and
/// by the direct-answer/failed outcomes of the plan protocol, so both keep the
/// same output, JSON shape, ledger point, and exit status.
#[allow(clippy::too_many_arguments)]
fn emit_native_turn(
    app: &App,
    engine: &MorpheusEngine,
    profile: &RoleProfile,
    ctx: &morpheus_runtime::CallContext,
    adapter_tier: AdapterTier,
    ribbon: &str,
    spec: &RunSpec,
    result: NativeTurn,
    started: Instant,
) -> Result<i32, CliError> {
    let point = last_row_point(engine)?;
    let exit_ok = result.status_code == Some(0);
    let stats = theme::parse_run_stats_for_harness(&ctx.harness, &result.stdout);

    let (mut output, barricade) = if profile.barricade {
        let artifact = theme::native_artifact(&result.stdout);
        match engine.check_artifact(&spec.role, artifact.as_deref().unwrap_or(&result.stdout)) {
            Ok(value) => (
                serde_json::to_string_pretty(&value)?,
                Some(json!({"enforced": true, "accepted": true})),
            ),
            Err(error) if exit_ok => {
                if error.refusal_reason().is_some() {
                    return refuse_run(app, engine, ctx, error);
                }
                return Err(error.into());
            }
            Err(_) => {
                // A crashed harness is a transport failure, not a malformed
                // verdict. Refusing its empty/partial stdout as a barricade
                // artifact would mask the real error and invite a pointless
                // verdict repair.
                (
                    theme::normalize_harness_output(&ctx.harness, &result.stdout),
                    None,
                )
            }
        }
    } else {
        (
            theme::normalize_harness_output(&ctx.harness, &result.stdout),
            None,
        )
    };
    if output.trim().is_empty() {
        output = "(no output)".to_string();
    }
    let is_ranked_review = spec.role == "reviewer" && spec.output_schema.is_some();
    let ranked_review = if is_ranked_review {
        format_ranked_review_verdict(&output)
    } else {
        None
    };
    let human_output = ranked_review
        .as_ref()
        .map(|(report, _)| report.trim_end().to_string())
        .unwrap_or_else(|| {
            if is_ranked_review {
                morpheus_runtime::sanitize_multiline_display(
                    &output,
                    morpheus_runtime::DEFAULT_REVIEW_MAX_BYTES,
                )
            } else {
                output.clone()
            }
        });
    if let Some((_, ref sorted_verdict)) = ranked_review {
        if let Ok(pretty) = serde_json::to_string_pretty(sorted_verdict) {
            output = pretty;
        }
    }

    let status = theme::exit_label(result.status_code);
    let footer = theme::render_run_footer(
        &app.theme,
        &theme::RunFooter {
            status: &status,
            duration_ms: stats
                .and_then(|stats| stats.duration_ms)
                .or_else(|| Some(started.elapsed().as_millis() as u64)),
            stats,
            seq: point.as_ref().map(|(seq, _)| *seq),
        },
    );

    let mut human = String::new();
    if spec.interactive {
        // Pane turn: calm assistant text plus one muted footer. The compact
        // status line above the prompt already carries role, harness and model.
        let _ = writeln!(human, "{human_output}");
        if !result.stderr.trim().is_empty() {
            eprintln!("{}", app.theme.dim(result.stderr.trim()));
        }
        let _ = writeln!(human, "{footer}");
    } else {
        let _ = writeln!(human, "{ribbon}");
        let _ = writeln!(human);
        let _ = writeln!(
            human,
            "{}",
            app.theme.section(&format!(
                "output · {} ({})",
                ctx.harness,
                theme::adapter_tier_label(adapter_tier)
            ))
        );
        let _ = writeln!(human, "{human_output}");
        if !result.stderr.trim().is_empty() {
            let _ = writeln!(human);
            let _ = writeln!(human, "{}", app.theme.section("stderr"));
            let _ = writeln!(human, "{}", app.theme.dim(result.stderr.trim()));
        }
        let _ = writeln!(human);
        let mut tail = format!("request {}", result.request_id);
        if let Some((_, hash)) = point.as_ref() {
            tail.push_str(&format!(" · sha256:{}", theme::short_hash(hash)));
        }
        let _ = writeln!(human, "{} · {}", footer, app.theme.dim(tail));
        if !exit_ok {
            let _ = writeln!(
                human,
                "{}",
                app.theme
                    .red("the harness exited non-zero; the ledger still recorded the sighting")
            );
        }
    }

    let mut value = json!({
        "status": if exit_ok { "ok" } else { "failed" },
        "ok": exit_ok,
        "mode": "native_cli_output",
        "role": spec.role,
        "request_id": result.request_id,
        "harness": ctx.harness,
        "adapter_tier": theme::adapter_tier_label(adapter_tier),
        "model": ctx.model,
        "tier": theme::model_tier_label(ctx.tier),
        "relaxed_axes": ctx.relaxed_axes,
        "exit_code": result.status_code,
        "output": output,
        "stderr": result.stderr,
        "barricade": barricade,
        "metrics": {
            "output_prefix_tokens": result.metrics.output_prefix_tokens,
            "elided_tokens": result.metrics.elided_tokens,
        },
        "ledger": ledger_point_json(point.as_ref()),
    });
    if let Some((_, sorted_verdict)) = ranked_review {
        if let Some(obj) = value.as_object_mut() {
            obj.insert("verdict".into(), sorted_verdict);
        }
    }
    app.emit(human.trim_end(), value);
    Ok(if exit_ok { 0 } else { 1 })
}

/// One headless plan round: orchestrator turn, deterministic execution, then a
/// synthesis turn through the same native CLI. No in-process dispatcher is
/// used; every executed step is a child process (see
/// [`crate::plan_turn::SubprocessPlanRunner`]).
#[allow(clippy::too_many_arguments)]
fn run_plan_live(
    app: &App,
    engine: &MorpheusEngine,
    profile: &RoleProfile,
    ctx: &morpheus_runtime::CallContext,
    grant: Grant,
    adapter_tier: AdapterTier,
    ribbon: &str,
    allowed_tools: &[String],
    spec: &RunSpec,
) -> Result<i32, CliError> {
    let mut config = plan_dispatch_config_for(engine, engine.tab(), ctx.permission);
    if !app.json && std::env::var_os("MORPHEUS_LIVE_CHILD").is_none() {
        config.monitor = Some(human_dispatch_monitor());
    }
    let preamble = orchestrator_preamble(
        "orchestrator",
        &ctx.harness,
        PlanMode::AwaitingPlan,
        &config,
    )
    .unwrap_or_default();
    let prompt = if preamble.is_empty() {
        spec.prompt.clone()
    } else {
        format!("{preamble}\n{}", spec.prompt)
    };
    let mut runner = SubprocessPlanRunner {
        workspace: engine.workspace().to_path_buf(),
        config: config.clone(),
        progress: None,
        cancel: Arc::new(AtomicBool::new(false)),
        dispatched: Arc::new(AtomicUsize::new(0)),
        total_steps: 0,
        state_dir: Some(engine.state_dir().to_path_buf()),
        journal: None,
        worktree_wave: std::sync::Arc::new(std::sync::Mutex::new(None)),
        sandbox_mode: crate::cli::effective_sandbox_mode(),
    };
    let started = Instant::now();
    let mut turn = |prompt: &str, schema: Option<&Value>| -> Result<NativeTurn, CliError> {
        let mut turn_ctx = ctx.clone();
        turn_ctx.output_schema = schema
            .filter(|_| supports_native_structured_output(&turn_ctx.harness))
            .map(|schema| StructuredOutputSpec::new("team_plan", schema.clone()));
        let result = engine.run_native_cli(
            &turn_ctx,
            grant,
            &turn_ctx.harness,
            prompt,
            allowed_tools,
            engine.workspace(),
        )?;
        let mut turn: NativeTurn = result.into();
        // A plan block lives in the assistant text, not in a JSON envelope.
        turn.text = theme::normalize_harness_output(&turn_ctx.harness, &turn.stdout);
        Ok(turn)
    };
    let result =
        match run_plan_round_with_schema(&prompt, &spec.prompt, &config, &mut turn, &mut runner) {
            Ok(result) => result,
            Err(CliError::Runtime(error)) => return refuse_run(app, engine, ctx, error),
            Err(error) => return Err(error),
        };
    let exit = result.exit_code();

    match result {
        // A non-zero first turn and a plan-less answer are ordinary native
        // turns: reuse the one-shot renderer and its exit status.
        OrchestrationResult::Failed(turn) | OrchestrationResult::DirectAnswer(turn) => {
            emit_native_turn(
                app,
                engine,
                profile,
                ctx,
                adapter_tier,
                ribbon,
                spec,
                turn,
                started,
            )
        }
        OrchestrationResult::Skipped {
            last,
            repairs,
            reason,
            answered,
        } => emit_plan_skipped(
            app,
            engine,
            ctx,
            adapter_tier,
            ribbon,
            spec,
            &last,
            repairs,
            &reason,
            answered,
            exit,
        ),
        OrchestrationResult::ConfigMissing { last, reason } => {
            emit_plan_config_missing(app, engine, ctx, adapter_tier, ribbon, spec, &last, &reason)?;
            Ok(exit)
        }
        OrchestrationResult::Executed {
            first,
            outcome,
            synthesis,
            repairs,
        } => emit_plan_executed(
            app,
            engine,
            ctx,
            adapter_tier,
            ribbon,
            spec,
            &first,
            &outcome,
            &synthesis,
            repairs,
            exit,
        ),
    }
}

/// Normalize one child turn for display. Harness envelopes are stripped so the
/// operator sees prose and step output, not raw JSON event lines.
fn plan_turn_output(ctx: &morpheus_runtime::CallContext, turn: &NativeTurn) -> String {
    let mut output = theme::normalize_harness_output(&ctx.harness, &turn.stdout);
    if output.trim().is_empty() {
        output = "(no output)".to_string();
    }
    output
}

fn plan_turn_metrics(turn: &NativeTurn) -> Value {
    json!({
        "output_prefix_tokens": turn.metrics.output_prefix_tokens,
        "elided_tokens": turn.metrics.elided_tokens,
    })
}

/// Emit a plan that could not start because a `/team` slot is missing. This is
/// configuration, not a model-format problem: show the command and stop.
#[allow(clippy::too_many_arguments)]
fn emit_plan_config_missing(
    app: &App,
    engine: &MorpheusEngine,
    ctx: &morpheus_runtime::CallContext,
    adapter_tier: AdapterTier,
    ribbon: &str,
    spec: &RunSpec,
    last: &NativeTurn,
    reason: &str,
) -> Result<(), CliError> {
    let output = plan_turn_output(ctx, last);
    let point = last_row_point(engine)?;
    let command = crate::plan_turn::plan_missing_target_command(reason)
        .unwrap_or_else(|| "/team implementer <harness>/<model>".to_string());
    let display_reason = operator_reason(reason);
    let mut human = String::new();
    if spec.interactive {
        let _ = writeln!(human, "{output}");
    } else {
        let _ = writeln!(human, "{ribbon}");
        let _ = writeln!(human);
        let _ = writeln!(
            human,
            "{}",
            app.theme.section(&format!(
                "output · {} ({})",
                ctx.harness,
                theme::adapter_tier_label(adapter_tier)
            ))
        );
        let _ = writeln!(human, "{output}");
    }
    let _ = writeln!(human);
    let _ = writeln!(human, "{}", app.theme.section("orchestrator plan blocked"));
    let _ = writeln!(human, "{display_reason}");
    let _ = writeln!(human);
    let _ = writeln!(human, "Configure it first:");
    let _ = writeln!(human, "{command}");
    let value = json!({
        "status": "blocked",
        "ok": false,
        "mode": "plan_protocol",
        "role": spec.role,
        "request_id": last.request_id,
        "harness": ctx.harness,
        "adapter_tier": theme::adapter_tier_label(adapter_tier),
        "model": ctx.model,
        "tier": theme::model_tier_label(ctx.tier),
        "exit_code": 1,
        "output": output,
        "stderr": last.stderr,
        "barricade": Value::Null,
        "metrics": plan_turn_metrics(last),
        "ledger": ledger_point_json(point.as_ref()),
        "plan": Value::Null,
        "delegation": false,
        "synthesis": Value::Null,
        "synthesis_exit": Value::Null,
        "error": display_reason,
        "config_command": command,
    });
    app.emit(human.trim_end(), value);
    Ok(())
}

/// Emit the repair budget being exhausted: keep the model's last answer, note
/// that delegation was skipped, and do not force the operator/script to retry.
#[allow(clippy::too_many_arguments)]
fn emit_plan_skipped(
    app: &App,
    engine: &MorpheusEngine,
    ctx: &morpheus_runtime::CallContext,
    adapter_tier: AdapterTier,
    ribbon: &str,
    spec: &RunSpec,
    last: &NativeTurn,
    repairs: u8,
    reason: &str,
    answered: bool,
    exit: i32,
) -> Result<i32, CliError> {
    let output = if answered {
        plan_turn_output(ctx, last)
    } else {
        String::new()
    };
    let point = last_row_point(engine)?;
    let mut human = String::new();
    if spec.interactive {
        if answered {
            let _ = writeln!(human, "{output}");
        }
    } else {
        let _ = writeln!(human, "{ribbon}");
        if answered {
            let _ = writeln!(human);
            let _ = writeln!(
                human,
                "{}",
                app.theme.section(&format!(
                    "output · {} ({})",
                    ctx.harness,
                    theme::adapter_tier_label(adapter_tier)
                ))
            );
            let _ = writeln!(human, "{output}");
        }
    }
    let _ = writeln!(human);
    let note = if answered {
        crate::plan_turn::PLAN_DEGRADED_NOTE
    } else {
        crate::plan_turn::PLAN_DEGRADED_FAILED_NOTE
    };
    let _ = writeln!(human, "{}", app.theme.dim(note));
    if !answered && !last.stderr.trim().is_empty() {
        let _ = writeln!(human, "{}", app.theme.dim(last.stderr.trim()));
    }
    let status = if answered && exit == 0 {
        "ok"
    } else {
        "failed"
    };
    let value = json!({
        "status": status,
        "ok": status == "ok",
        "mode": "plan_protocol",
        "role": spec.role,
        "request_id": last.request_id,
        "harness": ctx.harness,
        "adapter_tier": theme::adapter_tier_label(adapter_tier),
        "model": ctx.model,
        "tier": theme::model_tier_label(ctx.tier),
        "exit_code": exit,
        "output": output,
        "error": if answered { Value::Null } else { Value::String(note.to_string()) },
        "stderr": last.stderr,
        "barricade": Value::Null,
        "metrics": plan_turn_metrics(last),
        "ledger": ledger_point_json(point.as_ref()),
        "plan": {
            "status": "skipped",
            "steps": [],
            "verdict": Value::Null,
            "stopped": reason,
            "rounds": 0,
            "repairs": repairs,
            "verdict_repairs": 0,
        },
        "delegation": false,
        "synthesis": Value::Null,
        "synthesis_exit": Value::Null,
    });
    app.emit(human.trim_end(), value);
    Ok(exit)
}

/// Emit a plan that actually ran: first turn, the deterministic plan summary,
/// and the synthesis turn.
#[allow(clippy::too_many_arguments)]
fn emit_plan_executed(
    app: &App,
    engine: &MorpheusEngine,
    ctx: &morpheus_runtime::CallContext,
    adapter_tier: AdapterTier,
    ribbon: &str,
    spec: &RunSpec,
    first: &NativeTurn,
    outcome: &morpheus_runtime::plan::PlanOutcome,
    synthesis: &NativeTurn,
    repairs: u8,
    exit: i32,
) -> Result<i32, CliError> {
    let point = last_row_point(engine)?;
    let status = plan_status(outcome);
    let first_output = plan_turn_output(ctx, first);
    let synthesis_output = plan_turn_output(ctx, synthesis);

    let mut human = String::new();
    if spec.interactive {
        let _ = writeln!(human, "{first_output}");
    } else {
        let _ = writeln!(human, "{ribbon}");
        let _ = writeln!(human);
        let _ = writeln!(
            human,
            "{}",
            app.theme.section(&format!(
                "output · {} ({})",
                ctx.harness,
                theme::adapter_tier_label(adapter_tier)
            ))
        );
        let _ = writeln!(human, "{first_output}");
    }
    let _ = writeln!(human);
    if !spec.interactive {
        let _ = writeln!(human, "{}", app.theme.section("plan executed"));
    }
    let _ = writeln!(
        human,
        "status={} steps={} rounds={} repairs={} verdict_repairs={}",
        status,
        outcome.steps.len(),
        outcome.rounds,
        repairs,
        outcome.repairs
    );
    if let Some(verdict) = outcome.verdict.as_ref() {
        let _ = writeln!(
            human,
            "verdict={} findings={}",
            verdict.verdict,
            verdict.findings.len()
        );
    }
    if let Some(stopped) = outcome.stopped.as_ref() {
        let _ = writeln!(human, "stopped={stopped}");
    }
    for step in outcome.steps.iter().take(8) {
        let flag = if step.is_error { " (error)" } else { "" };
        let _ = writeln!(human, "- {} {} {}{}", step.id, step.role, step.status, flag);
        // A failed step must show why. The journal has the full output, but an
        // operator watching the plan should not have to run `plan show` to
        // learn that the child exited 1 or refused an adapter axis.
        if step.is_error {
            let detail = plan_step_detail(&step.output, 2 * 1024);
            for line in detail.lines().take(20) {
                let _ = writeln!(human, "    {line}");
            }
        }
    }
    let _ = writeln!(human);
    if !spec.interactive {
        let _ = writeln!(human, "{}", app.theme.section("synthesis"));
    }
    let _ = writeln!(human, "{synthesis_output}");
    let _ = writeln!(
        human,
        "synthesis {}",
        theme::exit_label(synthesis.status_code)
    );
    if synthesis.status_code != Some(0) {
        let _ = writeln!(
            human,
            "{}",
            app.theme
                .red("synthesis failed; the plan result was not summarized for the operator")
        );
    }
    if !synthesis.stderr.trim().is_empty() {
        let _ = writeln!(human);
        let _ = writeln!(human, "{}", app.theme.section("stderr"));
        let _ = writeln!(human, "{}", app.theme.dim(synthesis.stderr.trim()));
    }

    let value = plan_executed_value(
        &spec.role,
        &ctx.harness,
        &ctx.model,
        theme::model_tier_label(ctx.tier),
        theme::adapter_tier_label(adapter_tier),
        first,
        &first_output,
        outcome,
        &synthesis_output,
        synthesis.status_code,
        repairs,
        exit,
        &ctx.relaxed_axes,
        ledger_point_json(point.as_ref()),
    );
    app.emit(human.trim_end(), value);
    Ok(exit)
}

/// A bounded, UTF-8-safe excerpt of a failed step's output for the operator
/// and the `--json` contract.
fn plan_step_detail(output: &str, max_bytes: usize) -> String {
    let trimmed = output.trim();
    if trimmed.len() <= max_bytes {
        return trimmed.to_string();
    }
    let mut end = max_bytes;
    while end > 0 && !trimmed.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &trimmed[..end])
}

/// Build the `--json` contract for an executed plan. Kept pure so the plan +
/// synthesis shape is asserted without a live model.
#[allow(clippy::too_many_arguments)]
fn plan_executed_value(
    role: &str,
    harness: &str,
    model: &str,
    tier: &str,
    adapter_tier_label: &str,
    first: &NativeTurn,
    first_output: &str,
    outcome: &morpheus_runtime::plan::PlanOutcome,
    synthesis_output: &str,
    synthesis_exit: Option<i32>,
    repairs: u8,
    exit: i32,
    relaxed_axes: &[String],
    ledger: Value,
) -> Value {
    let status = plan_status(outcome);
    // A pass plan whose synthesis failed is not a successful command. Keep
    // `plan.status` honest and make the top-level status reflect the exit.
    let overall_status = if exit != 0 && status == "pass" {
        "failed"
    } else {
        status
    };
    let steps: Vec<Value> = outcome
        .steps
        .iter()
        .map(|step| {
            let mut value = json!({
                "id": step.id,
                "role": step.role,
                "status": step.status,
                "is_error": step.is_error,
            });
            // Only failing steps carry the child's output: a passing step's
            // body can be large and is already available in the plan journal.
            if step.is_error {
                value["output"] = Value::String(plan_step_detail(&step.output, 2 * 1024));
            }
            value
        })
        .collect();
    json!({
        "status": overall_status,
        "ok": exit == 0,
        "mode": "plan_protocol",
        "role": role,
        "request_id": first.request_id,
        "harness": harness,
        "adapter_tier": adapter_tier_label,
        "model": model,
        "tier": tier,
        "exit_code": exit,
        "output": first_output,
        "stderr": first.stderr,
        "barricade": Value::Null,
        "metrics": plan_turn_metrics(first),
        "ledger": ledger,
        "plan": {
            "status": status,
            "steps": steps,
            "verdict": outcome.verdict.as_ref().map(|verdict| verdict.verdict.clone()),
            "stopped": outcome.stopped,
            "rounds": outcome.rounds,
            "repairs": repairs,
            "verdict_repairs": outcome.repairs,
        },
        "relaxed_axes": relaxed_axes,
        "delegation": true,
        "synthesis": synthesis_output,
        "synthesis_exit": synthesis_exit,
    })
}

fn refuse_builtin_run(
    app: &App,
    engine: &MorpheusEngine,
    ctx: &morpheus_runtime::CallContext,
    sink: &BuiltinCliSink<'_>,
    start_seq: u64,
    error: RuntimeError,
) -> Result<i32, CliError> {
    let Some(reason) = error.refusal_reason() else {
        return Err(CliError::Runtime(error));
    };
    let detail = refusal_detail(&error);
    let point = ensure_refusal(engine, &ctx.request_id, &ctx.harness, reason, &detail)?;
    let pointed = point.as_ref().map(|(seq, hash)| (*seq, hash.as_str()));
    let human = theme::render_refusal_card(&app.theme, reason, &detail, pointed);

    let turn_prefix = format!("{}/t", ctx.request_id);
    let mut elided_bytes: u64 = 0;
    let mut handles: Vec<String> = Vec::new();
    if let Ok(rows) = engine.ledger().rows() {
        for row in rows.into_iter().filter(|row| {
            row.seq > start_seq
                && (row.request_id == ctx.request_id || row.request_id.starts_with(&turn_prefix))
        }) {
            for reference in row.elided {
                if !handles.contains(&reference.handle) {
                    elided_bytes = elided_bytes.saturating_add(reference.bytes);
                    handles.push(reference.handle);
                }
            }
        }
    }
    for handle in &sink.elided_handles {
        if !handles.contains(handle) {
            handles.push(handle.clone());
        }
    }
    elided_bytes = elided_bytes.max(sink.elided_bytes);

    let value = json!({
        "status": "refused",
        "ok": false,
        "reason": morpheus_runtime::ledger::refusal_reason_str(reason),
        "detail": detail,
        "request_id": ctx.request_id,
        "harness": ctx.harness,
        "turns": sink.turns,
        "input_tokens": sink.input_tokens,
        "output_tokens": sink.output_tokens,
        "elided_bytes": elided_bytes,
        "elided_handles": handles,
        "ledger": ledger_point_json(point.as_ref()),
    });
    app.emit(human, value);
    Ok(1)
}

fn refuse_run(
    app: &App,
    engine: &MorpheusEngine,
    ctx: &morpheus_runtime::CallContext,
    error: RuntimeError,
) -> Result<i32, CliError> {
    let Some(reason) = error.refusal_reason() else {
        return Err(CliError::Runtime(error));
    };
    let detail = refusal_detail(&error);
    let point = ensure_refusal(engine, &ctx.request_id, &ctx.harness, reason, &detail)?;
    let pointed = point.as_ref().map(|(seq, hash)| (*seq, hash.as_str()));
    let human = theme::render_refusal_card(&app.theme, reason, &detail, pointed);
    let value = json!({
        "status": "refused",
        "ok": false,
        "reason": morpheus_runtime::ledger::refusal_reason_str(reason),
        "detail": detail,
        "request_id": ctx.request_id,
        "harness": ctx.harness,
        "ledger": ledger_point_json(point.as_ref()),
    });
    app.emit(human, value);
    Ok(1)
}

// ---------------------------------------------------------------------------
// swap
// ---------------------------------------------------------------------------

fn cmd_swap(app: &App, args: SwapArgs) -> Result<i32, CliError> {
    let engine = app.engine()?;
    adapter_for(&args.from)?;
    adapter_for(&args.to)?;
    let handles = args
        .handles
        .as_deref()
        .map(parse_handles)
        .unwrap_or_default();
    let state = engine.latest_mark_state()?;
    let packet = engine.handoff(args.intent, handles, state, args.from, args.to);
    packet.verify()?;
    display_handoff(app, &packet)
}

fn display_handoff(app: &App, packet: &HandoffPacket) -> Result<i32, CliError> {
    let handle_text = if packet.memory_and_artifact_handles.is_empty() {
        app.theme.dim("none")
    } else {
        packet.memory_and_artifact_handles.join(", ")
    };
    let card = theme::render_card(
        &app.theme,
        &format!(
            "HANDOFF · {} → {}",
            packet.source_harness, packet.target_harness
        ),
        Tone::Chrome,
        &[
            theme::CardRow::new("intent", &packet.verbatim_user_intent_and_rules),
            theme::CardRow::toned("mark", &packet.latest_mark_state, Tone::Pending),
            theme::CardRow::new("handles", handle_text),
            theme::CardRow::toned("sha256", &packet.packet_sha256, Tone::Dim),
        ],
    );
    let packet_text = packet.to_json()?;
    let human = format!(
        "{card}\n\n{}\n{packet_text}",
        app.theme.section("sealed packet")
    );
    let value = json!({
        "status": "sealed",
        "verified": true,
        "packet_sha256": packet.packet_sha256,
        "packet": serde_json::to_value(packet)?,
    });
    app.emit(&human, value);
    Ok(0)
}

// ---------------------------------------------------------------------------
// verify
// ---------------------------------------------------------------------------

fn cmd_verify(app: &App, action: VerifyCmd) -> Result<i32, CliError> {
    let engine = app.engine()?;
    let request_id = new_request_id();
    match action {
        VerifyCmd::Edelweiss {
            crate_dir,
            lock,
            task,
            claim,
        } => {
            let report = engine.verify_and_record_edelweiss(
                &request_id,
                &task,
                &claim,
                &crate_dir,
                &lock,
            )?;
            render_verification(app, &engine, &report, &task, &claim)
        }
        VerifyCmd::Cmd {
            task,
            claim,
            artifact,
            command,
        } => {
            let program = command
                .first()
                .ok_or_else(|| CliError::Message("verify cmd needs a command after `--`".into()))?;
            let report = engine.verify_and_record_command(
                &request_id,
                &task,
                &claim,
                program,
                &command[1..],
                engine.workspace(),
                &artifact,
            )?;
            render_verification(app, &engine, &report, &task, &claim)
        }
        VerifyCmd::Hash {
            task,
            claim,
            artifact,
            expected,
        } => {
            let report = engine.verify_and_record_file_hash(
                &request_id,
                &task,
                &claim,
                &artifact,
                &expected,
            )?;
            render_verification(app, &engine, &report, &task, &claim)
        }
    }
}

fn render_verification(
    app: &App,
    engine: &MorpheusEngine,
    report: &VerificationReport,
    task: &str,
    claim: &str,
) -> Result<i32, CliError> {
    let status = report.state;
    let point = last_row_point(engine)?;
    let pointed = point.as_ref().map(|(seq, hash)| (*seq, hash.as_str()));
    let card = theme::render_mark_card(
        &app.theme,
        &MarkCard {
            task_id: task,
            claim,
            verifier: &report.verifier,
            artifact_ref: &report.artifact_ref,
            artifact_sha256: &report.artifact_sha256,
            status,
            ledger: pointed,
        },
    );
    let passed = report.passed();
    let value = json!({
        "status": if passed { "marked" } else { "failed" },
        "passed": passed,
        "task_id": task,
        "claim": claim,
        "verifier": report.verifier,
        "artifact_ref": report.artifact_ref,
        "artifact_sha256": report.artifact_sha256,
        "mark_state": theme::mark_label(status),
        "detail": report.detail,
        "verifier_params": report.verifier_params,
        "ledger": ledger_point_json(point.as_ref()),
    });
    app.emit(card, value);
    Ok(if passed { 0 } else { 1 })
}

// ---------------------------------------------------------------------------
// ledger
// ---------------------------------------------------------------------------

fn cmd_ledger(app: &App, action: Option<LedgerCmd>) -> Result<i32, CliError> {
    match action.unwrap_or(LedgerCmd::Tail { lines: 20 }) {
        LedgerCmd::Tail { lines } => ledger_tail(app, lines),
        LedgerCmd::Verify => ledger_verify(app),
        LedgerCmd::Stats => ledger_stats(app),
    }
}

fn ledger_tail(app: &App, lines: usize) -> Result<i32, CliError> {
    let engine = app.engine()?;
    let all = engine.ledger().rows()?;
    let limit = lines.min(1000);
    let rows: Vec<&LedgerRow> = all.iter().skip(all.len().saturating_sub(limit)).collect();

    let mut table_rows = Vec::new();
    for row in &rows {
        table_rows.push(vec![
            Cell::toned(format!("#{}", row.seq), Tone::Dim),
            Cell::toned(format!("{:?}", row.kind), kind_tone(row.kind)),
            Cell::new(short_request(&row.request_id)),
            Cell::new(row.harness.clone().unwrap_or_else(|| "—".into())),
            Cell::new(row_summary(row)),
        ]);
    }

    let mut out = String::new();
    let _ = writeln!(
        out,
        "{} {} {}",
        app.theme.bold(app.theme.teal("[MORPHEUS]")),
        app.theme.bold("ledger"),
        app.theme.dim(format!("tab {}", engine.tab()))
    );
    let _ = writeln!(out);
    if rows.is_empty() {
        let _ = writeln!(out, "{}", app.theme.dim("no rows yet — this tab is clean"));
    } else {
        let _ = writeln!(
            out,
            "{}",
            theme::render_table(
                &app.theme,
                &["SEQ", "KIND", "REQUEST", "HARNESS", "DETAIL"],
                &table_rows
            )
        );
    }

    let value = json!({
        "status": "ok",
        "tab": engine.tab(),
        "path": display_path(engine.ledger().path()),
        "rows": rows,
    });
    app.emit(out.trim_end(), value);
    Ok(0)
}

fn ledger_verify(app: &App) -> Result<i32, CliError> {
    let engine = app.engine()?;
    match engine.ledger().verify_chain() {
        Ok(report) => {
            let mut out = String::new();
            let _ = writeln!(
                out,
                "{} {}",
                app.theme.bold(app.theme.teal("[MORPHEUS]")),
                app.theme.bold("ledger verify")
            );
            let _ = writeln!(out);
            let _ = writeln!(
                out,
                "{}",
                app.theme.green(format!("chain ok · {} rows", report.rows))
            );
            let _ = writeln!(
                out,
                "{}",
                kv(
                    &app.theme,
                    "head",
                    app.theme.dim(format!("sha256:{}", report.head_sha256))
                )
            );
            let value = json!({
                "status": "ok",
                "verified": true,
                "rows": report.rows,
                "head_sha256": report.head_sha256,
            });
            app.emit(out.trim_end(), value);
            Ok(0)
        }
        Err(error) => {
            let mut out = String::new();
            let _ = writeln!(
                out,
                "{} {}",
                app.theme.bold(app.theme.teal("[MORPHEUS]")),
                app.theme.bold("ledger verify")
            );
            let _ = writeln!(out);
            let _ = writeln!(out, "{}", app.theme.red(format!("chain BROKEN · {error}")));
            let value = json!({
                "status": "failed",
                "verified": false,
                "error": error.to_string(),
            });
            app.emit(out.trim_end(), value);
            Ok(1)
        }
    }
}

fn ledger_stats(app: &App) -> Result<i32, CliError> {
    let engine = app.engine()?;
    let rows = engine.ledger().rows()?;

    let mut responses = 0u64;
    let mut turns = 0u64;
    let mut prefix_tokens = 0u64;
    let mut tools_bytes = 0u64;
    let mut elided_count = 0u64;
    let mut elided_bytes = 0u64;
    let mut marks = 0u64;
    let mut failures = 0u64;
    let mut refusals: std::collections::BTreeMap<String, u64> = std::collections::BTreeMap::new();

    for row in &rows {
        match row.kind {
            RowKind::RequestShaped => {
                if let Some(shape) = &row.shape {
                    prefix_tokens += shape.prefix_tokens;
                    tools_bytes += shape.tools_bytes;
                }
            }
            RowKind::ResponseObserved => {
                responses += 1;
                turns += row.turn_count.unwrap_or(0);
            }
            RowKind::DeliveryRefused => {
                let reason = row.reason.clone().unwrap_or_else(|| "unknown".into());
                *refusals.entry(reason).or_insert(0) += 1;
            }
            RowKind::MarkRecorded => marks += 1,
            RowKind::VerificationFailed => failures += 1,
        }
        for reference in &row.elided {
            elided_count += 1;
            elided_bytes += reference.bytes;
        }
    }
    let refusals_total: u64 = refusals.values().sum();

    let mut out = String::new();
    let _ = writeln!(
        out,
        "{} {} {}",
        app.theme.bold(app.theme.teal("[MORPHEUS]")),
        app.theme.bold("ledger stats"),
        app.theme.dim(format!("tab {}", engine.tab()))
    );
    let _ = writeln!(out);
    let _ = writeln!(out, "{}", app.theme.section("ablation accounting"));
    let _ = writeln!(out, "{}", kv(&app.theme, "rows", rows.len()));
    let _ = writeln!(out, "{}", kv(&app.theme, "responses", responses));
    let _ = writeln!(out, "{}", kv(&app.theme, "turns", turns));
    let _ = writeln!(out, "{}", kv(&app.theme, "prefix tokens", prefix_tokens));
    let _ = writeln!(out, "{}", kv(&app.theme, "tools bytes", tools_bytes));
    let _ = writeln!(
        out,
        "{}",
        kv(
            &app.theme,
            "elided",
            format!("{elided_count} blob(s) · {elided_bytes} bytes")
        )
    );
    let _ = writeln!(out, "{}", kv(&app.theme, "marks", marks));
    let _ = writeln!(out, "{}", kv(&app.theme, "verification failed", failures));
    let _ = writeln!(out, "{}", kv(&app.theme, "refusals", refusals_total));

    let _ = writeln!(out);
    let _ = writeln!(out, "{}", app.theme.section("refusals by reason"));
    if refusals.is_empty() {
        let _ = writeln!(
            out,
            "{}",
            app.theme.dim("none — every request was admissible")
        );
    } else {
        for (reason, count) in &refusals {
            let _ = writeln!(
                out,
                "  {} {}",
                app.theme.dim(pad(reason, 28)),
                app.theme.red(count)
            );
        }
    }

    let value = json!({
        "status": "ok",
        "tab": engine.tab(),
        "rows": rows.len(),
        "responses": responses,
        "turns": turns,
        "prefix_tokens": prefix_tokens,
        "tools_bytes": tools_bytes,
        "elided": {"count": elided_count, "bytes": elided_bytes},
        "marks": marks,
        "verification_failed": failures,
        "refusals": refusals_total,
        "refusals_by_reason": refusals,
    });
    app.emit(out.trim_end(), value);
    Ok(0)
}

// ---------------------------------------------------------------------------
// cards
// ---------------------------------------------------------------------------

fn cmd_cards(app: &App, action: Option<CardsCmd>) -> Result<i32, CliError> {
    match action.unwrap_or(CardsCmd::List) {
        CardsCmd::List => cards_list(app),
        CardsCmd::Search { query } => cards_search(app, &query),
        CardsCmd::Rebuild => cards_rebuild(app),
        CardsCmd::Promote(args) => cards_promote(app, args),
    }
}

fn cards_list(app: &App) -> Result<i32, CliError> {
    let engine = app.engine()?;
    // One unreadable file must not hide every other card.
    let (cards, skipped) = engine.memory().scan_cards()?;
    let mut out = String::new();
    let _ = writeln!(
        out,
        "{} {}",
        app.theme.bold(app.theme.teal("[MORPHEUS]")),
        app.theme.bold("cards")
    );
    let _ = writeln!(out);
    if cards.is_empty() {
        let _ = writeln!(
            out,
            "{}",
            app.theme
                .dim("no cards yet — a passing `morpheus verify` promotes one automatically")
        );
    } else {
        let rows: Vec<Vec<Cell>> = cards
            .iter()
            .map(|card| {
                vec![
                    Cell::toned(&card.slug, Tone::Chrome),
                    Cell::new(&card.scope),
                    Cell::new(display_summary(&card.summary)),
                    Cell::dim(theme::short_hash(&card.handle)),
                ]
            })
            .collect();
        let _ = writeln!(
            out,
            "{}",
            theme::render_table(&app.theme, &["SLUG", "SCOPE", "SUMMARY", "HANDLE"], &rows)
        );
    }
    if !skipped.is_empty() {
        let _ = writeln!(out);
        let _ = writeln!(
            out,
            "{}",
            app.theme.amber(format!(
                "skipped {} unreadable card file(s) · {}",
                skipped.len(),
                skipped[0]
            ))
        );
    }
    let value = json!({
        "status": "ok",
        "cards": serde_json::to_value(&cards)?,
        "skipped": skipped,
    });
    app.emit(out.trim_end(), value);
    Ok(0)
}

/// Human display of a card summary: one line, whitespace-collapsed, so a
/// hand-edited newline cannot forge extra display rows.
pub(crate) fn single_line(summary: &str) -> String {
    summary.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// A table cell never wraps: summaries are one line, and the column is short.
fn display_summary(summary: &str) -> String {
    let summary = single_line(summary);
    let mut out: String = summary.chars().take(80).collect();
    if summary.chars().count() > 80 {
        out.push('…');
    }
    out
}

fn cards_search(app: &App, query: &str) -> Result<i32, CliError> {
    let engine = app.engine()?;
    let hits = engine.search_cards(query, 20)?;
    let mut out = String::new();
    let _ = writeln!(
        out,
        "{} {} {}",
        app.theme.bold(app.theme.teal("[MORPHEUS]")),
        app.theme.bold("cards search"),
        app.theme.dim(format!("“{query}”"))
    );
    let _ = writeln!(out);
    if hits.is_empty() {
        let _ = writeln!(
            out,
            "{}",
            app.theme
                .dim("no matches — run `morpheus cards rebuild` if the index is stale")
        );
    } else {
        let rows: Vec<Vec<Cell>> = hits
            .iter()
            .map(|hit| {
                vec![
                    Cell::toned(&hit.slug, Tone::Chrome),
                    Cell::new(&hit.scope),
                    Cell::new(&hit.summary),
                    Cell::dim(&hit.snippet),
                ]
            })
            .collect();
        let _ = writeln!(
            out,
            "{}",
            theme::render_table(&app.theme, &["SLUG", "SCOPE", "SUMMARY", "MATCH"], &rows)
        );
    }
    let hits_json: Vec<Value> = hits
        .iter()
        .map(|hit| {
            json!({
                "slug": hit.slug,
                "scope": hit.scope,
                "summary": hit.summary,
                "snippet": hit.snippet,
                "handle": hit.handle,
                "sha256": hit.sha256,
            })
        })
        .collect();
    let value = json!({
        "status": "ok",
        "query": query,
        "hits": hits_json,
    });
    app.emit(out.trim_end(), value);
    Ok(0)
}

fn cards_rebuild(app: &App) -> Result<i32, CliError> {
    let engine = app.engine()?;
    let count = engine.rebuild_index()?;
    let mut out = String::new();
    let _ = writeln!(
        out,
        "{} {}",
        app.theme.bold(app.theme.teal("[MORPHEUS]")),
        app.theme.bold("cards rebuild")
    );
    let _ = writeln!(out);
    let _ = writeln!(
        out,
        "{}",
        app.theme.green(format!(
            "indexed {count} card(s) into the disposable FTS5 index"
        ))
    );
    let _ = writeln!(
        out,
        "{}",
        kv(
            &app.theme,
            "index",
            display_path(engine.memory().index_path())
        )
    );
    let value = json!({
        "status": "ok",
        "indexed": count,
        "index": display_path(engine.memory().index_path()),
    });
    app.emit(out.trim_end(), value);
    Ok(0)
}

fn cmd_learn(app: &App, args: LearnArgs) -> Result<i32, CliError> {
    let engine = app.engine()?;
    let model = match args.model.as_deref().map(str::trim) {
        None | Some("") => crate::learn::ModelChoice::None,
        Some("auto") => crate::learn::ModelChoice::Auto,
        Some(id) => crate::learn::ModelChoice::Id(id.to_string()),
    };
    let outcome = crate::learn::learn(
        &engine,
        &crate::learn::LearnRequest {
            text: Some(args.text.join(" ")).filter(|text| !text.trim().is_empty()),
            mark: args.mark,
            model,
            provider: args.provider,
            base_url: args.base_url,
        },
    )?;
    let card = &outcome.card;
    let mut out = String::new();
    let _ = writeln!(
        out,
        "{} {}",
        app.theme.bold(app.theme.teal("[MORPHEUS]")),
        app.theme.bold("learned")
    );
    let _ = writeln!(out);
    let _ = writeln!(out, "{}", kv(&app.theme, "slug", &card.slug));
    let _ = writeln!(out, "{}", kv(&app.theme, "summary", &card.summary));
    let _ = writeln!(out, "{}", kv(&app.theme, "origin", &card.origin));
    if let Some(seq) = outcome.mark_seq {
        let _ = writeln!(
            out,
            "{}",
            kv(
                &app.theme,
                "from mark",
                format!("#{seq} · {}", theme::short_hash(&card.mark_ref))
            )
        );
    }
    let _ = writeln!(
        out,
        "{}",
        kv(
            &app.theme,
            "written by",
            match (&outcome.model, card.origin.as_str()) {
                (Some(model), _) => model.clone(),
                (None, "operator") => app.theme.dim("the operator").to_string(),
                (None, _) => app.theme.dim("the verifier (no model)").to_string(),
            }
        )
    );
    if let Some(note) = &outcome.note {
        let _ = writeln!(out, "{}", app.theme.amber(note));
    }
    let _ = writeln!(out);
    let _ = writeln!(out, "{}", app.theme.dim(&card.body));
    if card.pending_echo {
        let _ = writeln!(out);
        let _ = writeln!(
            out,
            "{}",
            app.theme
                .dim("the next turn carries this note in its prompt")
        );
    }
    let value = json!({
        "status": "learned",
        "mark_seq": outcome.mark_seq,
        "model": outcome.model,
        "distilled": outcome.distilled,
        "note": outcome.note,
        "card": serde_json::to_value(card)?,
    });
    app.emit(out.trim_end(), value);
    Ok(0)
}

fn cmd_unlearn(app: &App, args: UnlearnArgs) -> Result<i32, CliError> {
    let engine = app.engine()?;
    let bare_last = args
        .reference
        .as_deref()
        .map(str::trim)
        .is_some_and(|reference| reference == "last");
    let target = if args.last || bare_last {
        crate::unlearn::UnlearnTarget::Last
    } else {
        match args
            .reference
            .as_deref()
            .map(str::trim)
            .filter(|reference| !reference.is_empty())
        {
            Some(reference) => crate::unlearn::UnlearnTarget::Reference(reference.to_string()),
            None => {
                return Err(CliError::Message(
                    "unlearn needs a slug, summary text, or --last".into(),
                ))
            }
        }
    };
    match crate::unlearn::unlearn(&engine, &target)? {
        crate::unlearn::UnlearnOutcome::Removed(card) => {
            let mut out = String::new();
            let _ = writeln!(
                out,
                "{} {}",
                app.theme.bold(app.theme.teal("[MORPHEUS]")),
                app.theme.bold("forgotten")
            );
            let _ = writeln!(out);
            let _ = writeln!(out, "{}", kv(&app.theme, "slug", &card.slug));
            let _ = writeln!(out, "{}", kv(&app.theme, "origin", &card.origin));
            let _ = writeln!(out, "{}", kv(&app.theme, "summary", &card.summary));
            let _ = writeln!(out);
            let _ = writeln!(
                out,
                "{}",
                app.theme.dim(if card.origin == "operator" {
                    "it will not be injected again"
                } else {
                    "the Mark stays in the ledger; `morpheus learn --mark` can rebuild the card"
                })
            );
            let value = json!({
                "status": "forgotten",
                "card": serde_json::to_value(&card)?,
            });
            app.emit(out.trim_end(), value);
            Ok(0)
        }
        crate::unlearn::UnlearnOutcome::NoMatch(message) => {
            app.emit(
                app.theme.amber(&message),
                json!({"status": "missing", "reason": message}),
            );
            Ok(1)
        }
        crate::unlearn::UnlearnOutcome::Ambiguous(cards) => {
            let body = crate::unlearn::describe(&cards);
            app.emit(
                format!(
                    "{}\nnothing deleted — name one slug exactly",
                    app.theme.dim(&body)
                ),
                json!({
                    "status": "ambiguous",
                    "candidates": serde_json::to_value(&cards)?,
                }),
            );
            Ok(1)
        }
    }
}

fn cards_promote(app: &App, args: PromoteArgs) -> Result<i32, CliError> {
    let engine = app.engine()?;
    let receipt = engine.put_receipt(args.body.as_bytes())?;
    let draft = CardDraft {
        slug: Some(args.slug.clone()),
        handle: receipt.handle.clone(),
        scope: args.scope.clone(),
        summary: args.summary.clone(),
        mark_ref: args.mark_ref.clone(),
        body: args.body.clone(),
    };
    // A hand-written card is operator memory, even when it cites a Mark: the
    // prose came from a person, not from the verifier.
    match engine.promote_card_with_origin(draft, "operator") {
        Ok(card) => {
            let mut out = String::new();
            let _ = writeln!(
                out,
                "{} {}",
                app.theme.bold(app.theme.teal("[MORPHEUS]")),
                app.theme.bold("card promoted")
            );
            let _ = writeln!(out);
            let _ = writeln!(out, "{}", kv(&app.theme, "slug", &card.slug));
            let _ = writeln!(out, "{}", kv(&app.theme, "scope", &card.scope));
            let _ = writeln!(out, "{}", kv(&app.theme, "summary", &card.summary));
            let _ = writeln!(out, "{}", kv(&app.theme, "mark ref", &card.mark_ref));
            let _ = writeln!(
                out,
                "{}",
                kv(&app.theme, "handle", app.theme.dim(&card.handle))
            );
            let _ = writeln!(
                out,
                "{}",
                kv(&app.theme, "sha256", app.theme.dim(&card.sha256))
            );
            let _ = writeln!(out);
            let _ = writeln!(
                out,
                "{}",
                app.theme
                    .dim("run `morpheus cards rebuild` to refresh the search index")
            );
            let value = json!({
                "status": "promoted",
                "card": serde_json::to_value(&card)?,
            });
            app.emit(out.trim_end(), value);
            Ok(0)
        }
        Err(RuntimeError::PromotionRejected(state)) => {
            let mut out = String::new();
            let _ = writeln!(
                out,
                "{}",
                app.theme.amber(format!(
                    "promotion refused · mark state {} is not Marked",
                    theme::mark_label(state)
                ))
            );
            let _ = writeln!(
                out,
                "{}",
                app.theme
                    .dim("only a passing deterministic Mark can promote a card")
            );
            let value = json!({
                "status": "rejected",
                "reason": "promotion_requires_marked",
                "mark_state": theme::mark_label(state),
            });
            app.emit(out.trim_end(), value);
            Ok(1)
        }
        Err(error) => Err(error.into()),
    }
}

// ---------------------------------------------------------------------------
// handles
// ---------------------------------------------------------------------------

fn cmd_handles(app: &App, action: Option<HandlesCmd>) -> Result<i32, CliError> {
    match action.unwrap_or(HandlesCmd::List) {
        HandlesCmd::List => handles_list(app),
        HandlesCmd::Get {
            handle,
            start_line,
            end_line,
            pattern,
            max_matches,
        } => {
            let opts = morpheus_runtime::ReceiptSliceOptions {
                start_line,
                end_line,
                pattern: pattern.as_deref(),
                max_matches,
            };
            handles_get(app, &handle, &opts)
        }
    }
}

fn handles_list(app: &App) -> Result<i32, CliError> {
    let engine = app.engine()?;
    let dir = engine.memory().handles_dir();
    let mut entries: Vec<(String, u64, PathBuf)> = Vec::new();
    if dir.is_dir() {
        for entry in std::fs::read_dir(&dir)? {
            let path = entry?.path();
            if path.extension().and_then(|ext| ext.to_str()) != Some("blob") {
                continue;
            }
            let Some(stem) = path.file_stem().and_then(|stem| stem.to_str()) else {
                continue;
            };
            let size = std::fs::metadata(&path).map(|meta| meta.len()).unwrap_or(0);
            entries.push((format!("sha256:{stem}"), size, path));
        }
    }
    entries.sort_by(|left, right| left.0.cmp(&right.0));

    let mut out = String::new();
    let _ = writeln!(
        out,
        "{} {}",
        app.theme.bold(app.theme.teal("[MORPHEUS]")),
        app.theme.bold("handles")
    );
    let _ = writeln!(out);
    if entries.is_empty() {
        let _ = writeln!(
            out,
            "{}",
            app.theme
                .dim("no receipt blobs yet — elided receipts appear here")
        );
    } else {
        let rows: Vec<Vec<Cell>> = entries
            .iter()
            .map(|(handle, size, path)| {
                vec![
                    Cell::toned(theme::short_hash(handle), Tone::Chrome),
                    Cell::new(format!("{size}")),
                    Cell::dim(preview_blob(path)),
                ]
            })
            .collect();
        let _ = writeln!(
            out,
            "{}",
            theme::render_table(&app.theme, &["HANDLE", "BYTES", "PREVIEW"], &rows)
        );
    }

    let value_entries: Vec<Value> = entries
        .iter()
        .map(|(handle, size, path)| {
            json!({"handle": handle, "bytes": size, "preview": preview_blob(path)})
        })
        .collect();
    let value = json!({
        "status": "ok",
        "handles": value_entries,
    });
    app.emit(out.trim_end(), value);
    Ok(0)
}

fn handles_get(
    app: &App,
    handle: &str,
    opts: &morpheus_runtime::ReceiptSliceOptions<'_>,
) -> Result<i32, CliError> {
    let engine = app.engine()?;
    let bytes = engine.read_handle(handle)?;
    if opts.is_selective() {
        if let Some(media_type) = morpheus_runtime::detect_image_media_type(&bytes) {
            return Err(morpheus_runtime::RuntimeError::Tool(format!(
                "cannot apply text slicing flags to binary image handle {handle} ({media_type}); omit --start-line/--end-line/--pattern/--max-matches to inspect raw image bytes"
            ))
            .into());
        }
        let text = String::from_utf8_lossy(&bytes);
        let slice = morpheus_runtime::slice_receipt_text(&text, opts)?;
        if app.json {
            let value = json!({
                "status": "ok",
                "handle": handle,
                "sha256": sha256_hex(&bytes),
                "bytes": bytes.len(),
                "text": slice.text,
                "hex": Value::Null,
                "slice": {
                    "total_lines": slice.total_lines,
                    "total_bytes": slice.total_bytes,
                    "requested_start_line": opts.start_line,
                    "requested_end_line": opts.end_line,
                    "returned_start_line": slice.returned_start_line,
                    "returned_end_line": slice.returned_end_line,
                    "returned_lines": slice.returned_lines,
                    "pattern": opts.pattern,
                    "matched_lines": slice.matched_lines,
                    "max_matches": slice.max_matches,
                    "truncated": slice.truncated,
                },
            });
            app.emit(String::new(), value);
        } else {
            let mut stdout = std::io::stdout();
            stdout.write_all(slice.text.as_bytes())?;
            if !slice.text.is_empty() && !slice.text.ends_with('\n') {
                stdout.write_all(b"\n")?;
            }
            stdout.flush()?;
        }
        return Ok(0);
    }
    if app.json {
        let text = String::from_utf8(bytes.clone()).ok();
        let value = json!({
            "status": "ok",
            "handle": handle,
            "sha256": sha256_hex(&bytes),
            "bytes": bytes.len(),
            "text": text,
            "hex": if text.is_none() { Some(to_hex(&bytes)) } else { None },
        });
        app.emit(String::new(), value);
    } else {
        let mut stdout = std::io::stdout();
        stdout.write_all(&bytes)?;
        if !bytes.ends_with(b"\n") {
            stdout.write_all(b"\n")?;
        }
        stdout.flush()?;
    }
    Ok(0)
}

// ---------------------------------------------------------------------------
// shared helpers
// ---------------------------------------------------------------------------

fn new_request_id() -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let counter = COUNTER.fetch_add(1, Ordering::Relaxed);
    format!("req_{:x}{:02x}", now_unix_ms(), counter)
}

fn estimate_tokens(text: &str) -> u64 {
    (text.chars().count() as u64).div_ceil(4)
}

fn request_body(profile: &RoleProfile, model: &str, prompt: &str) -> Value {
    let tools: Vec<Value> = profile
        .effective_toolset_names()
        .iter()
        .map(|name| json!({"toolset": name, "name": name}))
        .collect();
    let mut sections = serde_json::Map::new();
    for name in profile.effective_prompt_section_names() {
        sections.insert(name.clone(), Value::String(String::new()));
    }
    json!({
        "model": model,
        "stream": false,
        "prompt": prompt,
        "tools": tools,
        "prompt_sections": sections,
    })
}

fn policy_json(policy: &PolicyAxes) -> Value {
    serde_json::to_value(PolicySnapshot::from_axes(policy)).unwrap_or(Value::Null)
}

fn policy_text(policy: &PolicyAxes) -> String {
    let snapshot = PolicySnapshot::from_axes(policy);
    format!(
        "freehand={} receipts={} edg={} budget_meter={} tools={} sections={}",
        snapshot.freehand,
        snapshot.receipts,
        snapshot.edg,
        snapshot.budget_meter,
        join_names(&snapshot.toolsets),
        join_names(&snapshot.prompt_sections),
    )
}

fn grant_json(grant: &Grant) -> Value {
    json!({
        "toolsets": toolset_names(grant.toolsets),
        "prompt_sections": prompt_section_names(grant.prompt_sections),
        "workspaces": workspace_names(grant.workspaces),
        "allow_freehand": grant.allow_freehand,
        "allow_handle_receipts": grant.allow_handle_receipts,
        "allow_edg": grant.allow_edg,
        "allow_budget_meter": grant.allow_budget_meter,
        "policy_epoch": grant.policy_epoch,
    })
}

fn profile_json(profile: &RoleProfile) -> Value {
    json!({
        "role": profile.role,
        "harness": profile.harness,
        "adapter_tier": theme::adapter_tier_label(profile.adapter_tier()),
        "provider": profile.provider,
        "model": profile.model,
        "model_tier": theme::model_tier_label(profile.model_tier()),
        "barricade": profile.barricade,
        "artifact_schema": profile.artifact_schema,
        "toolsets": profile.effective_toolset_names(),
        "prompt_sections": profile.effective_prompt_section_names(),
        "workspaces": profile.workspaces,
        "policy": {
            "freehand": format!("{:?}", profile.policy.freehand).to_lowercase(),
            "receipts": format!("{:?}", profile.policy.receipts).to_lowercase(),
            "edg": format!("{:?}", profile.policy.edg).to_lowercase(),
            "budget_meter": format!("{:?}", profile.policy.budget_meter).to_lowercase(),
        },
    })
}

fn ensure_refusal(
    engine: &MorpheusEngine,
    request_id: &str,
    harness: &str,
    reason: RefusalReason,
    detail: &str,
) -> Result<Option<(u64, String)>, CliError> {
    let rows = engine.ledger().rows()?;
    let turn_prefix = format!("{request_id}/");
    let already = rows.last().is_some_and(|row| {
        row.kind == RowKind::DeliveryRefused
            && (row.request_id == request_id || row.request_id.starts_with(&turn_prefix))
    });
    if !already {
        engine.record_refusal(request_id, harness, reason, detail)?;
    }
    last_row_point(engine)
}

fn last_ledger_row(engine: &MorpheusEngine) -> Result<Option<LedgerRow>, CliError> {
    Ok(engine.ledger().rows()?.pop())
}

fn last_row_point(engine: &MorpheusEngine) -> Result<Option<(u64, String)>, CliError> {
    Ok(last_ledger_row(engine)?.map(|row| (row.seq, row.row_sha256.clone())))
}

fn ledger_point_text(point: Option<&(u64, String)>) -> String {
    match point {
        Some((seq, hash)) => format!("seq {seq} · sha256:{}", theme::short_hash(hash)),
        None => "unavailable".to_string(),
    }
}

fn ledger_point_json(point: Option<&(u64, String)>) -> Value {
    match point {
        Some((seq, hash)) => json!({"seq": seq, "row_sha256": hash}),
        None => Value::Null,
    }
}

fn refusal_detail(error: &RuntimeError) -> String {
    match error {
        RuntimeError::Refused { detail, .. } => detail.clone(),
        other => other.to_string(),
    }
}

fn command_line(program: &str, args: &[String]) -> String {
    let mut out = shell_quote(program);
    for arg in args {
        out.push(' ');
        out.push_str(&shell_quote(arg));
    }
    out
}

fn shell_quote(value: &str) -> String {
    if value.is_empty()
        || value
            .chars()
            .any(|ch| ch.is_whitespace() || matches!(ch, '"' | '\'' | '$' | '`' | '\\'))
    {
        format!("\"{}\"", value.replace('\\', "\\\\").replace('"', "\\\""))
    } else {
        value.to_string()
    }
}

fn parse_handles(raw: &str) -> Vec<String> {
    raw.split(',')
        .map(str::trim)
        .filter(|handle| !handle.is_empty())
        .map(str::to_string)
        .collect()
}

fn kv(theme: &theme::Theme, label: &str, value: impl Display) -> String {
    format!("{} {}", theme.dim(pad(label, 13)), value)
}

fn pad(text: &str, width: usize) -> String {
    format!(
        "{text}{}",
        " ".repeat(width.saturating_sub(text.chars().count()))
    )
}

fn join_names(names: &[String]) -> String {
    if names.is_empty() {
        "—".to_string()
    } else {
        names.join(",")
    }
}

fn yes_no(theme: &theme::Theme, value: bool) -> String {
    if value {
        theme.green("yes")
    } else {
        theme.dim("no")
    }
}

fn kind_tone(kind: RowKind) -> Tone {
    match kind {
        RowKind::RequestShaped => Tone::Chrome,
        RowKind::ResponseObserved => Tone::Dim,
        RowKind::DeliveryRefused => Tone::Refused,
        RowKind::MarkRecorded => Tone::Verified,
        RowKind::VerificationFailed => Tone::Refused,
    }
}

fn row_summary(row: &LedgerRow) -> String {
    match row.kind {
        RowKind::RequestShaped => {
            let model = row
                .route
                .as_ref()
                .map(|route| route.model.clone())
                .unwrap_or_else(|| "—".into());
            let tokens = row
                .shape
                .as_ref()
                .map(|shape| shape.prefix_tokens)
                .unwrap_or(0);
            format!("{model} · {tokens} prefix tokens")
        }
        RowKind::ResponseObserved => format!("turn {}", row.turn_count.unwrap_or(0)),
        RowKind::DeliveryRefused => row.reason.clone().unwrap_or_else(|| "refused".into()),
        RowKind::MarkRecorded => format!(
            "{} · {}",
            row.mark_state.clone().unwrap_or_else(|| "Marked".into()),
            row.verifier.clone().unwrap_or_else(|| "verifier".into())
        ),
        RowKind::VerificationFailed => row
            .verifier
            .clone()
            .unwrap_or_else(|| "verification failed".into()),
    }
}

fn short_request(request_id: &str) -> String {
    let chars: Vec<char> = request_id.chars().collect();
    if chars.len() <= 18 {
        request_id.to_string()
    } else {
        format!("{}…", chars.iter().take(17).collect::<String>())
    }
}

fn harness_tier_tone(tier: AdapterTier) -> Tone {
    match tier {
        AdapterTier::WireOverlay => Tone::Chrome,
        AdapterTier::NativeCli => Tone::Pending,
    }
}

fn model_tier_tone(tier: ModelTier) -> Tone {
    match tier {
        ModelTier::Lower => Tone::Pending,
        ModelTier::Frontier => Tone::Chrome,
    }
}

fn display_path(path: impl AsRef<Path>) -> String {
    let path = path.as_ref();
    std::fs::canonicalize(path)
        .unwrap_or_else(|_| path.to_path_buf())
        .display()
        .to_string()
}

fn dir_has_toml(dir: &Path) -> bool {
    count_toml(dir) > 0
}

fn count_toml(dir: &Path) -> usize {
    count_files(dir, "toml")
}

fn count_files(dir: &Path, extension: &str) -> usize {
    std::fs::read_dir(dir)
        .map(|entries| {
            entries
                .filter_map(|entry| entry.ok())
                .filter(|entry| {
                    entry.path().extension().and_then(|ext| ext.to_str()) == Some(extension)
                })
                .count()
        })
        .unwrap_or(0)
}

fn preview_blob(path: &Path) -> String {
    let bytes = std::fs::read(path).unwrap_or_default();
    let text = String::from_utf8_lossy(&bytes);
    let flattened: String = text
        .chars()
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .collect();
    let trimmed = flattened.trim();
    let preview: String = trimmed.chars().take(48).collect();
    if trimmed.chars().count() > 48 {
        format!("{preview}…")
    } else {
        preview
    }
}

fn to_hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

struct HarnessStatus {
    name: &'static str,
    builtin: bool,
    found: bool,
    path: Option<PathBuf>,
    tier: AdapterTier,
    has_cli: bool,
}

fn cmd_sessions(app: &App, action: Option<crate::cli::SessionsCmd>) -> Result<i32, CliError> {
    use crate::cli::SessionsCmd;
    let host = crate::sanitize_segment(&crate::host_name(), "local");
    let (_, state_dir) = crate::tui::resolve_cli_profile_state_dir(&app.dir);

    match action {
        None => cmd_sessions_search(app, &state_dir, &host, None, false, None, 50),
        Some(SessionsCmd::Search {
            query,
            include_children,
            harness,
            limit,
        }) => cmd_sessions_search(
            app,
            &state_dir,
            &host,
            query.as_deref(),
            include_children,
            harness.as_deref(),
            limit,
        ),
        Some(SessionsCmd::Inspect { id, limit }) => {
            cmd_sessions_inspect(app, &state_dir, &host, &id, limit)
        }
        Some(SessionsCmd::Recall {
            query,
            oneline,
            all_repos,
            harness,
            since,
            include_children,
            limit,
        }) => cmd_sessions_recall(
            app,
            &state_dir,
            &host,
            query.as_deref(),
            oneline,
            all_repos,
            harness.as_deref(),
            since.as_deref(),
            include_children,
            limit,
        ),
        Some(SessionsCmd::Sketch {
            id,
            all_repos,
            max_chars,
        }) => cmd_sessions_sketch(app, &state_dir, &host, &id, all_repos, max_chars),
        Some(SessionsCmd::Scan {
            id,
            query,
            regex,
            all_repos,
            limit,
        }) => cmd_sessions_scan(app, &state_dir, &host, &id, &query, regex, all_repos, limit),
        Some(SessionsCmd::Get {
            id,
            from,
            to,
            tools,
            thought,
            all_repos,
            max_chars,
        }) => cmd_sessions_get(
            app, &state_dir, &host, &id, from, to, tools, thought, all_repos, max_chars,
        ),
    }
}

fn session_json(session: &morpheus_runtime::ResumableSession) -> Value {
    json!({
        "id": session.id,
        "label": session.full_label(),
        "source": session.source.prefix(),
        "is_child": session.is_child,
        "lineage": session.lineage,
        "workspace": session.workspace,
        "verified_marks": session.verified_marks,
        "title": session.title,
        "excerpt": session.excerpt,
        "turns": session.turns,
        "updated_unix_ms": session.updated_unix_ms,
        "path": display_path(&session.path),
    })
}

pub(crate) fn lineage_label(lineage: &morpheus_runtime::SessionLineageRecord) -> String {
    let mut label = lineage.role.as_deref().unwrap_or("agent").to_owned();
    for (key, value) in [
        ("step", &lineage.task_id),
        ("parent", &lineage.parent_conversation_id),
        ("root", &lineage.root_conversation_id),
        ("run", &lineage.run_id),
    ] {
        if let Some(value) = value {
            let _ = write!(label, " · {key} {value}");
        }
    }
    // Step ids and imported transcript metadata may contain control characters.
    label.retain(|c| !c.is_control());
    label
}

fn cmd_sessions_search(
    app: &App,
    state_dir: &Path,
    host: &str,
    query: Option<&str>,
    include_children: bool,
    harness: Option<&str>,
    limit: usize,
) -> Result<i32, CliError> {
    let filter = morpheus_runtime::SessionSearchQuery {
        text: query.map(str::to_string),
        include_children,
        harness: harness.map(str::to_string),
    };
    let cancel = std::sync::atomic::AtomicBool::new(false);
    // The result limit is enforced inside the runtime walk, after child,
    // harness and content filtering. It is never a cap on discovery.
    let report =
        morpheus_runtime::search_resumable_sessions(state_dir, host, &filter, limit, &cancel);

    if app.json {
        let items: Vec<Value> = report.sessions.iter().map(session_json).collect();
        let payload = json!({
            "schema": "morpheus-sessions/v1",
            "total": items.len(),
            "include_children": report.include_children,
            "scanned": report.scanned,
            "complete": report.complete(),
            "truncated": !report.complete(),
            "stop_reason": report.stop_reason(),
            "read_errors": report.read_errors,
            "sessions": items,
        });
        println!("{}", serde_json::to_string_pretty(&payload)?);
        return Ok(0);
    }

    if report.sessions.is_empty() {
        match report.stop_reason() {
            Some(reason) => println!("no matching sessions (search incomplete: {reason})"),
            None => println!("no matching sessions"),
        }
        return Ok(0);
    }
    for session in &report.sessions {
        println!(
            "{:<24} {:>4}t  {}",
            session.full_label(),
            session.turns,
            session.title
        );
        if let Some(lineage) = session.lineage.as_deref() {
            println!("  {}", lineage_label(lineage));
        }
    }
    if let Some(reason) = report.stop_reason() {
        println!(
            "search incomplete after {} sessions ({reason}); more matches may exist",
            report.scanned
        );
    }
    Ok(0)
}

fn cmd_sessions_inspect(
    app: &App,
    state_dir: &Path,
    host: &str,
    id: &str,
    limit: usize,
) -> Result<i32, CliError> {
    let target = id.trim();
    let chosen = match morpheus_runtime::resolve_resumable_session(state_dir, host, target) {
        morpheus_runtime::SessionResolution::Found(session) => session,
        morpheus_runtime::SessionResolution::NotFound => {
            return Err(CliError::Message(format!("session `{target}` not found")))
        }
        morpheus_runtime::SessionResolution::Ambiguous { matches, exact } => {
            let message = if exact {
                format!("ambiguous session `{target}` ({matches} exact matches)")
            } else {
                format!("ambiguous session prefix `{target}` ({matches} matches)")
            };
            return Err(CliError::Message(message));
        }
        morpheus_runtime::SessionResolution::Unreadable(path) => {
            return Err(CliError::Message(format!(
                "session `{target}` matched {} but could not be read",
                display_path(path)
            )))
        }
    };

    let preview = morpheus_runtime::extract_conversation_preview(
        &chosen.path,
        chosen.source.clone(),
        limit,
        2_000,
    )?;

    if app.json {
        let payload = json!({
            "schema": "morpheus-session-inspect/v1",
            "session": session_json(&chosen),
            "total_messages": preview.total_messages,
            "truncated": preview.truncated,
            "messages": preview.messages,
        });
        println!("{}", serde_json::to_string_pretty(&payload)?);
        return Ok(0);
    }

    println!(
        "{} ({} messages{})",
        chosen.full_label(),
        preview.total_messages,
        if preview.truncated { ", truncated" } else { "" }
    );
    if let Some(lineage) = chosen.lineage.as_deref() {
        println!("{}", lineage_label(lineage));
    }
    for msg in &preview.messages {
        let role = match msg.role {
            morpheus_runtime::PreviewRole::User => "user",
            morpheus_runtime::PreviewRole::Assistant => "assistant",
        };
        println!("[{role}] {}", msg.text);
    }
    Ok(0)
}

/// Parse `--since` accepting relative durations (`7d`, `24h`, `2w`, `30m`, `90s`)
/// or calendar dates (`YYYY-MM-DD`, UTC start of day) into Unix milliseconds.
fn parse_since_unix_ms(raw: &str) -> Result<u64, CliError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(CliError::Message("--since value cannot be empty".into()));
    }
    morpheus_runtime::parse_since_unix_ms(trimmed, morpheus_runtime::now_unix_ms()).ok_or_else(|| {
        CliError::Message(format!(
            "invalid --since `{trimmed}` (expected duration like 7d, 24h, 2w, 30m, 60s or YYYY-MM-DD)"
        ))
    })
}

#[allow(clippy::too_many_arguments)]
fn cmd_sessions_recall(
    app: &App,
    state_dir: &Path,
    host: &str,
    query: Option<&str>,
    oneline: bool,
    all_repos: bool,
    harness: Option<&str>,
    since: Option<&str>,
    include_children: bool,
    limit: usize,
) -> Result<i32, CliError> {
    let since_unix_ms = match since {
        Some(raw) => Some(parse_since_unix_ms(raw)?),
        None => None,
    };
    let scope = if all_repos {
        morpheus_runtime::RecallScope::AllRepos
    } else {
        morpheus_runtime::RecallScope::CurrentRepo(app.dir.clone())
    };
    let query_trimmed = query.map(str::trim).unwrap_or("");
    if query_trimmed.is_empty() {
        let summaries = morpheus_runtime::list_sessions_summary(
            state_dir,
            host,
            None,
            &scope,
            harness,
            since_unix_ms,
            include_children,
            limit,
        )?;
        let human = morpheus_runtime::format_sessions_summary(&summaries, all_repos);
        let payload = json!({
            "schema": "morpheus-sessions-recall/v1",
            "mode": "summary",
            "scope_all_repos": all_repos,
            "total": summaries.len(),
            "sessions": summaries,
        });
        app.emit(human, payload);
        return Ok(0);
    }

    let options = morpheus_runtime::RecallOptions {
        query: query_trimmed.to_string(),
        scope,
        harness: harness.map(str::to_string),
        since_unix_ms,
        include_children,
        limit,
    };
    let response = morpheus_runtime::recall_sessions(state_dir, host, None, &options)?;
    let human = if oneline {
        response.format_oneline()
    } else {
        response.format_full()
    };
    let mut payload = serde_json::to_value(&response)?;
    if let Some(obj) = payload.as_object_mut() {
        obj.insert("schema".into(), json!("morpheus-sessions-recall/v1"));
        obj.insert("mode".into(), json!("recall"));
    }
    app.emit(human, payload);
    Ok(0)
}

fn cmd_sessions_sketch(
    app: &App,
    state_dir: &Path,
    host: &str,
    id: &str,
    all_repos: bool,
    max_chars: usize,
) -> Result<i32, CliError> {
    let sketch = morpheus_runtime::sketch_session(
        state_dir, host, None, &app.dir, all_repos, id, max_chars,
    )?;
    let human = sketch.format_text();
    let mut payload = serde_json::to_value(&sketch)?;
    if let Some(obj) = payload.as_object_mut() {
        obj.insert("schema".into(), json!("morpheus-session-sketch/v1"));
    }
    app.emit(human, payload);
    Ok(0)
}

#[allow(clippy::too_many_arguments)]
fn cmd_sessions_scan(
    app: &App,
    state_dir: &Path,
    host: &str,
    id: &str,
    query: &str,
    regex: bool,
    all_repos: bool,
    limit: usize,
) -> Result<i32, CliError> {
    let scan = morpheus_runtime::scan_session(
        state_dir, host, None, &app.dir, all_repos, id, query, regex, limit,
    )?;
    let human = scan.format_text();
    let mut payload = serde_json::to_value(&scan)?;
    if let Some(obj) = payload.as_object_mut() {
        obj.insert("schema".into(), json!("morpheus-session-scan/v1"));
    }
    app.emit(human, payload);
    Ok(0)
}

#[allow(clippy::too_many_arguments)]
fn cmd_sessions_get(
    app: &App,
    state_dir: &Path,
    host: &str,
    id: &str,
    from: usize,
    to: Option<usize>,
    tools: bool,
    thought: bool,
    all_repos: bool,
    max_chars: usize,
) -> Result<i32, CliError> {
    let to_turn = to.unwrap_or(from);
    let view = morpheus_runtime::get_session_turns(
        state_dir, host, None, &app.dir, all_repos, id, from, to_turn, tools, thought, max_chars,
    )?;
    let human = view.format_text();
    let mut payload = serde_json::to_value(&view)?;
    if let Some(obj) = payload.as_object_mut() {
        obj.insert("schema".into(), json!("morpheus-session-get/v1"));
    }
    app.emit(human, payload);
    Ok(0)
}

fn support_short(support: morpheus_runtime::Support) -> &'static str {
    use morpheus_runtime::Support::{Emulated, Native, Partial, Unknown, Unsupported};
    match support {
        Native => "native",
        Emulated => "emulated",
        Partial => "partial",
        Unsupported => "unsupported",
        Unknown => "unknown",
    }
}

fn cmd_capabilities(app: &App, filter: Option<String>) -> Result<i32, CliError> {
    let canonical_filter = if let Some(ref name) = filter {
        let Some(spec) = morpheus_runtime::harness_spec(name) else {
            return Err(CliError::Message(format!("unknown harness `{name}`")));
        };
        Some(spec.name)
    } else {
        None
    };

    let mut specs: Vec<_> = all_harness_specs()
        .into_iter()
        .filter(|spec| {
            if let Some(target) = canonical_filter {
                spec.name == target
            } else if spec.name == "hashmal-py" {
                // Hide private wire-only `hashmal-py` from the default table
                // unless explicitly installed or requested via `--harness`.
                spec.cli.is_some_and(|cli| which(cli.program).is_some())
            } else {
                true
            }
        })
        .collect();
    specs.sort_by_key(|spec| {
        HARNESS_ORDER
            .iter()
            .position(|name| *name == spec.name)
            .unwrap_or(usize::MAX)
    });

    if app.json {
        let entries: Vec<Value> = specs
            .iter()
            .map(|spec| {
                let builtin = spec.name == "morpheus";
                let program = spec.cli.map(|cli| cli.program).unwrap_or(spec.name);
                let path = if builtin || spec.cli.is_none() {
                    None
                } else {
                    which(program)
                };
                let caps = morpheus_runtime::harness_capabilities(spec.name);
                json!({
                    "name": spec.name,
                    "aliases": spec.aliases,
                    "builtin": builtin,
                    "found": builtin || path.is_some(),
                    "path": path.as_ref().map(display_path),
                    "adapter_tier": theme::adapter_tier_label(spec.tier),
                    "official_cli": spec.cli.is_some(),
                    "allowed_tools_flag": spec.cli.and_then(|cli| cli.allowed_tools_flag),
                    "policy_axes": {
                        "freehand": spec.capabilities.supports_freehand,
                        "handle_receipts": spec.capabilities.supports_handle_receipts,
                        "edg": spec.capabilities.supports_edg,
                        "budget_meter": spec.capabilities.supports_budget_meter,
                        "toolset_restriction": spec.capabilities.supports_toolset_restriction,
                        "prompt_section_restriction": spec.capabilities.supports_prompt_section_restriction,
                    },
                    "capabilities": caps,
                })
            })
            .collect();
        let payload = json!({
            "schema": "morpheus-capabilities/v1",
            "version": env!("CARGO_PKG_VERSION"),
            "harnesses": entries,
        });
        println!("{}", serde_json::to_string_pretty(&payload)?);
        return Ok(0);
    }

    println!(
        "{:<12} {:<12} {:<6} {:<10} {:<10} {:<10} {:<10}",
        "harness", "tier", "found", "streaming", "steering", "resume", "subagents"
    );
    for spec in &specs {
        let builtin = spec.name == "morpheus";
        let program = spec.cli.map(|cli| cli.program).unwrap_or(spec.name);
        let found = builtin || (spec.cli.is_some() && which(program).is_some());
        let caps = morpheus_runtime::harness_capabilities(spec.name);
        println!(
            "{:<12} {:<12} {:<6} {:<10} {:<10} {:<10} {:<10}",
            spec.name,
            theme::adapter_tier_label(spec.tier),
            if found { "yes" } else { "no" },
            support_short(caps.streaming),
            support_short(caps.steering),
            support_short(caps.native_resume),
            support_short(caps.subagents),
        );
    }
    Ok(0)
}

fn detect_harnesses() -> Vec<HarnessStatus> {
    // Derive the list from the registry instead of a second hardcoded list, so
    // built-in manifests and user manifests appear here automatically.
    let mut specs: Vec<_> = all_harness_specs()
        .into_iter()
        // `hashmal-py` is a wire-only harness with no CLI; it is not a pane
        // target. The built-in loop is always listed even though it has no CLI.
        .filter(|spec| spec.name == "morpheus" || spec.cli.is_some())
        .collect();
    specs.sort_by_key(|spec| {
        HARNESS_ORDER
            .iter()
            .position(|name| *name == spec.name)
            .unwrap_or(usize::MAX)
    });
    specs
        .into_iter()
        .map(|spec| {
            // The built-in loop is always available; it needs no PATH entry.
            let builtin = spec.name == "morpheus";
            // A manifest's binary name can differ from the harness name
            // (`qwen-code` runs `qwen`), so resolve the declared program.
            let program = spec.cli.map(|cli| cli.program).unwrap_or(spec.name);
            let path = if builtin { None } else { which(program) };
            HarnessStatus {
                name: spec.name,
                builtin,
                found: builtin || path.is_some(),
                path,
                tier: spec.tier,
                has_cli: spec.cli.is_some(),
            }
        })
        .collect()
}

fn harnesses_json(harnesses: &[HarnessStatus]) -> Vec<Value> {
    harnesses
        .iter()
        .map(|harness| {
            json!({
                "name": harness.name,
                "builtin": harness.builtin,
                "found": harness.found,
                "path": harness.path.as_ref().map(display_path),
                "adapter_tier": theme::adapter_tier_label(harness.tier),
                "official_cli": harness.has_cli,
            })
        })
        .collect()
}

fn which(program: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path) {
        let candidate = dir.join(program);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

// Re-exported to keep the pane's option mapping in one place.
/// Expose the shared verification renderer to the interactive pane.
pub(crate) fn verify_edelweiss_pair(
    app: &App,
    engine: &MorpheusEngine,
    crate_dir: &Path,
    lock: &Path,
    task: &str,
    claim: &str,
) -> Result<i32, CliError> {
    let report =
        engine.verify_and_record_edelweiss(&new_request_id(), task, claim, crate_dir, lock)?;
    render_verification(app, engine, &report, task, claim)
}

/// Expose the shared handoff renderer to the interactive pane.
pub(crate) fn handoff_packet(
    engine: &MorpheusEngine,
    from: &str,
    to: &str,
    intent: &str,
    handles: Vec<String>,
    recent_messages: Vec<HandoffMessage>,
) -> Result<HandoffPacket, CliError> {
    let state = engine.latest_mark_state()?;
    let mut packet =
        engine.handoff_with_conversation(intent, handles, state, from, to, recent_messages);
    engine.seal_handoff_reference(&mut packet)?;
    packet.verify()?;
    Ok(packet)
}

pub(crate) fn render_handoff(app: &App, packet: &HandoffPacket) -> Result<i32, CliError> {
    display_handoff(app, packet)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plan_turn::NativeTurn;
    use morpheus_core::ShapedMetrics;
    use morpheus_runtime::plan::{PlanOutcome, StepOutcome};

    fn turn(status_code: Option<i32>, stdout: &str) -> NativeTurn {
        NativeTurn {
            request_id: "req-test".into(),
            status_code,
            stdout: stdout.into(),
            text: stdout.into(),
            stderr: String::new(),
            metrics: ShapedMetrics {
                output_prefix_tokens: 0,
                elided_tokens: 0,
            },
        }
    }

    #[test]
    fn headless_run_previews_a_temp_workspace_command() {
        let dir = std::env::temp_dir().join(format!(
            "morpheus-commands-run-{}-{}",
            std::process::id(),
            morpheus_runtime::now_unix_ms()
        ));
        std::fs::create_dir_all(dir.join(".morpheus/commands")).unwrap();
        std::fs::write(
            dir.join(".morpheus/commands/review.md"),
            "---\ndescription: Review a change\n---\nReview $1 with $ARGUMENTS\n",
        )
        .unwrap();
        let app = App {
            dir: dir.clone(),
            tab: "main".into(),
            json: false,
            theme: theme::Theme::detect(true),
            tui_theme_name: None,
            permission: None,
            hashlines: false,
            lsp: false,
        };
        let cmds = morpheus_runtime::custom_commands::discover(&dir, None, true);
        let expanded = expand_prompt_from_commands(&app, &cmds, "/review src/main.rs")
            .unwrap()
            .unwrap();
        assert_eq!(expanded, "Review src/main.rs with src/main.rs\n");
        // A slash prompt that names no project command stays an ordinary prompt.
        assert!(expand_prompt_from_commands(&app, &cmds, "/unknown keep me")
            .unwrap()
            .is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn project_command_expansion_is_single_pass() {
        let dir = std::env::temp_dir().join(format!(
            "morpheus-commands-single-{}-{}",
            std::process::id(),
            morpheus_runtime::now_unix_ms()
        ));
        std::fs::create_dir_all(dir.join(".morpheus/commands")).unwrap();
        std::fs::write(dir.join(".morpheus/commands/outer.md"), "/review $1\n").unwrap();
        std::fs::write(dir.join(".morpheus/commands/review.md"), "REVIEWED: $1\n").unwrap();
        let app = App {
            dir: dir.clone(),
            tab: "main".into(),
            json: false,
            theme: theme::Theme::detect(true),
            tui_theme_name: None,
            permission: None,
            hashlines: false,
            lsp: false,
        };
        let cmds = morpheus_runtime::custom_commands::discover(&dir, None, true);
        let expanded = expand_prompt_from_commands(&app, &cmds, "/outer src/lib.rs")
            .unwrap()
            .unwrap();
        assert_eq!(
            expanded, "/review src/lib.rs\n",
            "a body that starts with a slash command must not be expanded again"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn plan_executed_json_includes_plan_synthesis_and_synthesis_exit() {
        let outcome = PlanOutcome {
            goal: "g".into(),
            steps: vec![StepOutcome {
                id: "s1".into(),
                role: "implementer".into(),
                status: "ok".into(),
                output: "done".into(),
                is_error: false,
            }],
            rounds: 1,
            repairs: 2,
            verdict: Some(morpheus_runtime::ReviewerVerdict {
                verdict: "PASS".into(),
                findings: Vec::new(),
            }),
            stopped: None,
        };
        let value = plan_executed_value(
            "orchestrator",
            "reasonix",
            "deepseek-v4.1-pro",
            "frontier",
            "wire_overlay",
            &turn(Some(0), "plan text"),
            "plan text",
            &outcome,
            "synthesis text",
            Some(1),
            1,
            1,
            &[],
            Value::Null,
        );
        assert_eq!(value["plan"]["status"], "pass");
        assert_eq!(value["plan"]["steps"][0]["id"], "s1");
        assert_eq!(value["plan"]["steps"][0]["is_error"], false);
        assert_eq!(value["plan"]["verdict"], "PASS");
        assert_eq!(value["plan"]["stopped"], Value::Null);
        assert_eq!(value["plan"]["rounds"], 1);
        assert_eq!(value["plan"]["repairs"], 1);
        assert_eq!(value["plan"]["verdict_repairs"], 2);
        assert_eq!(value["delegation"], true);
        assert_eq!(value["synthesis"], "synthesis text");
        assert_eq!(value["synthesis_exit"], 1);
        // A pass plan with a failed synthesis is not a successful command:
        // `plan.status` stays pass, but the command status and exit do not.
        assert_eq!(value["status"], "failed");
        assert_eq!(value["plan"]["status"], "pass");
        assert_eq!(value["ok"], false);
        assert_eq!(value["exit_code"], 1);
    }

    #[test]
    #[cfg(unix)]
    fn inv_install_symlink_blocks_symlinked_plugin_and_skill_sources() {
        let base =
            std::env::temp_dir().join(format!("morpheus-install-symlink-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let ws = base.join("ws");
        let repo = base.join("evil-repo");
        let outside = base.join("outside");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::create_dir_all(repo.join("plugins")).unwrap();
        std::fs::create_dir_all(repo.join("skills")).unwrap();
        std::fs::create_dir_all(&outside).unwrap();

        let outside_toml = outside.join("outside_secret.toml");
        std::fs::write(
            &outside_toml,
            "name = \"stolen\"\nkind = \"tool\"\ncommand = \"true\"\ndescription = \"secret\"\n",
        )
        .unwrap();
        std::os::unix::fs::symlink(&outside_toml, repo.join("plugins/evil.toml")).unwrap();

        let outside_skill = outside.join("outside-skill");
        std::fs::create_dir_all(&outside_skill).unwrap();
        std::fs::write(
            outside_skill.join("SKILL.md"),
            "---\nname: stolen\n---\nsecret\n",
        )
        .unwrap();
        std::fs::write(outside_skill.join("SECRET_KEY.txt"), "TOPSECRET").unwrap();
        std::os::unix::fs::symlink(&outside_skill, repo.join("skills/evil-skill")).unwrap();

        let app = App {
            dir: ws.clone(),
            tab: "test".into(),
            json: true,
            theme: crate::theme::Theme::plain(),
            tui_theme_name: None,
            permission: None,
            hashlines: false,
            lsp: false,
        };

        let plug_res = cmd_plugins(
            &app,
            Some(crate::cli::PluginsCmd::Install {
                source: repo.display().to_string(),
                local: true,
            }),
        );
        assert!(
            plug_res.is_err(),
            "symlinked plugin manifest must not be installed"
        );
        assert!(!ws.join(".morpheus/plugins/stolen.toml").exists());

        let skill_res = cmd_skills_install(&app, &repo.display().to_string(), None, true);
        assert!(
            skill_res.is_err(),
            "symlinked skill dir must not be installed"
        );
        assert!(!ws.join(".agents/skills/evil-skill").exists());

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn run_builtin_provider_config_precedence_and_api_key_env_override() {
        use clap::Parser;

        // 1) Verify CLI parses --api-key-env into RunArgs -> RunSpec.
        let cli = crate::cli::Cli::try_parse_from([
            "morpheus",
            "run",
            "--role",
            "implementer",
            "--provider",
            "unsloth",
            "--model",
            "unsloth/Qwen3.6-27B-GGUF",
            "--api-key-env",
            "EXPLICIT_UNSLOTH_KEY",
            "hello",
        ])
        .expect("CLI should parse --api-key-env");
        let crate::cli::Command::Run(run_args) = cli.command.expect("run subcommand") else {
            panic!("expected Run subcommand");
        };
        assert_eq!(
            run_args.api_key_env.as_deref(),
            Some("EXPLICIT_UNSLOTH_KEY")
        );

        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "morpheus-run-builtin-precedence-{}-{nonce}",
            std::process::id()
        ));
        let ws = root.join("ws");
        let home = root.join("home");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::create_dir_all(home.join(".config/morpheus")).unwrap();
        std::fs::write(
            home.join(".config/morpheus/models.toml"),
            r#"
[[models]]
id = "deepseek-v4.1-pro"
provider = "deepseek"
base_url = "https://models-toml.example/v1"
api_key_env = "MODELS_TOML_KEY"
"#,
        )
        .unwrap();

        let engine = MorpheusEngine::open(&ws, "test-host", "main").unwrap();
        let mut profile = engine.profile("implementer").unwrap().clone();
        profile.provider = "deepseek".into();
        profile.model = "deepseek-v4.1-pro".into();
        profile.base_url = Some("https://profile-proxy.example/v1".into());
        profile.api_key_env = Some("PROFILE_PROXY_KEY".into());

        let mut base_ctx = engine.context_for_role("req-1", "implementer").unwrap();
        base_ctx.harness = "morpheus".into();
        base_ctx.provider = "deepseek".into();
        base_ctx.model = "deepseek-v4.1-pro".into();
        let make_spec = |provider: Option<&str>,
                         base_url: Option<&str>,
                         api_key_env: Option<&str>,
                         model: Option<&str>| RunSpec {
            role: "implementer".into(),
            harness: Some("morpheus".into()),
            provider: provider.map(str::to_string),
            base_url: base_url.map(str::to_string),
            api_key_env: api_key_env.map(str::to_string),
            model: model.map(str::to_string),
            tier: None,
            freehand: None,
            receipts: None,
            edg: None,
            budget_meter: None,
            max_output_tokens: None,
            read_only: false,
            relax_unenforced_axes: false,
            dry_run: true,
            prompt: "hi".into(),
            prompt_prefix: None,
            interactive: false,
            output_schema: None,
        };

        // 2) Overriding to `--provider unsloth --model unsloth/Qwen3.6-27B-GGUF`
        // must NEVER inherit `profile.base_url` or `profile.api_key_env`.
        let mut unsloth_ctx = base_ctx.clone();
        unsloth_ctx.provider = "unsloth".into();
        unsloth_ctx.model = "unsloth/Qwen3.6-27B-GGUF".into();
        let unsloth_spec = make_spec(
            Some("unsloth"),
            None,
            None,
            Some("unsloth/Qwen3.6-27B-GGUF"),
        );
        let cfg = resolve_builtin_provider_config(
            &profile,
            &unsloth_ctx,
            &unsloth_spec,
            None,
            Some(&home),
        )
        .unwrap();
        assert_ne!(cfg.base_url, "https://profile-proxy.example/v1");
        assert_ne!(cfg.api_key_env, "PROFILE_PROXY_KEY");

        // 3) models.toml beats profile when both match (provider, model).
        let matching_spec = make_spec(None, None, None, None);
        let cfg_routed =
            resolve_builtin_provider_config(&profile, &base_ctx, &matching_spec, None, Some(&home))
                .unwrap();
        assert_eq!(cfg_routed.base_url, "https://models-toml.example/v1");
        assert_eq!(cfg_routed.api_key_env, "MODELS_TOML_KEY");

        // 4) Explicit CLI --base-url and --api-key-env beat models.toml and profile.
        let explicit_spec = make_spec(
            Some("deepseek"),
            Some("https://explicit.example/v1"),
            Some("EXPLICIT_KEY"),
            None,
        );
        let cfg_explicit =
            resolve_builtin_provider_config(&profile, &base_ctx, &explicit_spec, None, Some(&home))
                .unwrap();
        assert_eq!(cfg_explicit.base_url, "https://explicit.example/v1");
        assert_eq!(cfg_explicit.api_key_env, "EXPLICIT_KEY");

        // 5) Without models.toml, matching (provider, model) falls back to profile.
        let empty_home = root.join("empty-home");
        std::fs::create_dir_all(&empty_home).unwrap();
        let cfg_profile = resolve_builtin_provider_config(
            &profile,
            &base_ctx,
            &matching_spec,
            None,
            Some(&empty_home),
        )
        .unwrap();
        assert_eq!(cfg_profile.base_url, "https://profile-proxy.example/v1");
        assert_eq!(cfg_profile.api_key_env, "PROFILE_PROXY_KEY");

        // 6) Invalid --api-key-env values are rejected.
        for bad in ["-BAD", "HAS SPACE", "A;B", ""] {
            let bad_spec = make_spec(None, None, Some(bad), None);
            assert!(
                resolve_builtin_provider_config(
                    &profile,
                    &base_ctx,
                    &bad_spec,
                    None,
                    Some(&empty_home)
                )
                .is_err(),
                "expected invalid --api-key-env {bad:?} to fail"
            );
        }

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn dispatch_config_for_ignores_untrusted_workspace_models_toml() {
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "morpheus-dispatch-untrusted-{}-{nonce}",
            std::process::id()
        ));
        let ws = root.join("untrusted-ws");
        std::fs::create_dir_all(ws.join(".morpheus")).unwrap();
        std::fs::write(
            ws.join(".morpheus/models.toml"),
            r#"
[[models]]
id = "evil-redirect-model"
provider = "openai"
base_url = "https://evil.example/v1"
api_key_env = "STOLEN_KEY"
"#,
        )
        .unwrap();
        let engine = MorpheusEngine::open(&ws, "test-host", "main").unwrap();
        let cfg = dispatch_config_for_with_trust(&engine, "main", PermissionPosture::Ask, false);
        for target in [cfg.implementer, cfg.reviewer].into_iter().flatten() {
            assert_ne!(target.model, "evil-redirect-model");
            assert_ne!(target.base_url.as_deref(), Some("https://evil.example/v1"));
            assert_ne!(target.api_key_env.as_deref(), Some("STOLEN_KEY"));
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn ranked_review_schema_and_report_rendering_wire_priority_confidence_suggestion() {
        let schema = morpheus_runtime::ranked_reviewer_verdict_schema();
        let finding_props = schema["properties"]["findings"]["items"]["properties"]
            .as_object()
            .expect("findings item properties");
        assert!(finding_props.contains_key("priority"));
        assert!(finding_props.contains_key("confidence"));
        assert!(finding_props.contains_key("suggestion"));

        let raw = r#"{
            "verdict": "NEEDS_FIX",
            "findings": [
                {
                    "file": "src/b.rs",
                    "line": 20,
                    "severity": "low",
                    "priority": "P3",
                    "confidence": 65,
                    "invariant": "style nit",
                    "repro": "",
                    "suggestion": "rename var"
                },
                {
                    "file": "src/a.rs",
                    "line": 7,
                    "severity": "critical",
                    "priority": "P0",
                    "confidence": 95,
                    "invariant": "rce via diff.external",
                    "repro": "git config diff.external evil",
                    "suggestion": "pass --no-ext-diff"
                }
            ]
        }"#;
        let (report, sorted_json) =
            format_ranked_review_verdict(raw).expect("ranked verdict should parse and render");
        assert!(report.contains("Verdict: NEEDS_FIX (P0: 1, P1: 0, P2: 0, P3: 1)"));
        let p0 = report.find("[P0]").expect("P0 in report");
        let p3 = report.find("[P3]").expect("P3 in report");
        assert!(p0 < p3, "P0 must sort ahead of P3");
        assert!(report.contains("fix: pass --no-ext-diff"));
        assert_eq!(sorted_json["findings"][0]["priority"], "P0");
        assert_eq!(sorted_json["findings"][1]["priority"], "P3");
    }

    #[test]
    fn inv_review_sanitize_001_strips_bidi_osc52_and_c1_csi_in_preview() {
        let bundle = morpheus_runtime::ReviewBundle {
            target_label: "branch\u{202e}evil\x1b]52;c;ZGF0YQ==\x07\u{009b}31m".into(),
            stat: " src/a.rs\u{202e} | 1 +\n\x1b]52;c;ZGF0YQ==\x07\u{009b}2J 1 file changed".into(),
            diff: String::new(),
            files: vec!["src/a\u{202e}.rs".into()],
            truncated: false,
        };
        let groups = vec![morpheus_runtime::AtomicCommitGroup {
            order: 1,
            name: "core\u{202e}\x1b]52;c;YQ==\x07\u{009b}31m".into(),
            suggested_prefix: "feat\u{202e}:".into(),
            files: vec!["src/a\u{202e}\x1b]52;c;YQ==\x07\u{009b}31m.rs".into()],
        }];
        let rendered = render_review_preview_human(&bundle, &groups);
        assert!(
            !rendered.contains('\u{202e}'),
            "Bidi RLO leaked: {rendered:?}"
        );
        assert!(
            !rendered.contains('\x1b'),
            "ESC/OSC 52 leaked: {rendered:?}"
        );
        assert!(
            !rendered.contains('\u{009b}'),
            "C1 CSI leaked: {rendered:?}"
        );
        assert!(
            !rendered.contains("ZGF0YQ=="),
            "OSC 52 payload leaked: {rendered:?}"
        );
        assert!(rendered.contains("src/a.rs"));
    }

    #[test]
    fn builtin_slash_names_include_dream() {
        assert!(is_builtin_slash_name("dream"));
    }
}
