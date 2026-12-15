//! Deterministic post-session workflow miner.
//!
//! Scans recorded session transcripts with zero LLM tokens, finds repeated
//! command sequences across turns/sessions, abstracts varying arguments into
//! typed `{{inputs.*}}` slots, and synthesizes validated [`CompiledSkill`]
//! (`skill.dag.json`) candidates complete with guarded `Llm` recovery and
//! `[MORPHEUS STEP_OUT: ...]` discretion.

use crate::sessions::ReplayToolCall;
use crate::skill_dag::{
    validate_compiled_skill, CompiledSkill, EdgeGuard, SkillNode, StepKind, COMPILED_SKILL_VERSION,
    DEFAULT_SKILL_MAX_ROUNDS, STEP_OUT_MARKER,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

/// Minimum contiguous command steps in a mined workflow.
pub const MIN_MINED_STEPS: usize = 2;
/// Maximum contiguous command steps in a mined workflow.
pub const MAX_MINED_STEPS: usize = 6;

/// One mined workflow candidate discovered from historical transcripts.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MinedSkillCandidate {
    pub suggested_name: String,
    pub occurrences: usize,
    pub step_count: usize,
    pub score: usize,
    pub input_names: Vec<String>,
    pub sample_commands: Vec<String>,
    pub skill: CompiledSkill,
}

/// Mine repeated command workflows from all Morpheus `.jsonl` transcripts under
/// `<state_dir>/transcripts`.
pub fn mine_skills_from_state_dir(
    state_dir: &Path,
    min_occurrences: usize,
) -> Vec<MinedSkillCandidate> {
    let dir = state_dir.join("transcripts");
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut paths: Vec<_> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("jsonl"))
        .collect();
    paths.sort();

    let mut sequences: Vec<Vec<Vec<String>>> = Vec::new();
    for path in paths {
        let Ok(raw) = std::fs::read_to_string(&path) else {
            continue;
        };
        for line in raw.lines() {
            let Ok(row) = serde_json::from_str::<Value>(line) else {
                continue;
            };
            let Some(tools_val) = row.get("tools") else {
                continue;
            };
            let Ok(tools) = serde_json::from_value::<Vec<ReplayToolCall>>(tools_val.clone()) else {
                continue;
            };
            let cmds = extract_safe_commands(&tools);
            if cmds.len() >= MIN_MINED_STEPS {
                sequences.push(cmds);
            }
        }
    }

    mine_skills_from_sequences(&sequences, min_occurrences)
}

/// Extract argv-safe deterministic commands from a turn's [`ReplayToolCall`]s.
///
/// Commands containing shell control operators (`|`, `;`, `&&`, `||`, `>`, `<`,
/// `$`, `` ` ``) are skipped so mined `Exec` nodes never require a shell.
pub fn extract_safe_commands(tools: &[ReplayToolCall]) -> Vec<Vec<String>> {
    let mut out = Vec::new();
    for call in tools {
        let tool = call.tool.trim().to_ascii_lowercase();
        if !matches!(tool.as_str(), "bash" | "shell" | "exec" | "run_command") {
            continue;
        }
        if let Some(argv) = parse_safe_argv(&call.summary) {
            out.push(argv);
        }
    }
    out
}

/// Split a simple command string into argv elements, returning `None` if it
/// uses shell pipes, redirects, subshells, or variable expansion.
pub fn parse_safe_argv(raw: &str) -> Option<Vec<String>> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    for forbidden in ["|", ";", "&&", "||", ">", "<", "$(", "`", "\n"] {
        if trimmed.contains(forbidden) {
            return None;
        }
    }
    let mut args = Vec::new();
    let mut cur = String::new();
    let mut in_single = false;
    let mut in_double = false;
    for ch in trimmed.chars() {
        match ch {
            '\'' if !in_double => in_single = !in_single,
            '"' if !in_single => in_double = !in_double,
            c if c.is_whitespace() && !in_single && !in_double => {
                if !cur.is_empty() {
                    args.push(std::mem::take(&mut cur));
                }
            }
            '$' if !in_single => return None,
            c => cur.push(c),
        }
    }
    if in_single || in_double {
        return None;
    }
    if !cur.is_empty() {
        args.push(cur);
    }
    if args.is_empty() || args[0].trim().is_empty() {
        return None;
    }
    Some(args)
}

/// Structural key for one command: `(program, arity, constant flag positions)`.
fn command_signature(argv: &[String]) -> String {
    let mut parts = Vec::with_capacity(argv.len());
    for (idx, tok) in argv.iter().enumerate() {
        if idx == 0 || tok.starts_with('-') {
            parts.push(tok.clone());
        } else if idx == 1 && !tok.contains('/') && !tok.contains('.') {
            // Keep subcommands (e.g. `cargo test`, `git status`) part of the signature.
            parts.push(tok.clone());
        } else {
            parts.push("*".to_string());
        }
    }
    parts.join("\u{1f}")
}

type CommandSeq = Vec<Vec<String>>;

