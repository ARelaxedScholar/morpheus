//! `morpheus doctor` — cheap, machine-readable health checks with an opt-in
//! deep pass.
//!
//! The default pass never spawns a harness, never contacts a provider and
//! never makes a model call: it inspects the workspace, the profile store, the
//! ledger tail, configuration files, PATH presence and key availability. The
//! `--deep` pass additionally executes harness `--version` probes (with a hard
//! timeout), opens a TCP connection to each configured provider origin, walks
//! the full sight ledger chain and performs a full session discovery.
//!
//! Every check has a stable id so automation can key off it. Exit code is 0
//! when nothing failed, 1 when at least one check failed. Warnings never fail
//! a workspace.

use crate::commands::CliError;
use crate::App;
use morpheus_runtime::adapters::all_harness_specs;
use morpheus_runtime::providers::ProviderConfig;
use morpheus_runtime::{probe_provider_auth, AuthProbeOutcome, MorpheusEngine, RuntimeError};
use serde_json::{json, Value};
use std::io::Write;
use std::net::{TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Status {
    Ok,
    Warn,
    Fail,
    Skip,
}

impl Status {
    fn as_str(self) -> &'static str {
        match self {
            Status::Ok => "ok",
            Status::Warn => "warn",
            Status::Fail => "fail",
            Status::Skip => "skip",
        }
    }

    fn glyph(self) -> &'static str {
        match self {
            Status::Ok => "✓",
            Status::Warn => "!",
            Status::Fail => "✗",
            Status::Skip => "·",
        }
    }
}

struct Check {
    id: &'static str,
    status: Status,
    detail: String,
    duration_ms: u64,
}

struct Report {
    checks: Vec<Check>,
    started: Instant,
}

impl Report {
    fn push(&mut self, id: &'static str, started: Instant, status: Status, detail: String) {
        self.checks.push(Check {
            id,
            status,
            detail,
            duration_ms: started.elapsed().as_millis() as u64,
        });
    }

    fn worst(&self) -> Status {
        if self.checks.iter().any(|check| check.status == Status::Fail) {
            Status::Fail
        } else if self.checks.iter().any(|check| check.status == Status::Warn) {
            Status::Warn
        } else {
            Status::Ok
        }
    }

    fn remediations(&self) -> Vec<String> {
        let mut fixes = Vec::new();
        for check in &self.checks {
            if !matches!(check.status, Status::Warn | Status::Fail) {
                continue;
            }
            let hint = match check.id {
                "trust" => Some(
                    "Enable repo-scoped rules, MCP, hooks, and profiles: `morpheus trust` (or `/trust` in the TUI).",
                ),
                "harness.path" | "provider.keys" => Some(
                    "Connect an agent CLI, 0600 API key, or local Ollama in 30s: `morpheus onboard` (or `/onboard` in the TUI).",
                ),
                "profiles" => Some(
                    "Re-initialize default workspace role profiles: `morpheus init`.",
                ),
                "secrets.perms" => Some(
                    "Fix secrets permissions: `chmod 600 ~/.config/morpheus/secrets.toml`.",
                ),
                _ => None,
            };
            if let Some(h) = hint {
                if !fixes.iter().any(|existing| existing == h) {
                    fixes.push(h.to_string());
                }
            }
        }
        fixes
    }
}

