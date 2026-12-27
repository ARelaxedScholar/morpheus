//! The interactive control pane: one stdin loop, one persistent ribbon, one
//! dispatch path shared with `morpheus run`.

use crate::cli::{CardsCmd, Command, LedgerCmd, ProfilesCmd};
use crate::commands::{self, CliError, RunSpec};
use crate::theme::{self, Cell, Tone};
use crate::App;
use morpheus_runtime::{adapter_for, HandoffMessage, MorpheusEngine, RowKind};
use serde_json::json;
use std::io::{IsTerminal, Write};
use std::path::PathBuf;

struct PaneState {
    role: String,
    harness: String,
    provider: Option<String>,
    base_url: Option<String>,
    dry_run: bool,
    last_prompt: Option<String>,
    /// Exit status of the last dispatched turn. A plan can finish `pass` while
    /// its synthesis turn fails, so the pane must not treat every return as
    /// success.
    last_exit: i32,
    /// Handoff block queued for the next prompt after `/swap`.
    resumed_context: Option<String>,
    /// Project commands discovered once when the pane starts.
    custom_commands: Vec<morpheus_runtime::CustomCommand>,
}

/// Start the interactive pane. Interactive TTYs launch the full-screen
/// Ratatui control pane; piped stdin stays line-oriented so scripts and tests
/// remain deterministic.
pub fn run(
    app: &App,
    role: Option<String>,
    harness: Option<String>,
    provider: Option<String>,
    base_url: Option<String>,
) -> Result<i32, CliError> {
    if !app.json && std::io::stdin().is_terminal() && std::io::stdout().is_terminal() {
        return crate::tui::run(app, role, harness, provider, base_url);
    }

    let engine = app.engine()?;
    let profiles = engine.profiles();
    // `free.toml` sorts first on disk; skip it so the implicit default role is unchanged.
    let default_role = profiles
        .iter()
        .find(|profile| profile.role != "free")
        .or_else(|| profiles.first())
        .map(|profile| profile.role.clone())
        .unwrap_or_else(|| "orchestrator".to_string());
    let role = role.unwrap_or(default_role);
    let profile = engine.profile(&role)?.clone();
    adapter_for(&profile.harness)?;
    let harness = harness.unwrap_or_else(|| profile.harness.clone());
    adapter_for(&harness)?;

    let home = std::env::var_os("HOME").map(PathBuf::from);
    let custom_commands = morpheus_runtime::custom_commands::discover(
        &app.dir,
        home.as_deref(),
        morpheus_runtime::is_workspace_trusted(&app.dir),
    );

    let mut state = PaneState {
        role,
        harness,
        provider,
        base_url,
        dry_run: false,
        last_prompt: None,
        last_exit: 0,
        resumed_context: None,
        custom_commands,
    };

    if !app.json {
        print_status_header(app, &engine, &state)?;
    }

    loop {
        if !app.json && std::io::stdout().is_terminal() {
            print!("{} {} ", app.theme.teal("morpheus"), app.theme.dim("›"));
            let _ = std::io::stdout().flush();
        }

        let mut line = String::new();
        let read = std::io::stdin().read_line(&mut line)?;
        if read == 0 {
            if !app.json {
                println!();
                println!("{}", app.theme.dim("bye"));
            }
            break;
        }
        let input = line.trim();
        if input.is_empty() {
            continue;
        }

        if let Some(command) = commands::strip_slash_command(input) {
            match handle_slash(app, &engine, &mut state, command) {
                Ok(true) => print_status_header(app, &engine, &state)?,
                Ok(false) => {}
                Err(error) => report_error(app, &error),
            }
        } else if let Err(error) = dispatch_text(app, &engine, &mut state, input) {
            report_error(app, &error);
        }
    }
    // Scripted callers must see the last turn's failure, not a blanket success.
    Ok(state.last_exit)
}

