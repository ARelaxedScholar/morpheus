//! CLI and TUI command handlers for Self-Improvement Memory (`morpheus sim`,
//! `morpheus evolve`, and `/sim`), implementing Yu et al. (2026),
//! arXiv:2611.18856v2.

use crate::cli::{SimCmd, SimEvolveArgs, SimRecordArgs};
use crate::commands::CliError;
use crate::App;
use morpheus_core::SimCondition;
use morpheus_runtime::providers::{provider_for, ProviderConfig};
use morpheus_runtime::{
    collect_editable_harness_files, parse_sim_condition, render_sim_prompt_block, run_crsi,
    score_percentage_2dp, sim_condition_label, sim_document_json, sim_projection_summary,
    CandidateProposal, CommandTaskEvaluator, CrsiOptimizer, CrsiProposeContext, CrsiRunConfig,
    CrsiSelectContext, CrsiSuiteManifest, EvaluatedCandidate, MorpheusEngine,
    ProviderCrsiOptimizer, RuntimeError, SimDocument, SimProblemEntry, SimRecordInput, SimStore,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const DEFAULT_OPTIMIZER_CMD_TIMEOUT_MS: u64 = 120_000;
const MAX_OPTIMIZER_OUTPUT_BYTES: usize = 1024 * 1024;

fn load_target_doc(
    engine: &MorpheusEngine,
    sim_file: Option<&Path>,
) -> Result<(PathBuf, SimDocument), CliError> {
    let store = engine.sim();
    let path = sim_file
        .map(Path::to_path_buf)
        .unwrap_or_else(|| store.default_sim_path());
    let doc = SimStore::load_from(&path)?;
    Ok((path, doc))
}

fn save_target_doc(path: &Path, doc: &SimDocument) -> Result<(), CliError> {
    SimStore::save_to(path, doc)?;
    Ok(())
}

pub fn cmd_sim(
    app: &App,
    sim_file: Option<PathBuf>,
    action: Option<SimCmd>,
) -> Result<i32, CliError> {
    match action {
        None | Some(SimCmd::Status) => cmd_sim_status(app, sim_file.as_deref()),
        Some(SimCmd::List {
            domain,
            policy,
            unresolved,
        }) => cmd_sim_list(
            app,
            sim_file.as_deref(),
            domain.as_deref(),
            policy.as_deref(),
            unresolved,
        ),
        Some(SimCmd::Show { query }) => cmd_sim_show(app, sim_file.as_deref(), &query),
        Some(SimCmd::Record(args)) => cmd_sim_record(app, sim_file.as_deref(), args),
        Some(SimCmd::Render { condition }) => cmd_sim_render(app, sim_file.as_deref(), &condition),
        Some(SimCmd::Export { path }) => cmd_sim_export(app, sim_file.as_deref(), &path),
        Some(SimCmd::Import { path, replace }) => {
            cmd_sim_import(app, sim_file.as_deref(), &path, replace)
        }
        Some(SimCmd::Clear) => cmd_sim_clear(app, sim_file.as_deref()),
        Some(SimCmd::Evolve(mut args)) => {
            if args.sim_file.is_none() {
                args.sim_file = sim_file;
            }
            cmd_evolve(app, args)
        }
    }
}

fn cmd_sim_status(app: &App, sim_file: Option<&Path>) -> Result<i32, CliError> {
    let engine = app.engine()?;
    let (path, doc) = load_target_doc(&engine, sim_file)?;
    let value = sim_document_json(&doc, &path)?;
    let human = format_sim_status_human(&doc, &path);
    app.emit(human, value);
    Ok(0)
}

fn cmd_sim_list(
    app: &App,
    sim_file: Option<&Path>,
    domain_filter: Option<&str>,
    policy_filter: Option<&str>,
    unresolved_only: bool,
) -> Result<i32, CliError> {
    let engine = app.engine()?;
    let (path, doc) = load_target_doc(&engine, sim_file)?;
    let filtered: Vec<&SimProblemEntry> = doc
        .problems
        .iter()
        .filter(|entry| {
            if unresolved_only && !entry.has_unresolved_predictions() {
                return false;
            }
            if let Some(df) = domain_filter.map(str::trim).filter(|s| !s.is_empty()) {
                let needle = df.to_ascii_lowercase();
                if !entry
                    .attempts
                    .iter()
                    .any(|a| a.domain.to_ascii_lowercase().contains(&needle))
                {
                    return false;
                }
            }
            if let Some(pf) = policy_filter.map(str::trim).filter(|s| !s.is_empty()) {
                let needle = pf.to_ascii_lowercase();
                if !entry
                    .attempts
                    .iter()
                    .any(|a| a.policy.to_ascii_lowercase().contains(&needle))
                {
                    return false;
                }
            }
            true
        })
        .collect();

    let human = if filtered.is_empty() {
        format!("No SIM problem entries matched ({}).", path.display())
    } else {
        let mut out = String::new();
        let _ = writeln!(
            out,
            "SIM ({}) · {} matching entries:",
            path.display(),
            filtered.len()
        );
        for entry in &filtered {
            let (realized, total_pred) = entry.prediction_counts();
            let last_prov = entry
                .attempts
                .last()
                .map(|a| {
                    format!(
                        "last r{} domain={} policy={}",
                        a.round,
                        if a.domain.is_empty() { "-" } else { &a.domain },
                        if a.policy.is_empty() { "-" } else { &a.policy }
                    )
                })
                .unwrap_or_else(|| "0 attempts".to_string());
            let _ = writeln!(
                out,
                "  [{}] (opened r{}, {} attempts, fixed {}/{}){} · {}\n       {}",
                entry.id,
                entry.opened_round,
                entry.attempts.len(),
                realized,
                total_pred,
                if entry.has_unresolved_predictions() {
                    " [unresolved]"
                } else {
                    ""
                },
                last_prov,
                entry.name
            );
        }
        out.trim_end().to_string()
    };

    let value = json!({
        "schema": "morpheus-sim/v1",
        "path": path.display().to_string(),
        "matched_count": filtered.len(),
        "problems": filtered,
    });
    app.emit(human, value);
    Ok(0)
}

fn cmd_sim_show(app: &App, sim_file: Option<&Path>, query: &str) -> Result<i32, CliError> {
    let engine = app.engine()?;
    let (path, doc) = load_target_doc(&engine, sim_file)?;
    let Some(entry) = doc.find_entry(query) else {
        return Err(CliError::Message(format!(
            "no SIM problem entry matching '{query}' in {}",
            path.display()
        )));
    };
    let human = format_entry_detail(entry);
    let value = json!({
        "schema": "morpheus-sim-entry/v1",
        "path": path.display().to_string(),
        "problem": entry,
    });
    app.emit(human, value);
    Ok(0)
}

fn cmd_sim_record(
    app: &App,
    sim_file: Option<&Path>,
    args: SimRecordArgs,
) -> Result<i32, CliError> {
    let engine = app.engine()?;
    let (path, mut doc) = load_target_doc(&engine, sim_file)?;
    let diff_text = match &args.diff_file {
        Some(df) => Some(std::fs::read_to_string(df)?),
        None => None,
    };
    let round = args
        .round
        .unwrap_or_else(|| doc.total_attempts().saturating_add(1) as u64);
    let problem_id = doc.record_attempt(
        SimRecordInput {
            cited_problem_id: args.cited_id,
            root_cause: args.problem,
            opened_round_hint: Some(round),
            round,
            sample: args.sample,
            accepted: true,
            backfilled: args.backfilled,
            what: args.what,
            rationale: args.rationale.unwrap_or_default(),
            files: args.files,
            predicted: args.predicted,
            fixed: args.fixed,
            missed: args.missed,
            passed: args.passed,
            total: args.total,
            domain: args.domain,
            benchmark: args.benchmark.unwrap_or_default(),
            policy: args.policy.unwrap_or_default(),
            stage: args.stage,
            diff_text,
        },
        Some(engine.memory()),
    )?;
    save_target_doc(&path, &doc)?;
    let entry = doc
        .find_entry(&problem_id)
        .cloned()
        .ok_or_else(|| CliError::Message("recorded SIM entry missing after save".into()))?;
    let sha256 = doc.content_sha256()?;
    let human = format!(
        "Recorded SIM attempt under [{}] ({}) · total {} problems, {} attempts · sha256:{}",
        entry.id,
        entry.name,
        doc.problems.len(),
        doc.total_attempts(),
        &sha256[..12]
    );
    let value = json!({
        "schema": "morpheus-sim-record/v1",
        "path": path.display().to_string(),
        "problem_id": problem_id,
        "problem": entry,
        "problem_count": doc.problems.len(),
        "attempt_count": doc.total_attempts(),
        "sim_sha256": sha256,
    });
    app.emit(human, value);
    Ok(0)
}

fn cmd_sim_render(
    app: &App,
    sim_file: Option<&Path>,
    condition_raw: &str,
) -> Result<i32, CliError> {
    let engine = app.engine()?;
    let condition = parse_sim_condition(condition_raw)?;
    let (path, doc) = load_target_doc(&engine, sim_file)?;
    let summary = sim_projection_summary(condition, &doc);
    let prompt_block = render_sim_prompt_block(condition, &doc);
    let human = if prompt_block.is_empty() {
        format!(
            "(empty SIM prompt block under condition={})",
            sim_condition_label(condition)
        )
    } else {
        prompt_block.trim_end().to_string()
    };
    let value = json!({
        "schema": "morpheus-sim-render/v1",
        "path": path.display().to_string(),
        "condition": sim_condition_label(condition),
        "visible_problems": summary.visible_problems,
        "visible_attempts": summary.visible_attempts,
        "exposes_outcomes_and_provenance": summary.exposes_outcomes_and_provenance,
        "prompt_block": prompt_block,
    });
    app.emit(human, value);
    Ok(0)
}

fn cmd_sim_export(app: &App, sim_file: Option<&Path>, dest: &Path) -> Result<i32, CliError> {
    let engine = app.engine()?;
    let (_, doc) = load_target_doc(&engine, sim_file)?;
    SimStore::save_to(dest, &doc)?;
    let sha256 = doc.content_sha256()?;
    let human = format!(
        "Exported SIM ({} problems, {} attempts) to {} (sha256:{})",
        doc.problems.len(),
        doc.total_attempts(),
        dest.display(),
        &sha256[..12]
    );
    app.emit(
        human,
        json!({
            "schema": "morpheus-sim-export/v1",
            "exported_to": dest.display().to_string(),
            "problem_count": doc.problems.len(),
            "attempt_count": doc.total_attempts(),
            "sim_sha256": sha256,
        }),
    );
    Ok(0)
}

fn cmd_sim_import(
    app: &App,
    sim_file: Option<&Path>,
    src: &Path,
    replace: bool,
) -> Result<i32, CliError> {
    if !src.is_file() {
        return Err(CliError::Message(format!(
            "SIM import file {} does not exist",
            src.display()
        )));
    }
    let engine = app.engine()?;
    let incoming = SimStore::load_from(src)?;
    let (dest_path, mut current) = load_target_doc(&engine, sim_file)?;
    if replace {
        current = incoming;
    } else {
        current.problems.extend(incoming.problems);
        current.merge_duplicate_root_causes()?;
    }
    save_target_doc(&dest_path, &current)?;
    let sha256 = current.content_sha256()?;
    let human = format!(
        "Imported SIM from {} into {} ({} problems, {} attempts, sha256:{})",
        src.display(),
        dest_path.display(),
        current.problems.len(),
        current.total_attempts(),
        &sha256[..12]
    );
    app.emit(
        human,
        json!({
            "schema": "morpheus-sim-import/v1",
            "imported_from": src.display().to_string(),
            "path": dest_path.display().to_string(),
            "replaced": replace,
            "problem_count": current.problems.len(),
            "attempt_count": current.total_attempts(),
            "sim_sha256": sha256,
        }),
    );
    Ok(0)
}

fn cmd_sim_clear(app: &App, sim_file: Option<&Path>) -> Result<i32, CliError> {
    let engine = app.engine()?;
    let backup_handle = if let Some(custom) = sim_file {
        if custom.is_file() {
            let bytes = std::fs::read(custom)?;
            let handle = engine.memory().put_receipt(&bytes)?.handle;
            std::fs::remove_file(custom)?;
            Some(handle)
        } else {
            None
        }
    } else {
        engine.sim().clear(Some(engine.memory()))?
    };
    let human = match &backup_handle {
        Some(h) => format!("Cleared SIM (backed up to receipt {h})"),
        None => "SIM was already empty.".to_string(),
    };
    app.emit(
        human,
        json!({
            "schema": "morpheus-sim-clear/v1",
            "cleared": backup_handle.is_some(),
            "backup_receipt": backup_handle,
        }),
    );
    Ok(0)
}

// ---------------------------------------------------------------------------
// External Command Optimizer + Full `morpheus evolve` / `morpheus sim evolve`
// ---------------------------------------------------------------------------

#[derive(Serialize)]
struct CommandOptimizerRequest<'a> {
    phase: &'static str,
    round: u64,
    max_rounds: u64,
    max_candidates: usize,
    condition: &'static str,
    domain: &'a str,
    benchmark: &'a str,
    policy: &'a str,
    sim_prompt_block: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    harness_files: Option<BTreeMap<String, String>>,
    evolve_feedback: &'a morpheus_runtime::EvolveFeedback,
    run_history: &'a [morpheus_runtime::CrsiRoundRecord],
    #[serde(skip_serializing_if = "Vec::is_empty")]
    evaluated_candidates: Vec<CommandEvaluatedCandidateSummary<'a>>,
}

