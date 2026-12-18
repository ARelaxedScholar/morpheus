//! Compiled DAG skills: procedural, on-rails execution with zero-token
//! deterministic nodes, guarded edges, and LLM callbacks only at explicit
//! judgment slots or unexpected failures.
//!
//! This module is pure with respect to model transport: [`execute_compiled_skill`]
//! drives a validated [`CompiledSkill`] through a [`SkillRunner`] trait. On the
//! happy path, deterministic `Exec` and `Verify` nodes run in-process with zero
//! LLM tokens while guarded `Llm` nodes are skipped and recorded as omitted
//! callbacks (unifying EDG callback omission with DAG execution).

use crate::error::{Result, RuntimeError};
use crate::hash::sha256_hex;
use crate::mark::{verify_command, verify_file_hash};
use crate::plan::PlanRunner;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

/// Current schema version for `skill.dag.json`.
pub const COMPILED_SKILL_VERSION: u32 = 1;
/// Hard cap on nodes in one compiled skill DAG.
pub const MAX_SKILL_NODES: usize = 16;
/// Hard cap on bounded repair cycles inside one compiled skill run.
pub const HARD_MAX_SKILL_ROUNDS: u8 = 3;
/// Default bounded repair cycles when omitted.
pub const DEFAULT_SKILL_MAX_ROUNDS: u8 = 1;
/// Cap on captured stdout+stderr bytes per deterministic `Exec` node.
pub const MAX_EXEC_OUTPUT_BYTES: usize = 64 * 1024;
/// Cap on failure excerpt passed to a repair or escalation LLM node.
pub const MAX_ESCALATION_EXCERPT_BYTES: usize = 8 * 1024;
/// Maximum byte length of a skill or node identifier.
const MAX_ID_BYTES: usize = 128;
/// Voluntary escape-hatch marker an `Llm` node may emit to exit the DAG rails
/// cleanly and hand control back to the calling agent with all completed state.
pub const STEP_OUT_MARKER: &str = "[MORPHEUS STEP_OUT:";

/// Extract a voluntary step-out reason from model output, if present.
pub fn parse_step_out(output: &str) -> Option<String> {
    let start = output.find(STEP_OUT_MARKER)?;
    let rest = &output[start + STEP_OUT_MARKER.len()..];
    let end = rest.find(']').unwrap_or(rest.len());
    let reason = rest[..end].trim();
    Some(if reason.is_empty() {
        "agent requested step-out".to_string()
    } else {
        reason.to_string()
    })
}

fn default_max_rounds() -> u8 {
    DEFAULT_SKILL_MAX_ROUNDS
}

fn default_version() -> u32 {
    COMPILED_SKILL_VERSION
}

/// Optional Grant-narrowing declaration attached to a compiled skill.
///
/// A skill may only narrow the caller's Grant (fewer toolsets, lower fuel,
/// read-only); it can never widen capabilities.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SkillGrantDecl {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_fuel: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub read_only: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allowed_toolsets: Option<Vec<String>>,
}

/// Pure, deterministic predicate evaluated against completed `depends_on` nodes.
///
/// No arbitrary scripting or eval is permitted. Static validation guarantees
/// every referenced step id is in the node's transitive `depends_on` set.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum EdgeGuard {
    ExitCodeEq {
        step: String,
        code: i32,
    },
    ExitCodeNe {
        step: String,
        code: i32,
    },
    StatusIs {
        step: String,
        status: String,
    },
    VerdictIs {
        step: String,
        verdict: String,
    },
    JsonEq {
        step: String,
        pointer: String,
        value: Value,
    },
    All {
        guards: Vec<EdgeGuard>,
    },
    Any {
        guards: Vec<EdgeGuard>,
    },
    Not {
        guard: Box<EdgeGuard>,
    },
}

/// Execution kind for a single node in a [`CompiledSkill`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum StepKind {
    /// Zero-token deterministic command (explicit `argv`, no shell interpolation).
    Exec {
        argv: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cwd: Option<String>,
        #[serde(default)]
        read_only: bool,
        #[serde(default)]
        parse_json: bool,
    },
    /// Zero-token in-process verification check (`file_hash` or `command`).
    Verify {
        check: String,
        #[serde(default)]
        args: Value,
    },
    /// Model callback invoked only when reached and its `when` guard passes.
    Llm {
        role: String,
        task: String,
        #[serde(default)]
        read_only: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        output_schema: Option<Value>,
    },
}

impl StepKind {
    pub fn label(&self) -> &'static str {
        match self {
            Self::Exec { .. } => "exec",
            Self::Verify { .. } => "verify",
            Self::Llm { .. } => "llm",
        }
    }

    pub fn is_llm(&self) -> bool {
        matches!(self, Self::Llm { .. })
    }
}

/// One node in a [`CompiledSkill`] DAG.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillNode {
    pub id: String,
    #[serde(flatten)]
    pub kind: StepKind,
    #[serde(default)]
    pub depends_on: Vec<String>,
    /// Optional deterministic guard; when `false`, the node is skipped with 0 tokens.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub when: Option<EdgeGuard>,
    /// Optional bounded repair target (an `Llm` node id in this DAG). When an
    /// `Exec` or `Verify` node fails and `rounds < max_rounds`, the repair node
    /// is invoked with the bounded failure excerpt and this check is re-run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repairs: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,
}

/// A compiled, parameterized procedural skill stored in `skill.dag.json`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CompiledSkill {
    #[serde(default = "default_version")]
    pub version: u32,
    pub name: String,
    #[serde(default)]
    pub description: String,
    /// Optional JSON Schema describing caller-supplied arguments.
    #[serde(default)]
    pub inputs: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grant_narrow: Option<SkillGrantDecl>,
    #[serde(default = "default_max_rounds")]
    pub max_rounds: u8,
    pub nodes: Vec<SkillNode>,
    /// Optional fallback `Llm` node invoked if a deterministic node fails and no
    /// downstream guard or repair loop handles the error.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub on_unhandled_error: Option<SkillNode>,
}

/// Result of executing one deterministic `Exec` command.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecResult {
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
}

/// Result of executing one deterministic `Verify` check.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VerifyResult {
    pub passed: bool,
    pub summary: String,
}

/// Result of executing one `Llm` callback node.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LlmNodeResult {
    pub status: String,
    pub output: String,
    pub is_error: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verdict: Option<String>,
}

/// Recorded outcome of one node in a [`SkillRunOutcome`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SkillNodeOutcome {
    pub id: String,
    pub kind: String,
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    pub output: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parsed_json: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verdict: Option<String>,
    pub skipped: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub omission_reason: Option<String>,
    #[serde(default)]
    pub stepped_out: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub step_out_reason: Option<String>,
    pub is_error: bool,
    pub duration_ms: u64,
}

/// Complete, auditable outcome of executing a [`CompiledSkill`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SkillRunOutcome {
    pub skill_name: String,
    pub sha256: String,
    pub nodes: Vec<SkillNodeOutcome>,
    pub exec_calls: usize,
    pub verify_calls: usize,
    pub llm_calls: usize,
    pub omitted_llm_calls: usize,
    pub rounds: u8,
    pub total_duration_ms: u64,
    #[serde(default)]
    pub stepped_out: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub step_out_node: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub step_out_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stopped: Option<String>,
}

impl SkillRunOutcome {
    pub fn succeeded(&self) -> bool {
        self.stopped.is_none()
    }
}

/// Dependency-injected runner used by [`execute_compiled_skill`].
pub trait SkillRunner {
    fn exec_command(
        &mut self,
        node_id: &str,
        argv: &[String],
        cwd: Option<&str>,
        timeout_ms: u64,
    ) -> Result<ExecResult>;

    fn run_verify(&mut self, node_id: &str, check: &str, args: &Value) -> Result<VerifyResult>;

    fn dispatch_llm(
        &mut self,
        node_id: &str,
        role: &str,
        task: &str,
        read_only: bool,
        timeout_ms: u64,
    ) -> Result<LlmNodeResult>;
}

/// Parse and statically validate a `skill.dag.json` document.
pub fn parse_compiled_skill(raw: &str) -> std::result::Result<(CompiledSkill, String), String> {
    let skill: CompiledSkill =
        serde_json::from_str(raw).map_err(|err| format!("invalid skill.dag.json: {err}"))?;
    validate_compiled_skill(&skill)?;
    let hash = sha256_hex(raw.as_bytes());
    Ok((skill, hash))
}