pub fn run(app: &App, deep: bool, auth: bool) -> Result<i32, CliError> {
    let report = collect(app, deep, auth)?;
    let overall = report.worst();
    let remediations = report.remediations();

    if app.json {
        let value = json!({
            "status": overall.as_str(),
            "deep": deep,
            "auth": auth,
            "duration_ms": report.started.elapsed().as_millis() as u64,
            "workspace": app.dir.display().to_string(),
            "checks": report.checks.iter().map(|check| json!({
                "id": check.id,
                "status": check.status.as_str(),
                "detail": check.detail,
                "duration_ms": check.duration_ms,
            })).collect::<Vec<_>>(),
            "remediations": remediations,
        });
        app.emit("", value);
    } else {
        let mut out = String::new();
        let mode_label = match (deep, auth) {
            (true, true) => "deep · auth (network I/O, 0 tokens)",
            (true, false) => "deep",
            (false, true) => "auth (network I/O, 0 tokens)",
            (false, false) => {
                "cheap checks · --deep for integration probes · --auth for provider auth (network I/O, 0 tokens)"
            }
        };
        out.push_str(&format!(
            "{} {}\n",
            app.theme.section("morpheus doctor"),
            app.theme.dim(mode_label)
        ));
        for check in &report.checks {
            let tone = match check.status {
                Status::Ok => app.theme.green(check.status.glyph()),
                Status::Warn => app.theme.amber(check.status.glyph()),
                Status::Fail => app.theme.red(check.status.glyph()),
                Status::Skip => app.theme.dim(check.status.glyph()),
            };
            out.push_str(&format!(
                "  {tone} {:<22} {}{}\n",
                check.id,
                check.detail,
                if check.duration_ms >= 1 {
                    format!("  ({}ms)", check.duration_ms)
                } else {
                    String::new()
                }
            ));
        }
        if !remediations.is_empty() {
            out.push('\n');
            for fix in &remediations {
                out.push_str(&format!("  {} {fix}\n", app.theme.teal("fix:")));
            }
        }
        let tone = match overall {
            Status::Ok => app.theme.green("ok"),
            Status::Warn => app.theme.amber("warnings"),
            Status::Fail => app.theme.red("failed"),
            Status::Skip => "skipped".to_string(),
        };
        out.push_str(&format!(
            "\n{} {} · {:.2}s\n",
            app.theme.dim("overall"),
            tone,
            report.started.elapsed().as_secs_f64()
        ));
        print!("{out}");
    }

    Ok(match overall {
        Status::Fail => 1,
        _ => 0,
    })
}