#[derive(Serialize)]
struct CommandEvaluatedCandidateSummary<'a> {
    index: usize,
    sample: u64,
    proposal: &'a CandidateProposal,
    evolve_passed: u64,
    evolve_total: u64,
    evolve_score_pct: f64,
    fixed_tasks: &'a [String],
    missed_tasks: &'a [String],
    diff_summary: &'a str,
}

#[derive(Deserialize)]
struct CommandProposeResponse {
    #[serde(default)]
    candidates: Vec<CandidateProposal>,
}

#[derive(Deserialize)]
struct CommandSelectResponse {
    #[serde(default)]
    selected_sample: Option<u64>,
    #[serde(default)]
    selected_index: Option<usize>,
}

struct SubprocessCommandOptimizer {
    program: String,
    args: Vec<String>,
    workspace: PathBuf,
}

impl SubprocessCommandOptimizer {
    fn invoke(&self, payload: &Value) -> Result<String, RuntimeError> {
        let mut cmd = Command::new(&self.program);
        cmd.args(&self.args)
            .current_dir(&self.workspace)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt as _;
            cmd.process_group(0);
        }
        let mut child = cmd.spawn().map_err(|e| {
            RuntimeError::Adapter(format!(
                "failed to spawn optimizer command '{}': {e}",
                self.program
            ))
        })?;
        let bytes = serde_json::to_vec(payload)?;
        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(&bytes);
        }
        let mut stdout_pipe = child.stdout.take();
        let mut stderr_pipe = child.stderr.take();
        let out_handle = std::thread::spawn(move || {
            let mut buf = Vec::new();
            if let Some(ref mut r) = stdout_pipe {
                let _ = r
                    .take((MAX_OPTIMIZER_OUTPUT_BYTES as u64).saturating_add(1))
                    .read_to_end(&mut buf);
            }
            buf
        });
        let err_handle = std::thread::spawn(move || {
            let mut buf = Vec::new();
            if let Some(ref mut r) = stderr_pipe {
                let _ = r.take(64 * 1024).read_to_end(&mut buf);
            }
            buf
        });

        let deadline = Instant::now() + Duration::from_millis(DEFAULT_OPTIMIZER_CMD_TIMEOUT_MS);
        let status = loop {
            match child.try_wait() {
                Ok(Some(st)) => break Ok(st),
                Ok(None) => {
                    if Instant::now() >= deadline {
                        #[cfg(unix)]
                        {
                            let pgid = child.id() as libc::pid_t;
                            if pgid > 0 {
                                // SAFETY: child spawned with `process_group(0)`.
                                let _ = unsafe { libc::kill(-pgid, libc::SIGKILL) };
                            }
                        }
                        let _ = child.kill();
                        let _ = child.wait();
                        break Err(RuntimeError::Adapter(format!(
                            "optimizer command '{}' timed out after {}ms",
                            self.program, DEFAULT_OPTIMIZER_CMD_TIMEOUT_MS
                        )));
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(e) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    break Err(RuntimeError::Adapter(format!(
                        "optimizer command '{}' wait failed: {e}",
                        self.program
                    )));
                }
            }
        };
        let out_bytes = out_handle.join().unwrap_or_default();
        let err_bytes = err_handle.join().unwrap_or_default();
        let status = status?;
        if !status.success() {
            return Err(RuntimeError::Adapter(format!(
                "optimizer command '{}' exited with {}: {}",
                self.program,
                status,
                String::from_utf8_lossy(&err_bytes).trim()
            )));
        }
        if out_bytes.len() > MAX_OPTIMIZER_OUTPUT_BYTES {
            return Err(RuntimeError::Adapter(format!(
                "optimizer command '{}' stdout exceeded {} byte cap",
                self.program, MAX_OPTIMIZER_OUTPUT_BYTES
            )));
        }
        Ok(String::from_utf8_lossy(&out_bytes).into_owned())
    }
}