/// Returns `true` when the compact status header should be reprinted.
fn handle_slash(
    app: &App,
    engine: &MorpheusEngine,
    state: &mut PaneState,
    command: &str,
) -> Result<bool, CliError> {
    let mut parts = command.split_whitespace();
    let name = parts.next().unwrap_or("");
    let rest: Vec<&str> = parts.collect();

    match name {
        "help" | "?" => help(app)?,
        "quit" | "exit" | "q" => {
            if app.json {
                app.emit("", json!({"pane": "exit"}));
                std::process::exit(0);
            }
            println!("{}", app.theme.dim("bye"));
            std::process::exit(0);
        }
        "status" => {
            commands::dispatch(app, Some(Command::Status))?;
            return Ok(true);
        }
        "onboard" | "setup" | "quickstart" | "welcome" | "tour" => {
            let mut args = crate::cli::OnboardArgs {
                check: true,
                ..Default::default()
            };
            if rest.first().copied() == Some("dotfiles") {
                args.export_dotfiles = true;
            }
            crate::onboard::cmd_onboard(app, args)?;
            return Ok(false);
        }
        "trust" => {
            match rest.first().copied() {
                None | Some("on" | "enable" | "yes" | "true") => {
                    commands::dispatch(
                        app,
                        Some(Command::Trust {
                            path: None,
                            revoke: false,
                            list: false,
                        }),
                    )?;
                }
                Some("status" | "inspect" | "check") => {
                    let surface = crate::onboard::inspect_workspace_trust_surface(&app.dir);
                    let human = surface.format_report(&app.dir);
                    say(app, &human, surface.to_json(&app.dir))?;
                }
                Some("revoke" | "--revoke" | "off" | "untrust" | "disable" | "false" | "no") => {
                    commands::dispatch(
                        app,
                        Some(Command::Trust {
                            path: None,
                            revoke: true,
                            list: false,
                        }),
                    )?;
                }
                Some("list" | "--list") => {
                    commands::dispatch(
                        app,
                        Some(Command::Trust {
                            path: None,
                            revoke: false,
                            list: true,
                        }),
                    )?;
                }
                Some(other) => {
                    return Err(CliError::Message(format!(
                        "unknown `/trust` action `{other}` (expected: status, enable, revoke, or list)"
                    )));
                }
            }
            return Ok(true);
        }
        "profiles" => {
            commands::dispatch(
                app,
                Some(Command::Profiles {
                    action: Some(ProfilesCmd::List),
                }),
            )?;
        }
        "role" => {
            let Some(role) = rest.first() else {
                return say(
                    app,
                    "usage: /role <role>",
                    json!({"pane": "usage", "command": "role"}),
                );
            };
            let profile = engine.profile(role)?;
            state.role = profile.role.clone();
            state.harness = profile.harness.clone();
            say(
                app,
                &format!(
                    "{} role {} · harness {}",
                    app.theme.green("switched"),
                    app.theme.cyan(&state.role),
                    app.theme.cyan(&state.harness)
                ),
                json!({"pane": "role", "role": state.role, "harness": state.harness}),
            )?;
            return Ok(true);
        }
        "harness" => {
            let Some(target) = rest.first() else {
                return say(
                    app,
                    "usage: /harness <name>",
                    json!({"pane": "usage", "command": "harness"}),
                );
            };
            let resolved = adapter_for(target)?;
            state.harness = resolved.name.to_string();
            say(
                app,
                &format!(
                    "{} harness {}",
                    app.theme.green("switched"),
                    app.theme.cyan(theme::harness_display(&state.harness))
                ),
                json!({"pane": "harness", "harness": state.harness}),
            )?;
            return Ok(true);
        }
        "swap" => {
            let Some(target) = rest.first() else {
                return say(
                    app,
                    "usage: /swap <harness>",
                    json!({"pane": "usage", "command": "swap"}),
                );
            };
            adapter_for(target)?;
            let handles = recent_handles(engine)?;
            let intent = state.last_prompt.clone().unwrap_or_else(|| {
                format!(
                    "Continue role {} under Morpheus after the swap.",
                    state.role
                )
            });
            let recent = state
                .last_prompt
                .clone()
                .map(|prompt| vec![HandoffMessage::new("user", prompt)])
                .unwrap_or_default();
            let packet =
                commands::handoff_packet(engine, &state.harness, target, &intent, handles, recent)?;
            commands::render_handoff(app, &packet)?;
            state.resumed_context = Some(packet.render_prompt_block(None));
            state.harness = (*target).to_string();
            return Ok(true);
        }
        "ledger" => {
            let lines = rest
                .first()
                .and_then(|value| value.parse::<usize>().ok())
                .unwrap_or(20);
            commands::dispatch(
                app,
                Some(Command::Ledger {
                    action: Some(LedgerCmd::Tail { lines }),
                }),
            )?;
        }
        "provider" => {
            let Some(provider) = rest.first() else {
                return say(
                    app,
                    "usage: /provider <name>",
                    json!({"pane": "usage", "command": "provider"}),
                );
            };
            state.provider = Some((*provider).to_string());
            say(
                app,
                &format!(
                    "{} provider {}",
                    app.theme.green("switched"),
                    app.theme.cyan(provider)
                ),
                json!({"pane": "provider", "provider": provider}),
            )?;
            return Ok(true);
        }
        "base-url" | "base_url" => {
            let Some(base_url) = rest.first() else {
                return say(
                    app,
                    "usage: /base-url <url>",
                    json!({"pane": "usage", "command": "base-url"}),
                );
            };
            state.base_url = Some((*base_url).to_string());
            say(
                app,
                &format!(
                    "{} base-url {}",
                    app.theme.green("switched"),
                    app.theme.cyan(base_url)
                ),
                json!({"pane": "base_url", "base_url": base_url}),
            )?;
            return Ok(true);
        }
        "cards" => {
            let query = rest.join(" ");
            let action = if query.is_empty() {
                CardsCmd::List
            } else {
                CardsCmd::Search { query }
            };
            commands::dispatch(
                app,
                Some(Command::Cards {
                    action: Some(action),
                }),
            )?;
        }
        "learn" => {
            let request = crate::learn::LearnRequest::parse(&rest);
            let outcome = crate::learn::learn(engine, &request)?;
            let mut human = format!(
                "learned {} · {}\n{}",
                app.theme.cyan(&outcome.card.slug),
                outcome.card.summary,
                app.theme.dim(&outcome.card.body)
            );
            if let Some(note) = &outcome.note {
                human.push('\n');
                human.push_str(note);
            }
            return say(
                app,
                &human,
                json!({
                    "pane": "learn",
                    "mark_seq": outcome.mark_seq,
                    "model": outcome.model,
                    "distilled": outcome.distilled,
                    "note": outcome.note,
                    "card": serde_json::to_value(&outcome.card).ok(),
                }),
            );
        }
        "unlearn" => {
            let target = match rest.as_slice() {
                [] => {
                    // Skip unreadable files instead of claiming there are no
                    // cards (same degradation as `cards list`).
                    let cards = engine
                        .memory()
                        .scan_cards()
                        .map(|(cards, _)| cards)
                        .unwrap_or_default();
                    let body = if cards.is_empty() {
                        "no cards to forget".to_string()
                    } else {
                        let mut body = cards
                            .iter()
                            .rev()
                            .take(10)
                            .map(|card| {
                                format!(
                                    "{}  [{}]  {}",
                                    card.slug,
                                    card.origin,
                                    commands::single_line(&card.summary)
                                )
                            })
                            .collect::<Vec<_>>()
                            .join("\n");
                        body.push_str("\n\n/unlearn <slug>  ·  /unlearn last");
                        body
                    };
                    return say(app, &body, json!({"pane": "unlearn", "cards": cards}))
                        .map(|_| true);
                }
                ["last"] => crate::unlearn::UnlearnTarget::Last,
                words => crate::unlearn::UnlearnTarget::Reference(words.join(" ")),
            };
            match crate::unlearn::unlearn(engine, &target)? {
                crate::unlearn::UnlearnOutcome::Removed(card) => {
                    say(
                        app,
                        &format!(
                            "forgotten {} [{}] · {}",
                            app.theme.cyan(&card.slug),
                            card.origin,
                            card.summary
                        ),
                        json!({"pane": "unlearn", "status": "forgotten", "card": serde_json::to_value(&card).ok()}),
                    )?;
                }
                crate::unlearn::UnlearnOutcome::NoMatch(message) => {
                    say(
                        app,
                        &message,
                        json!({"pane": "unlearn", "status": "missing", "reason": message}),
                    )?;
                }
                crate::unlearn::UnlearnOutcome::Ambiguous(cards) => {
                    say(
                        app,
                        &format!(
                            "{}\nnothing deleted — name one slug exactly",
                            crate::unlearn::describe(&cards)
                        ),
                        json!({"pane": "unlearn", "status": "ambiguous", "candidates": serde_json::to_value(&cards).ok()}),
                    )?;
                }
            }
        }
        "marks" => marks(app, engine)?,
        "verify" => {
            if rest.len() != 2 {
                return say(
                    app,
                    "usage: /verify <crate_dir> <lockfile>",
                    json!({"pane": "usage", "command": "verify"}),
                );
            }
            let crate_dir = std::path::Path::new(rest[0]);
            let lock = std::path::Path::new(rest[1]);
            let task = crate_dir
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or("pane")
                .to_string();
            commands::verify_edelweiss_pair(
                app,
                engine,
                crate_dir,
                lock,
                &task,
                "deterministic Edelweiss verification from the Morpheus pane",
            )?;
        }
        "ask" | "btw" => {
            let question = rest.join(" ");
            let build = morpheus_runtime::BuildInfo::current();
            let source = morpheus_runtime::resolve_morpheus_source(Some(&app.dir));
            let source_label = source
                .as_ref()
                .map(|s| format!("{} ({:?})", s.root.display(), s.kind))
                .unwrap_or_else(|| "tier1-only (embedded build docs)".to_string());
            let mut human = format!(
                "{} {} (read-only · ephemeral)\n  role      {}\n  harness   {}\n  source    {}\n  note      interactive /ask side-thread overlay runs in the full-screen TTY TUI",
                app.theme.teal("morpheus /ask"),
                app.theme.dim(build.summary()),
                state.role,
                theme::harness_display(&state.harness),
                source_label,
            );
            if !question.is_empty() {
                human.push_str(&format!("\n  question  {question}"));
            }
            say(
                app,
                &human,
                json!({
                    "pane": "ask",
                    "read_only": true,
                    "ephemeral": true,
                    "build": build,
                    "role": state.role,
                    "harness": state.harness,
                    "source": source,
                    "question": if question.is_empty() { None } else { Some(question) },
                }),
            )?;
        }
        "dry-run" | "dry" => {
            state.dry_run = !state.dry_run;
            say(
                app,
                &format!(
                    "{} dry-run {}",
                    app.theme.teal("toggled"),
                    if state.dry_run {
                        app.theme.green("on")
                    } else {
                        app.theme.dim("off")
                    }
                ),
                json!({"pane": "dry_run", "enabled": state.dry_run}),
            )?;
        }
        other => {
            if let Some(_command) = state
                .custom_commands
                .iter()
                .find(|command| command.name == other)
            {
                // One expander only: pass the raw `/name args` line and let
                // `execute_run` expand it. Expanding here would run the
                // template twice when its body itself begins with a slash.
                dispatch_text(app, engine, state, &format!("/{command}"))?;
            } else {
                say(
                    app,
                    &format!(
                        "{} unknown command /{} — try /help",
                        app.theme.amber("·"),
                        other
                    ),
                    json!({"pane": "unknown", "command": other}),
                )?;
            }
        }
    }
    Ok(false)
}