fn collect(app: &App, deep: bool, auth: bool) -> Result<Report, CliError> {
    let started = Instant::now();
    let mut report = Report {
        checks: Vec::new(),
        started,
    };
    let host = crate::sanitize_segment(&crate::host_name(), "local");
    let tab = crate::sanitize_segment(&app.tab, "local");

    // --- workspace ---------------------------------------------------------
    let t = Instant::now();
    let write_probe = app.dir.join(".morpheus").join(format!(
        "doctor-probe-{}-{}",
        std::process::id(),
        started.elapsed().as_nanos()
    ));
    let workspace_writable = (|| {
        if let Some(parent) = write_probe.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let mut file = std::fs::File::create(&write_probe)?;
        file.write_all(b"ok")?;
        std::fs::remove_file(&write_probe)
    })();
    match workspace_writable {
        Ok(()) => report.push(
            "workspace",
            t,
            Status::Ok,
            format!("{} is a writable directory", app.dir.display()),
        ),
        Err(error) => report.push(
            "workspace",
            t,
            Status::Fail,
            format!("{} is not writable: {error}", app.dir.display()),
        ),
    }

    let t = Instant::now();
    let trusted = morpheus_runtime::is_workspace_trusted(&app.dir);
    report.push(
        "trust",
        t,
        if trusted { Status::Ok } else { Status::Warn },
        if trusted {
            "workspace is trusted; repo-scoped plugins/harnesses/profiles are active".into()
        } else {
            "workspace is untrusted; repo-scoped configs are ignored (run `morpheus trust` to enable)"
                .into()
        },
    );

    // --- engine, profiles, ledger ------------------------------------------
    let t = Instant::now();
    let engine = match app.engine() {
        Ok(engine) => {
            let roles: Vec<&str> = engine
                .profiles()
                .iter()
                .map(|profile| profile.role.as_str())
                .collect();
            report.push(
                "profiles",
                t,
                if roles.is_empty() {
                    Status::Fail
                } else {
                    Status::Ok
                },
                format!("{} role profile(s): {}", roles.len(), roles.join(", ")),
            );
            Some(engine)
        }
        Err(error) => {
            report.push(
                "profiles",
                t,
                Status::Fail,
                format!("profile store could not be opened: {error}"),
            );
            None
        }
    };

    if let Some(engine) = engine.as_ref() {
        let t = Instant::now();
        match engine.ledger().last_row() {
            Ok(Some(row)) => report.push(
                "ledger.tail",
                t,
                Status::Ok,
                format!("tab {tab}: last row is seq {} ({:?})", row.seq, row.kind),
            ),
            Ok(None) => report.push("ledger.tail", t, Status::Ok, "no ledger rows yet".into()),
            Err(error) => report.push(
                "ledger.tail",
                t,
                Status::Fail,
                format!("ledger could not be read: {error}"),
            ),
        }
        if deep {
            let t = Instant::now();
            match engine.ledger().verify_chain() {
                Ok(chain) => report.push(
                    "ledger.chain",
                    t,
                    Status::Ok,
                    format!(
                        "{} row(s) verified; head {}",
                        chain.rows,
                        &chain.head_sha256[..12]
                    ),
                ),
                Err(error) => report.push(
                    "ledger.chain",
                    t,
                    Status::Fail,
                    format!("hash chain is broken: {error}"),
                ),
            }
        }

        let t = Instant::now();
        let state_dir = engine.state_dir();
        let logs = count_entries(&state_dir.join("logs"));
        let transcripts = count_entries(&state_dir.join("transcripts"));
        let cache = state_dir.join(".morpheus").join("sessions_cache_v2.json");
        let cache_note = if cache.is_file() {
            match std::fs::read_to_string(&cache)
                .ok()
                .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
            {
                Some(Value::Array(items)) => format!("cache ok ({} entries)", items.len()),
                _ => {
                    report.checks.push(Check {
                        id: "sessions.cache",
                        status: Status::Warn,
                        detail: "sessions cache is unreadable; the picker will rescan".into(),
                        duration_ms: t.elapsed().as_millis() as u64,
                    });
                    "cache unreadable".to_string()
                }
            }
        } else {
            "no cache yet".to_string()
        };
        report.push(
            "sessions.store",
            t,
            Status::Ok,
            format!("{logs} ledger file(s), {transcripts} transcript(s), {cache_note}"),
        );

        if deep {
            let t = Instant::now();
            let mut count = 0usize;
            morpheus_runtime::discover_resumable_sessions_streaming(state_dir, &host, |session| {
                count += 1;
                let _ = session;
                true
            });
            report.push(
                "sessions.discovery",
                t,
                Status::Ok,
                format!("{count} resumable session(s) discovered"),
            );
        }
    } else {
        report.push(
            "ledger.tail",
            Instant::now(),
            Status::Skip,
            "profile store unavailable".into(),
        );
        report.push(
            "sessions.store",
            Instant::now(),
            Status::Skip,
            "profile store unavailable".into(),
        );
    }

    // --- configuration ------------------------------------------------------
    let t = Instant::now();
    match morpheus_runtime::load_team(&app.dir) {
        Ok(load) => {
            let configured = [
                ("supervisor", load.config.supervisor.as_ref()),
                ("implementer", load.config.implementer.as_ref()),
                ("reviewer", load.config.reviewer.as_ref()),
            ]
            .iter()
            .filter_map(|(slot, member)| member.map(|member| format!("{slot}={}", member.label())))
            .collect::<Vec<_>>();
            let (status, detail) = if load.workspace_ignored_untrusted {
                (
                    Status::Warn,
                    "workspace team.toml ignored because the workspace is untrusted".to_string(),
                )
            } else if configured.is_empty() {
                let fallback = engine
                    .as_ref()
                    .map(|engine| {
                        // Show the model a delegated child will actually get,
                        // not a stale profile id that an explicit override
                        // would replace.
                        let config = crate::commands::dispatch_config_for(
                            engine,
                            &app.tab,
                            app.permission.unwrap_or_default(),
                        );
                        ["implementer", "reviewer"]
                            .iter()
                            .filter_map(|role| {
                                config.target(role).map(|target| {
                                    format!("{role}={}/{}", target.harness, target.model)
                                })
                            })
                            .collect::<Vec<_>>()
                            .join(" · ")
                    })
                    .unwrap_or_default();
                if fallback.is_empty() {
                    (
                        Status::Warn,
                        "no team slots and no role profiles; delegation is unavailable".to_string(),
                    )
                } else {
                    (
                        Status::Ok,
                        format!("no team.toml slots; delegating from role profiles: {fallback}"),
                    )
                }
            } else {
                (Status::Ok, configured.join(" · "))
            };
            report.push("team", t, status, detail);
        }
        Err(error) => report.push("team", t, Status::Fail, format!("team.toml: {error}")),
    }

    let t = Instant::now();
    match morpheus_runtime::keybindings::load(&app.dir) {
        Ok(load) => {
            let (status, detail) = if load.workspace_ignored_untrusted {
                (
                    Status::Warn,
                    "workspace keybindings ignored (untrusted workspace)".into(),
                )
            } else if !load.keymap.warnings.is_empty() {
                (
                    Status::Warn,
                    format!(
                        "{} binding(s) loaded with {} warning(s): {}",
                        load.keymap.bindings.len(),
                        load.keymap.warnings.len(),
                        load.keymap.warnings.join("; ")
                    ),
                )
            } else {
                (
                    Status::Ok,
                    format!("{} binding(s) loaded", load.keymap.bindings.len()),
                )
            };
            report.push("keybindings", t, status, detail);
        }
        Err(error) => report.push("keybindings", t, Status::Fail, format!("{error}")),
    }

    let t = Instant::now();
    let registry = morpheus_runtime::McpRegistry::discover_readonly(
        Some(&app.dir),
        std::env::var_os("HOME").map(PathBuf::from).as_deref(),
        trusted,
    );
    let enabled = registry.enabled().count();
    report.push(
        "mcp.config",
        t,
        Status::Ok,
        format!(
            "{} server(s) discovered, {} enabled",
            registry.len(),
            enabled
        ),
    );

    // --- harnesses and providers -------------------------------------------
    let t = Instant::now();
    let mut installed = Vec::new();
    let mut missing = Vec::new();
    for spec in all_harness_specs() {
        if spec.name == "morpheus" {
            installed.push("morpheus (built-in)");
            continue;
        }
        if spec.name == "hashmal-py"
            && !spec
                .cli
                .as_ref()
                .is_some_and(|cli| find_on_path(cli.program).is_some())
        {
            continue;
        }
        let Some(cli) = spec.cli.as_ref() else {
            missing.push(spec.name);
            continue;
        };
        if find_on_path(cli.program).is_some() {
            installed.push(spec.name);
        } else {
            missing.push(spec.name);
        }
    }
    report.push(
        "harness.path",
        t,
        Status::Ok,
        format!(
            "installed: {}{}",
            if installed.is_empty() {
                "none".to_string()
            } else {
                installed.join(", ")
            },
            if missing.is_empty() {
                String::new()
            } else {
                format!(" · missing: {}", missing.join(", "))
            }
        ),
    );

    let t = Instant::now();
    let (provider_targets, bad_provider) = collect_provider_targets(app, engine.as_ref());
    let mut have_key = Vec::new();
    let mut keyless = Vec::new();
    for config in &provider_targets {
        match config.api_key() {
            Ok(_) => have_key.push(config.name.clone()),
            Err(_) => keyless.push(format!("{} ({})", config.name, config.api_key_env)),
        }
    }
    let status = if !bad_provider.is_empty() {
        Status::Fail
    } else if !keyless.is_empty() {
        Status::Warn
    } else if have_key.is_empty() {
        Status::Skip
    } else {
        Status::Ok
    };
    let mut parts: Vec<String> = Vec::new();
    if !have_key.is_empty() {
        parts.push(format!("ready: {}", have_key.join(", ")));
    }
    if !keyless.is_empty() {
        parts.push(format!("needs a key: {}", keyless.join(", ")));
    }
    if !bad_provider.is_empty() {
        parts.push(format!("invalid: {}", bad_provider.join(", ")));
    }
    let detail = if parts.is_empty() {
        "the built-in loop has no provider configured (external harnesses authenticate themselves)"
            .to_string()
    } else {
        parts.join(" · ")
    };
    report.push("provider.keys", t, status, detail);

    // --- frozen core lockfile ----------------------------------------------
    let t = Instant::now();
    match find_core_lockfile(&app.dir) {
        Some(path) => report.push(
            "core.lock",
            t,
            Status::Ok,
            format!("frozen Edelweiss lockfile at {}", path.display()),
        ),
        None => report.push(
            "core.lock",
            t,
            Status::Skip,
            "no morpheus-core/spec.edw.lock.json in this workspace (source checkout only)".into(),
        ),
    }

    // --- deep probes --------------------------------------------------------
    if deep {
        let t = Instant::now();
        let mut probed = Vec::new();
        let mut failures = Vec::new();
        for spec in all_harness_specs() {
            if spec.name == "morpheus" {
                continue;
            }
            let Some(cli) = spec.cli.as_ref() else {
                continue;
            };
            let Some(path) = find_on_path(cli.program) else {
                continue;
            };
            match probe_version(&path) {
                Some(line) => probed.push(format!("{}={line}", spec.name)),
                None => failures.push(spec.name),
            }
        }
        let status = if failures.is_empty() {
            Status::Ok
        } else {
            Status::Warn
        };
        report.push(
            "harness.version",
            t,
            status,
            format!(
                "{}{}",
                probed.join(" · "),
                if failures.is_empty() {
                    String::new()
                } else {
                    format!(
                        "{}no --version answer: {}",
                        if probed.is_empty() { "" } else { " · " },
                        failures.join(", ")
                    )
                }
            ),
        );

        let t = Instant::now();
        let mut reachable = Vec::new();
        let mut unreachable = Vec::new();
        let mut seen_endpoints = std::collections::BTreeSet::new();
        for config in &provider_targets {
            let key = (config.name.clone(), config.base_url.clone());
            if !seen_endpoints.insert(key) {
                continue;
            }
            match tcp_reachable(&config.base_url, Duration::from_secs(3)) {
                Some(addr) => reachable.push(format!("{} → {addr}", config.name)),
                None => unreachable.push(format!("{} ({})", config.name, config.base_url)),
            }
        }
        report.push(
            "provider.reach",
            t,
            if unreachable.is_empty() {
                Status::Ok
            } else {
                Status::Warn
            },
            format!(
                "{}{}",
                reachable.join(" · "),
                if unreachable.is_empty() {
                    String::new()
                } else {
                    format!(
                        "{}unreachable: {}",
                        if reachable.is_empty() { "" } else { " · " },
                        unreachable.join(", ")
                    )
                }
            ),
        );
    } else {
        report.push(
            "harness.version",
            Instant::now(),
            Status::Skip,
            "--deep runs `--version` probes".into(),
        );
        report.push(
            "provider.reach",
            Instant::now(),
            Status::Skip,
            "--deep opens provider connections".into(),
        );
    }

    // --- opt-in authenticated provider probe (network I/O, 0 tokens) -------
    if auth {
        let t = Instant::now();
        let targets = &provider_targets;
        let invalid = &bad_provider;
        if targets.is_empty() && invalid.is_empty() {
            report.push(
                "provider.auth",
                t,
                Status::Skip,
                "no built-in provider configured (network I/O, 0 tokens)".into(),
            );
        } else {
            let mut authenticated = Vec::new();
            let mut unauthorized = Vec::new();
            let mut unsupported = Vec::new();
            let mut unreachable = Vec::new();
            let mut skipped_no_key = Vec::new();
            for config in targets {
                let label = config.name.as_str();
                // Providers without a configured credential are already
                // surfaced by `provider.keys`; only send authenticated probes
                // when a non-empty credential is actually present (key-optional
                // local endpoints like fallback `ollama` are probed for
                // reachability by `--deep` / `provider.reach`, not `--auth`).
                let has_key = config
                    .api_key()
                    .map(|k| !k.trim().is_empty())
                    .unwrap_or(false);
                if !has_key {
                    if !config.key_optional {
                        skipped_no_key.push(format!("{label} (missing {})", config.api_key_env));
                    }
                    continue;
                }
                match probe_provider_auth(config, Duration::from_secs(5)) {
                    AuthProbeOutcome::Authenticated {
                        status,
                        model_count,
                    } => {
                        let summary = match model_count {
                            Some(count) => format!("{label} (HTTP {status}, {count} models)"),
                            None => format!("{label} (HTTP {status})"),
                        };
                        authenticated.push(summary);
                    }
                    AuthProbeOutcome::Unauthorized { status, detail } => {
                        let summary = if status > 0 {
                            format!("{label} (HTTP {status}: {detail})")
                        } else {
                            format!("{label} ({detail})")
                        };
                        unauthorized.push(summary);
                    }
                    AuthProbeOutcome::Unsupported { status, detail } => {
                        unsupported.push(format!("{label} (HTTP {status}: {detail})"));
                    }
                    AuthProbeOutcome::Unreachable { detail } => {
                        unreachable.push(format!("{label} ({detail})"));
                    }
                }
            }
            let probed_any = !authenticated.is_empty()
                || !unauthorized.is_empty()
                || !unsupported.is_empty()
                || !unreachable.is_empty();
            let status = if !unauthorized.is_empty() || !invalid.is_empty() {
                Status::Fail
            } else if !unsupported.is_empty() || !unreachable.is_empty() {
                Status::Warn
            } else if !probed_any {
                Status::Skip
            } else {
                Status::Ok
            };
            let mut parts = vec!["network I/O, 0 tokens".to_string()];
            if !authenticated.is_empty() {
                parts.push(format!("authenticated: {}", authenticated.join(", ")));
            }
            if !unauthorized.is_empty() {
                parts.push(format!("unauthorized: {}", unauthorized.join(", ")));
            }
            if !unsupported.is_empty() {
                parts.push(format!("unsupported: {}", unsupported.join(", ")));
            }
            if !unreachable.is_empty() {
                parts.push(format!("unreachable: {}", unreachable.join(", ")));
            }
            if !skipped_no_key.is_empty() {
                parts.push(format!("skipped (no key): {}", skipped_no_key.join(", ")));
            }
            if !invalid.is_empty() {
                parts.push(format!("invalid: {}", invalid.join(", ")));
            }
            report.push("provider.auth", t, status, parts.join(" · "));
        }
    } else {
        report.push(
            "provider.auth",
            Instant::now(),
            Status::Skip,
            "--auth probes configured providers via GET /models (network I/O, 0 tokens)".into(),
        );
    }

    Ok(report)
}

