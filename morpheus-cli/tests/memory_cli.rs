//! Compiled-binary CLI & `memory://` virtual URI integration tests for
//! Morpheus Memory v2 (`morpheus memory` subcommands and `ToolExecutor`).

mod support;

use morpheus_core::memory::MemoryAuthority;
use morpheus_core::MarkState;
use morpheus_runtime::tools::{ToolCall, ToolExecutor};
use morpheus_runtime::{
    live_file_anchor, resolve_workspace_identity, ClaimDraft, ClaimScope, MemoryStore,
};
use serde_json::json;
use support::TestWorkspace;

#[test]
fn cli_memory_lifecycle_status_migrate_query_consolidate_compact_export_import() {
    let ws = TestWorkspace::new("memory-cli-lifecycle");
    ws.init();
    ws.write("src/auth.rs", "pub fn check_jwt() {}\n");

    // 1. Status before migration reports v0 store.
    let status0 = ws.run_json(&["memory", "status"]);
    assert_eq!(status0["store_version"], 0);
    assert_eq!(status0["manifest_present"], false);
    assert!(status0["workspace_id"]
        .as_str()
        .unwrap_or_default()
        .starts_with("ws-"));

    // 2. Migrate v0 -> v1.
    let mig1 = ws.run_json(&["memory", "migrate"]);
    assert_eq!(mig1["migrated"], true);
    assert_eq!(mig1["receipt"]["from_version"], 0);
    assert_eq!(mig1["receipt"]["to_version"], 1);

    // Second migrate is a no-op.
    let mig2 = ws.run_json(&["memory", "migrate"]);
    assert_eq!(mig2["migrated"], false);

    // 3. Add an operator note via `morpheus learn`, then consolidate deterministically.
    let learned = ws.run_json(&["learn", "Always validate JWT expiry in src/auth.rs"]);
    assert_eq!(learned["card"]["origin"], "operator");

    let dream = ws.run_json(&["memory", "consolidate", "--no-llm"]);
    assert_eq!(dream["operator_peer_updated"], true);
    assert_eq!(dream["llm_derived_claims"], 0);

    // 4. Peer command exposes the compiled operator peer card.
    let peer = ws.run_json(&["memory", "peer", "operator"]);
    assert!(peer["operator"]["body"]
        .as_str()
        .unwrap_or_default()
        .contains("JWT expiry"));

    // 5. Query and file inspection find the learned card.
    let query = ws.run_json(&["memory", "query", "JWT", "expiry", "--file", "src/auth.rs"]);
    let hits = query["hits"].as_array().expect("hits array");
    assert!(!hits.is_empty(), "expected JWT hit: {query}");

    let file_view = ws.run_json(&["memory", "file", "src/auth.rs"]);
    assert!(!file_view["cards"].as_array().unwrap().is_empty());

    // 6. Compact claims log produces a valid receipt.
    let compact = ws.run_json(&["memory", "compact"]);
    assert!(compact["prev_log_handle"]
        .as_str()
        .unwrap_or_default()
        .starts_with("sha256:"));

    // 7. Export bundle to disk and import into a fresh workspace.
    let bundle_path = ws.dir.join("export-bundle.json");
    let exp = ws.run_json(&["memory", "export", "--out", bundle_path.to_str().unwrap()]);
    assert!(exp["cards_count"].as_u64().unwrap() >= 1);
    assert!(bundle_path.is_file());

    let ws2 = TestWorkspace::new("memory-cli-import-target");
    ws2.init();
    let imp = ws2.run_json(&["memory", "import", bundle_path.to_str().unwrap()]);
    assert!(imp["cards_imported"].as_u64().unwrap() >= 1);
    assert!(imp["peer_cards_imported"].as_u64().unwrap() >= 1);

    // Imported workspace can immediately query the transferred memory.
    let q2 = ws2.run_json(&["memory", "query", "JWT", "expiry"]);
    assert!(!q2["hits"].as_array().unwrap().is_empty());
}

