//! The acceptance registry is machine-readable and cannot silently rot.
//!
//! Every capability names the tests that establish it. This test resolves each
//! `file::test_name` against the repository, so deleting or renaming a test
//! fails the build instead of leaving a stale claim.

mod support;

use serde_json::Value;
use std::path::{Path, PathBuf};

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("workspace root")
        .to_path_buf()
}

fn registry() -> Value {
    let path = repo_root().join("docs/acceptance.json");
    let raw = std::fs::read_to_string(&path)
        .unwrap_or_else(|error| panic!("read {}: {error}", path.display()));
    serde_json::from_str(&raw).expect("acceptance registry is JSON")
}

fn resolve(reference: &str) -> (String, String) {
    reference
        .split_once("::")
        .map(|(file, test)| (file.to_string(), test.to_string()))
        .unwrap_or_else(|| panic!("bad test reference {reference:?}"))
}

fn assert_test_exists(reference: &str) {
    let (file, name) = resolve(reference);
    let path = if file.starts_with("morpheus-runtime/") {
        repo_root().join(file)
    } else {
        repo_root().join("morpheus-cli").join(file)
    };
    let source = std::fs::read_to_string(&path)
        .unwrap_or_else(|error| panic!("{reference}: read {}: {error}", path.display()));
    let needle = format!("fn {name}(");
    assert!(
        source.contains(&needle),
        "{reference}: {} does not define {name}",
        path.display()
    );
}

#[test]
fn every_recorded_capability_points_at_a_real_test() {
    let registry = registry();
    let states: Vec<String> = registry["states"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .filter_map(|state| state.as_str().map(str::to_string))
        .collect();
    assert!(states.contains(&"verified_fixture".to_string()));
    assert!(states.contains(&"verified_live".to_string()));

    let capabilities = registry["capabilities"]
        .as_array()
        .expect("capabilities array");
    assert!(
        capabilities.len() >= 14,
        "every assignment area is recorded"
    );
    let mut referenced_files = std::collections::BTreeSet::new();

    for capability in capabilities {
        let id = capability["id"].as_str().expect("capability id");
        assert!(id.starts_with("CAP-"), "{id}");
        let status = capability["status"].as_str().expect("status");
        assert!(states.iter().any(|state| state == status), "{id}: {status}");
        let live = capability["live"].as_bool().expect("live boolean");
        if status == "verified_live" {
            assert!(live, "{id} claims live verification");
        }
        assert!(
            !capability["limitations"]
                .as_str()
                .unwrap_or_default()
                .trim()
                .is_empty(),
            "{id} must name its limitations"
        );
        let tests = capability["tests"].as_array().expect("tests array");
        assert!(!tests.is_empty(), "{id} has no tests");
        for test in tests {
            let reference = test.as_str().expect("test reference");
            assert_test_exists(reference);
            referenced_files.insert(resolve(reference).0);
        }
        if let Some(runtime_tests) = capability["runtime_tests"].as_array() {
            for test in runtime_tests {
                let reference = test.as_str().expect("test reference");
                assert_test_exists(reference);
                referenced_files.insert(resolve(reference).0);
            }
        }
    }

    // Every black-box test file in the CLI crate is accounted for. A new
    // acceptance test cannot be added without recording it.
    let tests_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests");
    let mut unexpected = Vec::new();
    for entry in std::fs::read_dir(&tests_dir).expect("tests dir") {
        let entry = entry.expect("entry");
        let path = entry.path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("rs") {
            continue;
        }
        let name = path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or_default()
            .to_string();
        if name == "registry.rs" || name == "cli.rs" || name == "perf.rs" {
            // `cli.rs` predates the registry and is mapped through its
            // individual tests where relevant; `registry.rs` is this checker.
            continue;
        }
        let relative = format!("tests/{name}");
        if !referenced_files.contains(&relative) {
            unexpected.push(relative);
        }
    }
    assert!(
        unexpected.is_empty(),
        "untracked acceptance test files: {unexpected:?}"
    );
}

#[test]
fn tui_mod_rs_line_count_ratchet() {
    const MAX_TUI_MOD_LINES: usize = 35_632;
    let path = repo_root().join("morpheus-cli/src/tui/mod.rs");
    let source = std::fs::read_to_string(&path)
        .unwrap_or_else(|error| panic!("read {}: {error}", path.display()));
    let lines = source.lines().count();
    assert!(
        lines <= MAX_TUI_MOD_LINES,
        "morpheus-cli/src/tui/mod.rs grew to {lines} lines (ratchet max {MAX_TUI_MOD_LINES}); extract new TUI code into a focused submodule under morpheus-cli/src/tui/"
    );
}

fn collect_rs_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_rs_files(&path, out);
        } else if path.extension().and_then(|ext| ext.to_str()) == Some("rs") {
            out.push(path);
        }
    }
}

