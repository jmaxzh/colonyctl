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
//!
//! # Settings that widen `workspace-write`
//!
//! A `workspace-write` job runs in `acceptEdits` mode, which approves file edits in the
//! working directory and in `permissions.additionalDirectories` by itself, and allow rules
//! from every layer apply (ADR 0023: refuse, never approximate). [`widening`] finds what
//! would let such a job edit outside its workspace:
//!
//! - `permissions.additionalDirectories` with any entry;
//! - an allow rule for a file-editing tool ([`EDIT_RULE_TOOLS`]) that names no path (the
//!   bare name, `(*)` or `()`: every path), an absolute path (`//path`, or a Windows path
//!   such as `C:\...` or `\\server`), the home directory (`~`), a path with a `..`
//!   component, or, in user or managed settings, a `/path`, which starts at the
//!   configuration directory there (and at a place the documentation does not give for
//!   managed settings), not at the workspace. Rules relative to the working directory, and
//!   `/path` rules of project and local settings (which start at the working directory), are
//!   fine.
//!
//! Where Bash runs in Claude Code's sandbox (macOS and Linux; a `workspace-write` job gets
//! no shell on native Windows), sandbox settings count too (settings reference, sandbox
//! reference):
//!
//! - `sandbox.excludedCommands` with any entry: those commands run outside the sandbox;
//! - a `sandbox.filesystem.allowWrite` entry outside the workspace: an absolute path (`/`
//!   and `//` both are, in sandbox paths), the home directory (`~`), a `..` component, or,
//!   in user or managed settings, a relative path, which starts at the configuration
//!   directory there (and at a place the documentation does not give for managed
//!   settings); relative paths of project and local settings start at the project and are
//!   fine;
//! - `sandbox.filesystem.disabled` set to `true` in user or managed settings (the only
//!   layers that can set it): filesystem isolation is off.
//!
//! A settings file that exists but cannot be read as JSON counts too: what it would allow
//! cannot be told.

use std::fmt;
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
        // An editor's byte order mark is no part of the JSON, and an empty file sets nothing.
        Ok(text) => match text.trim_start_matches('\u{feff}').trim() {
            "" => Read::Settings(Value::Object(serde_json::Map::new())),
            text => match serde_json::from_str(text) {
                Ok(value) => Read::Settings(value),
                Err(e) => Read::Unreadable(format!("not JSON: {e}")),
            },
        },
        Err(e) => Read::Unreadable(e.to_string()),
    }
}

/// The `OTLP` exporter variable suffixes Claude Code ignores in project and local settings.
const REPOSITORY_IGNORED_OTLP_SUFFIXES: [&str; 6] = [
    "_ENDPOINT",
    "_HEADERS",
    "_PROTOCOL",
    "_CERTIFICATE",
    "_CLIENT_KEY",
    "_INSECURE",
];

