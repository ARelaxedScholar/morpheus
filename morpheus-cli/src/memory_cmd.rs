//! `morpheus memory` CLI subcommands and TUI `/dream` runner.

use crate::cli::MemoryCmd;
use crate::commands::CliError;
use crate::learn::{distiller, ModelChoice};
use crate::App;
use morpheus_core::memory::ClaimStatus;
use morpheus_runtime::{
    check_anchors_staleness, consolidate_memory, normalize_workspace_rel_path, parse_since_unix_ms,
    recall_sessions, resolve_workspace_identity, sanitize_origin, single_line, ClaimScope,
    ConsolidationOptions, ConsolidationReport, HybridQueryOptions, MemoryBundle, MorpheusEngine,
    RecallItemKind, RecallOptions, RecallScope, RepoAtlas,
};
use serde_json::{json, Value};
use std::path::PathBuf;

pub fn cmd_memory(app: &App, action: Option<MemoryCmd>) -> Result<i32, CliError> {
    let engine = app.engine()?;
    match action.unwrap_or(MemoryCmd::Status) {
        MemoryCmd::Status => cmd_status(app, &engine),
        MemoryCmd::Query {
            query,
            limit,
            history,
            as_of,
            file,
            sessions,
            scope_all,
        } => cmd_query(
            app,
            &engine,
            &query.join(" "),
            limit,
            history,
            as_of.as_deref(),
            file.as_deref(),
            sessions,
            scope_all,
        ),
        MemoryCmd::Consolidate {
            model,
            provider,
            base_url,
            no_llm,
            compact,
        } => cmd_consolidate(
            app,
            &engine,
            model.as_deref(),
            provider.as_deref(),
            base_url.as_deref(),
            no_llm,
            compact,
        ),
        MemoryCmd::Migrate => cmd_migrate(app, &engine),
        MemoryCmd::Compact => cmd_compact(app, &engine),
        MemoryCmd::Export { out } => cmd_export(app, &engine, out),
        MemoryCmd::Import { path } => cmd_import(app, &engine, path),
        MemoryCmd::Peer { target } => cmd_peer(app, &engine, target.as_deref()),
        MemoryCmd::File { path, neighbors } => cmd_file(app, &engine, &path, neighbors),
    }
}

fn parse_as_of(raw: &str) -> Result<u64, CliError> {
    let trimmed = raw.trim();
    if let Ok(ms) = trimmed.parse::<u64>() {
        return Ok(ms);
    }
    parse_since_unix_ms(trimmed, morpheus_runtime::now_unix_ms()).ok_or_else(|| {
        CliError::Message(format!(
            "invalid --as-of timestamp `{trimmed}` (expected unix_ms, YYYY-MM-DD, or duration like 7d)"
        ))
    })
}

fn cmd_status(app: &App, engine: &MorpheusEngine) -> Result<i32, CliError> {
    let store = engine.memory();
    let compat = store.store_compat_status()?;
    let ws = resolve_workspace_identity(engine.workspace());
    let cards = store.list_cards().unwrap_or_default();
    let replayed = store.replay_claims_log()?;

    let mut active = 0usize;
    let mut contested = 0usize;
    let mut superseded = 0usize;
    let mut forgotten = 0usize;
    let mut stale_anchors = 0usize;

    for claim in replayed.claims.values() {
        match claim.kernel.status {
            ClaimStatus::Active => active += 1,
            ClaimStatus::Contested => contested += 1,
            ClaimStatus::Superseded { .. } => superseded += 1,
            ClaimStatus::Forgotten { .. } => forgotten += 1,
        }
        if matches!(
            claim.kernel.status,
            ClaimStatus::Active | ClaimStatus::Contested
        ) && matches!(&claim.scope, ClaimScope::Workspace(id) if id == &ws.workspace_id)
        {
            stale_anchors += check_anchors_staleness(engine.workspace(), &claim.anchors).len();
        }
    }

    let op_peer = store.read_operator_peer_card().ok().flatten().is_some();
    let ws_peer = store
        .read_workspace_peer_card(engine.workspace())
        .ok()
        .flatten()
        .is_some();

    let human = format!(
        "Memory store status\n\
         store_version: {} (min_reader_version: {}, manifest_present: {})\n\
         compat_mode: {:?}\n\
         workspace_id: {} (git={})\n\
         cards: {}\n\
         claims: {} total ({} active, {} contested, {} superseded, {} forgotten)\n\
         peer_cards: operator={}, workspace={}\n\
         stale_anchors: {}",
        compat.header.store_version,
        compat.header.min_reader_version,
        compat.manifest_present,
        compat.mode,
        ws.workspace_id,
        ws.is_git,
        cards.len(),
        replayed.claims.len(),
        active,
        contested,
        superseded,
        forgotten,
        op_peer,
        ws_peer,
        stale_anchors
    );
    let payload = json!({
        "store_version": compat.header.store_version,
        "min_reader_version": compat.header.min_reader_version,
        "manifest_present": compat.manifest_present,
        "compat_mode": format!("{:?}", compat.mode),
        "can_mutate": compat.can_mutate(),
        "workspace_id": ws.workspace_id,
        "is_git": ws.is_git,
        "cards_count": cards.len(),
        "claims_total": replayed.claims.len(),
        "claims_active": active,
        "claims_contested": contested,
        "claims_superseded": superseded,
        "claims_forgotten": forgotten,
        "operator_peer_present": op_peer,
        "workspace_peer_present": ws_peer,
        "stale_anchors": stale_anchors,
    });
    app.emit(human, payload);
    Ok(0)
}