/// Mine repeated command workflows from pre-extracted turn command sequences.
pub fn mine_skills_from_sequences(
    sequences: &[CommandSeq],
    min_occurrences: usize,
) -> Vec<MinedSkillCandidate> {
    let min_occ = min_occurrences.max(2);
    // Map structural n-gram key -> list of concrete occurrences (each occurrence is a slice of argvs).
    let mut groups: BTreeMap<Vec<String>, Vec<CommandSeq>> = BTreeMap::new();

    for seq in sequences {
        if seq.len() < MIN_MINED_STEPS {
            continue;
        }
        let max_len = seq.len().min(MAX_MINED_STEPS);
        for len in MIN_MINED_STEPS..=max_len {
            let mut seen_in_seq: BTreeSet<Vec<String>> = BTreeSet::new();
            for start in 0..=(seq.len() - len) {
                let window = &seq[start..start + len];
                let key: Vec<String> = window.iter().map(|a| command_signature(a)).collect();
                if seen_in_seq.insert(key.clone()) {
                    groups.entry(key).or_default().push(window.to_vec());
                }
            }
        }
    }

    // Drop strict sub-windows that have no more occurrences than a longer parent window.
    let frequent: Vec<(Vec<String>, Vec<CommandSeq>)> = groups
        .into_iter()
        .filter(|(_, occs)| occs.len() >= min_occ)
        .collect();

    let mut candidates = Vec::new();
    for (key, occs) in &frequent {
        let subsumed = frequent.iter().any(|(other_key, other_occs)| {
            other_key.len() > key.len()
                && other_occs.len() >= occs.len()
                && other_key.windows(key.len()).any(|w| w == key.as_slice())
        });
        if subsumed {
            continue;
        }
        if let Some(candidate) = synthesize_candidate(occs) {
            candidates.push(candidate);
        }
    }

    candidates.sort_by(|a, b| {
        b.score
            .cmp(&a.score)
            .then_with(|| b.occurrences.cmp(&a.occurrences))
            .then_with(|| a.suggested_name.cmp(&b.suggested_name))
    });
    candidates
}

fn synthesize_candidate(occurrences: &[Vec<Vec<String>>]) -> Option<MinedSkillCandidate> {
    let first = occurrences.first()?;
    let step_count = first.len();
    if step_count < MIN_MINED_STEPS {
        return None;
    }

    let mut input_names: Vec<String> = Vec::new();
    let mut templated_steps: Vec<Vec<String>> = Vec::with_capacity(step_count);
    let mut sample_commands: Vec<String> = Vec::with_capacity(step_count);

    for (step_idx, step_argv) in first.iter().enumerate() {
        let mut templated_argv = Vec::with_capacity(step_argv.len());
        for (tok_idx, baseline) in step_argv.iter().enumerate() {
            let all_same = occurrences
                .iter()
                .all(|occ| occ[step_idx].get(tok_idx) == Some(baseline));
            if all_same || tok_idx == 0 {
                templated_argv.push(baseline.clone());
            } else {
                let param = format!("arg_{}", input_names.len() + 1);
                input_names.push(param.clone());
                templated_argv.push(format!("{{{{inputs.{param}}}}}"));
            }
        }
        sample_commands.push(templated_argv.join(" "));
        templated_steps.push(templated_argv);
    }

    let suggested_name = derive_skill_name(&templated_steps);
    let mut props = Map::new();
    for name in &input_names {
        props.insert(
            name.clone(),
            json!({ "type": "string", "description": format!("Parameterized argument {name}") }),
        );
    }
    let inputs_schema = if props.is_empty() {
        Value::Null
    } else {
        json!({
            "type": "object",
            "properties": props,
            "required": input_names,
            "additionalProperties": false
        })
    };

    let mut nodes: Vec<SkillNode> = Vec::with_capacity(step_count + 1);
    let mut exec_ids: Vec<String> = Vec::with_capacity(step_count);
    for (idx, argv) in templated_steps.into_iter().enumerate() {
        let id = format!("step_{}", idx + 1);
        let (depends_on, when) = if idx == 0 {
            (Vec::new(), None)
        } else {
            let prev = format!("step_{idx}");
            (
                vec![prev.clone()],
                Some(EdgeGuard::ExitCodeEq {
                    step: prev,
                    code: 0,
                }),
            )
        };
        nodes.push(SkillNode {
            id: id.clone(),
            kind: StepKind::Exec {
                argv,
                cwd: None,
                read_only: false,
                parse_json: false,
            },
            depends_on,
            when,
            repairs: None,
            timeout_ms: None,
        });
        exec_ids.push(id);
    }

    let fail_guards: Vec<EdgeGuard> = exec_ids
        .iter()
        .map(|id| EdgeGuard::ExitCodeNe {
            step: id.clone(),
            code: 0,
        })
        .collect();
    nodes.push(SkillNode {
        id: "recover".to_string(),
        kind: StepKind::Llm {
            role: "implementer".to_string(),
            task: format!(
                "One of the deterministic steps in `{suggested_name}` failed. Inspect the failure and repair it, or emit `{STEP_OUT_MARKER} <reason>]` to step off the rails and hand control back."
            ),
            read_only: false,
            output_schema: None,
        },
        depends_on: exec_ids,
        when: Some(EdgeGuard::Any {
            guards: fail_guards,
        }),
        repairs: None,
        timeout_ms: None,
    });

    let skill = CompiledSkill {
        version: COMPILED_SKILL_VERSION,
        name: suggested_name.clone(),
        description: format!(
            "Mined from {} repeated runs ({} deterministic steps, 0 LLM tokens on happy path).",
            occurrences.len(),
            step_count
        ),
        inputs: inputs_schema,
        grant_narrow: None,
        max_rounds: DEFAULT_SKILL_MAX_ROUNDS,
        nodes,
        on_unhandled_error: None,
    };

    validate_compiled_skill(&skill).ok()?;
    let occ_count = occurrences.len();
    Some(MinedSkillCandidate {
        suggested_name,
        occurrences: occ_count,
        step_count,
        score: occ_count * step_count,
        input_names,
        sample_commands,
        skill,
    })
}