fn collect_dep_table(table: &toml::map::Map<String, toml::Value>, names: &mut Vec<String>) {
    for (key, val) in table {
        names.push(key.clone());
        if let Some(pkg) = val
            .as_table()
            .and_then(|t| t.get("package"))
            .and_then(toml::Value::as_str)
        {
            names.push(pkg.to_string());
        }
    }
}

fn toml_dep_names(cargo_toml: &Path) -> Vec<String> {
    let raw = std::fs::read_to_string(cargo_toml)
        .unwrap_or_else(|error| panic!("read {}: {error}", cargo_toml.display()));
    let value: toml::Value = toml::from_str(&raw)
        .unwrap_or_else(|error| panic!("parse {}: {error}", cargo_toml.display()));
    let mut names = Vec::new();
    for section in ["dependencies", "dev-dependencies", "build-dependencies"] {
        if let Some(table) = value.get(section).and_then(toml::Value::as_table) {
            collect_dep_table(table, &mut names);
        }
    }
    if let Some(targets) = value.get("target").and_then(toml::Value::as_table) {
        for target_val in targets.values() {
            if let Some(target_tbl) = target_val.as_table() {
                for section in ["dependencies", "dev-dependencies", "build-dependencies"] {
                    if let Some(table) = target_tbl.get(section).and_then(toml::Value::as_table) {
                        collect_dep_table(table, &mut names);
                    }
                }
            }
        }
    }
    names
}