fn dispatch_text(
    app: &App,
    engine: &MorpheusEngine,
    state: &mut PaneState,
    prompt: &str,
) -> Result<(), CliError> {
    state.last_prompt = Some(prompt.to_string());
    let spec = RunSpec {
        role: state.role.clone(),
        harness: Some(state.harness.clone()),
        provider: state.provider.clone(),
        base_url: state.base_url.clone(),
        api_key_env: None,
        model: None,
        tier: None,
        freehand: None,
        receipts: None,
        edg: None,
        budget_meter: None,
        max_output_tokens: None,
        read_only: false,
        relax_unenforced_axes: false,
        dry_run: state.dry_run,
        prompt: prompt.to_string(),
        // Do not prepend here: expansion must see the raw prompt first.
        prompt_prefix: state.resumed_context.take(),
        interactive: true,
        output_schema: None,
    };
    state.last_exit = commands::execute_run(app, engine, &spec)?;
    if state.last_exit != 0 {
        // The turn's own output already explains why; this keeps a scripted or
        // human pane reader from treating a failed synthesis as a success.
        eprintln!(
            "{}",
            app.theme
                .dim(format!("turn failed with exit {}", state.last_exit))
        );
    }
    Ok(())
}

/// One compact status line. It is reprinted only when `/swap`, `/role`,
/// `/harness`, `/provider`, `/base-url` or `/status` changes what it shows —
/// never on every turn.
fn print_status_header(
    app: &App,
    engine: &MorpheusEngine,
    state: &PaneState,
) -> Result<(), CliError> {
    let profile = engine.profile(&state.role)?;
    let mark = engine.latest_mark_state()?;
    println!(
        "{}",
        theme::render_status_line(
            &app.theme,
            &state.role,
            &theme::harness_display(&state.harness),
            &profile.model,
            profile.max_fuel,
            mark,
        )
    );
    Ok(())
}

