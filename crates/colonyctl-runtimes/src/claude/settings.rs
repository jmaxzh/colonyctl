//! The settings files Claude Code loads besides a job's own `--settings` (settings and
//! permissions pages, checked 2026-12-23), read by `colonyctl doctor` and while preparing a
//! job. Only settings files are read, never credential files.
//!
//! | Layer | File | Rank against a job's `--settings` |
//! |---|---|---|
//! | managed | `managed-settings.json` and `managed-settings.d/*.json` in the platform's managed settings directory | above |
//! | user | `settings.json` in the configuration directory (`CLAUDE_CONFIG_DIR`, else `~/.claude`) | below |
//! | project | `<working directory>/.claude/settings.json` (no parent-directory fallback) | below |
//! | local | `<working directory>/.claude/settings.local.json`; on macOS and Linux the repository root's, when the working directory is inside a git repository | below |
//!
//! Settings merge across layers: `env` by key, arrays (permission rules, additional
//! directories, sandbox domains) by concatenation.

use std::path::{Path, PathBuf};

use serde_json::Value;

/// The largest settings file that is read.
pub(crate) const MAX_SETTINGS_BYTES: u64 = 2 * 1024 * 1024;

/// Where a settings file sits among the layers Claude Code loads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Layer {
    /// Managed settings: they rank above a job's `--settings`.
    Managed,
    /// The user's settings in the configuration directory.
    User,
    /// The project's `.claude/settings.json`.
    Project,
    /// The project's `.claude/settings.local.json`.
    Local,
}

/// A settings file Claude Code would load, and its layer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SettingsFile {
    /// Its layer.
    pub layer: Layer,
    /// Where it is (it may not exist).
    pub path: PathBuf,
}

/// The settings files of the managed and user layers, and of the project and local layers
/// of each of `workspaces`, in that order and without duplicates. Files that do not exist
/// are listed too; [`read`] skips them.
pub(crate) fn settings_files(
    config_dir: Option<&Path>,
    managed_dir: Option<&Path>,
    workspaces: &[&Path],
) -> Vec<SettingsFile> {
    let mut files = Vec::new();
    let mut push = |layer, path: PathBuf| {
        if !files.iter().any(|f: &SettingsFile| f.path == path) {
            files.push(SettingsFile { layer, path });
        }
    };
    if let Some(dir) = managed_dir {
        push(Layer::Managed, dir.join("managed-settings.json"));
        if let Ok(entries) = std::fs::read_dir(dir.join("managed-settings.d")) {
            let mut more: Vec<PathBuf> = entries
                .flatten()
                .map(|e| e.path())
                .filter(|p| p.extension().is_some_and(|e| e == "json"))
                .collect();
            more.sort();
            for path in more {
                push(Layer::Managed, path);
            }
        }
    }
    if let Some(dir) = config_dir {
        push(Layer::User, dir.join("settings.json"));
    }
    for workspace in workspaces {
        let claude = workspace.join(".claude");
        push(Layer::Project, claude.join("settings.json"));
        push(Layer::Local, claude.join("settings.local.json"));
        if !cfg!(windows)
            && let Some(root) = repository_root(workspace)
        {
            push(
                Layer::Local,
                root.join(".claude").join("settings.local.json"),
            );
        }
    }
    files
}

/// The git repository `dir` lies in: the nearest directory at or above it with a `.git`
/// entry (a directory, or a file in a worktree).
fn repository_root(dir: &Path) -> Option<PathBuf> {
    dir.ancestors()
        .find(|candidate| candidate.join(".git").exists())
        .map(Path::to_path_buf)
}

/// What reading a settings file gave.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Read {
    /// There is no such file.
    Missing,
    /// Its parsed content.
    Settings(Value),
    /// It exists but cannot be read as JSON (or is larger than [`MAX_SETTINGS_BYTES`]).
    Unreadable(String),
}