impl CrsiOptimizer for SubprocessCommandOptimizer {
    fn propose(
        &mut self,
        ctx: &CrsiProposeContext<'_>,
    ) -> Result<Vec<CandidateProposal>, RuntimeError> {
        let files_utf8: BTreeMap<String, String> = ctx
            .current_harness_files
            .iter()
            .map(|(k, v)| (k.clone(), String::from_utf8_lossy(v).into_owned()))
            .collect();
        let req = CommandOptimizerRequest {
            phase: "propose",
            round: ctx.round,
            max_rounds: ctx.max_rounds,
            max_candidates: ctx.max_candidates,
            condition: sim_condition_label(ctx.condition),
            domain: ctx.domain,
            benchmark: ctx.benchmark,
            policy: ctx.policy,
            sim_prompt_block: ctx.sim_prompt_block,
            harness_files: Some(files_utf8),
            evolve_feedback: ctx.evolve_feedback,
            run_history: ctx.run_history,
            evaluated_candidates: Vec::new(),
        };
        let raw = self.invoke(&serde_json::to_value(&req)?)?;
        let trimmed = raw.trim();
        let mut proposals = if trimmed.starts_with('[') {
            serde_json::from_str::<Vec<CandidateProposal>>(trimmed)?
        } else {
            serde_json::from_str::<CommandProposeResponse>(trimmed)?.candidates
        };
        proposals.truncate(ctx.max_candidates);
        Ok(proposals)
    }