/// Telemetry variables Claude Code ignores in project and local settings (settings
/// reference, "Variables Claude Code ignores in `env`", checked 2026-12-23): those that
/// turn telemetry on, choose where it goes or what content it captures. Only values that
/// turn something off still apply from there, and a job's own settings override those.
/// Compared without regard to case.
pub(crate) fn ignored_in_repository(key: &str) -> bool {
    let upper = key.to_ascii_uppercase();
    matches!(
        upper.as_str(),
        "CLAUDE_CODE_ENABLE_TELEMETRY"
            | "CLAUDE_CODE_ENHANCED_TELEMETRY_BETA"
            | "ENABLE_ENHANCED_TELEMETRY_BETA"
            | "OTEL_LOGS_EXPORTER"
            | "OTEL_METRICS_EXPORTER"
            | "OTEL_TRACES_EXPORTER"
            | "OTEL_LOG_USER_PROMPTS"
            | "OTEL_LOG_ASSISTANT_RESPONSES"
            | "OTEL_LOG_TOOL_CONTENT"
            | "OTEL_LOG_TOOL_DETAILS"
            | "OTEL_LOG_RAW_API_BODIES"
            | "OTEL_EXPORTER_PROMETHEUS_HOST"
            | "OTEL_EXPORTER_PROMETHEUS_PORT"
            | "OTEL_RESOURCE_INCLUDE_HOST"
    ) || (upper.starts_with("OTEL_EXPORTER_OTLP_")
        && REPOSITORY_IGNORED_OTLP_SUFFIXES
            .iter()
            .any(|suffix| upper.ends_with(suffix)))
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

/// The tools whose allow rules govern file edits (permissions page): `Edit` rules apply to
/// every built-in tool that edits files, a bare `Write`, `NotebookEdit` or legacy
/// `MultiEdit` allows that tool everywhere.
pub(crate) const EDIT_RULE_TOOLS: [&str; 4] = ["Edit", "Write", "NotebookEdit", "MultiEdit"];

/// A setting that would let a `workspace-write` Claude Code job edit outside its workspace
/// ([`crate::ClaudeCodeRuntime::widening_settings`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WideningSetting {
    /// The settings file.
    pub file: PathBuf,
    /// The key, for example `permissions.allow`.
    pub key: String,
    /// What the key holds that widens the job.
    pub problem: String,
}

impl fmt::Display for WideningSetting {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{}: `{}` {}",
            self.file.display(),
            self.key,
            self.problem
        )
    }
}

/// The settings among `files` that would widen a `workspace-write` job, in file order;
/// `sandboxed`: the job runs Bash in Claude Code's sandbox (macOS and Linux), so sandbox
/// settings count too.
pub(crate) fn widening_settings(files: &[SettingsFile], sandboxed: bool) -> Vec<WideningSetting> {
    let mut found = Vec::new();
    for file in files {
        let problems = match read(&file.path) {
            Read::Missing => continue,
            Read::Settings(value) => widening(&value, file.layer, sandboxed),
            Read::Unreadable(e) => vec![(
                "(file)".to_owned(),
                format!(
                    "cannot be read ({e}), so colonyctl cannot tell whether it widens the job; \
                     fix the file"
                ),
            )],
        };
        found.extend(problems.into_iter().map(|(key, problem)| WideningSetting {
            file: file.path.clone(),
            key,
            problem,
        }));
    }
    found
}

/// What a settings file of `layer` holds that would widen a `workspace-write` job: the key
/// and the problem. Sandbox settings count only when the job is `sandboxed`.
pub(crate) fn widening(settings: &Value, layer: Layer, sandboxed: bool) -> Vec<(String, String)> {
    let mut found = Vec::new();
    let permissions = settings.get("permissions");
    let directories = permissions.and_then(|p| p.get("additionalDirectories"));
    let lists_directories = match directories {
        None | Some(Value::Null) => false,
        Some(Value::Array(entries)) => !entries.is_empty(),
        Some(Value::String(entry)) => !entry.is_empty(),
        Some(_) => true,
    };
    if lists_directories {
        found.push((
            "permissions.additionalDirectories".to_owned(),
            "adds working directories besides the workspace, where `acceptEdits` approves \
             edits by itself"
                .to_owned(),
        ));
    }
    let rules = permissions
        .and_then(|p| p.get("allow"))
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str);
    for rule in rules {
        if let Some(reason) = rule_widens(rule, layer) {
            found.push((
                "permissions.allow".to_owned(),
                format!("has `{rule}`, which {reason}"),
            ));
        }
    }
    if sandboxed {
        found.extend(sandbox_widening(settings.get("sandbox"), layer));
    }
    found
}

