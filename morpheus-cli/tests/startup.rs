//! Startup and interaction responsiveness in the real terminal.
//!
//! The numbers here are generous debug-build ceilings, not performance
//! budgets: they exist to catch a blocked render thread, a synchronous
//! discovery pass or an input path that stops repainting. Release-build
//! measurements live in `tests/perf.rs` and `docs/PERFORMANCE.md`.

mod support;

use std::time::{Duration, Instant};
use support::TestWorkspace;

#[test]
fn the_pane_reaches_an_interactive_frame_quickly_and_echoes_input_without_blocking() {
    let ws = TestWorkspace::new("startup-responsive");
    ws.init();

    let spawned = Instant::now();
    let mut tui = ws.spawn_pane(
        &[
            "--role",
            "free",
            "--harness",
            "morpheus",
            "--provider",
            "ollama",
        ],
        40,
        130,
    );
    tui.wait_for_text("Ctrl+C quit", Duration::from_secs(20));
    let first_frame = spawned.elapsed();
    assert!(
        first_frame < Duration::from_secs(10),
        "first interactive frame took {first_frame:?} in a debug build"
    );

    // The composer must echo immediately: the render thread may not be doing
    // discovery, model probing or provider work between key and paint.
    let typed = Instant::now();
    tui.write_text("hello terminal").expect("type");
    tui.wait_for_text("hello terminal", Duration::from_secs(5));
    let echo = typed.elapsed();
    assert!(
        echo < Duration::from_millis(1500),
        "input echo took {echo:?}"
    );

    // No input is lost: the full draft survives a resize.
    tui.resize(30, 100).expect("resize");
    tui.wait_for_text("hello terminal", Duration::from_secs(5));

    eprintln!("first frame {first_frame:?}; first echo {echo:?}");

    tui.ctrl('c').expect("ctrl+c");
    // Ctrl+C is armed once; a second press quits when idle.
    tui.ctrl('c').expect("ctrl+c again");
    let code = tui
        .wait_for_exit(Duration::from_secs(15))
        .unwrap_or_else(|| panic!("TUI did not exit\n{}", tui.dump()));
    assert_eq!(code, 0, "clean exit\n{}", tui.dump());
}