    fn select(
        &mut self,
        ctx: &CrsiSelectContext<'_>,
        evaluated: &[EvaluatedCandidate],
    ) -> Result<Option<usize>, RuntimeError> {
        let summaries: Vec<CommandEvaluatedCandidateSummary<'_>> = evaluated
            .iter()
            .enumerate()
            .map(|(idx, c)| CommandEvaluatedCandidateSummary {
                index: idx,
                sample: c.sample_number,
                proposal: &c.proposal,
                evolve_passed: c.evolve_feedback.passed_trials,
                evolve_total: c.evolve_feedback.total_trials,
                evolve_score_pct: c.evolve_feedback.score_pct,
                fixed_tasks: &c.fixed_tasks,
                missed_tasks: &c.missed_tasks,
                diff_summary: &c.diff_summary,
            })
            .collect();
        let req = CommandOptimizerRequest {
            phase: "select",
            round: ctx.round,
            max_rounds: 0,
            max_candidates: evaluated.len(),
            condition: sim_condition_label(ctx.condition),
            domain: ctx.domain,
            benchmark: ctx.benchmark,
            policy: ctx.policy,
            sim_prompt_block: ctx.sim_prompt_block,
            harness_files: None,
            evolve_feedback: ctx.baseline_evolve,
            run_history: ctx.run_history,
            evaluated_candidates: summaries,
        };
        let raw = self.invoke(&serde_json::to_value(&req)?)?;
        let parsed: CommandSelectResponse = serde_json::from_str(raw.trim())?;
        if let Some(sample) = parsed.selected_sample {
            return match evaluated.iter().position(|c| c.sample_number == sample) {
                Some(idx) => Ok(Some(idx)),
                None => Err(RuntimeError::MalformedBarricadeArtifact(format!(
                    "optimizer command returned unknown selected_sample={sample}"
                ))),
            };
        }
        if let Some(idx) = parsed.selected_index {
            if idx < evaluated.len() {
                return Ok(Some(idx));
            }
            return Err(RuntimeError::MalformedBarricadeArtifact(format!(
                "optimizer command returned out-of-range selected_index={idx} (evaluated={})",
                evaluated.len()
            )));
        }
        Ok(None)
    }
}