fn recent_handles(engine: &MorpheusEngine) -> Result<Vec<String>, CliError> {
    let mut handles: Vec<String> = Vec::new();
    for row in engine.ledger().rows()? {
        for reference in row.elided {
            if !handles.contains(&reference.handle) {
                handles.push(reference.handle);
            }
        }
    }
    if handles.len() > 8 {
        handles.drain(0..handles.len() - 8);
    }
    Ok(handles)
}

fn marks(app: &App, engine: &MorpheusEngine) -> Result<(), CliError> {
    let rows: Vec<Vec<Cell>> = engine
        .ledger()
        .rows()?
        .into_iter()
        .filter(|row| {
            matches!(
                row.kind,
                RowKind::MarkRecorded | RowKind::VerificationFailed
            )
        })
        .rev()
        .take(10)
        .map(|row| {
            let detail = match row.kind {
                RowKind::MarkRecorded => row
                    .mark
                    .as_ref()
                    .map(|mark| {
                        format!("{} · {} · {}", mark.task_id, mark.mark_state, mark.verifier)
                    })
                    .unwrap_or_default(),
                _ => row
                    .verifier
                    .clone()
                    .unwrap_or_else(|| "verification failed".into()),
            };
            vec![
                Cell::dim(format!("#{}", row.seq)),
                Cell::toned(
                    format!("{:?}", row.kind),
                    if row.kind == RowKind::MarkRecorded {
                        Tone::Verified
                    } else {
                        Tone::Refused
                    },
                ),
                Cell::new(detail),
            ]
        })
        .collect();

    let human = if rows.is_empty() {
        app.theme
            .dim("no marks or verification failures on this tab yet")
            .to_string()
    } else {
        theme::render_table(&app.theme, &["SEQ", "KIND", "DETAIL"], &rows)
    };
    app.emit(
        human,
        json!({
            "pane": "marks",
            "marks": engine.latest_mark_state().map(theme::mark_label).unwrap_or("Pending"),
        }),
    );
    Ok(())
}

