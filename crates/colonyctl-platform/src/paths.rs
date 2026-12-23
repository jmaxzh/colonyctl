//! The data directory.
//!
//! `COLONYCTL_HOME` overrides it. Otherwise it is `colonyctl` inside the user's local data
//! directory:
//!
//! | Platform | Default |
//! |---|---|
//! | Windows | `%LOCALAPPDATA%\colonyctl` |
//! | macOS | `~/Library/Application Support/colonyctl` |
//! | Linux | `$XDG_DATA_HOME/colonyctl`, or `~/.local/share/colonyctl` |
//!
//! Spike S2 showed the outbox must stay on the system disk by default, which all of these
//! are.
//!
//! The module also resolves paths for containment checks ([`resolve`], [`is_within`],
//! [`overlaps`]): a node only lets a job write inside allowed directories, and those
//! checks must look through symbolic links, junctions, `\\?\` prefixes, 8.3 short names
//! and case differences.

use std::ffi::OsStr;
use std::io;
use std::path::{Component, Path, PathBuf};

use crate::PlatformError;

/// The environment variable that overrides the data directory.
pub const HOME_ENV_VAR: &str = "COLONYCTL_HOME";

/// The name of colonyctl's directory inside the user's local data directory.
pub const APP_DIR_NAME: &str = "colonyctl";

/// The data directory: `COLONYCTL_HOME` if set and not empty, otherwise the platform
/// default (see the module documentation). A relative `COLONYCTL_HOME` is resolved against
/// the current directory. The directory is not created.
pub fn data_dir() -> Result<PathBuf, PlatformError> {
    resolve_data_dir(
        std::env::var_os(HOME_ENV_VAR).as_deref(),
        default_data_dir(),
    )
}

/// The platform default data directory, if the user's local data directory is known.
pub fn default_data_dir() -> Option<PathBuf> {
    directories::BaseDirs::new().map(|dirs| dirs.data_local_dir().join(APP_DIR_NAME))
}

/// Chooses the data directory from an override (the value of `COLONYCTL_HOME`) and a
/// default. An empty override counts as unset.
pub fn resolve_data_dir(
    override_value: Option<&OsStr>,
    default: Option<PathBuf>,
) -> Result<PathBuf, PlatformError> {
    match override_value.filter(|value| !value.is_empty()) {
        Some(value) => std::path::absolute(value)
            .map_err(|source| PlatformError::io("resolve", PathBuf::from(value), source)),
        None => default.ok_or(PlatformError::NoDataDir),
    }
}

/// Resolves `path` for a containment check: the longest prefix that exists is
/// canonicalised (symbolic links and junctions followed, Windows paths in their long,
/// `\\?\`-prefixed form), and the components that do not exist yet are appended as they
/// are. Fails for a relative path and for a path with `.` or `..` components: their
/// meaning depends on the platform (Windows resolves `..` before following links, Unix
/// after), so they are refused rather than guessed.
pub fn resolve(path: &Path) -> io::Result<PathBuf> {
    if !path.is_absolute() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "a containment check needs an absolute path",
        ));
    }
    // In `\\?\` paths Windows does not interpret `.` and `..`, and `components()` returns
    // them as normal components; refuse them by name too.
    if path.components().any(|c| {
        matches!(c, Component::ParentDir | Component::CurDir)
            || c.as_os_str() == ".."
            || c.as_os_str() == "."
    }) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "a containment check refuses `.` and `..` components",
        ));
    }
    let mut existing = path.to_path_buf();
    let mut rest: Vec<std::ffi::OsString> = Vec::new();
    loop {
        match std::fs::canonicalize(&existing) {
            Ok(resolved) => {
                let mut full = resolved;
                for part in rest.iter().rev() {
                    full.push(part);
                }
                return Ok(full);
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                let Some(name) = existing.file_name().map(OsStr::to_os_string) else {
                    return Err(e);
                };
                rest.push(name);
                if !existing.pop() {
                    return Err(e);
                }
            }
            Err(e) => return Err(e),
        }
    }
}