fn strip_rust_strings_and_comments(source: &str) -> String {
    let bytes = source.as_bytes();
    let len = bytes.len();
    let mut out = String::with_capacity(len);
    let mut i = 0;

    while i < len {
        // Line comment: // ... \n
        if bytes[i] == b'/' && i + 1 < len && bytes[i + 1] == b'/' {
            i += 2;
            while i < len && bytes[i] != b'\n' {
                i += 1;
            }
            out.push(' ');
            continue;
        }
        // Nested block comment: /* ... */
        if bytes[i] == b'/' && i + 1 < len && bytes[i + 1] == b'*' {
            i += 2;
            let mut depth = 1usize;
            while i < len && depth > 0 {
                if bytes[i] == b'/' && i + 1 < len && bytes[i + 1] == b'*' {
                    depth += 1;
                    i += 2;
                } else if bytes[i] == b'*' && i + 1 < len && bytes[i + 1] == b'/' {
                    depth -= 1;
                    i += 2;
                } else {
                    i += 1;
                }
            }
            out.push(' ');
            continue;
        }
        // Raw string literal: r#"..."#, br#"..."#, cr#"..."#
        let raw_prefix = if bytes[i] == b'r' {
            Some(i + 1)
        } else if (bytes[i] == b'b' || bytes[i] == b'c') && i + 1 < len && bytes[i + 1] == b'r' {
            Some(i + 2)
        } else {
            None
        };
        if let Some(mut j) = raw_prefix {
            let mut hashes = 0usize;
            while j < len && bytes[j] == b'#' {
                hashes += 1;
                j += 1;
            }
            if j < len && bytes[j] == b'"' {
                j += 1;
                while j < len {
                    if bytes[j] == b'"' {
                        let mut k = j + 1;
                        let mut matched = 0usize;
                        while matched < hashes && k < len && bytes[k] == b'#' {
                            matched += 1;
                            k += 1;
                        }
                        if matched == hashes {
                            j = k;
                            break;
                        }
                    }
                    j += 1;
                }
                i = j;
                out.push(' ');
                continue;
            }
        }
        // Normal / byte / c string literal: "..."
        let str_start = if bytes[i] == b'"' {
            Some(i + 1)
        } else if (bytes[i] == b'b' || bytes[i] == b'c') && i + 1 < len && bytes[i + 1] == b'"' {
            Some(i + 2)
        } else {
            None
        };
        if let Some(mut j) = str_start {
            while j < len {
                if bytes[j] == b'\\' {
                    j = (j + 2).min(len);
                } else if bytes[j] == b'"' {
                    j += 1;
                    break;
                } else {
                    j += 1;
                }
            }
            i = j;
            out.push(' ');
            continue;
        }
        // Char literal (skip lifetimes like `'a` by checking closing quote)
        if bytes[i] == b'\'' {
            if i + 2 < len && bytes[i + 1] == b'\\' {
                let mut j = i + 3;
                while j < len && bytes[j] != b'\'' && bytes[j] != b'\n' && j <= i + 12 {
                    j += 1;
                }
                if j < len && bytes[j] == b'\'' {
                    i = j + 1;
                    out.push(' ');
                    continue;
                }
            } else if i + 2 < len && bytes[i + 1] != b'\'' && bytes[i + 2] == b'\'' {
                i += 3;
                out.push(' ');
                continue;
            }
        }
        // Copy UTF-8 character safely
        let ch = source[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn contains_unsafe_code_keyword(source: &str) -> bool {
    let stripped = strip_rust_strings_and_comments(source);
    stripped
        .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .any(|tok| tok == "unsafe")
}

#[test]
fn crate_boundary_and_ledger_isolation() {
    let root = repo_root();

    // morpheus-cli must not depend directly on rusqlite or ureq.
    let cli_deps = toml_dep_names(&root.join("morpheus-cli/Cargo.toml"));
    for forbidden in ["rusqlite", "ureq"] {
        assert!(
            !cli_deps.iter().any(|dep| dep == forbidden),
            "morpheus-cli/Cargo.toml must not depend directly on {forbidden}; keep I/O in morpheus-runtime"
        );
    }

    // morpheus-core must remain pure (no I/O, HTTP, or SQLite dependencies).
    let core_deps = toml_dep_names(&root.join("morpheus-core/Cargo.toml"));
    let forbidden_core_deps = [
        "rusqlite",
        "sqlite",
        "ureq",
        "reqwest",
        "hyper",
        "tokio",
        "async-std",
        "curl",
        "serde_json",
        "toml",
    ];
    for dep in &core_deps {
        assert!(
            !forbidden_core_deps
                .iter()
                .any(|bad| dep.eq_ignore_ascii_case(bad)),
            "morpheus-core/Cargo.toml must not depend on I/O/HTTP/SQLite crate {dep:?}"
        );
    }

    // morpheus-core/src/*.rs must contain no `unsafe` keyword in code.
    let mut core_rs = Vec::new();
    collect_rs_files(&root.join("morpheus-core/src"), &mut core_rs);
    assert!(!core_rs.is_empty(), "morpheus-core/src has no .rs files");
    for path in core_rs {
        let source = std::fs::read_to_string(&path)
            .unwrap_or_else(|error| panic!("read {}: {error}", path.display()));
        assert!(
            !contains_unsafe_code_keyword(&source),
            "{} must not contain `unsafe` code",
            path.display()
        );
    }

    // Workspace crates must not depend on hashmal/octopus crates or reference commit_ledger.jsonl.
    for crate_dir in ["morpheus-core", "morpheus-runtime", "morpheus-cli"] {
        let deps = toml_dep_names(&root.join(crate_dir).join("Cargo.toml"));
        for dep in deps {
            let lower = dep.to_ascii_lowercase();
            assert!(
                !lower.contains("hashmal") && !lower.contains("octopus"),
                "{crate_dir}/Cargo.toml must not depend on {dep:?} (ledger isolation)"
            );
        }
        let mut rs_files = Vec::new();
        collect_rs_files(&root.join(crate_dir).join("src"), &mut rs_files);
        for path in rs_files {
            let source = std::fs::read_to_string(&path)
                .unwrap_or_else(|error| panic!("read {}: {error}", path.display()));
            assert!(
                !source.contains("commit_ledger.jsonl"),
                "{} must not reference commit_ledger.jsonl (ledger isolation)",
                path.display()
            );
        }
    }
}

#[test]
fn capabilities_doc_matches_runtime_registry() {
    use morpheus_runtime::adapters::{harness_capabilities, Support, HARNESS_REGISTRY};

    fn support_label(support: Support) -> &'static str {
        match support {
            Support::Native => "native",
            Support::Emulated => "emulated",
            Support::Partial => "partial",
            Support::Unsupported => "unsupported",
            Support::Unknown => "unknown",
        }
    }

    let path = repo_root().join("docs/CAPABILITIES.md");
    let raw = std::fs::read_to_string(&path)
        .unwrap_or_else(|error| panic!("read {}: {error}", path.display()));

    let mut in_typed_table = false;
    let mut rows: std::collections::BTreeMap<String, Vec<String>> =
        std::collections::BTreeMap::new();

    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("| Harness | Streaming |") {
            in_typed_table = true;
            continue;
        }
        if !in_typed_table {
            continue;
        }
        if !trimmed.starts_with('|') {
            break;
        }
        if trimmed.starts_with("|---") {
            continue;
        }
        let cells: Vec<String> = trimmed
            .trim_matches('|')
            .split('|')
            .map(|c| c.trim().to_string())
            .collect();
        assert_eq!(
            cells.len(),
            12,
            "typed capabilities row must have 12 columns (harness + 11 capabilities): {trimmed}"
        );
        let harness = cells[0].split_whitespace().next().unwrap_or("").to_string();
        rows.insert(harness, cells[1..].to_vec());
    }

    assert!(
        !rows.is_empty(),
        "could not locate typed capabilities table in docs/CAPABILITIES.md"
    );

    for spec in HARNESS_REGISTRY {
        let doc_cells = rows.get(spec.name).unwrap_or_else(|| {
            panic!(
                "harness {:?} from HARNESS_REGISTRY is missing from docs/CAPABILITIES.md typed table",
                spec.name
            )
        });
        let caps = harness_capabilities(spec.name);
        let expected = vec![
            support_label(caps.streaming),
            support_label(caps.tool_events),
            support_label(caps.native_resume),
            support_label(caps.steering),
            support_label(caps.cancellation),
            support_label(caps.images),
            support_label(caps.permissions),
            support_label(caps.structured_output),
            support_label(caps.context_usage),
            support_label(caps.native_commands),
            support_label(caps.subagents),
        ];
        assert_eq!(
            doc_cells.iter().map(String::as_str).collect::<Vec<&str>>(),
            expected,
            "docs/CAPABILITIES.md typed row for {:?} drifted from harness_capabilities({:?})",
            spec.name,
            spec.name
        );
    }
}

#[test]
fn security_tcb_and_contracts_doc_sync() {
    let root = repo_root();
    let security = std::fs::read_to_string(root.join("SECURITY.md")).expect("read SECURITY.md");
    let contributing =
        std::fs::read_to_string(root.join("CONTRIBUTING.md")).expect("read CONTRIBUTING.md");
    let contracts = std::fs::read_to_string(root.join("docs/contracts-spec.md"))
        .expect("read docs/contracts-spec.md");

    for entry in std::fs::read_dir(root.join("morpheus-core/src")).expect("read morpheus-core/src")
    {
        let path = entry.expect("entry").path();
        if path.extension().and_then(|e| e.to_str()) != Some("rs") {
            continue;
        }
        let stem = path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or_default();
        if stem == "lib" || stem == "spec" {
            continue;
        }
        let module_file = format!("{stem}.rs");
        assert!(
            security.contains(&module_file),
            "SECURITY.md must document morpheus-core policy module {module_file}"
        );
    }

    for stale in ["1,615 LOC", "~1.6k LOC"] {
        assert!(
            !security.contains(stale),
            "SECURITY.md contains stale core LOC claim {stale:?}"
        );
        assert!(
            !contributing.contains(stale),
            "CONTRIBUTING.md contains stale core LOC claim {stale:?}"
        );
    }

    assert!(
        !contracts.contains("blake3:"),
        "docs/contracts-spec.md must not contain stale `blake3:` examples (v0 uses sha256)"
    );
}

fn collect_promo_html_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if matches!(name, "node_modules" | ".hyperframes" | "renders") {
                continue;
            }
            collect_promo_html_files(&path, out);
        } else if path.extension().and_then(|ext| ext.to_str()) == Some("html") {
            out.push(path);
        }
    }
}

