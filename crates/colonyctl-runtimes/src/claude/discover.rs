//! Finding the `claude` the user runs, and asking it for its version and its login
//! (architecture §8).
//!
//! Places looked at, most specific first: `claude` on `PATH` (on Windows `claude.exe`
//! before npm's `claude.cmd` in each directory), the native installer's
//! `~/.local/bin/claude[.exe]`, npm's global directory. The newest version wins and the
//! others are reported. The copy bundled inside Claude's desktop app is never picked by
//! itself: it changes with the app and is not the `claude` the user installed (ADR 0007);
//! `[runtimes.claude-code] executable` can name it.
//!
//! `claude auth status` prints JSON and exits with 0 when logged in and 1 when not; its
//! `authMethod` is one of `none`, `claude.ai`, `oauth_token`, `api_key`, `api_key_helper`
//! or `third_party` (CLI reference, checked 2026-12-23). In `-p` mode an API key in the
//! environment is always used when present (authentication page), so such a key also makes
//! the billing `api`.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use tokio::process::Command;

use crate::info::{BillingMode, LoginState};

/// How long `claude --version` may take.
const VERSION_TIMEOUT: Duration = Duration::from_secs(15);
/// How long `claude auth status` may take.
const AUTH_TIMEOUT: Duration = Duration::from_secs(30);

/// The environment variable that names Claude Code's configuration directory (default
/// `~/.claude`).
pub const CLAUDE_CONFIG_DIR_ENV_VAR: &str = "CLAUDE_CONFIG_DIR";

/// Environment variables that make `claude -p` bill an API key instead of the
/// subscription whenever they are set (authentication page).
pub(crate) const API_KEY_ENV_VARS: [&str; 2] = ["ANTHROPIC_API_KEY", "ANTHROPIC_AUTH_TOKEN"];

/// A Claude Code installation and the version it reported.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Installation {
    /// The executable.
    pub path: PathBuf,
    /// The version, for example `2.1.357`.
    pub version: String,
}

/// The result of looking for Claude Code.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Discovery {
    /// The installation to use: the configured one, or the newest found.
    pub chosen: Option<Installation>,
    /// Problems: duplicates, an old version, a configured executable that does not run.
    pub warnings: Vec<String>,
}

/// Finds Claude Code. With `configured` (`[runtimes.claude-code] executable`), only that
/// one is asked for its version.
pub(crate) async fn discover(configured: Option<&Path>) -> Discovery {
    if let Some(path) = configured {
        return match version_of(path).await {
            Ok(version) => Discovery {
                warnings: version_warning(&version)
                    .into_iter()
                    .chain(batch_file_warning(path))
                    .collect(),
                chosen: Some(Installation {
                    path: path.to_path_buf(),
                    version,
                }),
            },
            Err(e) => Discovery {
                chosen: None,
                warnings: vec![format!(
                    "the configured Claude Code executable {} cannot be run: {e}",
                    path.display()
                )],
            },
        };
    }
    let mut found = Vec::new();
    for path in candidates() {
        if let Ok(version) = version_of(&path).await {
            found.push(Installation { path, version });
        }
    }
    choose(found)
}

/// Picks the newest installation and reports the others. Installations are given in the
/// order they were found; among equal versions the first wins.
pub(crate) fn choose(found: Vec<Installation>) -> Discovery {
    let mut chosen: Option<&Installation> = None;
    for installation in &found {
        let newer = match chosen {
            None => true,
            Some(best) => parse_version(&installation.version) > parse_version(&best.version),
        };
        if newer {
            chosen = Some(installation);
        }
    }
    let Some(chosen) = chosen.cloned() else {
        return Discovery::default();
    };
    let mut warnings: Vec<String> = version_warning(&chosen.version)
        .into_iter()
        .chain(batch_file_warning(&chosen.path))
        .collect();
    if found.len() > 1 {
        let list: Vec<String> = found
            .iter()
            .map(|i| format!("{} ({})", i.path.display(), i.version))
            .collect();
        warnings.push(format!(
            "found {} Claude Code installations: {}; colonyctl uses {} (set \
             `[runtimes.claude-code] executable` in node.toml to choose another)",
            found.len(),
            list.join(", "),
            chosen.path.display()
        ));
    }
    Discovery {
        chosen: Some(chosen),
        warnings,
    }
}