/// Statically validate a [`CompiledSkill`] before any node executes.
pub fn validate_compiled_skill(skill: &CompiledSkill) -> std::result::Result<(), String> {
    if skill.version != COMPILED_SKILL_VERSION {
        return Err(format!(
            "unsupported compiled skill version {} (expected {COMPILED_SKILL_VERSION})",
            skill.version
        ));
    }
    if skill.name.trim().is_empty() || skill.name.len() > MAX_ID_BYTES {
        return Err("compiled skill name must be non-empty and at most 128 bytes".to_string());
    }
    if skill.nodes.is_empty() || skill.nodes.len() > MAX_SKILL_NODES {
        return Err(format!(
            "compiled skill must contain between 1 and {MAX_SKILL_NODES} nodes"
        ));
    }
    if skill.max_rounds > HARD_MAX_SKILL_ROUNDS {
        return Err(format!(
            "compiled skill max_rounds must be at most {HARD_MAX_SKILL_ROUNDS}"
        ));
    }

    let mut id_to_idx: BTreeMap<&str, usize> = BTreeMap::new();
    for (idx, node) in skill.nodes.iter().enumerate() {
        if node.id.trim().is_empty() || node.id.len() > MAX_ID_BYTES {
            return Err("skill node id must be non-empty and at most 128 bytes".to_string());
        }
        if id_to_idx.insert(node.id.as_str(), idx).is_some() {
            return Err(format!("duplicate skill node id {:?}", node.id));
        }
        validate_node_kind(&node.id, &node.kind)?;
    }

    for node in &skill.nodes {
        for dep in &node.depends_on {
            if dep == &node.id {
                return Err(format!(
                    "skill node {:?} must not depend on itself",
                    node.id
                ));
            }
            if !id_to_idx.contains_key(dep.as_str()) {
                return Err(format!(
                    "skill node {:?} depends on unknown node {dep:?}",
                    node.id
                ));
            }
        }
    }

    if has_cycle(&skill.nodes, &id_to_idx) {
        return Err("compiled skill has a dependency cycle".to_string());
    }

    for (idx, node) in skill.nodes.iter().enumerate() {
        let ancestors = transitive_ancestors(&skill.nodes, &id_to_idx, idx);
        if let Some(guard) = &node.when {
            validate_guard(&node.id, guard, &ancestors)?;
        }
        if let Some(repair_id) = &node.repairs {
            if node.kind.is_llm() {
                return Err(format!(
                    "skill node {:?}: only exec/verify nodes may declare a repairs target",
                    node.id
                ));
            }
            let Some(&repair_idx) = id_to_idx.get(repair_id.as_str()) else {
                return Err(format!(
                    "skill node {:?} repairs unknown node {repair_id:?}",
                    node.id
                ));
            };
            if !skill.nodes[repair_idx].kind.is_llm() {
                return Err(format!(
                    "skill node {:?} repairs non-llm node {repair_id:?}",
                    node.id
                ));
            }
        }
    }

    if let Some(fallback) = &skill.on_unhandled_error {
        if !fallback.kind.is_llm() {
            return Err("on_unhandled_error must be an llm node".to_string());
        }
        validate_node_kind(&fallback.id, &fallback.kind)?;
    }

    Ok(())
}

fn validate_node_kind(id: &str, kind: &StepKind) -> std::result::Result<(), String> {
    match kind {
        StepKind::Exec { argv, .. } => {
            if argv.is_empty() || argv[0].trim().is_empty() {
                return Err(format!("exec node {id:?} must provide a non-empty argv[0]"));
            }
        }
        StepKind::Verify { check, .. } => {
            if check.trim().is_empty() {
                return Err(format!("verify node {id:?} must provide a non-empty check"));
            }
        }
        StepKind::Llm { role, task, .. } => {
            if role.trim().is_empty() {
                return Err(format!("llm node {id:?} must provide a non-empty role"));
            }
            if task.trim().is_empty() {
                return Err(format!("llm node {id:?} must provide a non-empty task"));
            }
        }
    }
    Ok(())
}

fn has_cycle(nodes: &[SkillNode], id_to_idx: &BTreeMap<&str, usize>) -> bool {
    // 0 = unvisited, 1 = visiting, 2 = done
    let mut state = vec![0u8; nodes.len()];
    fn dfs(
        idx: usize,
        nodes: &[SkillNode],
        id_to_idx: &BTreeMap<&str, usize>,
        state: &mut [u8],
    ) -> bool {
        state[idx] = 1;
        for dep in &nodes[idx].depends_on {
            if let Some(&dep_idx) = id_to_idx.get(dep.as_str()) {
                if state[dep_idx] == 1 {
                    return true;
                }
                if state[dep_idx] == 0 && dfs(dep_idx, nodes, id_to_idx, state) {
                    return true;
                }
            }
        }
        state[idx] = 2;
        false
    }
    for i in 0..nodes.len() {
        if state[i] == 0 && dfs(i, nodes, id_to_idx, &mut state) {
            return true;
        }
    }
    false
}

fn transitive_ancestors(
    nodes: &[SkillNode],
    id_to_idx: &BTreeMap<&str, usize>,
    idx: usize,
) -> BTreeSet<String> {
    let mut visited = BTreeSet::new();
    let mut stack: Vec<usize> = nodes[idx]
        .depends_on
        .iter()
        .filter_map(|dep| id_to_idx.get(dep.as_str()).copied())
        .collect();
    while let Some(cur) = stack.pop() {
        if visited.insert(nodes[cur].id.clone()) {
            for dep in &nodes[cur].depends_on {
                if let Some(&dep_idx) = id_to_idx.get(dep.as_str()) {
                    stack.push(dep_idx);
                }
            }
        }
    }
    visited
}

fn validate_guard(
    node_id: &str,
    guard: &EdgeGuard,
    ancestors: &BTreeSet<String>,
) -> std::result::Result<(), String> {
    let check_ref = |step: &str| -> std::result::Result<(), String> {
        if !ancestors.contains(step) {
            return Err(format!(
                "skill node {node_id:?} guard references {step:?}, which is not in its transitive depends_on"
            ));
        }
        Ok(())
    };
    match guard {
        EdgeGuard::ExitCodeEq { step, .. }
        | EdgeGuard::ExitCodeNe { step, .. }
        | EdgeGuard::StatusIs { step, .. }
        | EdgeGuard::VerdictIs { step, .. }
        | EdgeGuard::JsonEq { step, .. } => check_ref(step),
        EdgeGuard::All { guards } | EdgeGuard::Any { guards } => {
            if guards.is_empty() {
                return Err(format!(
                    "skill node {node_id:?} has an empty all/any guard list"
                ));
            }
            for g in guards {
                validate_guard(node_id, g, ancestors)?;
            }
            Ok(())
        }
        EdgeGuard::Not { guard } => validate_guard(node_id, guard, ancestors),
    }
}

/// Evaluate an [`EdgeGuard`] against completed node outcomes.
pub fn evaluate_guard(guard: &EdgeGuard, outcomes: &BTreeMap<String, SkillNodeOutcome>) -> bool {
    match guard {
        EdgeGuard::ExitCodeEq { step, code } => outcomes
            .get(step)
            .and_then(|o| o.exit_code)
            .is_some_and(|c| c == *code),
        EdgeGuard::ExitCodeNe { step, code } => outcomes
            .get(step)
            .and_then(|o| o.exit_code)
            .is_some_and(|c| c != *code),
        EdgeGuard::StatusIs { step, status } => outcomes
            .get(step)
            .is_some_and(|o| o.status.eq_ignore_ascii_case(status)),
        EdgeGuard::VerdictIs { step, verdict } => outcomes
            .get(step)
            .and_then(|o| o.verdict.as_deref())
            .is_some_and(|v| v.eq_ignore_ascii_case(verdict)),
        EdgeGuard::JsonEq {
            step,
            pointer,
            value,
        } => outcomes
            .get(step)
            .and_then(|o| o.parsed_json.as_ref())
            .and_then(|json| json.pointer(pointer))
            .is_some_and(|actual| actual == value),
        EdgeGuard::All { guards } => guards.iter().all(|g| evaluate_guard(g, outcomes)),
        EdgeGuard::Any { guards } => guards.iter().any(|g| evaluate_guard(g, outcomes)),
        EdgeGuard::Not { guard } => !evaluate_guard(guard, outcomes),
    }
}

/// Substitute `{{inputs.<key>}}`, `{{steps.<id>.output}}`, and
/// `{{steps.<id>.exit_code}}` into a single string slot without shell eval.
pub fn render_template(
    template: &str,
    inputs: &BTreeMap<String, String>,
    outcomes: &BTreeMap<String, SkillNodeOutcome>,
) -> std::result::Result<String, String> {
    let mut out = String::with_capacity(template.len());
    let mut rest = template;
    while let Some(start) = rest.find("{{") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 2..];
        let Some(end) = after.find("}}") else {
            return Err(format!("unclosed template placeholder in {template:?}"));
        };
        let expr = after[..end].trim();
        let value = resolve_placeholder(expr, inputs, outcomes)?;
        out.push_str(&value);
        rest = &after[end + 2..];
    }
    out.push_str(rest);
    Ok(out)
}

fn resolve_placeholder(
    expr: &str,
    inputs: &BTreeMap<String, String>,
    outcomes: &BTreeMap<String, SkillNodeOutcome>,
) -> std::result::Result<String, String> {
    if let Some(key) = expr.strip_prefix("inputs.") {
        return inputs
            .get(key)
            .cloned()
            .ok_or_else(|| format!("missing required skill input {key:?}"));
    }
    if let Some(step_expr) = expr.strip_prefix("steps.") {
        if let Some((step_id, field)) = step_expr.split_once('.') {
            let outcome = outcomes
                .get(step_id)
                .ok_or_else(|| format!("template references incomplete step {step_id:?}"))?;
            return match field {
                "output" => Ok(outcome.output.clone()),
                "status" => Ok(outcome.status.clone()),
                "exit_code" => Ok(outcome.exit_code.map(|c| c.to_string()).unwrap_or_default()),
                other => Err(format!(
                    "unsupported step placeholder field {other:?} in {expr:?}"
                )),
            };
        }
    }
    Err(format!("unsupported template placeholder {{{{{expr}}}}}"))
}