pub fn cmd_evolve(app: &App, args: SimEvolveArgs) -> Result<i32, CliError> {
    let engine = app.engine()?;
    let condition = parse_sim_condition(&args.condition)?;
    let suite_raw = std::fs::read_to_string(&args.suite).map_err(|e| {
        CliError::Message(format!(
            "failed to read CRSI suite {}: {e}",
            args.suite.display()
        ))
    })?;
    let suite: CrsiSuiteManifest = serde_json::from_str(&suite_raw).map_err(|e| {
        CliError::Message(format!(
            "invalid CRSI suite JSON in {}: {e}",
            args.suite.display()
        ))
    })?;

    let (sim_path, inherited_sim) = load_target_doc(&engine, args.sim_file.as_deref())?;

    let cold_start_seed_files = if let Some(seed_dir) = &args.seed_dir {
        Some(collect_editable_harness_files(
            seed_dir,
            &suite.editable_paths,
        )?)
    } else {
        None
    };

    let run_cfg = CrsiRunConfig {
        run_id: format!("crsi-{}", morpheus_runtime::now_unix_ms()),
        condition,
        rounds: args.rounds,
        candidates_per_round: args.candidates,
        policy_label: args.policy.clone(),
        stage_label: args.stage.clone(),
        cold_start_seed_files,
        record_round_held_out_curve: args.round_curve,
    };

    let mut evaluator = CommandTaskEvaluator::verifier_only();
    if let Some(policy_cmd) = args.policy_cmd.as_ref() {
        let mut argv = vec![policy_cmd.clone()];
        argv.extend(args.policy_args.clone());
        evaluator = evaluator.with_policy_argv(argv);
    }

    let (updated_sim, report) = if let Some(opt_cmd) = args.optimizer_cmd.as_ref() {
        let mut optimizer = SubprocessCommandOptimizer {
            program: opt_cmd.clone(),
            args: args.optimizer_args.clone(),
            workspace: app.dir.clone(),
        };
        run_crsi(
            &app.dir,
            &suite,
            &run_cfg,
            &inherited_sim,
            Some(engine.memory()),
            &mut optimizer,
            &mut evaluator,
        )?
    } else {
        let detected = morpheus_runtime::detect_default_builtin_provider();
        let provider_name = args.provider.clone().unwrap_or(detected.provider);
        let model_id = args.model.clone().unwrap_or(detected.model);
        let provider_cfg = ProviderConfig::resolve(&provider_name, args.base_url.as_deref())?;
        let provider = provider_for(&provider_cfg)?;
        let mut optimizer = ProviderCrsiOptimizer::new(provider.into(), model_id);
        run_crsi(
            &app.dir,
            &suite,
            &run_cfg,
            &inherited_sim,
            Some(engine.memory()),
            &mut optimizer,
            &mut evaluator,
        )?
    };

    if matches!(condition, SimCondition::FullSim | SimCondition::ProblemOnly) {
        save_target_doc(&sim_path, &updated_sim)?;
    }
    let report_path = engine.sim().save_run_report(&report)?;

    let held_out_line = match (
        report.before_held_out,
        report.after_held_out,
        report.held_out_gain,
    ) {
        (Some(b), Some(a), Some(g)) => format!(
            "held-out  {:.2}% ({}/{}) -> {:.2}% ({}/{})  ({:+.2} pts)",
            b.score_pct,
            b.passed_trials,
            b.total_trials,
            a.score_pct,
            a.passed_trials,
            a.total_trials,
            g
        ),
        _ => "held-out  (no held-out split in suite)".to_string(),
    };
    let human = format!(
        "CRSI complete ({}) · condition={} · domain={} · benchmark={} · policy={}\n\
         evolve    {:.2}% -> {:.2}%  ({:+.2} pts)\n\
         {}\n\
         rounds    {} accepted / {} budget · {} evals ({} screened out)\n\
         SIM       {} problems, {} attempts -> {}\n\
         report    {}",
        report.run_id,
        report.condition,
        report.domain,
        report.benchmark,
        report.policy,
        report.before_evolve_score,
        report.after_evolve_score,
        report.evolve_gain,
        held_out_line,
        report.accepted_rounds,
        report.rounds_budget,
        report.candidate_evaluations_executed,
        report.candidate_evaluations_screened_out,
        report.sim_problems_count,
        report.sim_attempts_count,
        sim_path.display(),
        report_path.display()
    );
    let value = serde_json::to_value(&report)?;
    app.emit(human, value);
    Ok(0)
}