/// Reads a settings file.
pub(crate) fn read(path: &Path) -> Read {
    let meta = match std::fs::metadata(path) {
        Ok(meta) => meta,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Read::Missing,
        Err(e) => return Read::Unreadable(e.to_string()),
    };
    if !meta.is_file() {
        return Read::Unreadable("not a regular file".to_owned());
    }
    if meta.len() > MAX_SETTINGS_BYTES {
        return Read::Unreadable(format!(
            "larger than {} MiB",
            MAX_SETTINGS_BYTES / 1024 / 1024
        ));
    }
    match std::fs::read_to_string(path) {
        Ok(text) => match serde_json::from_str(&text) {
            Ok(value) => Read::Settings(value),
            Err(e) => Read::Unreadable(format!("not JSON: {e}")),
        },
        Err(e) => Read::Unreadable(e.to_string()),
    }
}

/// The telemetry variables a settings file sets in its `env`: `OTEL_*` (compared without
/// regard to case) and `CLAUDE_CODE_ENABLE_TELEMETRY`, sorted.
pub(crate) fn telemetry_env_keys(settings: &Value) -> Vec<String> {
    let mut keys: Vec<String> = settings
        .get("env")
        .and_then(Value::as_object)
        .map(|env| {
            env.keys()
                .filter(|k| {
                    crate::plan::is_otel_var(k)
                        || k.eq_ignore_ascii_case("CLAUDE_CODE_ENABLE_TELEMETRY")
                })
                .cloned()
                .collect()
        })
        .unwrap_or_default();
    keys.sort();
    keys
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn the_layers_claude_code_loads() {
        let temp = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let managed = temp.path().join("managed");
        std::fs::create_dir_all(managed.join("managed-settings.d"))
            .unwrap_or_else(|e| panic!("{e}"));
        for name in ["20-b.json", "10-a.json", "notes.txt"] {
            std::fs::write(managed.join("managed-settings.d").join(name), "{}")
                .unwrap_or_else(|e| panic!("{e}"));
        }
        let repo = temp.path().join("repo");
        let work = repo.join("app");
        std::fs::create_dir_all(repo.join(".git")).unwrap_or_else(|e| panic!("{e}"));
        std::fs::create_dir_all(&work).unwrap_or_else(|e| panic!("{e}"));
        let config = temp.path().join("claude");

        let files = settings_files(Some(&config), Some(&managed), &[&work, &work]);
        let mut expected = vec![
            (Layer::Managed, managed.join("managed-settings.json")),
            (
                Layer::Managed,
                managed.join("managed-settings.d").join("10-a.json"),
            ),
            (
                Layer::Managed,
                managed.join("managed-settings.d").join("20-b.json"),
            ),
            (Layer::User, config.join("settings.json")),
            (Layer::Project, work.join(".claude").join("settings.json")),
            (
                Layer::Local,
                work.join(".claude").join("settings.local.json"),
            ),
        ];
        if !cfg!(windows) {
            expected.push((
                Layer::Local,
                repo.join(".claude").join("settings.local.json"),
            ));
        }
        let got: Vec<(Layer, PathBuf)> = files.into_iter().map(|f| (f.layer, f.path)).collect();
        assert_eq!(got, expected);
        assert!(settings_files(None, None, &[]).is_empty());
    }

    #[test]
    fn files_are_read_or_reported() {
        let temp = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let good = temp.path().join("good.json");
        let bad = temp.path().join("bad.json");
        std::fs::write(
            &good,
            r#"{"env":{"otel_logs_exporter":"otlp","CLAUDE_CODE_ENABLE_TELEMETRY":"1","X":"y"}}"#,
        )
        .unwrap_or_else(|e| panic!("{e}"));
        std::fs::write(&bad, "{ // comment\n}").unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(read(&temp.path().join("missing.json")), Read::Missing);
        assert!(matches!(read(&bad), Read::Unreadable(_)));
        assert!(matches!(read(temp.path()), Read::Unreadable(_)));
        let Read::Settings(settings) = read(&good) else {
            panic!("not read");
        };
        assert_eq!(
            telemetry_env_keys(&settings),
            ["CLAUDE_CODE_ENABLE_TELEMETRY", "otel_logs_exporter"]
        );
        assert!(telemetry_env_keys(&json!({"env": []})).is_empty());
    }
}