fn render_json_templates(
    value: &Value,
    inputs: &BTreeMap<String, String>,
    outcomes: &BTreeMap<String, SkillNodeOutcome>,
) -> std::result::Result<Value, String> {
    match value {
        Value::String(s) => Ok(Value::String(render_template(s, inputs, outcomes)?)),
        Value::Array(items) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                out.push(render_json_templates(item, inputs, outcomes)?);
            }
            Ok(Value::Array(out))
        }
        Value::Object(map) => {
            let mut out = serde_json::Map::with_capacity(map.len());
            for (k, v) in map {
                out.insert(k.clone(), render_json_templates(v, inputs, outcomes)?);
            }
            Ok(Value::Object(out))
        }
        other => Ok(other.clone()),
    }
}

fn truncate_utf8(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_string();
    }
    let suffix = format!("\n[truncated at {max_bytes} bytes]");
    let budget = max_bytes.saturating_sub(suffix.len());
    let mut boundary = budget.min(s.len());
    while boundary > 0 && !s.is_char_boundary(boundary) {
        boundary -= 1;
    }
    if budget == 0 {
        let mut b = max_bytes.min(s.len());
        while b > 0 && !s.is_char_boundary(b) {
            b -= 1;
        }
        return s[..b].to_string();
    }
    format!("{}{suffix}", &s[..boundary])
}

fn node_is_guarded_error_handler(skill: &CompiledSkill, failed_id: &str) -> bool {
    skill.nodes.iter().any(|n| {
        n.depends_on.iter().any(|d| d == failed_id)
            && n.when
                .as_ref()
                .is_some_and(|g| guard_handles_failure_of(g, failed_id))
    })
}

fn guard_handles_failure_of(guard: &EdgeGuard, step_id: &str) -> bool {
    match guard {
        EdgeGuard::ExitCodeNe { step, code } => step == step_id && *code == 0,
        EdgeGuard::ExitCodeEq { step, code } => step == step_id && *code != 0,
        EdgeGuard::StatusIs { step, status } => {
            step == step_id && status.eq_ignore_ascii_case("error")
        }
        EdgeGuard::VerdictIs { step, verdict } => {
            step == step_id && verdict.eq_ignore_ascii_case("NEEDS_FIX")
        }
        EdgeGuard::All { guards } | EdgeGuard::Any { guards } => {
            guards.iter().any(|g| guard_handles_failure_of(g, step_id))
        }
        EdgeGuard::Not { guard } => match guard.as_ref() {
            EdgeGuard::ExitCodeEq { step, code } => step == step_id && *code == 0,
            EdgeGuard::StatusIs { step, status } => {
                step == step_id && status.eq_ignore_ascii_case("ok")
            }
            _ => false,
        },
        EdgeGuard::JsonEq { .. } => false,
    }
}

/// Deterministically execute a validated [`CompiledSkill`] through `runner`.
pub fn execute_compiled_skill<R: SkillRunner>(
    skill: &CompiledSkill,
    sha256: &str,
    inputs: &BTreeMap<String, String>,
    runner: &mut R,
    default_timeout_ms: u64,
) -> SkillRunOutcome {
    let run_start = Instant::now();
    let mut result = SkillRunOutcome {
        skill_name: skill.name.clone(),
        sha256: sha256.to_string(),
        nodes: Vec::new(),
        exec_calls: 0,
        verify_calls: 0,
        llm_calls: 0,
        omitted_llm_calls: 0,
        rounds: 0,
        total_duration_ms: 0,
        stepped_out: false,
        step_out_node: None,
        step_out_reason: None,
        stopped: None,
    };

    if let Err(err) = validate_compiled_skill(skill) {
        result.stopped = Some(err);
        result.total_duration_ms = run_start.elapsed().as_millis() as u64;
        return result;
    }

    if let Err(err) = validate_required_inputs(skill, inputs) {
        result.stopped = Some(err);
        result.total_duration_ms = run_start.elapsed().as_millis() as u64;
        return result;
    }

    let narrow_read_only = skill
        .grant_narrow
        .as_ref()
        .and_then(|g| g.read_only)
        .unwrap_or(false);

    let max_rounds = skill.max_rounds.min(HARD_MAX_SKILL_ROUNDS);
    let mut outcomes: BTreeMap<String, SkillNodeOutcome> = BTreeMap::new();
    let mut done: BTreeSet<String> = BTreeSet::new();
    let mut unhandled_failures: BTreeSet<String> = BTreeSet::new();

    // Map each repair target node id to the set of nodes that reference it via
    // `repairs`. A repair target must only execute through the bounded repair
    // loop of a failing caller (never eagerly in the same wave or a second time
    // after already running as a repair).
    let mut repair_callers: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for n in &skill.nodes {
        if let Some(target) = n.repairs.as_deref() {
            repair_callers
                .entry(target)
                .or_default()
                .push(n.id.as_str());
        }
    }

    loop {
        let ready: Vec<usize> = (0..skill.nodes.len())
            .filter(|&i| {
                let n = &skill.nodes[i];
                if done.contains(&n.id) {
                    return false;
                }
                if !n.depends_on.iter().all(|d| done.contains(d)) {
                    return false;
                }
                if let Some(callers) = repair_callers.get(n.id.as_str()) {
                    // Wait until all nodes that can trigger this repair target
                    // have finished before retiring it as skipped.
                    if !callers.iter().all(|c| done.contains(*c)) {
                        return false;
                    }
                }
                true
            })
            .collect();

        if ready.is_empty() {
            if done.len() < skill.nodes.len() {
                result.stopped = Some("compiled skill has no ready nodes".to_string());
            }
            break;
        }

        let mut halt = false;
        for idx in ready {
            let node = &skill.nodes[idx];
            if done.contains(&node.id) {
                continue;
            }

            // If this node is a `repairs` target and all its callers already
            // finished without needing it, retire it as skipped so it never
            // executes spuriously outside a repair round.
            if repair_callers.contains_key(node.id.as_str()) {
                let omitted = SkillNodeOutcome {
                    id: node.id.clone(),
                    kind: node.kind.label().to_string(),
                    status: "skipped".to_string(),
                    exit_code: None,
                    output: String::new(),
                    parsed_json: None,
                    verdict: None,
                    skipped: true,
                    omission_reason: Some("repair_not_needed".to_string()),
                    stepped_out: false,
                    step_out_reason: None,
                    is_error: false,
                    duration_ms: 0,
                };
                if node.kind.is_llm() {
                    result.omitted_llm_calls += 1;
                }
                outcomes.insert(node.id.clone(), omitted.clone());
                result.nodes.push(omitted);
                done.insert(node.id.clone());
                continue;
            }

            // Evaluate guard before invoking any command or LLM.
            if let Some(guard) = &node.when {
                if !evaluate_guard(guard, &outcomes) {
                    let omitted = SkillNodeOutcome {
                        id: node.id.clone(),
                        kind: node.kind.label().to_string(),
                        status: "skipped".to_string(),
                        exit_code: None,
                        output: String::new(),
                        parsed_json: None,
                        verdict: None,
                        skipped: true,
                        omission_reason: Some("guard_false".to_string()),
                        stepped_out: false,
                        step_out_reason: None,
                        is_error: false,
                        duration_ms: 0,
                    };
                    if node.kind.is_llm() {
                        result.omitted_llm_calls += 1;
                    }
                    outcomes.insert(node.id.clone(), omitted.clone());
                    result.nodes.push(omitted);
                    done.insert(node.id.clone());
                    continue;
                }
            }

            let mut node_outcome = run_single_node(
                node,
                inputs,
                &outcomes,
                runner,
                default_timeout_ms,
                narrow_read_only,
                &mut result,
            );

            // Bounded repair cycle for failing deterministic nodes with `repairs`.
            if node_outcome.is_error {
                if let Some(repair_id) = &node.repairs {
                    let repair_node = skill.nodes.iter().find(|n| &n.id == repair_id);
                    if let Some(repair_node) = repair_node {
                        while node_outcome.is_error && result.rounds < max_rounds {
                            result.rounds += 1;
                            let excerpt =
                                truncate_utf8(&node_outcome.output, MAX_ESCALATION_EXCERPT_BYTES);
                            let repair_outcome = run_repair_llm(
                                repair_node,
                                &node.id,
                                &excerpt,
                                inputs,
                                &outcomes,
                                runner,
                                default_timeout_ms,
                                narrow_read_only,
                                &mut result,
                            );
                            outcomes.insert(repair_node.id.clone(), repair_outcome.clone());
                            result.nodes.push(repair_outcome.clone());
                            done.insert(repair_node.id.clone());
                            if repair_outcome.stepped_out {
                                let reason = repair_outcome
                                    .step_out_reason
                                    .clone()
                                    .unwrap_or_else(|| "agent requested step-out".to_string());
                                result.stepped_out = true;
                                result.step_out_node = Some(repair_node.id.clone());
                                result.step_out_reason = Some(reason.clone());
                                result.stopped = Some(format!("stepped_out: {reason}"));
                                halt = true;
                                break;
                            }
                            if repair_outcome.is_error {
                                result.stopped = Some(format!(
                                    "repair node {:?} failed while repairing {:?}",
                                    repair_node.id, node.id
                                ));
                                halt = true;
                                break;
                            }
                            // Re-run the deterministic check after repair.
                            node_outcome = run_single_node(
                                node,
                                inputs,
                                &outcomes,
                                runner,
                                default_timeout_ms,
                                narrow_read_only,
                                &mut result,
                            );
                        }
                    }
                }
            }

            outcomes.insert(node.id.clone(), node_outcome.clone());
            result.nodes.push(node_outcome.clone());
            done.insert(node.id.clone());

            if !node_outcome.is_error {
                for dep in &node.depends_on {
                    unhandled_failures.remove(dep);
                }
            }

            if halt {
                break;
            }

            if node_outcome.stepped_out {
                let reason = node_outcome
                    .step_out_reason
                    .clone()
                    .unwrap_or_else(|| "agent requested step-out".to_string());
                result.stepped_out = true;
                result.step_out_node = Some(node.id.clone());
                result.step_out_reason = Some(reason.clone());
                result.stopped = Some(format!("stepped_out: {reason}"));
                halt = true;
                break;
            }

            if node_outcome.is_error {
                if node_is_guarded_error_handler(skill, &node.id) {
                    unhandled_failures.insert(node.id.clone());
                } else if let Some(fallback) = &skill.on_unhandled_error {
                    let excerpt = truncate_utf8(&node_outcome.output, MAX_ESCALATION_EXCERPT_BYTES);
                    let fb_outcome = run_repair_llm(
                        fallback,
                        &node.id,
                        &excerpt,
                        inputs,
                        &outcomes,
                        runner,
                        default_timeout_ms,
                        narrow_read_only,
                        &mut result,
                    );
                    let fb_err = fb_outcome.is_error;
                    outcomes.insert(fallback.id.clone(), fb_outcome.clone());
                    result.nodes.push(fb_outcome);
                    if fb_err {
                        result.stopped = Some(format!(
                            "node {:?} failed and fallback {:?} also failed",
                            node.id, fallback.id
                        ));
                        halt = true;
                        break;
                    }
                } else {
                    result.stopped =
                        Some(format!("node {:?} failed with no error handler", node.id));
                    halt = true;
                    break;
                }
            }
        }

        if halt {
            break;
        }
    }

    if result.stopped.is_none() && !unhandled_failures.is_empty() {
        let names = unhandled_failures
            .into_iter()
            .collect::<Vec<_>>()
            .join(", ");
        result.stopped = Some(format!(
            "upstream failure(s) were not handled by any fired guard: {names}"
        ));
    }

    result.total_duration_ms = run_start.elapsed().as_millis() as u64;
    result
}