#[allow(clippy::too_many_arguments)]
fn cmd_query(
    app: &App,
    engine: &MorpheusEngine,
    query: &str,
    limit: usize,
    history: bool,
    as_of: Option<&str>,
    file: Option<&str>,
    sessions: bool,
    scope_all: bool,
) -> Result<i32, CliError> {
    let as_of_ms = match as_of.map(str::trim).filter(|s| !s.is_empty()) {
        Some(raw) => Some(parse_as_of(raw)?),
        None => None,
    };
    let opts = HybridQueryOptions {
        as_of_ms,
        query_vec_i8: None,
        embedding_space_id: None,
        read_only: false,
        include_history: history,
        file_filter: file.map(str::to_string),
        scope_all_workspaces: scope_all,
        cards_only: false,
    };
    let hits =
        engine
            .memory()
            .hybrid_recall(engine.workspace(), query, limit.clamp(1, 100), &opts)?;

    let mut session_hits_json: Vec<Value> = Vec::new();
    let mut session_section = String::new();
    if sessions && !query.trim().is_empty() {
        let host = crate::sanitize_segment(&crate::host_name(), "local");
        let scope = if scope_all {
            RecallScope::AllRepos
        } else {
            RecallScope::CurrentRepo(engine.workspace().to_path_buf())
        };
        let recall_opts = RecallOptions {
            query: query.trim().to_string(),
            scope,
            harness: None,
            since_unix_ms: None,
            include_children: false,
            limit: limit.min(10),
        };
        if let Ok(resp) = recall_sessions(engine.state_dir(), &host, None, &recall_opts) {
            session_section = resp.format_oneline();
            for h in resp.hits {
                session_hits_json.push(json!({
                    "session_id": h.session_id,
                    "uri": h.uri,
                    "turn_index": h.turn_index,
                    "title": h.title,
                    "snippet": h.matched_snippet,
                    "score": h.score,
                }));
            }
        }
    }

    let mut human = format!("Memory query {:?} ({} hit(s)):", query, hits.len());
    if hits.is_empty() {
        human.push_str("\n(no matching cards or claims)");
    } else {
        for hit in &hits {
            let id_label = match &hit.item_kind {
                RecallItemKind::Card { slug } => format!("card:{slug}"),
                RecallItemKind::Claim { claim_id } => format!("claim:#{claim_id}"),
            };
            let stale_suffix = if hit.staleness.is_empty() {
                String::new()
            } else {
                let badges: Vec<String> = hit
                    .staleness
                    .iter()
                    .map(|s| format!("[stale: {} {}]", single_line(&s.rel_path, 120), s.reason))
                    .collect();
                format!(" {}", badges.join(" "))
            };
            let safe_origin = match hit.origin_label.as_str() {
                "verified" | "distilled" | "operator" | "observed" | "derived"
                | "operator,contested" | "verified,contested" | "observed,contested"
                | "derived,contested" => hit.origin_label.clone(),
                other => sanitize_origin(other),
            };
            human.push_str(&format!(
                "\n- [{safe_origin}] ({id_label}, score={:.4}) {}{}",
                hit.score,
                single_line(&hit.summary, 200),
                stale_suffix
            ));
        }
    }
    if !session_section.is_empty() {
        human.push_str("\n\n");
        human.push_str(&session_section);
    }

    let hits_json: Vec<Value> = hits
        .iter()
        .map(|h| {
            let (kind, id) = match &h.item_kind {
                RecallItemKind::Card { slug } => ("card", slug.clone()),
                RecallItemKind::Claim { claim_id } => ("claim", claim_id.to_string()),
            };
            json!({
                "kind": kind,
                "id": id,
                "origin": h.origin_label,
                "score": h.score,
                "summary": h.summary,
                "body": h.body,
                "staleness": h.staleness.iter().map(|s| json!({
                    "rel_path": s.rel_path,
                    "reason": s.reason,
                })).collect::<Vec<_>>(),
            })
        })
        .collect();

    app.emit(
        human,
        json!({
            "query": query,
            "as_of_ms": as_of_ms,
            "history": history,
            "hits": hits_json,
            "session_hits": session_hits_json,
        }),
    );
    Ok(0)
}