/// A warning for a version older than the one whose documentation the runtime follows
/// ([`super::FOLLOWED_CLI_VERSION`]): older versions may lack flags and fields it uses.
/// Newer versions get no warning; unknown messages and fields are kept.
pub(crate) fn version_warning(version: &str) -> Option<String> {
    let followed = parse_version(super::FOLLOWED_CLI_VERSION)?;
    match parse_version(version) {
        Some(found) if found >= followed => None,
        Some(_) => Some(format!(
            "Claude Code {version} is older than {}, whose documentation colonyctl follows; \
             update it (`claude update`) if jobs fail",
            super::FOLLOWED_CLI_VERSION
        )),
        None => Some(format!(
            "Claude Code reported a version colonyctl cannot read: `{version}`"
        )),
    }
}

/// Whether `path` is a batch file (`.cmd` or `.bat`), such as the `claude.cmd` an npm
/// installation puts on Windows' `PATH`: Windows runs it through `cmd.exe`.
pub(crate) fn is_batch_file(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("cmd") || e.eq_ignore_ascii_case("bat"))
}

/// A warning when the Claude Code to run is a batch file ([`is_batch_file`]): `cmd.exe`
/// parses its command line again, and whether the verdict's JSON Schema
/// (`--json-schema`, full of quotes) reaches Claude Code intact cannot be checked without
/// the real CLI. The standard library refuses arguments it cannot pass to a batch file
/// safely; the session explains such a refusal.
pub(crate) fn batch_file_warning(path: &Path) -> Option<String> {
    is_batch_file(path).then(|| {
        format!(
            "Claude Code at {} is a batch file (an npm installation's `claude.cmd`): Windows runs \
             it through cmd.exe, and whether the verdict's JSON Schema (`--json-schema`) reaches \
             Claude Code intact cannot be checked without the real CLI; install the native \
             build (Claude Code's native installer puts `claude.exe` in `~/.local/bin`, which \
             colonyctl prefers) or set `[runtimes.claude-code] executable` to a `claude.exe`",
            path.display()
        )
    })
}

/// `major.minor.patch` of a version such as `2.1.357` or `2.1.357-beta.1`.
pub(crate) fn parse_version(version: &str) -> Option<(u64, u64, u64)> {
    let core = version.split(['-', '+']).next()?;
    let mut parts = core.split('.').map(|p| p.parse::<u64>().ok());
    Some((
        parts.next()??,
        parts.next()??,
        parts.next().flatten().unwrap_or(0),
    ))
}

/// The version in `claude --version`'s first line: its first word that starts with a
/// digit (for example `2.1.357` in `2.1.357 (Claude Code)`).
pub(crate) fn version_in(text: &str) -> Option<String> {
    text.lines()
        .next()?
        .split_whitespace()
        .find(|word| word.starts_with(|c: char| c.is_ascii_digit()))
        .map(str::to_owned)
}

/// Settings for the short-lived `claude` processes `detect` runs: no automatic update and
/// no error reporting, as in jobs, and the configured configuration directory.
fn probe_command(path: &Path, config_dir: Option<&Path>) -> Command {
    let mut command = Command::new(path);
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .env("DISABLE_AUTOUPDATER", "1")
        .env("DISABLE_ERROR_REPORTING", "1")
        .kill_on_drop(true);
    if let Some(dir) = config_dir {
        command.env(CLAUDE_CONFIG_DIR_ENV_VAR, dir);
    }
    hide_window(&mut command);
    command
}

/// Runs `<path> --version` and returns the version.
pub(crate) async fn version_of(path: &Path) -> Result<String, String> {
    let mut command = probe_command(path, None);
    command.arg("--version");
    let output = tokio::time::timeout(VERSION_TIMEOUT, command.output())
        .await
        .map_err(|_| "`--version` did not answer in time".to_owned())?
        .map_err(|e| e.to_string())?;
    if !output.status.success() {
        return Err(format!("`--version` failed with {}", output.status));
    }
    version_in(&String::from_utf8_lossy(&output.stdout))
        .ok_or_else(|| "`--version` printed no version".to_owned())
}