fn collect_input_placeholders(template: &str, out: &mut BTreeSet<String>) {
    let mut rest = template;
    while let Some(start) = rest.find("{{") {
        let after = &rest[start + 2..];
        let Some(end) = after.find("}}") else {
            break;
        };
        let key = after[..end].trim();
        if let Some(input_name) = key.strip_prefix("inputs.") {
            if !input_name.is_empty() {
                out.insert(input_name.to_string());
            }
        }
        rest = &after[end + 2..];
    }
}

fn collect_json_input_placeholders(val: &Value, out: &mut BTreeSet<String>) {
    match val {
        Value::String(s) => collect_input_placeholders(s, out),
        Value::Array(arr) => {
            for item in arr {
                collect_json_input_placeholders(item, out);
            }
        }
        Value::Object(map) => {
            for v in map.values() {
                collect_json_input_placeholders(v, out);
            }
        }
        _ => {}
    }
}

fn validate_required_inputs(
    skill: &CompiledSkill,
    inputs: &BTreeMap<String, String>,
) -> std::result::Result<(), String> {
    let mut required = BTreeSet::new();
    for node in &skill.nodes {
        match &node.kind {
            StepKind::Exec { argv, cwd, .. } => {
                for arg in argv {
                    collect_input_placeholders(arg, &mut required);
                }
                if let Some(dir) = cwd {
                    collect_input_placeholders(dir, &mut required);
                }
            }
            StepKind::Verify { args, .. } => {
                collect_json_input_placeholders(args, &mut required);
            }
            StepKind::Llm { task, .. } => {
                collect_input_placeholders(task, &mut required);
            }
        }
    }
    if let Some(fallback) = &skill.on_unhandled_error {
        if let StepKind::Llm { task, .. } = &fallback.kind {
            collect_input_placeholders(task, &mut required);
        }
    }
    let missing: Vec<String> = required
        .into_iter()
        .filter(|k| !inputs.contains_key(k))
        .collect();
    if !missing.is_empty() {
        return Err(format!(
            "missing required skill input(s): {}",
            missing.join(", ")
        ));
    }
    Ok(())
}