fn cmd_consolidate(
    app: &App,
    engine: &MorpheusEngine,
    model: Option<&str>,
    provider: Option<&str>,
    base_url: Option<&str>,
    no_llm: bool,
    compact: bool,
) -> Result<i32, CliError> {
    let model_choice = if no_llm {
        ModelChoice::None
    } else {
        match model.map(str::trim).filter(|s| !s.is_empty()) {
            None | Some("none") | Some("off") => ModelChoice::None,
            Some("auto") => ModelChoice::Auto,
            Some(id) => ModelChoice::Id(id.to_string()),
        }
    };

    let (route, mut note) = if model_choice != ModelChoice::None {
        distiller(engine, &model_choice, provider, base_url)?
    } else {
        (None, None)
    };

    let host = crate::sanitize_segment(&crate::host_name(), "local");
    let mut opts = ConsolidationOptions::new(engine.workspace(), host);
    opts.no_llm = no_llm || route.is_none();
    opts.compact = compact;

    let mut report = match route.as_ref() {
        Some((model_id, prov)) => consolidate_memory(
            engine.memory(),
            &opts,
            Some((prov.as_ref(), model_id.as_str())),
        )?,
        None => consolidate_memory(engine.memory(), &opts, None)?,
    };
    if report.note.is_none() {
        report.note = note.take();
    }

    let mut human = format!(
        "Consolidated memory ({})\n\
         sessions_scanned: {}\n\
         gear1_session_claims: {}\n\
         llm_derived_claims: {}\n\
         supersessions_applied: {}\n\
         contestations_applied: {}\n\
         operator_peer_updated: {}\n\
         workspace_peer_updated: {}\n\
         compacted: {}",
        report.workspace_id,
        report.sessions_scanned,
        report.gear1_session_claims,
        report.llm_derived_claims,
        report.supersessions_applied,
        report.contestations_applied,
        report.operator_peer_updated,
        report.workspace_peer_updated,
        report.compacted
    );
    if let Some(ref used) = report.used_model {
        human.push_str(&format!("\nused_model: {used}"));
    }
    if let Some(ref n) = report.note {
        human.push_str(&format!("\nnote: {n}"));
    }
    app.emit(human, serde_json::to_value(&report).unwrap_or(json!({})));
    Ok(0)
}

/// Run `/dream` consolidation from the TUI (`[model=auto|ID|none] [compact]`).
pub fn run_tui_dream(
    engine: &MorpheusEngine,
    args: &[&str],
) -> Result<ConsolidationReport, CliError> {
    let mut model_choice = ModelChoice::None;
    let mut compact = false;
    for arg in args {
        if let Some(m) = arg.strip_prefix("model=") {
            model_choice = match m.trim() {
                "" | "none" | "off" => ModelChoice::None,
                "auto" => ModelChoice::Auto,
                id => ModelChoice::Id(id.to_string()),
            };
        } else if *arg == "compact" || *arg == "--compact" {
            compact = true;
        }
    }

    let (route, mut note) = if model_choice != ModelChoice::None {
        distiller(engine, &model_choice, None, None)?
    } else {
        (None, None)
    };

    let host = crate::sanitize_segment(&crate::host_name(), "local");
    let mut opts = ConsolidationOptions::new(engine.workspace(), host);
    opts.no_llm = route.is_none();
    opts.compact = compact;

    let mut report = match route.as_ref() {
        Some((model_id, prov)) => consolidate_memory(
            engine.memory(),
            &opts,
            Some((prov.as_ref(), model_id.as_str())),
        )?,
        None => consolidate_memory(engine.memory(), &opts, None)?,
    };
    if report.note.is_none() {
        report.note = note.take();
    }
    Ok(report)
}