/// The plain form of a path for people and for the wire. On Windows, the `\\?\` prefix
/// that [`resolve`] produces is removed from drive and UNC paths (`\\?\C:\x` becomes
/// `C:\x`, `\\?\UNC\server\share` becomes `\\server\share`); other verbatim forms and
/// paths on other platforms are returned unchanged. Use [`resolve`] for containment
/// checks and this for anything another program compares lexically.
pub fn plain(path: &Path) -> PathBuf {
    #[cfg(windows)]
    {
        let text = path.to_string_lossy();
        if let Some(rest) = text.strip_prefix(r"\\?\UNC\") {
            return PathBuf::from(format!(r"\\{rest}"));
        }
        if let Some(rest) = text.strip_prefix(r"\\?\")
            && rest.as_bytes().get(1) == Some(&b':')
        {
            return PathBuf::from(rest);
        }
    }
    path.to_path_buf()
}

/// Whether file names on this platform compare without regard to case (Windows, macOS).
pub const CASE_INSENSITIVE: bool = cfg!(any(windows, target_os = "macos"));

fn same_component(a: &OsStr, b: &OsStr) -> bool {
    if CASE_INSENSITIVE {
        a.to_string_lossy().to_lowercase() == b.to_string_lossy().to_lowercase()
    } else {
        a == b
    }
}

/// Whether `path` is `root` or lies below it, comparing component by component (case
/// insensitively on Windows and macOS). Both paths should come from [`resolve`];
/// this function does not touch the file system.
pub fn is_within(path: &Path, root: &Path) -> bool {
    let mut path = path.components();
    for root_part in root.components() {
        match path.next() {
            Some(part) if same_component(part.as_os_str(), root_part.as_os_str()) => {}
            _ => return false,
        }
    }
    true
}

/// Whether one of the two paths contains the other (see [`is_within`]).
pub fn overlaps(a: &Path, b: &Path) -> bool {
    is_within(a, b) || is_within(b, a)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_drops_the_verbatim_prefix() {
        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let resolved = resolve(dir.path()).unwrap_or_else(|e| panic!("{e}"));
        let shown = plain(&resolved).to_string_lossy().into_owned();
        assert!(!shown.starts_with(r"\\?\"), "{shown}");
        assert!(is_within(
            &resolve(Path::new(&shown)).unwrap_or_else(|e| panic!("{e}")),
            &resolved
        ));
        #[cfg(windows)]
        {
            assert_eq!(plain(Path::new(r"\\?\C:\work")), PathBuf::from(r"C:\work"));
            assert_eq!(
                plain(Path::new(r"\\?\UNC\server\share\x")),
                PathBuf::from(r"\\server\share\x")
            );
            let volume = r"\\?\Volume{0}\x";
            assert_eq!(plain(Path::new(volume)), PathBuf::from(volume));
        }
        assert_eq!(plain(Path::new("/srv/work")), PathBuf::from("/srv/work"));
    }

    #[test]
    fn containment_resolves_links_and_case() {
        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let root = resolve(dir.path()).unwrap_or_else(|e| panic!("{e}"));
        let work = root.join("work");
        std::fs::create_dir_all(&work).unwrap_or_else(|e| panic!("{e}"));
        let inside = resolve(&work.join("new").join("file.txt")).unwrap_or_else(|e| panic!("{e}"));
        assert!(is_within(&inside, &work));
        assert!(!is_within(&root, &work));
        assert!(overlaps(&root, &work));
        // Built as text: `join("..")` on a Windows `\\?\` path pops instead.
        let sep = std::path::MAIN_SEPARATOR;
        let dotted = PathBuf::from(format!("{}{sep}new{sep}..{sep}x", work.display()));
        assert!(resolve(&dotted).is_err());
        assert!(resolve(Path::new("relative")).is_err());
        if CASE_INSENSITIVE {
            let upper = PathBuf::from(work.to_string_lossy().to_uppercase());
            assert!(is_within(&upper, &work));
        }
        // A link inside the root that points outside resolves to its target.
        let outside = root.join("outside");
        std::fs::create_dir_all(&outside).unwrap_or_else(|e| panic!("{e}"));
        let link = work.join("link");
        #[cfg(unix)]
        let linked = std::os::unix::fs::symlink(&outside, &link).is_ok();
        #[cfg(windows)]
        let linked = std::os::windows::fs::symlink_dir(&outside, &link).is_ok();
        if linked {
            let through = resolve(&link.join("x")).unwrap_or_else(|e| panic!("{e}"));
            assert!(!is_within(&through, &work));
            assert!(is_within(&through, &outside));
        }
    }

    #[test]
    fn override_wins_and_empty_is_unset() {
        let default = Some(PathBuf::from("default-dir"));
        let chosen = resolve_data_dir(Some(OsStr::new("custom")), default.clone());
        let Ok(chosen) = chosen else {
            panic!("override rejected: {chosen:?}");
        };
        assert!(chosen.is_absolute());
        assert!(chosen.ends_with("custom"));
        let chosen = resolve_data_dir(Some(OsStr::new("")), default.clone());
        assert_eq!(chosen.ok(), default);
        assert!(matches!(
            resolve_data_dir(None, None),
            Err(PlatformError::NoDataDir)
        ));
    }

    #[test]
    fn default_ends_with_app_dir() {
        if let Some(dir) = default_data_dir() {
            assert!(dir.ends_with(APP_DIR_NAME));
            #[cfg(windows)]
            if let Some(local) = std::env::var_os("LOCALAPPDATA") {
                assert_eq!(dir, PathBuf::from(local).join(APP_DIR_NAME));
            }
        }
    }
}