/// What the `sandbox` object of a settings file of `layer` holds that would let a
/// `workspace-write` job's Bash commands write outside the workspace ([`widening`]).
fn sandbox_widening(sandbox: Option<&Value>, layer: Layer) -> Vec<(String, String)> {
    let mut found = Vec::new();
    let Some(sandbox) = sandbox else {
        return found;
    };
    let excluded = match sandbox.get("excludedCommands") {
        None | Some(Value::Null) => false,
        Some(Value::Array(entries)) => !entries.is_empty(),
        Some(Value::String(entry)) => !entry.is_empty(),
        Some(_) => true,
    };
    if excluded {
        found.push((
            "sandbox.excludedCommands".to_owned(),
            "lists commands that run outside Claude Code's sandbox, where they can write outside \
             the workspace"
                .to_owned(),
        ));
    }
    let filesystem = sandbox.get("filesystem");
    let paths = filesystem
        .and_then(|f| f.get("allowWrite"))
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str);
    for path in paths {
        if let Some(reason) = sandbox_path_widens(path, layer) {
            found.push((
                "sandbox.filesystem.allowWrite".to_owned(),
                format!("has `{path}`, which {reason}"),
            ));
        }
    }
    let disabled = filesystem
        .and_then(|f| f.get("disabled"))
        .and_then(Value::as_bool)
        == Some(true);
    if disabled && matches!(layer, Layer::User | Layer::Managed) {
        found.push((
            "sandbox.filesystem.disabled".to_owned(),
            "turns off the sandbox's filesystem isolation, so sandboxed commands can write \
             anywhere"
                .to_owned(),
        ));
    }
    found
}

/// Whether a path is absolute in Windows form: a drive (`C:`) or a path from the root of
/// the current drive or a share (`\`).
fn windows_absolute(path: &str) -> bool {
    let bytes = path.as_bytes();
    path.starts_with('\\')
        || (bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':')
}

/// Whether a path has a `..` component.
fn has_parent_component(path: &str) -> bool {
    path.split(['/', '\\']).any(|component| component == "..")
}

/// Why a `sandbox.filesystem.allowWrite` entry of `layer` lies outside the workspace, if it
/// does (settings reference, "Sandbox path prefixes": `/` and `//` are absolute, `~/` is the
/// home directory, other paths start at the project root in project settings and at
/// `~/.claude` in user settings).
pub(crate) fn sandbox_path_widens(path: &str, layer: Layer) -> Option<&'static str> {
    let path = path.trim();
    if path.is_empty() {
        return None;
    }
    if path.starts_with('/') || windows_absolute(path) {
        return Some("is an absolute path");
    }
    if path.starts_with('~') {
        return Some("is in the home directory");
    }
    if has_parent_component(path) {
        return Some("can leave the workspace with `..`");
    }
    match layer {
        Layer::User => Some(
            "is relative to Claude Code's configuration directory, where a relative sandbox path \
             of user settings starts",
        ),
        Layer::Managed => Some(
            "is a relative sandbox path of managed settings, which the documentation does not \
             anchor in the workspace",
        ),
        Layer::Project | Layer::Local => None,
    }
}