fn cmd_migrate(app: &App, engine: &MorpheusEngine) -> Result<i32, CliError> {
    let receipt = engine.memory().migrate_store_to_current()?;
    match receipt {
        Some(r) => {
            let human = format!(
                "Migrated memory store v{} -> v{} (cards={}, claims={}, snapshot={})",
                r.from_version, r.to_version, r.cards_count, r.claims_count, r.snapshot_handle
            );
            app.emit(
                human,
                json!({
                    "migrated": true,
                    "receipt": r,
                }),
            );
        }
        None => {
            app.emit(
                "Memory store is already at the current schema version.",
                json!({
                    "migrated": false,
                    "receipt": null,
                }),
            );
        }
    }
    Ok(0)
}

fn cmd_compact(app: &App, engine: &MorpheusEngine) -> Result<i32, CliError> {
    let receipt = engine.memory().compact_claims_log()?;
    let human = format!(
        "Compacted claims log: archived {} events -> {} remaining (unknown preserved: {}, snapshot={})",
        receipt.archived_events,
        receipt.remaining_events,
        receipt.preserved_unknown_events,
        receipt.prev_log_handle
    );
    app.emit(human, serde_json::to_value(&receipt).unwrap_or(json!({})));
    Ok(0)
}

fn cmd_export(app: &App, engine: &MorpheusEngine, out: Option<PathBuf>) -> Result<i32, CliError> {
    let bundle = engine.memory().export_memory_bundle()?;
    if let Some(path) = out {
        let bytes = serde_json::to_vec_pretty(&bundle)
            .map_err(|e| CliError::Message(format!("serialize bundle: {e}")))?;
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }
        std::fs::write(&path, bytes)?;
        let human = format!(
            "Exported memory bundle to {} (cards={}, handles={})",
            path.display(),
            bundle.cards.len(),
            bundle.handles.len()
        );
        app.emit(
            human,
            json!({
                "path": path.display().to_string(),
                "bundle_version": bundle.bundle_version,
                "cards_count": bundle.cards.len(),
                "handles_count": bundle.handles.len(),
            }),
        );
    } else {
        let json_val = serde_json::to_value(&bundle)
            .map_err(|e| CliError::Message(format!("serialize bundle: {e}")))?;
        let pretty = serde_json::to_string_pretty(&bundle)
            .map_err(|e| CliError::Message(format!("serialize bundle: {e}")))?;
        app.emit(pretty, json_val);
    }
    Ok(0)
}

fn cmd_import(app: &App, engine: &MorpheusEngine, path: PathBuf) -> Result<i32, CliError> {
    let raw = std::fs::read_to_string(&path)?;
    let bundle: MemoryBundle = serde_json::from_str(&raw)
        .map_err(|e| CliError::Message(format!("invalid memory bundle JSON: {e}")))?;
    let report = engine.memory().import_memory_bundle(&bundle)?;
    let human = format!(
        "Imported memory bundle from {}: {} handles, {} cards, {} claim events, {} peer cards",
        path.display(),
        report.handles_imported,
        report.cards_imported,
        report.claims_events_imported,
        report.peer_cards_imported
    );
    app.emit(human, serde_json::to_value(&report).unwrap_or(json!({})));
    Ok(0)
}

fn cmd_peer(app: &App, engine: &MorpheusEngine, target: Option<&str>) -> Result<i32, CliError> {
    let which = target
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("both");
    let op = if which == "operator" || which == "both" {
        engine.memory().read_operator_peer_card()?
    } else {
        None
    };
    let ws = if which == "workspace" || which == "both" {
        engine
            .memory()
            .read_workspace_peer_card(engine.workspace())?
    } else {
        None
    };

    let mut sections = Vec::new();
    if which == "operator" || which == "both" {
        match &op {
            Some(card) => sections.push(format!("## Operator Peer Card\n{}", card.body)),
            None => sections.push("## Operator Peer Card\n(not created yet)".into()),
        }
    }
    if which == "workspace" || which == "both" {
        match &ws {
            Some(card) => sections.push(format!(
                "## Workspace Peer Card ({})\n{}",
                card.workspace_id.as_deref().unwrap_or("unknown"),
                card.body
            )),
            None => sections.push("## Workspace Peer Card\n(not created yet)".into()),
        }
    }
    if which != "operator" && which != "workspace" && which != "both" {
        return Err(CliError::Message(format!(
            "unknown peer target `{which}` (expected `operator` or `workspace`)"
        )));
    }

    app.emit(
        sections.join("\n\n"),
        json!({
            "target": which,
            "operator": op,
            "workspace": ws,
        }),
    );
    Ok(0)
}