// ---------------------------------------------------------------------------
// Shared Human Formatters & TUI `/sim` Dispatcher
// ---------------------------------------------------------------------------

pub fn format_sim_status_human(doc: &SimDocument, path: &Path) -> String {
    let sha = doc.content_sha256().unwrap_or_default();
    let short_sha = if sha.len() >= 12 { &sha[..12] } else { &sha };
    if doc.problems.is_empty() {
        return format!(
            "Self-Improvement Memory is empty ({})\n\
             Record a harness fix with `morpheus sim record --problem \"...\" --what \"...\"` \
             or `/sim record <root_cause> :: <what> [:: <rationale>]`, or run `morpheus sim evolve --suite <suite.json>`.",
            path.display()
        );
    }
    let unresolved = doc
        .problems
        .iter()
        .filter(|p| p.has_unresolved_predictions())
        .count();
    let mut domains = std::collections::BTreeSet::new();
    let mut policies = std::collections::BTreeSet::new();
    for p in &doc.problems {
        for a in &p.attempts {
            if !a.domain.is_empty() {
                domains.insert(a.domain.as_str());
            }
            if !a.policy.is_empty() {
                policies.insert(a.policy.as_str());
            }
        }
    }
    let mut out = String::new();
    let _ = writeln!(
        out,
        "store       {}\nproblems    {} ({} with unresolved predictions)\nattempts    {} · sha256:{short_sha}",
        path.display(),
        doc.problems.len(),
        unresolved,
        doc.total_attempts()
    );
    if !domains.is_empty() {
        let _ = writeln!(
            out,
            "domains     {}",
            domains.into_iter().collect::<Vec<_>>().join(", ")
        );
    }
    if !policies.is_empty() {
        let _ = writeln!(
            out,
            "policies    {}",
            policies.into_iter().collect::<Vec<_>>().join(", ")
        );
    }
    out.push_str("\nentries:\n");
    for entry in &doc.problems {
        let (realized, pred_total) = entry.prediction_counts();
        let _ = writeln!(
            out,
            "  [{}] (r{}, {} attempts, fixed {}/{}) {}",
            entry.id,
            entry.opened_round,
            entry.attempts.len(),
            realized,
            pred_total,
            entry.name
        );
    }
    out.trim_end().to_string()
}