/// Why an allow rule would let a file-editing tool work outside the workspace, if it
/// would ([`widening`]).
pub(crate) fn rule_widens(rule: &str, layer: Layer) -> Option<&'static str> {
    let rule = rule.trim();
    let (tool, specifier) = match rule.split_once('(') {
        Some((tool, rest)) => (tool.trim(), Some(rest.strip_suffix(')').unwrap_or(rest))),
        None => (rule, None),
    };
    if !EDIT_RULE_TOOLS.contains(&tool) {
        return None;
    }
    let path = match specifier.map(str::trim) {
        None | Some("" | "*") => {
            return Some("allows the tool on every path, outside the workspace too");
        }
        Some(path) => path,
    };
    if path.starts_with("//") || windows_absolute(path) {
        return Some("allows edits at an absolute path");
    }
    if path.starts_with('~') {
        return Some("allows edits in the home directory");
    }
    if has_parent_component(path) {
        return Some("can leave the workspace with `..`");
    }
    if path.starts_with('/') {
        return match layer {
            Layer::User => Some(
                "allows edits under Claude Code's configuration directory, where a `/` rule \
                 of user settings starts",
            ),
            Layer::Managed => Some(
                "allows edits at a `/` path of managed settings, which the documentation does \
                 not anchor in the workspace",
            ),
            Layer::Project | Layer::Local => None,
        };
    }
    None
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
    fn rules_that_widen_workspace_write() {
        for layer in [Layer::Managed, Layer::User, Layer::Project, Layer::Local] {
            for rule in [
                "Edit",
                "Write",
                "NotebookEdit",
                "MultiEdit",
                "Edit(*)",
                "Edit()",
                "Edit(//etc/**)",
                "Write(//c/Users/**)",
                "Edit(C:\\work\\**)",
                "Edit(c:/work/**)",
                "Edit(\\\\server\\share\\**)",
                "Edit(~/notes/**)",
                "Edit(~)",
                "Edit(../other/**)",
                "Edit(src/../../x)",
                "Edit(/docs/../../x)",
                " Edit ( //tmp/x ) ",
            ] {
                assert!(rule_widens(rule, layer).is_some(), "{rule} in {layer:?}");
            }
            for rule in [
                "Edit(src/**)",
                "Edit(./docs/*.md)",
                "Edit(**)",
                "Read(//etc/**)",
                "Read",
                "Bash(npm test)",
                "WebFetch(domain:example.test)",
                "mcp__mobile__*",
            ] {
                assert_eq!(rule_widens(rule, layer), None, "{rule} in {layer:?}");
            }
        }
        // A `/path` starts at the working directory in project and local settings only.
        assert!(rule_widens("Edit(/src/**)", Layer::User).is_some());
        assert!(rule_widens("Edit(/src/**)", Layer::Managed).is_some());
        assert_eq!(rule_widens("Edit(/src/**)", Layer::Project), None);
        assert_eq!(rule_widens("Edit(/src/**)", Layer::Local), None);
    }

    #[test]
    fn additional_directories_and_allow_rules_are_found() {
        let settings = json!({
            "permissions": {
                "additionalDirectories": ["../shared"],
                "allow": ["Edit(src/**)", "Edit(//etc/hosts)", "Bash(npm test)", 7],
                "deny": ["Edit"]
            }
        });
        let found = widening(&settings, Layer::Project, true);
        assert_eq!(found.len(), 2, "{found:?}");
        assert_eq!(found[0].0, "permissions.additionalDirectories");
        assert_eq!(found[1].0, "permissions.allow");
        assert!(found[1].1.contains("`Edit(//etc/hosts)`"), "{found:?}");
        assert!(
            widening(
                &json!({"permissions": {"additionalDirectories": []}}),
                Layer::User,
                true
            )
            .is_empty()
        );
        assert!(
            widening(
                &json!({"permissions": {"deny": ["Edit"]}}),
                Layer::User,
                true
            )
            .is_empty()
        );
        assert!(widening(&json!({}), Layer::Managed, true).is_empty());
    }

    /// Where Bash runs in the sandbox, sandbox settings that let commands write outside the
    /// workspace count; elsewhere (native Windows, no shell) they do not.
    #[test]
    fn sandbox_settings_that_widen_workspace_write() {
        let settings = json!({ "sandbox": {
            "excludedCommands": ["docker"],
            "filesystem": {
                "allowWrite": ["./build", "out", "/tmp/build", "//srv/x", "~/.kube", "../shared",
                               "C:\\cache", "", "src/../.."],
                "disabled": true
            }
        }});
        let keys = |layer| -> Vec<String> {
            widening(&settings, layer, true)
                .into_iter()
                .map(|(key, problem)| format!("{key}: {problem}"))
                .collect()
        };
        let project = keys(Layer::Project);
        assert_eq!(project.len(), 7, "{project:#?}");
        assert!(project[0].starts_with("sandbox.excludedCommands: lists commands"));
        for (found, path) in project[1..].iter().zip([
            "/tmp/build",
            "//srv/x",
            "~/.kube",
            "../shared",
            "C:\\cache",
            "src/../..",
        ]) {
            assert!(
                found.starts_with(&format!("sandbox.filesystem.allowWrite: has `{path}`")),
                "{found}"
            );
        }
        // `disabled` counts only where it can be set; relative paths of user and managed
        // settings start outside the workspace.
        for layer in [Layer::User, Layer::Managed] {
            let found = keys(layer);
            assert_eq!(found.len(), 10, "{layer:?}: {found:#?}");
            assert!(
                found
                    .iter()
                    .any(|f| f.starts_with("sandbox.filesystem.disabled"))
            );
            assert!(found.iter().any(|f| f.contains("`./build`")));
            assert!(found.iter().any(|f| f.contains("`out`")));
        }
        assert!(widening(&settings, Layer::Local, false).is_empty());
        assert!(
            widening(
                &json!({"sandbox": {"excludedCommands": [], "filesystem": {"allowWrite": ["dist"], "disabled": false}}}),
                Layer::Project,
                true
            )
            .is_empty()
        );
        assert_eq!(sandbox_path_widens("./build", Layer::Local), None);
        assert!(sandbox_path_widens("/build", Layer::Local).is_some());
    }

    #[test]
    fn widening_settings_name_the_file_and_the_key() {
        let temp = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let user = temp.path().join("settings.json");
        let broken = temp.path().join("broken.json");
        std::fs::write(&user, r#"{"permissions":{"allow":["Write"]}}"#)
            .unwrap_or_else(|e| panic!("{e}"));
        std::fs::write(&broken, "{").unwrap_or_else(|e| panic!("{e}"));
        let files = [
            SettingsFile {
                layer: Layer::User,
                path: user.clone(),
            },
            SettingsFile {
                layer: Layer::Project,
                path: broken.clone(),
            },
            SettingsFile {
                layer: Layer::Local,
                path: temp.path().join("missing.json"),
            },
        ];
        let found = widening_settings(&files, true);
        assert_eq!(found.len(), 2, "{found:?}");
        assert_eq!(found[0].file, user);
        assert_eq!(found[0].key, "permissions.allow");
        let text = found[0].to_string();
        assert!(
            text.starts_with(&user.display().to_string())
                && text.contains("`permissions.allow` has `Write`"),
            "{text}"
        );
        assert_eq!(found[1].file, broken);
        assert!(found[1].problem.contains("cannot be read"), "{found:?}");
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
        let odd = temp.path().join("odd.json");
        for (text, expected) in [
            ("", serde_json::json!({})),
            (
                "\u{feff}{\"model\":\"m\"}\r\n",
                serde_json::json!({"model": "m"}),
            ),
        ] {
            std::fs::write(&odd, text).unwrap_or_else(|e| panic!("{e}"));
            assert_eq!(read(&odd), Read::Settings(expected));
        }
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

    #[test]
    fn telemetry_variables_a_repository_cannot_set() {
        for key in [
            "CLAUDE_CODE_ENABLE_TELEMETRY",
            "OTEL_LOGS_EXPORTER",
            "OTEL_LOG_USER_PROMPTS",
            "OTEL_EXPORTER_OTLP_ENDPOINT",
            "otel_exporter_otlp_logs_endpoint",
            "OTEL_EXPORTER_OTLP_METRICS_HEADERS",
            "OTEL_EXPORTER_OTLP_TRACES_PROTOCOL",
            "OTEL_RESOURCE_INCLUDE_HOST",
        ] {
            assert!(ignored_in_repository(key), "{key}");
        }
        for key in [
            "OTEL_METRICS_INCLUDE_ACCOUNT_UUID",
            "OTEL_RESOURCE_ATTRIBUTES",
            "OTEL_LOGS_EXPORT_INTERVAL",
            "OTEL_EXPORTER_OTLP_TIMEOUT",
        ] {
            assert!(!ignored_in_repository(key), "{key}");
        }
    }
}
