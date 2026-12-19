//! Switching model and harness through the real terminal.
//!
//! Ctrl+P opens the model picker; selecting a model updates the persistent
//! status line. Tab cycles roles and applies that role's declared harness, so
//! the status line changes harness without starting a turn.

mod support;

use std::time::Duration;
use support::provider::{Chunk, FakeProvider};
use support::TestWorkspace;

const START: Duration = Duration::from_secs(25);

fn set_toml_string(toml: &str, key: &str, value: &str) -> String {
    let prefix = format!("{key} = ");
    let mut replaced = false;
    let mut out: Vec<String> = toml
        .lines()
        .map(|line| {
            if !replaced && line.trim_start().starts_with(&prefix) {
                replaced = true;
                format!("{key} = \"{value}\"")
            } else {
                line.to_string()
            }
        })
        .collect();
    if !replaced {
        out.push(format!("{key} = \"{value}\""));
    }
    out.join("\n") + "\n"
}

#[test]
fn the_model_picker_changes_the_model_and_tab_cycles_the_harness() {
    let ws = TestWorkspace::new("tui-switch");
    ws.init();
    // Ensure the implementer profile explicitly declares an external harness
    // distinct from `morpheus`, so the Tab-cycle assertion holds deterministically
    // regardless of which CLIs happen to be installed on the test host's PATH.
    let implementer = ws.read(".morpheus/profiles/implementer.toml");
    let implementer = set_toml_string(&implementer, "harness", "claude");
    let implementer = set_toml_string(&implementer, "adapter_tier", "native_cli");
    ws.write(".morpheus/profiles/implementer.toml", &implementer);
    let added = ws.run(&[
        "models",
        "add",
        "ollama",
        "fixture-model-zeta",
        "--workspace",
        "--label",
        "Fixture Zeta",
    ]);
    assert!(
        added.status.success(),
        "models add failed: {}",
        String::from_utf8_lossy(&added.stderr)
    );

    let provider = FakeProvider::start(|_body, _index| {
        vec![Chunk::text("unused"), Chunk::Finish("stop"), Chunk::Done]
    });
    let mut tui = ws.spawn_pane_with_env(
        &[
            "--role",
            "free",
            "--harness",
            "morpheus",
            "--provider",
            "ollama",
            "--base-url",
            &provider.base_url(),
        ],
        42,
        140,
        &[("OLLAMA_HOST", provider.base_url())],
    );
    tui.wait_for_text("Ctrl+C quit", START);

    // Model switch.
    tui.ctrl('p').expect("ctrl+p");
    tui.wait_for_text("◆ models", Duration::from_secs(10));
    for ch in "fixture-model-zeta".chars() {
        tui.write_text(&ch.to_string()).expect("type filter");
    }
    tui.wait_for_text("Fixture Zeta", Duration::from_secs(10));
    tui.enter().expect("select model");
    tui.wait_for_text("fixture-model-zeta", START);
    // The picker is gone and the status line carries the selection.
    assert!(
        support::wait_until(Duration::from_secs(5), || {
            (!tui.screen_contains("◆ models")).then_some(())
        })
        .is_some(),
        "the model picker did not close\n{}",
        tui.dump()
    );

    // Harness switch: free -> orchestrator -> implementer. The implementer
    // profile declares claude, so the harness line must change.
    tui.write_bytes(b"\t").expect("tab");
    tui.wait_for_text("orchestrator", Duration::from_secs(10));
    tui.write_bytes(b"\t").expect("tab");
    tui.wait_for_text("implementer", Duration::from_secs(10));
    let switched = tui.wait_for("claude", Duration::from_secs(10));
    assert!(
        switched.is_some(),
        "the harness line never changed to the role's harness\n{}",
        tui.dump()
    );

    tui.write_text("/quit").expect("quit");
    tui.enter().expect("enter");
    let code = tui
        .wait_for_exit(Duration::from_secs(15))
        .unwrap_or_else(|| panic!("TUI did not exit\n{}", tui.dump()));
    assert_eq!(code, 0, "clean exit\n{}", tui.dump());
}