/// What `claude auth status` reported.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AuthStatus {
    /// Logged in, not logged in, or unknown.
    pub login: LoginState,
    /// `authMethod`, if reported.
    pub method: Option<String>,
}

/// Runs `<path> auth status` with `config_dir` as `CLAUDE_CONFIG_DIR` (when set). Nothing
/// of its output but `authMethod` is looked at.
pub(crate) async fn auth_status(
    path: &Path,
    config_dir: Option<&Path>,
) -> Result<AuthStatus, String> {
    let mut command = probe_command(path, config_dir);
    command.args(["auth", "status"]);
    let output = tokio::time::timeout(AUTH_TIMEOUT, command.output())
        .await
        .map_err(|_| "`auth status` did not answer in time".to_owned())?
        .map_err(|e| e.to_string())?;
    parse_auth_status(
        output.status.code(),
        &String::from_utf8_lossy(&output.stdout),
    )
}

/// Reads `auth status`: exit code 0 is logged in, 1 is not (CLI reference); an
/// `authMethod` of `none` is not logged in either.
pub(crate) fn parse_auth_status(code: Option<i32>, stdout: &str) -> Result<AuthStatus, String> {
    let method = serde_json::from_str::<serde_json::Value>(stdout.trim())
        .ok()
        .and_then(|value| value["authMethod"].as_str().map(str::to_owned));
    let login = match (code, method.as_deref()) {
        (_, Some("none")) | (Some(1), _) => LoginState::LoggedOut,
        (Some(0), _) => LoginState::LoggedIn,
        (code, _) => {
            return Err(match code {
                Some(code) => format!("`auth status` exited with code {code}"),
                None => "`auth status` was ended by a signal".to_owned(),
            });
        }
    };
    Ok(AuthStatus { login, method })
}

/// How jobs are billed: `claude.ai` and `oauth_token` logins are a subscription,
/// `api_key`, `api_key_helper` and `third_party` are API billing; an API key in the jobs'
/// environment (`api_key_env`) makes it API billing whatever the login says.
pub(crate) fn billing(method: Option<&str>, api_key_env: bool) -> BillingMode {
    if api_key_env {
        return BillingMode::Api;
    }
    match method {
        Some("claude.ai" | "oauth_token") => BillingMode::Subscription,
        Some("api_key" | "api_key_helper" | "third_party") => BillingMode::Api,
        _ => BillingMode::Unknown,
    }
}

/// The [`API_KEY_ENV_VARS`] set (and not empty) in this process's environment, which jobs
/// inherit.
pub(crate) fn api_key_variables() -> Vec<&'static str> {
    API_KEY_ENV_VARS
        .into_iter()
        .filter(|name| std::env::var_os(name).is_some_and(|v| !v.is_empty()))
        .collect()
}

#[cfg(windows)]
fn hide_window(command: &mut Command) {
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    command.creation_flags(CREATE_NO_WINDOW);
}

#[cfg(not(windows))]
fn hide_window(_command: &mut Command) {}

fn home() -> Option<PathBuf> {
    std::env::home_dir().filter(|home| home.is_absolute())
}

/// Claude Code's configuration directory when nothing configures it: `CLAUDE_CONFIG_DIR`,
/// or `~/.claude`.
pub(crate) fn default_config_dir() -> Option<PathBuf> {
    std::env::var_os(CLAUDE_CONFIG_DIR_ENV_VAR)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .or_else(|| home().map(|home| home.join(".claude")))
}

/// Executable names in a directory, in the order they are preferred.
const NAMES: &[&str] = if cfg!(windows) {
    &["claude.exe", "claude.cmd"]
} else {
    &["claude"]
};

/// Where Claude Code may be installed, in order, existing files only, without duplicates
/// and without the desktop app's own copy.
fn candidates() -> Vec<PathBuf> {
    let path_dirs: Vec<PathBuf> = std::env::var_os("PATH")
        .map(|path| std::env::split_paths(&path).collect())
        .unwrap_or_default();
    let mut list = in_dirs(&path_dirs);
    list.extend(in_dirs(&install_dirs()));
    let mut seen = Vec::new();
    let mut unique = Vec::new();
    for path in list
        .into_iter()
        .filter(|p| p.is_file() && !is_desktop_app_copy(p))
    {
        let key = std::fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
        if !seen.contains(&key) {
            seen.push(key);
            unique.push(path);
        }
    }
    unique
}

