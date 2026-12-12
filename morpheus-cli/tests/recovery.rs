#![cfg(target_os = "linux")]

//! Interrupted execution recovery.
//!
//! A plan run is killed with SIGKILL while its reviewer is still working (the
//! terminal closed, the machine restarted, or the operator killed the process).
//! The durable journal must let `morpheus plan resume` continue without
//! re-running the completed implementer step, and the run must complete once
//! the reviewer answers.

mod support;

use std::process::Stdio;
use std::time::{Duration, Instant};
use support::harness::{fixture_script, write_executable};
use support::TestWorkspace;

fn install_harnesses(ws: &TestWorkspace) {
    let impl_calls = ws.bin.join("impl.calls");
    let rev_calls = ws.bin.join("rev.calls");
    let reviewer_started = ws.bin.join("reviewer.started");
    let marker = format!("MORPHEUS-RESUME-REVIEWER-{}", std::process::id());
    let script = format!(
        r#"#!/bin/sh
case "$*" in
  *"[MORPHEUS REVIEWER]"*)
    n=$(cat '{rev}' 2>/dev/null || echo 0); n=$((n+1)); echo "$n" > '{rev}'
    if [ "$n" -eq 1 ]; then
      : > '{started}'
      printf '%s' '{{"type":"result","subtype":"success","is_error":false,"duration_ms":1,"num_turns":1,"result":"prose before the crash"}}' >/dev/null
      exec python3 -c 'import time; time.sleep(60)' {marker}
    fi
    printf '%s' '{{"type":"result","subtype":"success","is_error":false,"duration_ms":1,"num_turns":1,"result":"{{\"verdict\":\"PASS\",\"findings\":[]}}"}}'
    ;;
  *"[MORPHEUS IMPLEMENTER]"*)
    n=$(cat '{imp}' 2>/dev/null || echo 0); n=$((n+1)); echo "$n" > '{imp}'
    printf '%s' '{{"type":"result","subtype":"success","is_error":false,"duration_ms":1,"num_turns":1,"result":"implemented once"}}'
    ;;
  *)
    printf '%s' '{{"type":"result","subtype":"success","is_error":false,"duration_ms":1,"num_turns":1,"result":"Synthesis."}}'
    ;;
esac
"#,
        rev = rev_calls.display(),
        started = reviewer_started.display(),
        imp = impl_calls.display(),
        marker = marker
    );
    write_executable(&ws.bin, "reasonix", &script);

    let plan = fixture_script("claude/plan_valid.jsonl", 0);
    let synthesis = fixture_script("claude/synthesis_ok.jsonl", 0);
    let claude = format!(
        "#!/bin/sh\ncase \"$*\" in\n  *\"MORPHEUS PLAN RESULT\"*)\n{synthesis}\n    ;;\n  *)\n{plan}\n    ;;\nesac\n",
        synthesis = synthesis.trim_start_matches("#!/bin/sh\n"),
        plan = plan.trim_start_matches("#!/bin/sh\n")
    );
    write_executable(&ws.bin, "claude", &claude);
}

fn descendants(root: u32) -> Vec<u32> {
    let mut children: std::collections::HashMap<u32, Vec<u32>> = Default::default();
    if let Ok(entries) = std::fs::read_dir("/proc") {
        for entry in entries.flatten() {
            let Ok(name) = entry.file_name().into_string() else {
                continue;
            };
            let Ok(pid) = name.parse::<u32>() else {
                continue;
            };
            let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
                continue;
            };
            if let Some((_, rest)) = stat.rsplit_once(')') {
                let mut fields = rest.split_whitespace();
                let _state = fields.next();
                if let Some(parent) = fields.next().and_then(|p| p.parse::<u32>().ok()) {
                    children.entry(parent).or_default().push(pid);
                }
            }
        }
    }
    let mut out = Vec::new();
    let mut stack = vec![root];
    while let Some(current) = stack.pop() {
        if let Some(kids) = children.get(&current) {
            for kid in kids {
                out.push(*kid);
                stack.push(*kid);
            }
        }
    }
    out
}

#[test]
fn a_sigkilled_plan_resumes_without_duplicating_the_completed_step() {
    let ws = TestWorkspace::new("recovery");
    ws.init();
    ws.write_user_team("reasonix", Some("reasonix"));
    install_harnesses(&ws);
    let impl_calls = ws.bin.join("impl.calls");
    let rev_calls = ws.bin.join("rev.calls");
    let reviewer_started = ws.bin.join("reviewer.started");

    let mut command = ws.command();
    ws.with_bin_on_path(&mut command);
    let mut child = command
        .arg("--json")
        .args([
            "run",
            "--role",
            "orchestrator",
            "--harness",
            "claude",
            "delegate the fixture work",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn orchestrator");

    support::wait_until(Duration::from_secs(30), || {
        reviewer_started.is_file().then_some(())
    })
    .unwrap_or_else(|| panic!("reviewer never started"));

    // Simulate a terminal close / crash: kill the process and every child it
    // owns, including the fake reviewer's sleeping process.
    let root = child.id();
    let mut victims = descendants(root);
    victims.push(root);
    for pid in victims.iter().rev() {
        unsafe {
            libc::kill(*pid as libc::pid_t, libc::SIGKILL);
        }
    }
    let _ = child.wait();

    // The journal survived. Find the run and resume it.
    let list = ws.run_json(&["plan", "list"]);
    let runs = list["runs"].as_array().cloned().unwrap_or_default();
    assert_eq!(runs.len(), 1, "one durable run expected: {list:#}");
    let run_id = runs[0]["id"].as_str().expect("run id").to_string();
    assert_ne!(runs[0]["status"], "completed", "{list:#}");

    let resumed_at = Instant::now();
    let mut resume_cmd = ws.command();
    ws.with_bin_on_path(&mut resume_cmd);
    let resumed_output = resume_cmd
        .args(["--json", "plan", "resume", &run_id])
        .output()
        .expect("resume plan");
    let resumed = support::json_stdout(&resumed_output);
    assert_eq!(resumed["status"], "pass", "{resumed:#}");
    let steps = resumed["outcome"]["steps"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    assert_eq!(steps.len(), 2, "{resumed:#}");
    assert_eq!(steps[0]["status"], "ok", "implementer step: {resumed:#}");
    assert_eq!(steps[1]["status"], "ok", "reviewer retried: {resumed:#}");
    assert_eq!(
        resumed["outcome"]["verdict"]["verdict"], "PASS",
        "{resumed:#}"
    );
    assert!(
        resumed_at.elapsed() < Duration::from_secs(30),
        "resume took {:?}",
        resumed_at.elapsed()
    );

    // The completed step was not re-executed; the interrupted one was retried.
    assert_eq!(
        counter(&impl_calls),
        1,
        "the completed implementer step ran again"
    );
    assert_eq!(
        counter(&rev_calls),
        2,
        "the interrupted reviewer was not retried exactly once"
    );

    // The run is now complete and cannot be resumed a second time.
    let after = ws.run_json(&["plan", "list"]);
    assert_eq!(after["runs"][0]["status"], "completed", "{after:#}");
}

fn counter(path: &std::path::Path) -> u64 {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|text| text.trim().parse::<u64>().ok())
        .unwrap_or(0)
}