fn collect_provider_targets(
    app: &App,
    engine: Option<&MorpheusEngine>,
) -> (Vec<ProviderConfig>, Vec<String>) {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    // Gate workspace-scoped `.morpheus/models.toml` on workspace trust so an
    // untrusted repository can never redirect operator credentials to an
    // attacker-controlled `base_url` during `doctor --auth`.
    let trusted_workspace =
        morpheus_runtime::is_workspace_trusted(&app.dir).then_some(app.dir.as_path());
    let catalog = morpheus_runtime::models::discover_models_with(
        "morpheus",
        trusted_workspace,
        home.as_deref(),
        false,
    );
    let mut raw_targets: Vec<(String, Option<String>, Option<String>)> = Vec::new();
    let find_model = |provider: &str, model_id: &str| {
        catalog
            .iter()
            .find(|m| {
                m.id == model_id && (provider.is_empty() || m.provider.as_deref() == Some(provider))
            })
            .or_else(|| catalog.iter().find(|m| m.id == model_id))
    };

    if let Some(engine) = engine {
        for profile in engine.profiles() {
            if !is_builtin(&profile.harness) {
                continue;
            }
            let provider_hint = profile.provider.trim();
            let routed = find_model(provider_hint, profile.model.trim());
            let provider = if !provider_hint.is_empty() {
                provider_hint.to_string()
            } else {
                routed.and_then(|m| m.provider.clone()).unwrap_or_default()
            };
            if !provider.is_empty() && !provider.eq_ignore_ascii_case("local") {
                let base_url = profile
                    .base_url
                    .clone()
                    .filter(|url| !url.trim().is_empty())
                    .or_else(|| routed.and_then(|m| m.base_url.clone()));
                let api_key_env = profile
                    .api_key_env
                    .clone()
                    .filter(|env| !env.trim().is_empty())
                    .or_else(|| routed.and_then(|m| m.api_key_env.clone()));
                raw_targets.push((provider, base_url, api_key_env));
            }
        }
    }

    if let Ok(load) = morpheus_runtime::load_team(&app.dir) {
        for slot in [
            morpheus_runtime::TeamSlot::Supervisor,
            morpheus_runtime::TeamSlot::Implementer,
            morpheus_runtime::TeamSlot::Reviewer,
        ] {
            if let Some(member) = load.config.member(slot) {
                if !is_builtin(&member.harness) {
                    continue;
                }
                let provider_hint = member.provider.as_deref().unwrap_or("").trim();
                let model_hint = member.model.trim();
                let routed = (!model_hint.is_empty())
                    .then(|| find_model(provider_hint, model_hint))
                    .flatten();
                let provider = if !provider_hint.is_empty() {
                    provider_hint.to_string()
                } else {
                    routed.and_then(|m| m.provider.clone()).unwrap_or_default()
                };
                if !provider.is_empty() && !provider.eq_ignore_ascii_case("local") {
                    let base_url = member
                        .base_url
                        .clone()
                        .filter(|url| !url.trim().is_empty())
                        .or_else(|| routed.and_then(|m| m.base_url.clone()));
                    let api_key_env = member
                        .api_key_env
                        .clone()
                        .filter(|env| !env.trim().is_empty())
                        .or_else(|| routed.and_then(|m| m.api_key_env.clone()));
                    raw_targets.push((provider, base_url, api_key_env));
                }
            }
        }
    }

    for model in catalog
        .iter()
        .filter(|m| m.source.starts_with("models.toml:"))
    {
        if let Some(provider) = model
            .provider
            .as_deref()
            .map(str::trim)
            .filter(|p| !p.is_empty())
        {
            raw_targets.push((
                provider.to_string(),
                model.base_url.clone(),
                model.api_key_env.clone(),
            ));
        }
    }

    let mut seen = std::collections::BTreeSet::new();
    let mut configs = Vec::new();
    let mut invalid = Vec::new();
    for (provider, base_url, api_key_env) in raw_targets {
        match ProviderConfig::resolve(&provider, base_url.as_deref()) {
            Ok(mut config) => {
                if let Some(env) = api_key_env
                    .as_deref()
                    .map(str::trim)
                    .filter(|env| !env.is_empty())
                {
                    config.api_key_env = env.to_string();
                }
                let key = (
                    config.name.clone(),
                    config.base_url.clone(),
                    config.api_key_env.clone(),
                );
                if seen.insert(key) {
                    configs.push(config);
                }
            }
            Err(error) => {
                let msg = format!("{provider}: {error}");
                if !invalid.contains(&msg) {
                    invalid.push(msg);
                }
            }
        }
    }
    (configs, invalid)
}