fn cmd_file(
    app: &App,
    engine: &MorpheusEngine,
    rel_raw: &str,
    neighbors: bool,
) -> Result<i32, CliError> {
    let Some(rel) = normalize_workspace_rel_path(engine.workspace(), rel_raw) else {
        return Err(CliError::Message(
            "file path must be a valid workspace-relative path".into(),
        ));
    };
    let ws_id = resolve_workspace_identity(engine.workspace());
    let mut target_paths = vec![rel.clone()];
    if neighbors {
        for n in RepoAtlas::one_hop_neighbors(engine.workspace(), std::slice::from_ref(&rel), &[]) {
            if !target_paths.contains(&n) {
                target_paths.push(n);
            }
        }
    }
    let replayed = engine.memory().replay_claims_log()?;
    let cards = engine.memory().list_cards().unwrap_or_default();

    let mut claim_rows = Vec::new();
    let mut card_rows = Vec::new();
    let mut lines = vec![format!("Memory anchored to `{}`:", single_line(&rel, 200))];

    for claim in replayed.claims.values().rev() {
        if !matches!(
            claim.kernel.status,
            ClaimStatus::Active | ClaimStatus::Contested
        ) {
            continue;
        }
        if matches!(&claim.scope, ClaimScope::Workspace(ws) if ws != &ws_id.workspace_id) {
            continue;
        }
        let matches = claim.anchors.iter().any(|a| {
            target_paths
                .iter()
                .any(|tp| a.rel_path == *tp || a.rel_path.ends_with(&format!("/{tp}")))
        }) || target_paths
            .iter()
            .any(|tp| claim.summary.contains(tp) || claim.body.contains(tp));
        if !matches {
            continue;
        }
        let staleness = if matches!(&claim.scope, ClaimScope::Workspace(ws) if ws == &ws_id.workspace_id)
        {
            check_anchors_staleness(engine.workspace(), &claim.anchors)
        } else {
            Vec::new()
        };
        let stale_suffix = if staleness.is_empty() {
            String::new()
        } else {
            let badges: Vec<String> = staleness
                .iter()
                .map(|s| format!("[stale: {} {}]", single_line(&s.rel_path, 120), s.reason))
                .collect();
            format!(" {}", badges.join(" "))
        };
        let status_badge = if matches!(claim.kernel.status, ClaimStatus::Contested) {
            ",contested"
        } else {
            ""
        };
        let clean_summary = single_line(&claim.summary, 200);
        lines.push(format!(
            "- claim #{} [{:?}{status_badge}] {}{}",
            claim.kernel.claim_id, claim.kernel.authority, clean_summary, stale_suffix
        ));
        claim_rows.push(json!({
            "claim_id": claim.kernel.claim_id,
            "authority": format!("{:?}", claim.kernel.authority),
            "summary": clean_summary,
            "staleness": staleness.iter().map(|s| json!({"rel_path": single_line(&s.rel_path, 120), "reason": s.reason})).collect::<Vec<_>>(),
        }));
    }

    for card in &cards {
        let matches = target_paths.iter().any(|tp| {
            card.summary.contains(tp) || card.body.contains(tp) || card.scope.contains(tp)
        });
        if matches {
            let safe_origin = sanitize_origin(&card.origin);
            let clean_slug = single_line(&card.slug, 100);
            let clean_summary = single_line(&card.summary, 200);
            lines.push(format!(
                "- card [{safe_origin}] {clean_slug} — {clean_summary}"
            ));
            card_rows.push(json!({
                "slug": clean_slug,
                "origin": safe_origin,
                "summary": clean_summary,
            }));
        }
    }

    if claim_rows.is_empty() && card_rows.is_empty() {
        lines.push("(none)".into());
    }

    app.emit(
        lines.join("\n"),
        json!({
            "file": rel,
            "paths_checked": target_paths,
            "claims": claim_rows,
            "cards": card_rows,
        }),
    );
    Ok(0)
}
