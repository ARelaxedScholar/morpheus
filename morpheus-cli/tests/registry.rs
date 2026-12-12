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