pub fn format_entry_detail(entry: &SimProblemEntry) -> String {
    let (realized, pred_total) = entry.prediction_counts();
    let mut out = String::new();
    let _ = writeln!(
        out,
        "[{}] {} (opened round {}, {} attempts, realized predictions {}/{})",
        entry.id,
        entry.name,
        entry.opened_round,
        entry.attempts.len(),
        realized,
        pred_total
    );
    for (idx, att) in entry.attempts.iter().enumerate() {
        let score = if att.total > 0 {
            format!(
                "{}/{} ({:.2}%)",
                att.passed,
                att.total,
                score_percentage_2dp(att.passed, att.total)
            )
        } else {
            "unscored".to_string()
        };
        let _ = writeln!(
            out,
            "\n  #{:<2} round {} sample {} · evolve {} · domain={} benchmark={} policy={}{}",
            idx + 1,
            att.round,
            att.sample,
            score,
            if att.domain.is_empty() {
                "-"
            } else {
                &att.domain
            },
            if att.benchmark.is_empty() {
                "-"
            } else {
                &att.benchmark
            },
            if att.policy.is_empty() {
                "-"
            } else {
                &att.policy
            },
            if att.backfilled { " [backfilled]" } else { "" }
        );
        let _ = writeln!(out, "      what:      {}", att.what);
        if !att.rationale.is_empty() {
            let _ = writeln!(out, "      rationale: {}", att.rationale);
        }
        if !att.files.is_empty() {
            let _ = writeln!(out, "      files:     {}", att.files.join(", "));
        }
        let _ = writeln!(
            out,
            "      predicted: [{}] · fixed: [{}] · missed: [{}]",
            att.predicted.join(", "),
            att.fixed.join(", "),
            att.missed.join(", ")
        );
        if let Some(h) = &att.diff_handle {
            let _ = writeln!(out, "      diff:      {h}");
        }
    }
    out.trim_end().to_string()
}

