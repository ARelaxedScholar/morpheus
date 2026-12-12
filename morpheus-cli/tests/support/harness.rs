//! Fake external harnesses built from realistic protocol fixtures.
//!
//! A fake harness is a real executable on `PATH`; the production adapter
//! spawns it, parses its stdout exactly as it parses the vendor CLI, and the
//! plan/verdict normalizers run unchanged. Fixtures live in
//! `tests/fixtures/<harness>/<case>.jsonl` so the wire protocol under test is
//! reviewable on its own.

use std::path::{Path, PathBuf};

pub fn write_executable(dir: &Path, name: &str, script: &str) -> PathBuf {
    let path = dir.join(name);
    std::fs::create_dir_all(dir).expect("fake harness dir");
    std::fs::write(&path, script).expect("write fake harness");
    use std::os::unix::fs::PermissionsExt;
    let mut permissions = std::fs::metadata(&path)
        .expect("fake harness stat")
        .permissions();
    permissions.set_mode(0o755);
    std::fs::set_permissions(&path, permissions).expect("chmod fake harness");
    path
}

/// Read a fixture and return its non-empty lines.
pub fn fixture_lines(relative: &str) -> Vec<String> {
    let path = crate::support::fixture(relative);
    std::fs::read_to_string(&path)
        .unwrap_or_else(|error| panic!("read fixture {}: {error}", path.display()))
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(str::to_string)
        .collect()
}

/// A shell script that emits a fixture, one line at a time, optionally sleeping
/// between lines so a streaming consumer sees incremental events.
pub fn fixture_script(relative: &str, delay_ms: u64) -> String {
    let lines = fixture_lines(relative);
    let mut script = String::from("#!/bin/sh\n");
    if delay_ms == 0 {
        script.push_str("cat <<'MORPHEUS_FIXTURE_EOF'\n");
        for line in &lines {
            script.push_str(line);
            script.push('\n');
        }
        script.push_str("MORPHEUS_FIXTURE_EOF\n");
        return script;
    }
    script.push_str("while IFS= read -r line; do\n");
    script.push_str("  printf '%s\\n' \"$line\"\n");
    script.push_str(&format!("  sleep {}\n", delay_ms as f64 / 1000.0));
    script.push_str("done <<'MORPHEUS_FIXTURE_EOF'\n");
    for line in &lines {
        script.push_str(line);
        script.push('\n');
    }
    script.push_str("MORPHEUS_FIXTURE_EOF\n");
    script
}

/// A plan-carrying envelope for the reasonix/pi-shaped JSON result protocol.
pub fn result_envelope(text: &str) -> String {
    serde_json::json!({
        "type": "result",
        "subtype": "success",
        "is_error": false,
        "duration_ms": 1,
        "num_turns": 1,
        "result": text,
        "usage": {"input_tokens": 1, "output_tokens": 1, "cache_read_input_tokens": 0}
    })
    .to_string()
}

/// A CLI-harness stand-in keyed by prompt content. Each reply is the raw
/// stdout the production normalizer will parse.
///
/// `env_var` optionally selects a branch from the environment (`$FAKE_MODE`).
/// A call counter is written to `<dir>/<name>.calls`, so a test can prove the
/// planner was called exactly once.
pub fn prompt_keyed_harness(
    dir: &Path,
    name: &str,
    replan: &[(&str, &str)],
    fallback: &str,
) -> PathBuf {
    let mut script = String::from("#!/bin/sh\n");
    script.push_str(&format!(
        "printf '%s\\n' \"$*\" >> '{}.args'\n",
        dir.join(name).display()
    ));
    let mut first = true;
    for (needle, reply) in replan {
        let keyword = if first { "if" } else { "elif" };
        first = false;
        script.push_str(&format!(
            "{keyword} printf '%s' \"$*\" | grep -F -q -- {needle:?}; then\n  cat <<'REPLY_EOF'\n{reply}\nREPLY_EOF\n"
        ));
    }
    if first {
        script.push_str("if false; then\n  :\n");
    }
    script.push_str(&format!(
        "else\n  cat <<'REPLY_EOF'\n{fallback}\nREPLY_EOF\nfi\n"
    ));
    write_executable(dir, name, &script)
}

/// A tiny deterministic harness that emits one line per fixture, and records
/// its argv so tests can assert the adapter's flags.
pub fn recording_fixture_harness(
    dir: &Path,
    name: &str,
    fixture_relative: &str,
    delay_ms: u64,
) -> PathBuf {
    let mut script = String::from("#!/bin/sh\n");
    script.push_str(&format!(
        "printf '%s\\n' \"$*\" >> '{}.args'\n",
        dir.join(name).display()
    ));
    script.push_str(&fixture_script(fixture_relative, delay_ms));
    write_executable(dir, name, &script)
}