/// Every [`NAMES`] entry in each absolute directory of `dirs`, directory by directory.
pub(crate) fn in_dirs(dirs: &[PathBuf]) -> Vec<PathBuf> {
    dirs.iter()
        .filter(|dir| dir.is_absolute())
        .flat_map(|dir| NAMES.iter().map(move |name| dir.join(name)))
        .collect()
}

/// The native installer's directory and npm's global directories.
fn install_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(home) = home() {
        dirs.push(home.join(".local").join("bin"));
    }
    if cfg!(windows) {
        if let Some(app_data) = std::env::var_os("APPDATA").map(PathBuf::from) {
            dirs.push(app_data.join("npm"));
        }
    } else {
        if let Some(prefix) = std::env::var_os("NPM_CONFIG_PREFIX").filter(|p| !p.is_empty()) {
            dirs.push(PathBuf::from(prefix).join("bin"));
        }
        if let Some(home) = home() {
            dirs.push(home.join(".npm-global").join("bin"));
        }
        dirs.push(PathBuf::from("/usr/local/bin"));
        dirs.push(PathBuf::from("/opt/homebrew/bin"));
    }
    dirs
}

/// Whether `path` is the copy of the CLI that Claude's desktop app bundles for itself
/// (inside `Claude.app`, the Windows app's `AnthropicClaude` directory, or its
/// `claude-code` directory under the app's data).
pub(crate) fn is_desktop_app_copy(path: &Path) -> bool {
    let components: Vec<String> = path
        .components()
        .map(|c| c.as_os_str().to_string_lossy().to_ascii_lowercase())
        .collect();
    components
        .iter()
        .any(|c| c == "claude.app" || c == "anthropicclaude")
        || components
            .windows(2)
            .any(|pair| pair[0] == "claude" && pair[1] == "claude-code")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn batch_files_are_warned_about() {
        for path in [r"C:\npm\claude.cmd", "/npm/claude.CMD", "claude.bat"] {
            assert!(is_batch_file(Path::new(path)), "{path}");
            let warning = batch_file_warning(Path::new(path)).unwrap_or_default();
            assert!(
                warning.contains("cmd.exe") && warning.contains("claude.exe"),
                "{warning}"
            );
        }
        for path in [
            r"C:\Users\me\.local\bin\claude.exe",
            "/usr/local/bin/claude",
            "claude",
        ] {
            assert!(!is_batch_file(Path::new(path)), "{path}");
            assert_eq!(batch_file_warning(Path::new(path)), None);
        }
        // The chosen installation's warnings say so.
        let found = choose(vec![Installation {
            path: PathBuf::from(r"C:\npm\claude.cmd"),
            version: super::super::FOLLOWED_CLI_VERSION.to_owned(),
        }]);
        assert_eq!(found.warnings.len(), 1, "{:?}", found.warnings);
        assert!(found.warnings[0].contains("batch file"));
    }

    fn at(path: &str, version: &str) -> Installation {
        Installation {
            path: PathBuf::from(path),
            version: version.to_owned(),
        }
    }

    #[test]
    fn the_newest_wins_and_duplicates_are_reported() {
        let discovery = choose(vec![
            at("/usr/local/bin/claude", "2.1.300"),
            at("/home/me/.local/bin/claude", "2.1.400"),
            at("/other/claude", "2.1.400"),
            at("/broken/claude", "unknown"),
        ]);
        assert_eq!(
            discovery.chosen.map(|c| c.path),
            Some(PathBuf::from("/home/me/.local/bin/claude"))
        );
        assert_eq!(discovery.warnings.len(), 1);
        assert!(discovery.warnings[0].contains("found 4 Claude Code installations"));
        assert!(discovery.warnings[0].contains("2.1.300"));
        assert!(choose(vec![at("/x/claude", "2.1.400")]).warnings.is_empty());
        assert_eq!(choose(Vec::new()), Discovery::default());
    }

    #[test]
    fn only_versions_older_than_the_followed_one_warn() {
        for fine in [
            super::super::FOLLOWED_CLI_VERSION,
            "2.1.400",
            "2.2.0",
            "3.0.0-beta.1",
        ] {
            assert_eq!(version_warning(fine), None, "{fine}");
        }
        let old = version_warning("2.1.100").unwrap_or_default();
        assert!(old.contains("older than"), "{old}");
        assert!(
            version_warning("x")
                .unwrap_or_default()
                .contains("cannot read")
        );
    }

    #[test]
    fn versions_are_read_from_the_first_line() {
        assert_eq!(
            version_in("2.1.357 (Claude Code)\n").as_deref(),
            Some("2.1.357")
        );
        assert_eq!(version_in("claude 2.0.1").as_deref(), Some("2.0.1"));
        assert_eq!(version_in("Claude Code"), None);
        assert_eq!(parse_version("2.1.357"), Some((2, 1, 357)));
        assert!(parse_version("2.1.99") < parse_version("2.1.357"));
    }

    #[test]
    fn auth_status_and_billing() {
        let parsed = |code, text: &str| parse_auth_status(code, text).ok();
        let logged_in = parsed(
            Some(0),
            r#"{"authMethod":"claude.ai","configDirectory":"/home/me/.claude"}"#,
        );
        assert_eq!(
            logged_in,
            Some(AuthStatus {
                login: LoginState::LoggedIn,
                method: Some("claude.ai".into())
            })
        );
        assert_eq!(
            parsed(Some(1), r#"{"authMethod":"none"}"#).map(|s| s.login),
            Some(LoginState::LoggedOut)
        );
        assert_eq!(
            parsed(Some(0), r#"{"authMethod":"none"}"#).map(|s| s.login),
            Some(LoginState::LoggedOut)
        );
        // Not JSON: the exit code decides.
        assert_eq!(
            parsed(Some(0), "Logged in").map(|s| s.login),
            Some(LoginState::LoggedIn)
        );
        assert!(parse_auth_status(Some(2), "").is_err());
        assert!(parse_auth_status(None, "").is_err());

        assert_eq!(billing(Some("claude.ai"), false), BillingMode::Subscription);
        assert_eq!(
            billing(Some("oauth_token"), false),
            BillingMode::Subscription
        );
        for method in ["api_key", "api_key_helper", "third_party"] {
            assert_eq!(billing(Some(method), false), BillingMode::Api);
        }
        assert_eq!(billing(Some("claude.ai"), true), BillingMode::Api);
        assert_eq!(billing(None, false), BillingMode::Unknown);
    }

    #[test]
    fn the_desktop_apps_copy_is_left_out() {
        for path in [
            "/Applications/Claude.app/Contents/Resources/claude",
            "C:/Users/me/AppData/Local/AnthropicClaude/app-1.0/claude.exe",
            "/home/me/Library/Application Support/Claude/claude-code/2.1.0/claude",
        ] {
            assert!(is_desktop_app_copy(Path::new(path)), "{path}");
        }
        for path in [
            "/home/me/.local/bin/claude",
            "C:/Users/me/AppData/Roaming/npm/claude.cmd",
        ] {
            assert!(!is_desktop_app_copy(Path::new(path)), "{path}");
        }
        // Only Windows separates path components with backslashes.
        if cfg!(windows) {
            assert!(is_desktop_app_copy(Path::new(
                r"C:\Users\me\AppData\Local\AnthropicClaude\app-1.0\claude.exe"
            )));
            assert!(!is_desktop_app_copy(Path::new(
                r"C:\Users\me\AppData\Roaming\npm\claude.cmd"
            )));
        }
    }

    #[test]
    fn executables_are_looked_for_directory_by_directory() {
        let dirs = [PathBuf::from("relative"), std::env::temp_dir()];
        let found = in_dirs(&dirs);
        assert_eq!(found.len(), NAMES.len());
        assert!(found[0].ends_with(NAMES[0]));
    }

    #[tokio::test]
    async fn a_configured_executable_that_does_not_run_is_reported() {
        let missing = std::env::temp_dir().join("colonyctl-no-such-claude.exe");
        let discovery = discover(Some(&missing)).await;
        assert!(discovery.chosen.is_none());
        assert!(discovery.warnings[0].contains("cannot be run"));
    }
}