fn help(app: &App) -> Result<(), CliError> {
    let lines = [
        ("/status", "unified dashboard"),
        ("/profiles", "role table"),
        ("/role <role>", "switch role and its default harness"),
        (
            "/harness <name>",
            "switch harness (morpheus/builtin is in-process)",
        ),
        (
            "/swap <harness>",
            "seal a handoff packet and switch harness",
        ),
        ("/ledger [n]", "most recent ledger rows"),
        ("/provider <name>", "BYOK provider for the built-in loop"),
        ("/base-url <url>", "provider base URL override"),
        ("/cards [query]", "list or search Mark-promoted cards"),
        ("/learn <text>", "remember a note; mark=REF cards a Mark"),
        (
            "/unlearn [slug|last]",
            "forget a card; the ledger Mark stays",
        ),
        ("/marks", "recent Mark and verification rows"),
        (
            "/verify <crate> <lock>",
            "in-process Edelweiss verification",
        ),
        (
            "/ask [question]",
            "ephemeral read-only side-thread (project + Morpheus self-help)",
        ),
        ("/dry-run", "toggle gate-and-preview"),
        ("/quit", "leave the pane"),
        (
            "plain text",
            "dispatch through the active profile and adapter",
        ),
    ];
    let mut out = String::new();
    out.push_str(&app.theme.section("pane commands"));
    for (command, description) in lines {
        out.push('\n');
        out.push_str(&format!(
            "  {} {}",
            app.theme.cyan(format!("{command:<24}")),
            app.theme.dim(description)
        ));
    }
    app.emit(
        out,
        json!({
            "pane": "help",
            "commands": lines.iter().map(|(c, d)| json!({"command": c, "description": d})).collect::<Vec<_>>(),
        }),
    );
    Ok(())
}

