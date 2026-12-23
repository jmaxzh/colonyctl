//! Finding the Codex the user actually runs (architecture §8).
//!
//! Codex is often not on `PATH`: on Windows the Codex app installs it inside its app
//! package (`<package>\app\resources\codex.exe`, found through `Get-AppxPackage`); on
//! macOS the desktop apps bundle it, and a stale copy may sit in `~/.local/bin`. Several
//! installations share `~/.codex`, and an older version fails when a newer one wrote it,
//! so the newest is used and the others are reported.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use tokio::process::Command;

/// How long `codex --version` may take.
const VERSION_TIMEOUT: Duration = Duration::from_secs(15);

/// The Codex minor versions colonyctl was validated with: 0.179 in spike S1, 0.180 (as
/// 0.180.0-alpha.5) in the quickstart with a real Codex on Windows and macOS. A version is
/// added when a check with a real Codex passes. Other versions work with a warning.
pub(crate) const TESTED_VERSIONS: &[(u64, u64)] = &[(0, 179), (0, 180)];

/// A Codex installation and the version it reported.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Installation {
    /// The executable.
    pub path: PathBuf,
    /// What `--version` reported, without the program name (for example `0.179.0`).
    pub version: String,
}

/// The result of looking for Codex.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Discovery {
    /// The installation to use: the configured one, or the newest found.
    pub chosen: Option<Installation>,
    /// Problems: duplicates, an untested version, a configured executable that does not
    /// run.
    pub warnings: Vec<String>,
}