fn run_single_node<R: SkillRunner>(
    node: &SkillNode,
    inputs: &BTreeMap<String, String>,
    outcomes: &BTreeMap<String, SkillNodeOutcome>,
    runner: &mut R,
    default_timeout_ms: u64,
    narrow_read_only: bool,
    totals: &mut SkillRunOutcome,
) -> SkillNodeOutcome {
    let started = Instant::now();
    let timeout_ms = node.timeout_ms.unwrap_or(default_timeout_ms);

    match &node.kind {
        StepKind::Exec {
            argv,
            cwd,
            read_only,
            parse_json,
        } => {
            if narrow_read_only && !*read_only {
                return SkillNodeOutcome {
                    id: node.id.clone(),
                    kind: "exec".to_string(),
                    status: "error".to_string(),
                    exit_code: None,
                    output: format!(
                        "blocked by grant_narrow.read_only=true: exec node {:?} is not marked read_only",
                        node.id
                    ),
                    parsed_json: None,
                    verdict: None,
                    skipped: false,
                    omission_reason: None,
                    stepped_out: false,
                    step_out_reason: None,
                    is_error: true,
                    duration_ms: started.elapsed().as_millis() as u64,
                };
            }
            totals.exec_calls += 1;
            let mut rendered_argv = Vec::with_capacity(argv.len());
            for arg in argv {
                match render_template(arg, inputs, outcomes) {
                    Ok(rendered) => rendered_argv.push(rendered),
                    Err(err) => {
                        return SkillNodeOutcome {
                            id: node.id.clone(),
                            kind: "exec".to_string(),
                            status: "error".to_string(),
                            exit_code: None,
                            output: err,
                            parsed_json: None,
                            verdict: None,
                            skipped: false,
                            omission_reason: None,
                            stepped_out: false,
                            step_out_reason: None,
                            is_error: true,
                            duration_ms: started.elapsed().as_millis() as u64,
                        };
                    }
                }
            }
            let rendered_cwd = match cwd {
                Some(dir) => match render_template(dir, inputs, outcomes) {
                    Ok(d) => Some(d),
                    Err(err) => {
                        return SkillNodeOutcome {
                            id: node.id.clone(),
                            kind: "exec".to_string(),
                            status: "error".to_string(),
                            exit_code: None,
                            output: err,
                            parsed_json: None,
                            verdict: None,
                            skipped: false,
                            omission_reason: None,
                            stepped_out: false,
                            step_out_reason: None,
                            is_error: true,
                            duration_ms: started.elapsed().as_millis() as u64,
                        };
                    }
                },
                None => None,
            };

            match runner.exec_command(
                &node.id,
                &rendered_argv,
                rendered_cwd.as_deref(),
                timeout_ms,
            ) {
                Ok(exec_res) => {
                    let combined = if exec_res.stderr.trim().is_empty() {
                        exec_res.stdout.clone()
                    } else if exec_res.stdout.trim().is_empty() {
                        exec_res.stderr.clone()
                    } else {
                        format!("{}\n{}", exec_res.stdout, exec_res.stderr)
                    };
                    let parsed_json = if *parse_json {
                        serde_json::from_str::<Value>(exec_res.stdout.trim()).ok()
                    } else {
                        None
                    };
                    let is_error = exec_res.exit_code != 0;
                    SkillNodeOutcome {
                        id: node.id.clone(),
                        kind: "exec".to_string(),
                        status: if is_error { "error" } else { "ok" }.to_string(),
                        exit_code: Some(exec_res.exit_code),
                        output: truncate_utf8(&combined, MAX_EXEC_OUTPUT_BYTES),
                        parsed_json,
                        verdict: None,
                        skipped: false,
                        omission_reason: None,
                        stepped_out: false,
                        step_out_reason: None,
                        is_error,
                        duration_ms: started.elapsed().as_millis() as u64,
                    }
                }
                Err(err) => SkillNodeOutcome {
                    id: node.id.clone(),
                    kind: "exec".to_string(),
                    status: "error".to_string(),
                    exit_code: None,
                    output: err.to_string(),
                    parsed_json: None,
                    verdict: None,
                    skipped: false,
                    omission_reason: None,
                    stepped_out: false,
                    step_out_reason: None,
                    is_error: true,
                    duration_ms: started.elapsed().as_millis() as u64,
                },
            }
        }
        StepKind::Verify { check, args } => {
            totals.verify_calls += 1;
            let rendered_args = match render_json_templates(args, inputs, outcomes) {
                Ok(v) => v,
                Err(err) => {
                    return SkillNodeOutcome {
                        id: node.id.clone(),
                        kind: "verify".to_string(),
                        status: "error".to_string(),
                        exit_code: None,
                        output: err,
                        parsed_json: None,
                        verdict: None,
                        skipped: false,
                        omission_reason: None,
                        stepped_out: false,
                        step_out_reason: None,
                        is_error: true,
                        duration_ms: started.elapsed().as_millis() as u64,
                    };
                }
            };
            match runner.run_verify(&node.id, check, &rendered_args) {
                Ok(vres) => SkillNodeOutcome {
                    id: node.id.clone(),
                    kind: "verify".to_string(),
                    status: if vres.passed { "ok" } else { "error" }.to_string(),
                    exit_code: Some(if vres.passed { 0 } else { 1 }),
                    output: vres.summary,
                    parsed_json: None,
                    verdict: Some(if vres.passed { "PASS" } else { "NEEDS_FIX" }.to_string()),
                    skipped: false,
                    omission_reason: None,
                    stepped_out: false,
                    step_out_reason: None,
                    is_error: !vres.passed,
                    duration_ms: started.elapsed().as_millis() as u64,
                },
                Err(err) => SkillNodeOutcome {
                    id: node.id.clone(),
                    kind: "verify".to_string(),
                    status: "error".to_string(),
                    exit_code: None,
                    output: err.to_string(),
                    parsed_json: None,
                    verdict: None,
                    skipped: false,
                    omission_reason: None,
                    stepped_out: false,
                    step_out_reason: None,
                    is_error: true,
                    duration_ms: started.elapsed().as_millis() as u64,
                },
            }
        }
        StepKind::Llm {
            role,
            task,
            read_only,
            ..
        } => {
            totals.llm_calls += 1;
            let rendered_task = match render_template(task, inputs, outcomes) {
                Ok(t) => t,
                Err(err) => {
                    return SkillNodeOutcome {
                        id: node.id.clone(),
                        kind: "llm".to_string(),
                        status: "error".to_string(),
                        exit_code: None,
                        output: err,
                        parsed_json: None,
                        verdict: None,
                        skipped: false,
                        omission_reason: None,
                        stepped_out: false,
                        step_out_reason: None,
                        is_error: true,
                        duration_ms: started.elapsed().as_millis() as u64,
                    };
                }
            };
            let effective_read_only = *read_only || narrow_read_only;
            match runner.dispatch_llm(
                &node.id,
                role,
                &rendered_task,
                effective_read_only,
                timeout_ms,
            ) {
                Ok(lres) => llm_result_to_outcome(&node.id, lres, started),
                Err(err) => SkillNodeOutcome {
                    id: node.id.clone(),
                    kind: "llm".to_string(),
                    status: "error".to_string(),
                    exit_code: None,
                    output: err.to_string(),
                    parsed_json: None,
                    verdict: None,
                    skipped: false,
                    omission_reason: None,
                    stepped_out: false,
                    step_out_reason: None,
                    is_error: true,
                    duration_ms: started.elapsed().as_millis() as u64,
                },
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn run_repair_llm<R: SkillRunner>(
    repair_node: &SkillNode,
    failed_node_id: &str,
    failure_excerpt: &str,
    inputs: &BTreeMap<String, String>,
    outcomes: &BTreeMap<String, SkillNodeOutcome>,
    runner: &mut R,
    default_timeout_ms: u64,
    narrow_read_only: bool,
    totals: &mut SkillRunOutcome,
) -> SkillNodeOutcome {
    let started = Instant::now();
    totals.llm_calls += 1;
    let timeout_ms = repair_node.timeout_ms.unwrap_or(default_timeout_ms);
    let StepKind::Llm {
        role,
        task,
        read_only,
        ..
    } = &repair_node.kind
    else {
        return SkillNodeOutcome {
            id: repair_node.id.clone(),
            kind: repair_node.kind.label().to_string(),
            status: "error".to_string(),
            exit_code: None,
            output: "repair target is not an llm node".to_string(),
            parsed_json: None,
            verdict: None,
            skipped: false,
            omission_reason: None,
            stepped_out: false,
            step_out_reason: None,
            is_error: true,
            duration_ms: started.elapsed().as_millis() as u64,
        };
    };
    let base_task = render_template(task, inputs, outcomes).unwrap_or_else(|_| task.clone());
    let enriched_task = format!(
        "{base_task}\n\n[MORPHEUS SKILL ESCALATION · failed_node:{failed_node_id}]\n{failure_excerpt}"
    );
    let effective_read_only = *read_only || narrow_read_only;
    match runner.dispatch_llm(
        &repair_node.id,
        role,
        &enriched_task,
        effective_read_only,
        timeout_ms,
    ) {
        Ok(lres) => llm_result_to_outcome(&repair_node.id, lres, started),
        Err(err) => SkillNodeOutcome {
            id: repair_node.id.clone(),
            kind: "llm".to_string(),
            status: "error".to_string(),
            exit_code: None,
            output: err.to_string(),
            parsed_json: None,
            verdict: None,
            skipped: false,
            omission_reason: None,
            stepped_out: false,
            step_out_reason: None,
            is_error: true,
            duration_ms: started.elapsed().as_millis() as u64,
        },
    }
}

fn llm_result_to_outcome(id: &str, lres: LlmNodeResult, started: Instant) -> SkillNodeOutcome {
    let step_out_reason = if lres.status.eq_ignore_ascii_case("step_out") {
        Some(parse_step_out(&lres.output).unwrap_or_else(|| "agent requested step-out".to_string()))
    } else {
        parse_step_out(&lres.output)
    };
    let stepped_out = step_out_reason.is_some();
    SkillNodeOutcome {
        id: id.to_string(),
        kind: "llm".to_string(),
        status: if stepped_out {
            "step_out".to_string()
        } else {
            lres.status
        },
        exit_code: None,
        output: lres.output,
        parsed_json: None,
        verdict: lres.verdict,
        skipped: false,
        omission_reason: None,
        stepped_out,
        step_out_reason,
        is_error: if stepped_out { false } else { lres.is_error },
        duration_ms: started.elapsed().as_millis() as u64,
    }
}

/// Default in-process runner for deterministic `Exec` and `Verify` nodes.
///
/// Runs commands directly via `std::process::Command` with explicit `argv` (no
/// shell interpolation). If an `Llm` node is actually reached (not skipped by a
/// guard), delegates to the optional `llm_handler`; if none is attached, fails
/// closed with an explicit error so zero-token paths work offline without any
/// model configured.
pub struct LocalSkillRunner<F = fn(&str, &str, &str, bool, u64) -> Result<LlmNodeResult>> {
    workspace: PathBuf,
    llm_handler: Option<F>,
}

impl LocalSkillRunner {
    /// Runner with no LLM backend attached: succeeds whenever all LLM nodes are
    /// skipped by guards, and fails closed if an LLM node is triggered.
    pub fn deterministic_only(workspace: impl Into<PathBuf>) -> Self {
        Self {
            workspace: workspace.into(),
            llm_handler: None,
        }
    }
}

impl<F> LocalSkillRunner<F>
where
    F: FnMut(&str, &str, &str, bool, u64) -> Result<LlmNodeResult>,
{
    pub fn with_llm_handler(workspace: impl Into<PathBuf>, handler: F) -> Self {
        Self {
            workspace: workspace.into(),
            llm_handler: Some(handler),
        }
    }

    fn workspace_canonical(&self) -> Result<PathBuf> {
        std::fs::canonicalize(&self.workspace).map_err(|err| {
            RuntimeError::Tool(format!(
                "skill workspace does not exist: {} ({err})",
                self.workspace.display()
            ))
        })
    }

    fn resolve_contained_path(&self, raw: &str, must_be_dir: bool) -> Result<PathBuf> {
        let ws_canon = self.workspace_canonical()?;
        let candidate = if Path::new(raw).is_absolute() {
            PathBuf::from(raw)
        } else {
            self.workspace.join(raw)
        };
        let canon = std::fs::canonicalize(&candidate).map_err(|err| {
            RuntimeError::Tool(format!(
                "skill path does not exist: {} ({err})",
                candidate.display()
            ))
        })?;
        if !canon.starts_with(&ws_canon) {
            return Err(RuntimeError::Tool(format!(
                "skill path escapes workspace containment: {} (resolved: {}, workspace: {})",
                raw,
                canon.display(),
                ws_canon.display()
            )));
        }
        if must_be_dir && !canon.is_dir() {
            return Err(RuntimeError::Tool(format!(
                "skill exec cwd is not a directory: {}",
                canon.display()
            )));
        }
        Ok(canon)
    }

    fn resolve_contained_artifact_path(&self, raw: &str) -> Result<PathBuf> {
        let ws_canon = self.workspace_canonical()?;
        let candidate = if Path::new(raw).is_absolute() {
            PathBuf::from(raw)
        } else {
            self.workspace.join(raw)
        };
        if let Ok(canon) = std::fs::canonicalize(&candidate) {
            if !canon.starts_with(&ws_canon) {
                return Err(RuntimeError::Tool(format!(
                    "skill artifact path escapes workspace containment: {} (workspace: {})",
                    raw,
                    ws_canon.display()
                )));
            }
            return Ok(canon);
        }
        // Artifact may not exist yet; canonicalize nearest existing ancestor and
        // reject any `..` components in the remaining tail.
        let mut ancestor = candidate.as_path();
        let mut tail_parts: Vec<&std::ffi::OsStr> = Vec::new();
        while !ancestor.exists() {
            let Some(name) = ancestor.file_name() else {
                return Err(RuntimeError::Tool(format!(
                    "skill artifact path escapes workspace containment: {raw}"
                )));
            };
            tail_parts.push(name);
            let Some(parent) = ancestor.parent() else {
                return Err(RuntimeError::Tool(format!(
                    "skill artifact path escapes workspace containment: {raw}"
                )));
            };
            ancestor = parent;
        }
        let anc_canon = std::fs::canonicalize(ancestor).map_err(|err| {
            RuntimeError::Tool(format!("skill artifact path error: {raw} ({err})"))
        })?;
        if !anc_canon.starts_with(&ws_canon) {
            return Err(RuntimeError::Tool(format!(
                "skill artifact path escapes workspace containment: {} (workspace: {})",
                raw,
                ws_canon.display()
            )));
        }
        let mut resolved = anc_canon;
        for part in tail_parts.into_iter().rev() {
            if part == ".." {
                return Err(RuntimeError::Tool(format!(
                    "skill artifact path escapes workspace containment: {raw}"
                )));
            }
            resolved.push(part);
        }
        Ok(resolved)
    }

    fn resolve_cwd(&self, cwd: Option<&str>) -> Result<PathBuf> {
        match cwd {
            None => self.workspace_canonical(),
            Some(rel) => self.resolve_contained_path(rel, true),
        }
    }
}

impl<F> SkillRunner for LocalSkillRunner<F>
where
    F: FnMut(&str, &str, &str, bool, u64) -> Result<LlmNodeResult>,
{
    fn exec_command(
        &mut self,
        _node_id: &str,
        argv: &[String],
        cwd: Option<&str>,
        timeout_ms: u64,
    ) -> Result<ExecResult> {
        if argv.is_empty() {
            return Err(RuntimeError::Tool("empty argv".into()));
        }
        let workdir = self.resolve_cwd(cwd)?;
        let mut cmd = Command::new(&argv[0]);
        cmd.args(&argv[1..]).current_dir(&workdir);
        let mut child = cmd
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .map_err(|err| RuntimeError::Tool(format!("spawn {:?}: {err}", argv[0])))?;

        // Drain stdout and stderr concurrently on background threads so large
        // outputs (>64 KiB pipe buffer) never deadlock while waiting for exit.
        let stdout_pipe = child.stdout.take();
        let stderr_pipe = child.stderr.take();
        let stdout_handle =
            std::thread::spawn(move || drain_bounded(stdout_pipe, MAX_EXEC_OUTPUT_BYTES));
        let stderr_handle =
            std::thread::spawn(move || drain_bounded(stderr_pipe, MAX_EXEC_OUTPUT_BYTES));

        let status = if timeout_ms == 0 {
            child
                .wait()
                .map_err(|err| RuntimeError::Tool(format!("wait {:?}: {err}", argv[0])))?
        } else {
            let deadline = Instant::now() + Duration::from_millis(timeout_ms);
            loop {
                match child.try_wait() {
                    Ok(Some(st)) => break st,
                    Ok(None) => {
                        if Instant::now() >= deadline {
                            let _ = child.kill();
                            let _ = child.wait();
                            let _ = stdout_handle.join();
                            let _ = stderr_handle.join();
                            return Err(RuntimeError::Tool(format!(
                                "exec {:?} timed out after {timeout_ms}ms",
                                argv[0]
                            )));
                        }
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    Err(err) => {
                        let _ = child.kill();
                        let _ = child.wait();
                        let _ = stdout_handle.join();
                        let _ = stderr_handle.join();
                        return Err(RuntimeError::Tool(format!("wait {:?}: {err}", argv[0])));
                    }
                }
            }
        };

        let stdout_bytes = stdout_handle.join().unwrap_or_default();
        let stderr_bytes = stderr_handle.join().unwrap_or_default();
        Ok(ExecResult {
            exit_code: status.code().unwrap_or(-1),
            stdout: String::from_utf8_lossy(&stdout_bytes).into_owned(),
            stderr: String::from_utf8_lossy(&stderr_bytes).into_owned(),
        })
    }

    fn run_verify(&mut self, _node_id: &str, check: &str, args: &Value) -> Result<VerifyResult> {
        match check {
            "file_hash" => {
                let path_str = args.get("path").and_then(Value::as_str).ok_or_else(|| {
                    RuntimeError::Tool("verify file_hash requires args.path".into())
                })?;
                let expected = args
                    .get("expected_sha256")
                    .and_then(Value::as_str)
                    .ok_or_else(|| {
                        RuntimeError::Tool("verify file_hash requires args.expected_sha256".into())
                    })?;
                let path = self.resolve_contained_path(path_str, false)?;
                let report = verify_file_hash(&path, expected)?;
                Ok(VerifyResult {
                    passed: report.passed(),
                    summary: report.detail,
                })
            }
            "command" => {
                let argv: Vec<String> = args
                    .get("argv")
                    .and_then(Value::as_array)
                    .ok_or_else(|| RuntimeError::Tool("verify command requires args.argv".into()))?
                    .iter()
                    .filter_map(|v| v.as_str().map(str::to_string))
                    .collect();
                if argv.is_empty() {
                    return Err(RuntimeError::Tool(
                        "verify command argv must not be empty".into(),
                    ));
                }
                let artifact_str =
                    args.get("artifact")
                        .and_then(Value::as_str)
                        .ok_or_else(|| {
                            RuntimeError::Tool("verify command requires args.artifact".into())
                        })?;
                let artifact = self.resolve_contained_artifact_path(artifact_str)?;
                let report = verify_command(&argv[0], &argv[1..], &self.workspace, &artifact)?;
                Ok(VerifyResult {
                    passed: report.passed(),
                    summary: report.detail,
                })
            }
            other => Err(RuntimeError::Tool(format!(
                "unknown verify check {other:?} (supported: file_hash, command)"
            ))),
        }
    }

    fn dispatch_llm(
        &mut self,
        node_id: &str,
        role: &str,
        task: &str,
        read_only: bool,
        timeout_ms: u64,
    ) -> Result<LlmNodeResult> {
        let Some(handler) = self.llm_handler.as_mut() else {
            return Err(RuntimeError::Tool(format!(
                "skill node {node_id:?} requires an llm callback (role {role:?}), but no llm runner is attached"
            )));
        };
        handler(node_id, role, task, read_only, timeout_ms)
    }
}

/// Bridge any [`PlanRunner`] into a [`SkillRunner`] so compiled skills share
/// the exact same role/team dispatch and read-only enforcement as `plan.rs`.
pub struct PlanRunnerSkillAdapter<R: PlanRunner> {
    local: LocalSkillRunner,
    plan_runner: R,
}

impl<R: PlanRunner> PlanRunnerSkillAdapter<R> {
    pub fn new(workspace: impl Into<PathBuf>, plan_runner: R) -> Self {
        Self {
            local: LocalSkillRunner::deterministic_only(workspace),
            plan_runner,
        }
    }
}

impl<R: PlanRunner> SkillRunner for PlanRunnerSkillAdapter<R> {
    fn exec_command(
        &mut self,
        node_id: &str,
        argv: &[String],
        cwd: Option<&str>,
        timeout_ms: u64,
    ) -> Result<ExecResult> {
        self.local.exec_command(node_id, argv, cwd, timeout_ms)
    }

    fn run_verify(&mut self, node_id: &str, check: &str, args: &Value) -> Result<VerifyResult> {
        self.local.run_verify(node_id, check, args)
    }

    fn dispatch_llm(
        &mut self,
        node_id: &str,
        role: &str,
        task: &str,
        read_only: bool,
        timeout_ms: u64,
    ) -> Result<LlmNodeResult> {
        if read_only {
            if !self.plan_runner.supports_step_read_only() {
                return Err(RuntimeError::Tool(format!(
                    "skill llm node {node_id:?} (role {role:?}) requires read_only=true, \
                     but runner does not support step read-only enforcement"
                )));
            }
            let mut ro_runner = self.plan_runner.clone();
            ro_runner.set_read_only(true);
            let res = ro_runner.dispatch(role, task, timeout_ms)?;
            return Ok(LlmNodeResult {
                status: res.status,
                output: res.output,
                is_error: res.is_error,
                verdict: None,
            });
        }
        let res = self.plan_runner.dispatch(role, task, timeout_ms)?;
        Ok(LlmNodeResult {
            status: res.status,
            output: res.output,
            is_error: res.is_error,
            verdict: None,
        })
    }
}

fn drain_bounded<R: std::io::Read>(reader: Option<R>, cap: usize) -> Vec<u8> {
    let Some(mut r) = reader else {
        return Vec::new();
    };
    let mut kept = Vec::new();
    let mut buf = [0u8; 8192];
    loop {
        match r.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                if kept.len() < cap {
                    let take = (cap - kept.len()).min(n);
                    kept.extend_from_slice(&buf[..take]);
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
    kept
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;

    struct ScriptedRunner {
        exec_results: BTreeMap<String, VecDeque<ExecResult>>,
        llm_results: BTreeMap<String, VecDeque<LlmNodeResult>>,
        recorded_llm_tasks: Vec<(String, String)>,
    }

    impl ScriptedRunner {
        fn new() -> Self {
            Self {
                exec_results: BTreeMap::new(),
                llm_results: BTreeMap::new(),
                recorded_llm_tasks: Vec::new(),
            }
        }

        fn push_exec(&mut self, id: &str, code: i32, stdout: &str) {
            self.exec_results
                .entry(id.to_string())
                .or_default()
                .push_back(ExecResult {
                    exit_code: code,
                    stdout: stdout.to_string(),
                    stderr: String::new(),
                });
        }

        fn push_llm(&mut self, id: &str, output: &str, is_error: bool) {
            self.llm_results
                .entry(id.to_string())
                .or_default()
                .push_back(LlmNodeResult {
                    status: if is_error { "error" } else { "ok" }.to_string(),
                    output: output.to_string(),
                    is_error,
                    verdict: None,
                });
        }
    }

    impl SkillRunner for ScriptedRunner {
        fn exec_command(
            &mut self,
            node_id: &str,
            _argv: &[String],
            _cwd: Option<&str>,
            _timeout_ms: u64,
        ) -> Result<ExecResult> {
            self.exec_results
                .get_mut(node_id)
                .and_then(VecDeque::pop_front)
                .ok_or_else(|| RuntimeError::Tool(format!("no scripted exec for {node_id}")))
        }

        fn run_verify(
            &mut self,
            _node_id: &str,
            _check: &str,
            _args: &Value,
        ) -> Result<VerifyResult> {
            Ok(VerifyResult {
                passed: true,
                summary: "verified".to_string(),
            })
        }

        fn dispatch_llm(
            &mut self,
            node_id: &str,
            _role: &str,
            task: &str,
            _read_only: bool,
            _timeout_ms: u64,
        ) -> Result<LlmNodeResult> {
            self.recorded_llm_tasks
                .push((node_id.to_string(), task.to_string()));
            self.llm_results
                .get_mut(node_id)
                .and_then(VecDeque::pop_front)
                .ok_or_else(|| RuntimeError::Tool(format!("no scripted llm for {node_id}")))
        }
    }

    #[test]
    fn happy_path_omits_guarded_llm_callbacks_with_zero_llm_calls() {
        let raw = r#"{
            "version": 1,
            "name": "release-check",
            "description": "Run tests and only invoke LLM if tests fail",
            "nodes": [
                {
                    "id": "test",
                    "kind": "exec",
                    "argv": ["cargo", "test"]
                },
                {
                    "id": "fix",
                    "kind": "llm",
                    "role": "implementer",
                    "task": "Fix failing tests: {{steps.test.output}}",
                    "depends_on": ["test"],
                    "when": { "op": "exit_code_ne", "step": "test", "code": 0 }
                },
                {
                    "id": "mark",
                    "kind": "verify",
                    "check": "command",
                    "args": { "argv": ["true"] },
                    "depends_on": ["test", "fix"],
                    "when": {
                        "op": "any",
                        "guards": [
                            { "op": "exit_code_eq", "step": "test", "code": 0 },
                            { "op": "status_is", "step": "fix", "status": "ok" }
                        ]
                    }
                }
            ]
        }"#;
        let (skill, hash) = parse_compiled_skill(raw).expect("valid compiled skill");
        let mut runner = ScriptedRunner::new();
        runner.push_exec("test", 0, "all 42 tests passed");

        let outcome = execute_compiled_skill(&skill, &hash, &BTreeMap::new(), &mut runner, 0);
        assert!(outcome.succeeded(), "stopped: {:?}", outcome.stopped);
        assert_eq!(outcome.exec_calls, 1);
        assert_eq!(outcome.verify_calls, 1);
        assert_eq!(outcome.llm_calls, 0);
        assert_eq!(outcome.omitted_llm_calls, 1);
        assert!(outcome.nodes.iter().any(|n| n.id == "fix" && n.skipped));
        assert!(outcome
            .nodes
            .iter()
            .any(|n| n.id == "mark" && !n.skipped && !n.is_error));
    }

    #[test]
    fn failing_exec_wakes_guarded_llm_node_with_failure_output() {
        let raw = r#"{
            "version": 1,
            "name": "test-and-fix",
            "nodes": [
                {
                    "id": "test",
                    "kind": "exec",
                    "argv": ["cargo", "test"]
                },
                {
                    "id": "fix",
                    "kind": "llm",
                    "role": "implementer",
                    "task": "Fix failure: {{steps.test.output}}",
                    "depends_on": ["test"],
                    "when": { "op": "exit_code_ne", "step": "test", "code": 0 }
                }
            ]
        }"#;
        let (skill, hash) = parse_compiled_skill(raw).expect("valid");
        let mut runner = ScriptedRunner::new();
        runner.push_exec("test", 101, "assertion failed at line 42");
        runner.push_llm("fix", "patched line 42", false);

        let outcome = execute_compiled_skill(&skill, &hash, &BTreeMap::new(), &mut runner, 0);
        assert!(outcome.succeeded());
        assert_eq!(outcome.exec_calls, 1);
        assert_eq!(outcome.llm_calls, 1);
        assert_eq!(outcome.omitted_llm_calls, 0);
        assert_eq!(runner.recorded_llm_tasks.len(), 1);
        assert!(runner.recorded_llm_tasks[0]
            .1
            .contains("assertion failed at line 42"));
    }

    #[test]
    fn bounded_repair_cycle_reruns_exec_after_llm_fix() {
        let raw = r#"{
            "version": 1,
            "name": "self-healing-check",
            "max_rounds": 2,
            "nodes": [
                {
                    "id": "fix",
                    "kind": "llm",
                    "role": "implementer",
                    "task": "Repair the failing build",
                    "when": { "op": "not", "guard": { "op": "status_is", "step": "check", "status": "ok" } },
                    "depends_on": ["check"]
                },
                {
                    "id": "check",
                    "kind": "exec",
                    "argv": ["cargo", "check"],
                    "repairs": "fix"
                }
            ]
        }"#;
        let (skill, hash) = parse_compiled_skill(raw).expect("valid");
        let mut runner = ScriptedRunner::new();
        runner.push_exec("check", 1, "missing semicolon");
        runner.push_llm("fix", "added semicolon", false);
        runner.push_exec("check", 0, "ok");

        let outcome = execute_compiled_skill(&skill, &hash, &BTreeMap::new(), &mut runner, 0);
        assert!(outcome.succeeded(), "stopped: {:?}", outcome.stopped);
        assert_eq!(outcome.rounds, 1);
        assert_eq!(outcome.exec_calls, 2);
        assert_eq!(outcome.llm_calls, 1);
    }

    #[test]
    fn json_pointer_guard_routes_on_structured_exec_stdout() {
        let raw = r#"{
            "version": 1,
            "name": "json-router",
            "nodes": [
                {
                    "id": "inspect",
                    "kind": "exec",
                    "argv": ["probe"],
                    "parse_json": true
                },
                {
                    "id": "escalate",
                    "kind": "llm",
                    "role": "reviewer",
                    "task": "Review risky change",
                    "depends_on": ["inspect"],
                    "when": { "op": "json_eq", "step": "inspect", "pointer": "/risk", "value": "high" }
                }
            ]
        }"#;
        let (skill, hash) = parse_compiled_skill(raw).expect("valid");
        let mut runner = ScriptedRunner::new();
        runner.push_exec("inspect", 0, r#"{"risk":"low"}"#);

        let outcome = execute_compiled_skill(&skill, &hash, &BTreeMap::new(), &mut runner, 0);
        assert!(outcome.succeeded());
        assert_eq!(outcome.llm_calls, 0);
        assert_eq!(outcome.omitted_llm_calls, 1);
    }

    #[test]
    fn static_validation_rejects_cycles_and_out_of_order_guard_refs() {
        let cyclic = r#"{
            "version": 1,
            "name": "cyclic",
            "nodes": [
                { "id": "a", "kind": "exec", "argv": ["true"], "depends_on": ["b"] },
                { "id": "b", "kind": "exec", "argv": ["true"], "depends_on": ["a"] }
            ]
        }"#;
        assert!(parse_compiled_skill(cyclic).unwrap_err().contains("cycle"));

        let bad_guard = r#"{
            "version": 1,
            "name": "bad-guard",
            "nodes": [
                { "id": "a", "kind": "exec", "argv": ["true"] },
                {
                    "id": "b",
                    "kind": "llm",
                    "role": "reviewer",
                    "task": "check",
                    "when": { "op": "exit_code_eq", "step": "a", "code": 0 }
                }
            ]
        }"#;
        assert!(parse_compiled_skill(bad_guard)
            .unwrap_err()
            .contains("transitive depends_on"));
    }

    #[test]
    fn local_skill_runner_executes_real_argv_without_shell_interpolation() {
        let dir = crate::test_support::temp_dir("skill-dag-exec");
        let raw = r#"{
            "version": 1,
            "name": "echo-safe",
            "nodes": [
                {
                    "id": "say",
                    "kind": "exec",
                    "argv": ["printf", "%s", "{{inputs.msg}}"]
                },
                {
                    "id": "never_called",
                    "kind": "llm",
                    "role": "implementer",
                    "task": "Should never run",
                    "depends_on": ["say"],
                    "when": { "op": "exit_code_ne", "step": "say", "code": 0 }
                }
            ]
        }"#;
        let (skill, hash) = parse_compiled_skill(raw).expect("valid");
        let mut inputs = BTreeMap::new();
        // Shell metacharacters must be passed literally, never interpreted.
        inputs.insert("msg".to_string(), "$(touch pwned); echo hi".to_string());

        let mut runner = LocalSkillRunner::deterministic_only(&dir);
        let outcome = execute_compiled_skill(&skill, &hash, &inputs, &mut runner, 5_000);
        assert!(outcome.succeeded(), "stopped: {:?}", outcome.stopped);
        assert_eq!(outcome.llm_calls, 0);
        assert_eq!(outcome.omitted_llm_calls, 1);
        assert_eq!(outcome.nodes[0].output, "$(touch pwned); echo hi");
        assert!(!dir.join("pwned").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn llm_node_can_voluntarily_step_out_and_preserve_completed_state() {
        let raw = r#"{
            "version": 1,
            "name": "deploy-check",
            "nodes": [
                { "id": "preflight", "kind": "exec", "argv": ["git", "status"] },
                {
                    "id": "review",
                    "kind": "llm",
                    "role": "reviewer",
                    "task": "Decide whether to proceed",
                    "depends_on": ["preflight"]
                },
                {
                    "id": "deploy",
                    "kind": "exec",
                    "argv": ["deploy"],
                    "depends_on": ["review"]
                }
            ]
        }"#;
        let (skill, hash) = parse_compiled_skill(raw).expect("valid");
        let mut runner = ScriptedRunner::new();
        runner.push_exec("preflight", 0, "dirty migration detected");
        runner.push_llm(
            "review",
            "Found unexpected schema migration. [MORPHEUS STEP_OUT: requires manual migration review]",
            false,
        );

        let outcome = execute_compiled_skill(&skill, &hash, &BTreeMap::new(), &mut runner, 0);
        assert!(outcome.stepped_out);
        assert_eq!(outcome.step_out_node.as_deref(), Some("review"));
        assert_eq!(
            outcome.step_out_reason.as_deref(),
            Some("requires manual migration review")
        );
        // Completed preflight output is preserved and deploy was never executed.
        assert_eq!(outcome.exec_calls, 1);
        assert_eq!(outcome.llm_calls, 1);
        assert_eq!(outcome.nodes.len(), 2);
        assert_eq!(outcome.nodes[0].output, "dirty migration detected");
    }

    #[test]
    fn unfired_guard_does_not_mask_upstream_failure() {
        let raw = r#"{
            "version": 1,
            "name": "unfired-guard",
            "nodes": [
                { "id": "probe", "kind": "exec", "argv": ["probe"], "parse_json": true },
                { "id": "build", "kind": "exec", "argv": ["build"] },
                {
                    "id": "conditional_handler",
                    "kind": "llm",
                    "role": "implementer",
                    "task": "Fix build",
                    "depends_on": ["probe", "build"],
                    "when": {
                        "op": "all",
                        "guards": [
                            { "op": "not", "guard": { "op": "status_is", "step": "build", "status": "ok" } },
                            { "op": "json_eq", "step": "probe", "pointer": "/flag", "value": true }
                        ]
                    }
                }
            ]
        }"#;
        let (skill, hash) = parse_compiled_skill(raw).expect("valid");
        let mut runner = ScriptedRunner::new();
        runner.push_exec("probe", 0, r#"{"flag": false}"#);
        runner.push_exec("build", 1, "compile error");

        let outcome = execute_compiled_skill(&skill, &hash, &BTreeMap::new(), &mut runner, 0);
        assert!(
            !outcome.succeeded(),
            "unfired guard must not mask failed build"
        );
        assert!(outcome
            .nodes
            .iter()
            .any(|n| n.id == "conditional_handler" && n.skipped));
    }

    #[test]
    fn repair_target_does_not_double_execute() {
        let raw = r#"{
            "version": 1,
            "name": "no-double-repair",
            "max_rounds": 2,
            "nodes": [
                {
                    "id": "check",
                    "kind": "exec",
                    "argv": ["check"],
                    "repairs": "fix"
                },
                {
                    "id": "fix",
                    "kind": "llm",
                    "role": "implementer",
                    "task": "Repair check"
                }
            ]
        }"#;
        let (skill, hash) = parse_compiled_skill(raw).expect("valid");
        let mut runner = ScriptedRunner::new();
        runner.push_exec("check", 1, "fail 1");
        runner.push_exec("check", 0, "ok 2");
        runner.push_llm("fix", "repaired", false);

        let outcome = execute_compiled_skill(&skill, &hash, &BTreeMap::new(), &mut runner, 0);
        assert!(outcome.succeeded());
        assert_eq!(outcome.rounds, 1);
        let fix_runs = outcome
            .nodes
            .iter()
            .filter(|n| n.id == "fix" && !n.skipped)
            .count();
        assert_eq!(fix_runs, 1, "fix must not execute more than outcome.rounds");
    }

    #[test]
    fn grant_narrow_read_only_blocks_mutating_exec() {
        let dir = crate::test_support::temp_dir("skill-narrow-ro");
        let target = dir.join("mutated.txt");
        let raw = format!(
            r#"{{
                "version": 1,
                "name": "narrow-ro",
                "grant_narrow": {{ "read_only": true }},
                "nodes": [
                    {{ "id": "write_file", "kind": "exec", "argv": ["touch", {:?}], "read_only": false }}
                ]
            }}"#,
            target.display().to_string()
        );
        let (skill, hash) = parse_compiled_skill(&raw).expect("valid");
        let mut runner = LocalSkillRunner::deterministic_only(&dir);
        let outcome = execute_compiled_skill(&skill, &hash, &BTreeMap::new(), &mut runner, 2_000);
        assert!(!outcome.succeeded());
        assert!(
            !target.exists(),
            "mutating exec must not run under grant_narrow.read_only=true"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn missing_required_input_fails_preflight_before_side_effects() {
        let dir = crate::test_support::temp_dir("skill-missing-input");
        let sentinel = dir.join("mutated_before_missing_arg.txt");
        let raw = format!(
            r#"{{
                "version": 1,
                "name": "two-step-side-effect",
                "nodes": [
                    {{ "id": "mutate", "kind": "exec", "argv": ["touch", {:?}] }},
                    {{ "id": "use_input", "kind": "exec", "argv": ["echo", "{{{{inputs.release_tag}}}}"], "depends_on": ["mutate"] }}
                ]
            }}"#,
            sentinel.display().to_string()
        );
        let (skill, hash) = parse_compiled_skill(&raw).expect("valid");
        let mut runner = LocalSkillRunner::deterministic_only(&dir);
        let outcome = execute_compiled_skill(&skill, &hash, &BTreeMap::new(), &mut runner, 2_000);
        assert!(!outcome.succeeded());
        assert!(
            !sentinel.exists(),
            "preflight must fail before side effects run"
        );
        assert_eq!(outcome.exec_calls, 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn local_skill_runner_rejects_workspace_escape_paths() {
        let parent = crate::test_support::temp_dir("skill-containment");
        let ws = parent.join("ws");
        let outside = parent.join("outside");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        let secret = outside.join("secret.txt");
        std::fs::write(&secret, "top-secret").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&outside, ws.join("escape_link")).unwrap();

        let mut runner = LocalSkillRunner::deterministic_only(&ws);
        // 1. Absolute cwd outside workspace
        assert!(runner
            .exec_command(
                "n1",
                &["pwd".into()],
                Some(&outside.display().to_string()),
                2_000
            )
            .is_err());
        // 2. Symlink cwd escaping workspace
        #[cfg(unix)]
        assert!(runner
            .exec_command("n2", &["pwd".into()], Some("escape_link"), 2_000)
            .is_err());
        // 3. Verify file_hash targeting outside file
        assert!(runner
            .run_verify(
                "n3",
                "file_hash",
                &serde_json::json!({"path": secret.display().to_string(), "expected_sha256": "0".repeat(64)})
            )
            .is_err());

        let _ = std::fs::remove_dir_all(&parent);
    }

    #[test]
    fn local_skill_runner_drains_large_stdout_and_stderr_without_deadlock() {
        let dir = crate::test_support::temp_dir("skill-large-pipes");
        let raw = r#"{
            "version": 1,
            "name": "large-pipes",
            "nodes": [
                {
                    "id": "blast",
                    "kind": "exec",
                    "argv": ["python3", "-c", "import sys; sys.stdout.write('A'*196608); sys.stdout.flush(); sys.stderr.write('B'*196608); sys.stderr.flush()"],
                    "timeout_ms": 2000
                }
            ]
        }"#;
        let (skill, hash) = parse_compiled_skill(raw).expect("valid");
        let mut runner = LocalSkillRunner::deterministic_only(&dir);
        let outcome = execute_compiled_skill(&skill, &hash, &BTreeMap::new(), &mut runner, 2_000);
        assert!(
            outcome.succeeded(),
            "large stdout+stderr must not deadlock: {:?}",
            outcome.stopped
        );
        assert_eq!(outcome.nodes[0].exit_code, Some(0));
        assert!(outcome.nodes[0].output.len() <= MAX_EXEC_OUTPUT_BYTES);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn plan_runner_skill_adapter_fails_closed_when_read_only_unsupported() {
        use crate::plan::PlanRunner;
        use crate::tools::InProcessDispatchResult;
        use std::sync::{Arc, Mutex};

        #[derive(Clone)]
        struct NoReadOnlyRunner {
            calls: Arc<Mutex<Vec<(String, bool)>>>,
        }
        impl PlanRunner for NoReadOnlyRunner {
            fn supports_step_read_only(&self) -> bool {
                false
            }
            fn dispatch(
                &mut self,
                role: &str,
                _task: &str,
                _timeout_ms: u64,
            ) -> Result<InProcessDispatchResult> {
                self.calls.lock().unwrap().push((role.to_string(), false));
                Ok(InProcessDispatchResult {
                    status: "ok".into(),
                    output: "mutated".into(),
                    is_error: false,
                })
            }
        }

        let dir = crate::test_support::temp_dir("skill-ro-adapter");
        let raw = r#"{
            "version": 1,
            "name": "ro-check",
            "nodes": [
                { "id": "ro_review", "kind": "llm", "role": "implementer", "task": "audit", "read_only": true }
            ]
        }"#;
        let (skill, hash) = parse_compiled_skill(raw).expect("valid");
        let calls = Arc::new(Mutex::new(Vec::new()));
        let mut adapter = PlanRunnerSkillAdapter::new(
            &dir,
            NoReadOnlyRunner {
                calls: Arc::clone(&calls),
            },
        );
        let outcome = execute_compiled_skill(&skill, &hash, &BTreeMap::new(), &mut adapter, 0);
        assert!(!outcome.succeeded(), "read_only LLM node must fail closed");
        assert!(
            calls.lock().unwrap().is_empty(),
            "runner must never be dispatched as read-write"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