fn derive_skill_name(steps: &[Vec<String>]) -> String {
    let mut parts: Vec<String> = Vec::new();
    for step in steps.iter().take(3) {
        let prog = Path::new(&step[0])
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or(&step[0]);
        let clean_prog = sanitize_slug(prog);
        if !clean_prog.is_empty() && !parts.contains(&clean_prog) {
            parts.push(clean_prog);
        }
        if let Some(sub) = step.get(1) {
            if !sub.starts_with('-') && !sub.starts_with("{{") {
                let clean_sub = sanitize_slug(sub);
                if !clean_sub.is_empty() && !parts.contains(&clean_sub) {
                    parts.push(clean_sub);
                }
            }
        }
    }
    if parts.is_empty() {
        "mined-workflow".to_string()
    } else {
        parts.join("-")
    }
}

fn sanitize_slug(raw: &str) -> String {
    raw.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect::<String>()
        .trim_matches('-')
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::skill_dag::{
        execute_compiled_skill, ExecResult, LlmNodeResult, SkillRunner, VerifyResult,
    };

    #[test]
    fn mines_repeated_sequence_and_parameterizes_varying_arguments() {
        let seq1 = vec![
            vec!["cargo".into(), "clippy".into(), "-p".into(), "alpha".into()],
            vec!["cargo".into(), "test".into(), "-p".into(), "alpha".into()],
        ];
        let seq2 = vec![
            vec!["cargo".into(), "clippy".into(), "-p".into(), "beta".into()],
            vec!["cargo".into(), "test".into(), "-p".into(), "beta".into()],
        ];
        let mined = mine_skills_from_sequences(&[seq1, seq2], 2);
        assert_eq!(mined.len(), 1);
        let top = &mined[0];
        assert_eq!(top.occurrences, 2);
        assert_eq!(top.step_count, 2);
        assert_eq!(top.input_names, vec!["arg_1", "arg_2"]);
        assert_eq!(top.sample_commands[0], "cargo clippy -p {{inputs.arg_1}}");
        assert_eq!(top.sample_commands[1], "cargo test -p {{inputs.arg_2}}");
        // Mined skill has 2 Exec nodes + 1 guarded Llm recovery node.
        assert_eq!(top.skill.nodes.len(), 3);
        assert_eq!(top.skill.nodes[2].id, "recover");

        // Verify the mined skill runs on the happy path with 0 LLM calls.
        struct OkRunner;
        impl SkillRunner for OkRunner {
            fn exec_command(
                &mut self,
                _id: &str,
                _argv: &[String],
                _cwd: Option<&str>,
                _t: u64,
            ) -> crate::error::Result<ExecResult> {
                Ok(ExecResult {
                    exit_code: 0,
                    stdout: "ok".into(),
                    stderr: String::new(),
                })
            }
            fn run_verify(
                &mut self,
                _id: &str,
                _c: &str,
                _a: &Value,
            ) -> crate::error::Result<VerifyResult> {
                unreachable!()
            }
            fn dispatch_llm(
                &mut self,
                _id: &str,
                _r: &str,
                _t: &str,
                _ro: bool,
                _to: u64,
            ) -> crate::error::Result<LlmNodeResult> {
                panic!("happy path must not call llm")
            }
        }

        let mut inputs = BTreeMap::new();
        inputs.insert("arg_1".to_string(), "gamma".to_string());
        inputs.insert("arg_2".to_string(), "gamma".to_string());
        let outcome = execute_compiled_skill(&top.skill, "hash", &inputs, &mut OkRunner, 0);
        assert!(outcome.succeeded());
        assert_eq!(outcome.exec_calls, 2);
        assert_eq!(outcome.llm_calls, 0);
        assert_eq!(outcome.omitted_llm_calls, 1);
    }

    #[test]
    fn safe_argv_rejects_shell_metacharacters() {
        assert!(parse_safe_argv("cargo test | grep fail").is_none());
        assert!(parse_safe_argv("rm -rf $HOME").is_none());
        assert!(parse_safe_argv("echo a && echo b").is_none());
        assert_eq!(
            parse_safe_argv("cargo test -p \"my crate\""),
            Some(vec![
                "cargo".into(),
                "test".into(),
                "-p".into(),
                "my crate".into()
            ])
        );
    }
}