/// Execute `/sim` from the TUI, returning `(title, body, is_error)`.
pub fn tui_sim_dispatch(
    engine: &MorpheusEngine,
    active_harness: &str,
    active_model: &str,
    rest: &[&str],
) -> (String, String, bool) {
    let store = engine.sim();
    let path = store.default_sim_path();
    let sub = rest.first().copied().unwrap_or("status");

    match sub {
        "status" | "list" => match store.load() {
            Ok(doc) => {
                let filter = if sub == "list" && rest.len() > 1 {
                    Some(rest[1..].join(" ").to_ascii_lowercase())
                } else {
                    None
                };
                if let Some(needle) = filter {
                    let matched: Vec<String> = doc
                        .problems
                        .iter()
                        .filter(|p| {
                            p.id.to_ascii_lowercase().contains(&needle)
                                || p.name.to_ascii_lowercase().contains(&needle)
                                || p.attempts.iter().any(|a| {
                                    a.what.to_ascii_lowercase().contains(&needle)
                                        || a.domain.to_ascii_lowercase().contains(&needle)
                                        || a.policy.to_ascii_lowercase().contains(&needle)
                                })
                        })
                        .map(|p| {
                            let (r, t) = p.prediction_counts();
                            format!(
                                "[{}] (r{}, {} attempts, fixed {}/{}) {}",
                                p.id,
                                p.opened_round,
                                p.attempts.len(),
                                r,
                                t,
                                p.name
                            )
                        })
                        .collect();
                    let body = if matched.is_empty() {
                        format!("no SIM entries matching '{needle}'")
                    } else {
                        matched.join("\n")
                    };
                    ("sim · list".into(), body, false)
                } else {
                    ("self-improvement memory (SIM)".into(), format_sim_status_human(&doc, &path), false)
                }
            }
            Err(err) => ("sim error".into(), err.to_string(), true),
        },
        "show" => {
            let query = rest[1..].join(" ");
            if query.trim().is_empty() {
                return (
                    "usage".into(),
                    "/sim show <P1 | root-cause query>".into(),
                    true,
                );
            }
            match store.load() {
                Ok(doc) => match doc.find_entry(&query) {
                    Some(entry) => (
                        format!("sim · {}", entry.id),
                        format_entry_detail(entry),
                        false,
                    ),
                    None => (
                        "sim".into(),
                        format!("no SIM problem entry matching '{query}'"),
                        true,
                    ),
                },
                Err(err) => ("sim error".into(), err.to_string(), true),
            }
        }
        "record" => {
            let payload = rest[1..].join(" ");
            let parts: Vec<&str> = payload.split("::").map(str::trim).collect();
            if parts.len() < 2 || parts[0].is_empty() || parts[1].is_empty() {
                return (
                    "usage".into(),
                    "/sim record <root_cause> :: <modification> [:: <rationale>]".into(),
                    true,
                );
            }
            let mut doc = match store.load() {
                Ok(d) => d,
                Err(err) => return ("sim error".into(), err.to_string(), true),
            };
            let round = doc.total_attempts().saturating_add(1) as u64;
            let rationale = parts.get(2).copied().unwrap_or("").to_string();
            let ws_name = engine
                .workspace()
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("workspace")
                .to_string();
            match doc.record_attempt(
                SimRecordInput {
                    cited_problem_id: None,
                    root_cause: parts[0].to_string(),
                    opened_round_hint: Some(round),
                    round,
                    sample: 1,
                    accepted: true,
                    backfilled: true,
                    what: parts[1].to_string(),
                    rationale,
                    files: Vec::new(),
                    predicted: Vec::new(),
                    fixed: Vec::new(),
                    missed: Vec::new(),
                    passed: 0,
                    total: 0,
                    domain: ws_name,
                    benchmark: "interactive".into(),
                    policy: format!("{active_harness}/{active_model}"),
                    stage: "interactive".into(),
                    diff_text: None,
                },
                Some(engine.memory()),
            ) {
                Ok(id) => match store.save(&doc) {
                    Ok(_) => (
                        "sim recorded".into(),
                        format!(
                            "[{}] {} · {}\nPersisted to {} (carried automatically on `/swap` and `/ask`).",
                            id,
                            parts[0],
                            parts[1],
                            path.display()
                        ),
                        false,
                    ),
                    Err(err) => ("sim save failed".into(), err.to_string(), true),
                },
                Err(err) => ("sim record failed".into(), err.to_string(), true),
            }
        }
        "prompt" | "render" => {
            let cond_str = rest.get(1).copied().unwrap_or("full");
            let cond = match parse_sim_condition(cond_str) {
                Ok(c) => c,
                Err(err) => return ("sim error".into(), err.to_string(), true),
            };
            match store.load() {
                Ok(doc) => {
                    let block = render_sim_prompt_block(cond, &doc);
                    let body = if block.is_empty() {
                        format!(
                            "(empty SIM prompt under condition={})",
                            sim_condition_label(cond)
                        )
                    } else {
                        block
                    };
                    (
                        format!("sim prompt · {}", sim_condition_label(cond)),
                        body,
                        false,
                    )
                }
                Err(err) => ("sim error".into(), err.to_string(), true),
            }
        }
        "clear" => match store.clear(Some(engine.memory())) {
            Ok(Some(handle)) => (
                "sim cleared".into(),
                format!("Cleared SIM store (backed up to receipt {handle})"),
                false,
            ),
            Ok(None) => ("sim".into(), "SIM store is already empty.".into(), false),
            Err(err) => ("sim error".into(), err.to_string(), true),
        },
        "evolve" => {
            let status_summary = match store.load() {
                Ok(doc) => format_sim_status_human(&doc, &path),
                Err(err) => format!("(failed to load SIM: {err})"),
            };
            (
                "sim · evolve (CLI)".into(),
                format!(
                    "Continual RSI optimization runs from the CLI:\n  morpheus evolve --suite <suite.json> [--condition full|problem-only|harness-transfer|cold-start] [--rounds 10] [--candidates 3]\n\n{status_summary}"
                ),
                false,
            )
        }
        other => (
            "usage".into(),
            format!(
                "unknown `/sim {other}` · expected `/sim [status|list [filter]|show <id>|record <cause> :: <edit> [:: <why>]|prompt [full|problem-only]|evolve|clear]`"
            ),
            true,
        ),
    }
}