#[test]
fn memory_virtual_uris_read_search_and_honors_read_only_mode() {
    let ws = TestWorkspace::new("memory-virtual-uris");
    ws.init();
    ws.write(
        "src/db.rs",
        "pub fn open_pool() {}\nuse crate::config::DbConfig;\n",
    );
    ws.write("src/config.rs", "pub struct DbConfig;\n");

    let state_dir = ws.dir.join(".morpheus-test-state");
    std::fs::create_dir_all(&state_dir).unwrap();
    let store = MemoryStore::open(&state_dir).unwrap();
    store.migrate_store_to_current().unwrap();

    let ws_id = resolve_workspace_identity(&ws.dir).workspace_id;
    let db_anchor = live_file_anchor(&ws.dir, "src/db.rs", None).unwrap();

    let c1 = store
        .assert_claim(ClaimDraft {
            claim_id: Some(1),
            authority: MemoryAuthority::Operator,
            scope: ClaimScope::Operator,
            summary: "Prefer explicit error types over anyhow".into(),
            body: "Use typed RuntimeError variants.".into(),
            anchors: Vec::new(),
            evidence_ref: None,
            mark_ref: None,
            mark_state: MarkState::Pending,
            operator_direct: true,
            valid_from_ms: Some(1_000),
            tags: vec!["decision".into()],
        })
        .unwrap();

    let c2 = store
        .assert_claim(ClaimDraft {
            claim_id: Some(2),
            authority: MemoryAuthority::Observed,
            scope: ClaimScope::Workspace(ws_id.clone()),
            summary: "open_pool uses busy_timeout 2000ms".into(),
            body: "Configured in src/db.rs.".into(),
            anchors: vec![db_anchor],
            evidence_ref: Some("turn://1".into()),
            mark_ref: None,
            mark_state: MarkState::Pending,
            operator_direct: false,
            valid_from_ms: Some(2_000),
            tags: vec!["sqlite".into()],
        })
        .unwrap();

    let c3 = store
        .assert_claim(ClaimDraft {
            claim_id: Some(3),
            authority: MemoryAuthority::Observed,
            scope: ClaimScope::Workspace(ws_id),
            summary: "open_pool uses busy_timeout 5000ms".into(),
            body: "Increased busy_timeout in src/db.rs.".into(),
            anchors: Vec::new(),
            evidence_ref: Some("turn://2".into()),
            mark_ref: None,
            mark_state: MarkState::Pending,
            operator_direct: false,
            valid_from_ms: Some(3_000),
            tags: vec!["sqlite".into()],
        })
        .unwrap();
    store
        .supersede_or_contest_claim(c2.kernel.claim_id, c3.kernel.claim_id, Some(3_000))
        .unwrap();

    // Remove disposable memory.sqlite before read-only URI execution to prove
    // read_only mode NEVER creates or mutates store files on disk.
    let db_path = store.unified_db_path();
    let _ = std::fs::remove_file(&db_path);
    assert!(!db_path.exists());

    let reviewer = morpheus_runtime::default_profiles()
        .into_iter()
        .find(|p| p.role == "reviewer")
        .expect("reviewer profile");
    let tools = morpheus_runtime::tools::active_tools(
        morpheus_runtime::tools::read_only_grant(reviewer.declaration_grant(1).unwrap()),
        reviewer.policy_axes().unwrap(),
    );
    let exec = ToolExecutor::new(&ws.dir, &store, tools).with_read_only(true);

    let status_out = exec.execute(&ToolCall::new(
        "r1",
        "read",
        json!({"path": "memory://status"}),
    ));
    assert!(!status_out.is_error, "{}", status_out.content);
    assert!(status_out.content.contains("store_version: 1"));
    assert!(status_out.content.contains("claims: 3 total"));

    let op_out = exec.execute(&ToolCall::new(
        "r2",
        "read",
        json!({"path": "memory://operator"}),
    ));
    assert!(!op_out.is_error, "{}", op_out.content);
    assert!(op_out.content.contains(&c1.summary));

    let ws_out = exec.execute(&ToolCall::new(
        "r3",
        "read",
        json!({"path": "memory://workspace"}),
    ));
    assert!(!ws_out.is_error, "{}", ws_out.content);
    assert!(ws_out.content.contains("busy_timeout 5000ms"));

    let dec_out = exec.execute(&ToolCall::new(
        "r4",
        "read",
        json!({"path": "memory://decisions"}),
    ));
    assert!(!dec_out.is_error, "{}", dec_out.content);
    assert!(dec_out.content.contains("explicit error types"));

    let hist_out = exec.execute(&ToolCall::new(
        "r5",
        "read",
        json!({"path": "memory://history?as_of=2500&limit=10"}),
    ));
    assert!(!hist_out.is_error, "{}", hist_out.content);
    assert!(hist_out.content.contains("busy_timeout 2000ms"));
    assert!(!hist_out.content.contains("busy_timeout 5000ms"));

    let file_out = exec.execute(&ToolCall::new(
        "r6",
        "read",
        json!({"path": "memory://file/src/db.rs?neighbors=1"}),
    ));
    assert!(!file_out.is_error, "{}", file_out.content);
    assert!(file_out.content.contains("open_pool"));

    let search_out = exec.execute(&ToolCall::new(
        "s1",
        "search",
        json!({"path": "memory://?history=1&limit=5", "pattern": "busy_timeout"}),
    ));
    assert!(!search_out.is_error, "{}", search_out.content);
    assert!(search_out.content.contains("busy_timeout 5000ms"));
    assert!(search_out.content.contains("busy_timeout 2000ms"));

    // Read-only guarantee: memory.sqlite was NEVER created on disk!
    assert!(
        !db_path.exists(),
        "read_only memory:// reads and searches must never create or mutate memory.sqlite"
    );
}
