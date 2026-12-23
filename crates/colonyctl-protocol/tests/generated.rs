//! Checks that the committed JSON Schemas (`docs/schemas/`) and TypeScript bindings
//! (`web/src/generated/`) match the types. Run with `COLONYCTL_UPDATE_GENERATED=1` to
//! rewrite them.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use colonyctl_protocol::schema::{export_typescript, json_schemas};

const UPDATE_ENV_VAR: &str = "COLONYCTL_UPDATE_GENERATED";

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn update_requested() -> bool {
    std::env::var(UPDATE_ENV_VAR).is_ok_and(|v| v == "1")
}

/// Every file under `dir`, keyed by its `/`-separated relative path.
fn read_tree(dir: &Path) -> BTreeMap<String, String> {
    fn walk(base: &Path, dir: &Path, out: &mut BTreeMap<String, String>) {
        let Ok(entries) = fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                walk(base, &path, out);
            } else if let Ok(text) = fs::read_to_string(&path) {
                let rel = path
                    .strip_prefix(base)
                    .unwrap_or(&path)
                    .components()
                    .map(|c| c.as_os_str().to_string_lossy().into_owned())
                    .collect::<Vec<_>>()
                    .join("/");
                out.insert(rel, text.replace("\r\n", "\n"));
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(dir, dir, &mut out);
    out
}

fn compare_or_update(dir: &Path, expected: &BTreeMap<String, String>) {
    let actual = read_tree(dir);
    if update_requested() {
        for stale in actual.keys().filter(|k| !expected.contains_key(*k)) {
            fs::remove_file(dir.join(stale))
                .unwrap_or_else(|e| panic!("cannot remove {stale}: {e}"));
        }
        for (rel, text) in expected {
            let path = dir.join(rel);
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent)
                    .unwrap_or_else(|e| panic!("cannot create {}: {e}", parent.display()));
            }
            fs::write(&path, text).unwrap_or_else(|e| panic!("cannot write {rel}: {e}"));
        }
        return;
    }
    let mut problems = Vec::new();
    for (rel, text) in expected {
        match actual.get(rel) {
            None => problems.push(format!("missing: {rel}")),
            Some(current) if current != text => problems.push(format!("stale: {rel}")),
            Some(_) => {}
        }
    }
    for rel in actual.keys().filter(|k| !expected.contains_key(*k)) {
        problems.push(format!("not generated: {rel}"));
    }
    assert!(
        problems.is_empty(),
        "{} is out of date; run `{UPDATE_ENV_VAR}=1 cargo test -p colonyctl-protocol --test generated`:\n{}",
        dir.display(),
        problems.join("\n")
    );
}

#[test]
fn json_schemas_are_current() {
    let expected: BTreeMap<String, String> = json_schemas()
        .into_iter()
        .map(|(name, schema)| {
            let text = serde_json::to_string_pretty(&schema)
                .unwrap_or_else(|e| panic!("cannot serialise schema {name}: {e}"));
            (format!("{name}.json"), text + "\n")
        })
        .collect();
    compare_or_update(&repo_root().join("docs/schemas"), &expected);
}

#[test]
fn typescript_bindings_are_current() {
    let tmp = tempfile::tempdir().unwrap_or_else(|e| panic!("cannot create a temp dir: {e}"));
    export_typescript(tmp.path()).unwrap_or_else(|e| panic!("cannot export TypeScript: {e}"));
    let expected = read_tree(tmp.path());
    assert!(expected.contains_key("JobView.ts"));
    compare_or_update(&repo_root().join("web/src/generated"), &expected);
}