#[test]
fn promo_hyperframes_static_lint() {
    let promo_dir = repo_root().join("promo");
    if !promo_dir.is_dir() {
        return;
    }
    let mut html_files = Vec::new();
    collect_promo_html_files(&promo_dir, &mut html_files);
    for path in html_files {
        let content = std::fs::read_to_string(&path)
            .unwrap_or_else(|error| panic!("read {}: {error}", path.display()));
        for forbidden in ["Date.now(", "Math.random(", "fetch("] {
            assert!(
                !content.contains(forbidden),
                "{} contains non-deterministic call {forbidden:?}",
                path.display()
            );
        }
    }
}

#[test]
fn root_agent_docs_stay_lean() {
    let root = repo_root();
    let agents_bytes = std::fs::metadata(root.join("AGENTS.md"))
        .expect("stat AGENTS.md")
        .len();
    let contributing_bytes = std::fs::metadata(root.join("CONTRIBUTING.md"))
        .expect("stat CONTRIBUTING.md")
        .len();
    assert!(
        agents_bytes <= 2400,
        "AGENTS.md is {agents_bytes} bytes (budget <= 2400); keep root agent instructions lean"
    );
    assert!(
        contributing_bytes <= 3600,
        "CONTRIBUTING.md is {contributing_bytes} bytes (budget <= 3600); keep contributor docs lean"
    );
}

#[test]
fn unsafe_scanner_handles_string_literals_and_comments() {
    assert!(contains_unsafe_code_keyword(r#"let s = "//"; unsafe { }"#));
    assert!(contains_unsafe_code_keyword("let s = r#\"//\"#; unsafe {}"));
    assert!(contains_unsafe_code_keyword("/* ok */ unsafe fn foo() {}"));
    assert!(!contains_unsafe_code_keyword(r#"let s = "unsafe";"#));
    assert!(!contains_unsafe_code_keyword("// unsafe fn foo() {}"));
    assert!(!contains_unsafe_code_keyword(
        "/* outer /* unsafe */ */ fn ok() {}"
    ));
}