fn say(app: &App, human: &str, value: serde_json::Value) -> Result<bool, CliError> {
    app.emit(human, value);
    Ok(false)
}

fn report_error(app: &App, error: &CliError) {
    if app.json {
        app.emit("", json!({"pane": "error", "error": error.to_string()}));
    } else {
        eprintln!("{} {}", app.theme.red("error:"), error);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn custom_command(name: &str, body: &str) -> morpheus_runtime::CustomCommand {
        morpheus_runtime::CustomCommand {
            name: name.into(),
            description: name.into(),
            argument_hint: None,
            body: body.into(),
            source: std::path::PathBuf::from(format!("{name}.md")),
            workspace_scoped: true,
        }
    }

    #[test]
    fn pane_applies_the_handoff_after_expanding_a_project_command() {
        const HANDOFF: &str = "[MORPHEUS HANDOFF · reasonix -> hashmal-py]\n";
        let dir = std::env::temp_dir().join(format!(
            "morpheus-pane-single-expand-{}-{}",
            std::process::id(),
            morpheus_runtime::now_unix_ms()
        ));
        std::fs::create_dir_all(&dir).unwrap();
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
        let engine = MorpheusEngine::open(&dir, "testhost", "main").unwrap();
        let mut state = PaneState {
            role: "implementer".into(),
            harness: "hashmal-py".into(),
            provider: None,
            base_url: None,
            dry_run: true,
            last_prompt: None,
            last_exit: 0,
            resumed_context: Some(HANDOFF.to_string()),
            // `outer` begins with `/review`, which is exactly the shape that
            // used to expand twice (pane then execute_run).
            custom_commands: vec![
                custom_command("outer", "/review $1"),
                custom_command("review", "REVIEWED: $1"),
            ],
        };

        handle_slash(&app, &engine, &mut state, "outer src/lib.rs").unwrap();

        assert_eq!(
            state.last_prompt.as_deref(),
            Some("/outer src/lib.rs"),
            "the pane must hand execute_run the raw line, not an expanded one"
        );

        // `run_dry_wire` builds body.prompt from exactly this value.
        let body_prompt = commands::prepare_prompt_from_commands(
            &app,
            &state.custom_commands,
            "/outer src/lib.rs",
            Some(HANDOFF),
        )
        .unwrap();
        assert!(body_prompt.starts_with(HANDOFF), "{body_prompt}");
        assert!(
            body_prompt.contains("/review src/lib.rs"),
            "expanded body must follow the handoff: {body_prompt}"
        );
        assert!(!body_prompt.contains("/outer src/lib.rs"), "{body_prompt}");
        assert!(
            !body_prompt.contains("REVIEWED"),
            "expansion must run exactly once: {body_prompt}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