/// Finds Codex. With `configured` (an executable override), only that one is asked for
/// its version.
pub(crate) async fn discover(configured: Option<&Path>) -> Discovery {
    if let Some(path) = configured {
        return match version_of(path).await {
            Ok(version) => Discovery {
                warnings: version_warning(&version).into_iter().collect(),
                chosen: Some(Installation {
                    path: path.to_path_buf(),
                    version,
                }),
            },
            Err(e) => Discovery {
                chosen: None,
                warnings: vec![format!(
                    "the configured Codex executable {} cannot be run: {e}",
                    path.display()
                )],
            },
        };
    }
    let mut found = Vec::new();
    for path in candidates().await {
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
    let mut warnings: Vec<String> = version_warning(&chosen.version).into_iter().collect();
    if found.len() > 1 {
        let list: Vec<String> = found
            .iter()
            .map(|i| format!("{} ({})", i.path.display(), i.version))
            .collect();
        warnings.push(format!(
            "found {} Codex installations that share one configuration directory, where older \
             versions fail: {}; colonyctl uses {}",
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

/// A warning for a version colonyctl was not validated with.
pub(crate) fn version_warning(version: &str) -> Option<String> {
    match parse_version(version) {
        Some((major, minor, _)) if TESTED_VERSIONS.contains(&(major, minor)) => None,
        _ => Some(format!(
            "Codex {version} has not been tested with colonyctl (tested: {}); jobs run, but \
             its protocol may differ",
            tested_versions()
        )),
    }
}

/// The tested minor versions as text, for example `0.179, 0.180`.
fn tested_versions() -> String {
    TESTED_VERSIONS
        .iter()
        .map(|(major, minor)| format!("{major}.{minor}"))
        .collect::<Vec<_>>()
        .join(", ")
}

/// `major.minor.patch` of a version such as `0.179.0` or `0.180.0-alpha.2`.
pub(crate) fn parse_version(version: &str) -> Option<(u64, u64, u64)> {
    let core = version.split(['-', '+']).next()?;
    let mut parts = core.split('.').map(|p| p.parse::<u64>().ok());
    Some((
        parts.next()??,
        parts.next()??,
        parts.next().flatten().unwrap_or(0),
    ))
}

/// Runs `<path> --version` and returns the version (the last word of its first line).
pub(crate) async fn version_of(path: &Path) -> Result<String, String> {
    let mut command = Command::new(path);
    command
        .arg("--version")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    hide_window(&mut command);
    let output = tokio::time::timeout(VERSION_TIMEOUT, command.output())
        .await
        .map_err(|_| "`--version` did not answer in time".to_owned())?
        .map_err(|e| e.to_string())?;
    if !output.status.success() {
        return Err(format!("`--version` failed with {}", output.status));
    }
    let text = String::from_utf8_lossy(&output.stdout);
    text.lines()
        .next()
        .and_then(|line| line.split_whitespace().last())
        .map(str::to_owned)
        .ok_or_else(|| "`--version` printed nothing".to_owned())
}

#[cfg(windows)]
fn hide_window(command: &mut Command) {
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    command.creation_flags(CREATE_NO_WINDOW);
}

#[cfg(not(windows))]
fn hide_window(_command: &mut Command) {}

/// Where Codex may be installed, most specific first, existing files only, without
/// duplicates.
async fn candidates() -> Vec<PathBuf> {
    let mut list = platform_candidates().await;
    list.extend(path_candidates());
    let mut seen = Vec::new();
    let mut unique = Vec::new();
    for path in list.into_iter().filter(|p| p.is_file()) {
        let key = std::fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
        if !seen.contains(&key) {
            seen.push(key);
            unique.push(path);
        }
    }
    unique
}

/// The executable name on `PATH`.
const EXECUTABLE: &str = if cfg!(windows) { "codex.exe" } else { "codex" };

fn path_candidates() -> Vec<PathBuf> {
    std::env::var_os("PATH")
        .map(|path| {
            std::env::split_paths(&path)
                .filter(|dir| dir.is_absolute())
                .map(|dir| dir.join(EXECUTABLE))
                .collect()
        })
        .unwrap_or_default()
}

fn home() -> Option<PathBuf> {
    std::env::home_dir().filter(|home| home.is_absolute())
}

#[cfg(windows)]
async fn platform_candidates() -> Vec<PathBuf> {
    let mut list = Vec::new();
    for location in app_package_locations().await {
        let resources = location.join("app").join("resources").join(EXECUTABLE);
        if resources.is_file() {
            list.push(resources);
        } else {
            list.extend(find_file(&location, EXECUTABLE, 4));
        }
    }
    // The npm package vendors the native binary next to its `codex.cmd` shim.
    if let Some(app_data) = std::env::var_os("APPDATA").map(PathBuf::from) {
        let vendor = app_data
            .join("npm")
            .join("node_modules")
            .join("@openai")
            .join("codex")
            .join("vendor");
        for target in ["x86_64-pc-windows-msvc", "aarch64-pc-windows-msvc"] {
            list.push(vendor.join(target).join("codex").join(EXECUTABLE));
        }
    }
    list
}

/// Install locations of the Codex app package (`OpenAI.Codex`), from `Get-AppxPackage`.
/// The `WindowsApps` directory cannot be listed by users, but files inside a package can
/// be run once its location is known.
#[cfg(windows)]
async fn app_package_locations() -> Vec<PathBuf> {
    let Some(root) = std::env::var_os("SystemRoot").map(PathBuf::from) else {
        return Vec::new();
    };
    let powershell = root
        .join("System32")
        .join("WindowsPowerShell")
        .join("v1.0")
        .join("powershell.exe");
    let mut command = Command::new(powershell);
    command
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            "Get-AppxPackage -Name OpenAI.Codex | ForEach-Object { $_.InstallLocation }",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    hide_window(&mut command);
    match tokio::time::timeout(Duration::from_secs(30), command.output()).await {
        Ok(Ok(output)) => String::from_utf8_lossy(&output.stdout)
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
            .collect(),
        _ => Vec::new(),
    }
}

#[cfg(windows)]
fn find_file(dir: &Path, name: &str, depth: usize) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut found = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            if depth > 0 {
                found.extend(find_file(&path, name, depth - 1));
            }
        } else if entry.file_name().eq_ignore_ascii_case(name) {
            found.push(path);
        }
    }
    found
}

#[cfg(target_os = "macos")]
async fn platform_candidates() -> Vec<PathBuf> {
    const BUNDLED: [&str; 3] = [
        "ChatGPT.app/Contents/Resources/codex-cli/CodexCLI.app/Contents/MacOS/codex",
        "Codex.app/Contents/Resources/codex",
        "Codex.app/Contents/MacOS/codex",
    ];
    let mut roots = vec![PathBuf::from("/Applications")];
    let home = home();
    if let Some(home) = &home {
        roots.push(home.join("Applications"));
    }
    let mut list: Vec<PathBuf> = roots
        .iter()
        .flat_map(|root| BUNDLED.iter().map(move |path| root.join(path)))
        .collect();
    if let Some(home) = home {
        list.push(home.join(".local").join("bin").join(EXECUTABLE));
    }
    list.push(PathBuf::from("/opt/homebrew/bin/codex"));
    list.push(PathBuf::from("/usr/local/bin/codex"));
    list
}

#[cfg(all(unix, not(target_os = "macos")))]
async fn platform_candidates() -> Vec<PathBuf> {
    home()
        .map(|home| vec![home.join(".local").join("bin").join(EXECUTABLE)])
        .unwrap_or_default()
}

#[cfg(not(any(unix, windows)))]
async fn platform_candidates() -> Vec<PathBuf> {
    Vec::new()
}

/// Codex's configuration directory when nothing configures it: `CODEX_HOME`, or
/// `~/.codex`.
pub(crate) fn default_codex_home() -> Option<PathBuf> {
    std::env::var_os(super::CODEX_HOME_ENV_VAR)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .or_else(|| home().map(|home| home.join(".codex")))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(path: &str, version: &str) -> Installation {
        Installation {
            path: PathBuf::from(path),
            version: version.to_owned(),
        }
    }

    #[test]
    fn the_newest_wins_and_duplicates_are_reported() {
        let discovery = choose(vec![
            at("/stale/codex", "0.144.5"),
            at("/app/codex", "0.179.0"),
            at("/other/codex", "0.179.0"),
            at("/broken/codex", "unknown"),
        ]);
        assert_eq!(
            discovery.chosen.map(|c| c.path),
            Some(PathBuf::from("/app/codex"))
        );
        assert_eq!(discovery.warnings.len(), 1);
        assert!(discovery.warnings[0].contains("found 4 Codex installations"));
        assert!(discovery.warnings[0].contains("0.144.5"));

        let single = choose(vec![at("/app/codex", "0.179.2")]);
        assert!(single.warnings.is_empty());
        let untested = choose(vec![at("/app/codex", "0.181.0-alpha.1")]);
        assert!(untested.warnings[0].contains("not been tested"));
        assert_eq!(choose(Vec::new()), Discovery::default());
    }

    #[test]
    fn only_versions_outside_the_tested_list_warn() {
        for tested in ["0.179.0", "0.179.3", "0.180.0", "0.180.0-alpha.5"] {
            assert_eq!(version_warning(tested), None, "{tested}");
        }
        for untested in ["0.178.9", "0.181.0-alpha.1", "1.180.0", "unknown"] {
            let warning = version_warning(untested).expect(untested);
            assert!(warning.contains(&format!("Codex {untested} has not been tested")));
            assert!(warning.contains("(tested: 0.179, 0.180)"), "{warning}");
            assert!(warning.contains("jobs run"), "{warning}");
        }
    }

    #[test]
    fn versions_are_compared_numerically() {
        assert_eq!(parse_version("0.179.0"), Some((0, 179, 0)));
        assert_eq!(parse_version("0.180.0-alpha.2"), Some((0, 180, 0)));
        assert_eq!(parse_version("1.2"), Some((1, 2, 0)));
        assert_eq!(parse_version("codex"), None);
        assert!(parse_version("0.99.0") < parse_version("0.179.0"));
    }

    #[tokio::test]
    async fn a_configured_executable_that_does_not_run_is_reported() {
        let missing = std::env::temp_dir().join("colonyctl-no-such-codex.exe");
        let discovery = discover(Some(&missing)).await;
        assert!(discovery.chosen.is_none());
        assert!(discovery.warnings[0].contains("cannot be run"));
    }
}