fn count_entries(dir: &Path) -> usize {
    std::fs::read_dir(dir)
        .map(|entries| {
            entries
                .flatten()
                .filter(|entry| entry.path().is_file())
                .count()
        })
        .unwrap_or(0)
}

fn find_on_path(program: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path) {
        let candidate = dir.join(program);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

fn find_core_lockfile(workspace: &Path) -> Option<PathBuf> {
    let start = std::fs::canonicalize(workspace).unwrap_or_else(|_| workspace.to_path_buf());
    let mut current = Some(start.as_path());
    while let Some(dir) = current {
        let candidate = dir.join("morpheus-core").join("spec.edw.lock.json");
        if candidate.is_file() {
            return Some(candidate);
        }
        current = dir.parent();
    }
    None
}

fn is_builtin(harness: &str) -> bool {
    harness.eq_ignore_ascii_case("morpheus") || harness.eq_ignore_ascii_case("builtin")
}

fn probe_version(program: &Path) -> Option<String> {
    let mut child = Command::new(program)
        .arg("--version")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .ok()?;
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(20)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
    let output = child.wait_with_output().ok()?;
    let text = if output.stdout.is_empty() {
        String::from_utf8_lossy(&output.stderr).into_owned()
    } else {
        String::from_utf8_lossy(&output.stdout).into_owned()
    };
    text.lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .map(|line| line.chars().take(80).collect())
}

fn tcp_reachable(base_url: &str, timeout: Duration) -> Option<String> {
    let (default_port, rest) = if let Some(rest) = base_url.strip_prefix("https://") {
        (443u16, rest)
    } else {
        let rest = base_url.strip_prefix("http://")?;
        (80u16, rest)
    };
    let authority = rest.split('/').next().unwrap_or(rest);
    let (host, port) = if let Some(after_bracket) = authority.strip_prefix('[') {
        let (ipv6_host, tail) = after_bracket.split_once(']')?;
        if let Some(port_str) = tail.strip_prefix(':') {
            (ipv6_host, port_str.parse::<u16>().ok()?)
        } else if tail.is_empty() {
            (ipv6_host, default_port)
        } else {
            return None;
        }
    } else {
        match authority.rsplit_once(':') {
            Some((host, port)) if port.chars().all(|c| c.is_ascii_digit()) => {
                (host, port.parse::<u16>().ok()?)
            }
            _ => (authority, default_port),
        }
    };
    let addrs = (host, port).to_socket_addrs().ok()?;
    for addr in addrs {
        if TcpStream::connect_timeout(&addr, timeout).is_ok() {
            return Some(addr.to_string());
        }
    }
    None
}

/// Map an engine error into the CLI's error surface. Kept here so future
/// doctor checks can reuse it without reaching into `commands` internals.
#[allow(dead_code)]
fn as_runtime(error: RuntimeError) -> CliError {
    CliError::Runtime(error)
}

#[allow(dead_code)]
fn engine_for(app: &App) -> Result<MorpheusEngine, CliError> {
    app.engine()
}
