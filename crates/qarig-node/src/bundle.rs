//! Skill bundles on the node (`docs/protocol.md` §9, `docs/development.md` §4): fetched
//! from the hub's blob endpoint while an attempt is prepared, verified, cached by digest
//! and unpacked into the job directory's `skills/<name>/` before the runtime computes the
//! launch plan.
//!
//! A bundle is the deterministic POSIX `ustar` archive the hub packs from a skill
//! directory. The node accepts regular files and directories with plain relative paths,
//! at most [`MAX_BUNDLE_BYTES`] and [`MAX_BUNDLE_FILES`] files, with `SKILL.md` at the
//! root, and on Windows no full path longer than programs open without long path support.
//! Anything else rejects the attempt with `invalid_request` and a detail that names the
//! skill and the problem.
//!
//! Verified bundles are cached as `bundles/<sha256>.tar` in the node's data directory, so
//! a bundle is fetched once however many attempts use it. Each job directory lists the
//! bundles its attempt used in `bundles.txt`; when the node starts, [`prune`] removes
//! cached bundles that no job directory lists any more, so the cache is kept as long as
//! the job directories are.

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};

use qarig_platform::paths::portable_name_problem;
use qarig_protocol::Sha256Digest;
use qarig_protocol::node::{RejectReason, StartJob};
use qarig_runtimes::JobDir;

use crate::blob::{DownloadError, digest_file};
use crate::context::Context;
use crate::policy::Rejection;

/// The most bytes a bundle may have (protocol §10; the hub refuses to pack more).
pub(crate) const MAX_BUNDLE_BYTES: u64 = qarig_protocol::node::limits::MAX_SKILL_BUNDLE_BYTES;

/// The most files a bundle may hold (protocol §10; the hub refuses to pack more).
pub(crate) const MAX_BUNDLE_FILES: usize = qarig_protocol::node::limits::MAX_SKILL_BUNDLE_FILES;

/// The cache's directory in the node's data directory.
pub(crate) const BUNDLES_DIR_NAME: &str = "bundles";

/// The file in a job directory that lists the digests of the bundles its attempt used,
/// one per line.
pub(crate) const BUNDLE_LIST_FILE_NAME: &str = "bundles.txt";

/// The file every skill has at its root.
const SKILL_FILE_NAME: &str = "SKILL.md";

/// The longest full path, in UTF-16 units, that Windows programs open without long path
/// support (`MAX_PATH` less the terminating NUL); no limit elsewhere.
#[cfg(windows)]
pub(crate) const MAX_PATH_UNITS: Option<usize> = Some(259);
#[cfg(not(windows))]
pub(crate) const MAX_PATH_UNITS: Option<usize> = None;

/// The size of a ustar header and of the blocks data is padded to.
const BLOCK: usize = 512;

/// Why a bundle cannot be used.
#[derive(Debug, thiserror::Error)]
pub(crate) enum BundleError {
    /// The bundle breaks a rule, or the hub sent other bytes than the digest names.
    #[error("{0}")]
    Invalid(String),
    /// The hub did not deliver it.
    #[error("{0}")]
    Fetch(DownloadError),
    /// A local file could not be read or written.
    #[error("{0}")]
    Io(#[from] std::io::Error),
}

impl From<DownloadError> for BundleError {
    fn from(error: DownloadError) -> Self {
        match error {
            DownloadError::Io(e) => Self::Io(e),
            other => Self::Fetch(other),
        }
    }
}

impl BundleError {
    /// The `job_rejected` reason (protocol §7.3): a fetch that may succeed later is
    /// temporary (`capacity`), a full disk too (`disk_full`); everything else is lasting.
    pub(crate) fn reject_reason(&self) -> RejectReason {
        match self {
            Self::Fetch(e) if e.is_retryable() => RejectReason::Capacity,
            Self::Io(e) if e.kind() == ErrorKind::StorageFull => RejectReason::DiskFull,
            Self::Io(_) => RejectReason::WorkspaceUnavailable,
            Self::Invalid(_) | Self::Fetch(_) => RejectReason::InvalidRequest,
        }
    }
}

fn invalid(detail: impl Into<String>) -> BundleError {
    BundleError::Invalid(detail.into())
}

/// The rejection for a bundle that `what` (for example "skill `kit`") needs.
fn rejection(what: &str, error: &BundleError) -> Rejection {
    let detail = match error {
        BundleError::Fetch(e) if e.is_retryable() => format!(
            "{what}: cannot fetch the bundle from the hub now ({e}); the hub offers the job again"
        ),
        BundleError::Fetch(e) => format!("{what}: cannot fetch the bundle from the hub: {e}"),
        other => format!("{what}: {other}"),
    };
    Rejection::new(error.reject_reason(), detail)
}

/// The node's cache of verified bundles, by digest.
#[derive(Debug)]
pub(crate) struct BundleCache {
    dir: PathBuf,
    /// One lock per digest, so that attempts prepared at the same time fetch a bundle
    /// once.
    locks: Mutex<HashMap<Sha256Digest, Arc<tokio::sync::Mutex<()>>>>,
}

impl BundleCache {
    /// The cache of the node whose data directory is `node_dir`.
    pub fn new(node_dir: &Path) -> Self {
        Self {
            dir: node_dir.join(BUNDLES_DIR_NAME),
            locks: Mutex::new(HashMap::new()),
        }
    }

    fn path_of(&self, sha256: &Sha256Digest) -> PathBuf {
        self.dir.join(format!("{}.tar", sha256.to_hex()))
    }

    fn lock(&self, sha256: Sha256Digest) -> Arc<tokio::sync::Mutex<()>> {
        let mut locks = self.locks.lock().unwrap_or_else(PoisonError::into_inner);
        // Locks nobody holds or waits for are dropped.
        locks.retain(|_, lock| Arc::strong_count(lock) > 1);
        Arc::clone(locks.entry(sha256).or_default())
    }

    /// The path of the verified bundle `sha256` of `size` bytes: the cached copy while it
    /// still matches, otherwise fetched with `fetch` (which writes the bytes to the path it
    /// is given) and verified before it is cached.
    pub async fn get<F, Fut>(
        &self,
        sha256: Sha256Digest,
        size: u64,
        fetch: F,
    ) -> Result<PathBuf, BundleError>
    where
        F: FnOnce(PathBuf) -> Fut,
        Fut: Future<Output = Result<u64, DownloadError>>,
    {
        let lock = self.lock(sha256);
        let _serial = lock.lock().await;
        let path = self.path_of(&sha256);
        // Checked on every use: a damaged copy is fetched again rather than unpacked.
        if let Ok((digest, length)) = digest_file(&path).await {
            if digest == sha256 && length == size {
                return Ok(path);
            }
            tracing::warn!(bundle = %sha256, "a cached skill bundle does not match its digest; fetching it again");
            tokio::fs::remove_file(&path).await?;
        }
        tokio::fs::create_dir_all(&self.dir).await?;
        let part = self.dir.join(format!("{}.part", sha256.to_hex()));
        let fetched = Self::fetch_into(&part, sha256, size, fetch).await;
        let cached = match fetched {
            Ok(()) => tokio::fs::rename(&part, &path)
                .await
                .map_err(BundleError::from),
            Err(e) => Err(e),
        };
        if cached.is_err() {
            let _ = tokio::fs::remove_file(&part).await;
        }
        cached.map(|()| path)
    }

    async fn fetch_into<F, Fut>(
        part: &Path,
        sha256: Sha256Digest,
        size: u64,
        fetch: F,
    ) -> Result<(), BundleError>
    where
        F: FnOnce(PathBuf) -> Fut,
        Fut: Future<Output = Result<u64, DownloadError>>,
    {
        fetch(part.to_path_buf()).await?;
        let (digest, length) = digest_file(part).await?;
        if length != size {
            return Err(invalid(format!(
                "the hub sent {length} bytes instead of {size}"
            )));
        }
        if digest != sha256 {
            return Err(invalid(
                "the bytes the hub sent do not match the bundle's digest",
            ));
        }
        Ok(())
    }
}

/// Fetches the bundles of `command` (from the cache when it holds them) and unpacks each
/// of the definition's skills into `dir`'s `skills/<name>/`. Runs while the attempt is
/// prepared, before the runtime computes the launch plan; a failure rejects the attempt.
pub(crate) async fn install(
    ctx: &Context,
    command: &StartJob,
    dir: &JobDir,
) -> Result<(), Rejection> {
    let skills = &command.agent.definition.skills;
    if skills.is_empty() && command.bundles.is_empty() {
        return Ok(());
    }
    let refuse = |detail: String| Rejection::new(RejectReason::InvalidRequest, detail);
    let mut names = HashSet::new();
    for skill in skills {
        if dir.skill_dir(&skill.name).is_none() {
            let why =
                portable_name_problem(&skill.name).unwrap_or("is not a single path component");
            return Err(refuse(format!(
                "skill `{}`: the name is not a plain directory name: it {why}",
                skill.name.escape_debug()
            )));
        }
        if !names.insert(skill.name.as_str()) {
            return Err(refuse(format!(
                "skill `{}` appears twice in the definition",
                skill.name
            )));
        }
        match command.bundles.iter().find(|b| b.sha256 == skill.sha256) {
            None => {
                return Err(refuse(format!(
                    "skill `{}`: start_job carries no bundle with its digest",
                    skill.name
                )));
            }
            Some(bundle) if bundle.size != skill.size => {
                return Err(refuse(format!(
                    "skill `{}`: start_job and the definition give the bundle different sizes",
                    skill.name
                )));
            }
            Some(_) => {}
        }
    }
    // The skills that use a bundle, to name them in details.
    let users = |sha256: &Sha256Digest| -> String {
        let names: Vec<&str> = skills
            .iter()
            .filter(|s| s.sha256 == *sha256)
            .map(|s| s.name.as_str())
            .collect();
        if names.is_empty() {
            format!("bundle {sha256}")
        } else {
            format!("skill `{}`", names.join("`, `"))
        }
    };
    for bundle in &command.bundles {
        if bundle.size > MAX_BUNDLE_BYTES {
            return Err(refuse(format!(
                "{}: the bundle is {} bytes, more than the {MAX_BUNDLE_BYTES} a node accepts",
                users(&bundle.sha256),
                bundle.size
            )));
        }
    }
    // Listed before fetching, so that the cache keeps what this job directory used.
    let mut digests: Vec<Sha256Digest> = command.bundles.iter().map(|b| b.sha256).collect();
    digests.sort();
    digests.dedup();
    let list: String = digests
        .iter()
        .map(|d| format!("{}\n", d.to_hex()))
        .collect();
    std::fs::write(dir.path().join(BUNDLE_LIST_FILE_NAME), list)
        .map_err(|e| rejection("skill bundles", &BundleError::Io(e)))?;
    let mut cached: HashMap<Sha256Digest, PathBuf> = HashMap::new();
    for bundle in &command.bundles {
        if cached.contains_key(&bundle.sha256) {
            continue;
        }
        let path = ctx
            .bundles
            .get(bundle.sha256, bundle.size, |part| async move {
                ctx.blobs.download(&bundle.sha256, bundle.size, &part).await
            })
            .await
            .map_err(|e| rejection(&users(&bundle.sha256), &e))?;
        cached.insert(bundle.sha256, path);
    }
    for skill in skills {
        let (Some(archive), Some(dest)) = (
            cached.get(&skill.sha256).cloned(),
            dir.skill_dir(&skill.name),
        ) else {
            continue;
        };
        let unpacked = tokio::task::spawn_blocking(move || -> Result<(), BundleError> {
            let bytes = std::fs::read(&archive)?;
            unpack(&bytes, &dest, MAX_PATH_UNITS, true)
        })
        .await
        .unwrap_or_else(|e| Err(invalid(format!("unpacking failed: {e}"))));
        unpacked.map_err(|e| rejection(&format!("skill `{}`", skill.name), &e))?;
    }
    Ok(())
}

/// Removes cached bundles that no job directory lists in its `bundles.txt` any more, and
/// downloads that did not finish. Called when the node starts, before any attempt is
/// prepared. Returns how many files it removed.
pub(crate) fn prune(node_dir: &Path) -> std::io::Result<usize> {
    let entries = match std::fs::read_dir(node_dir.join(BUNDLES_DIR_NAME)) {
        Ok(entries) => entries,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(0),
        Err(e) => return Err(e),
    };
    let listed = listed_bundles(&node_dir.join(JobDir::JOBS_DIR_NAME));
    let mut removed = 0;
    for entry in entries {
        let entry = entry?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        let keep = match name.strip_suffix(".tar") {
            Some(hex) => listed.contains(hex),
            None => !name.ends_with(".part"),
        };
        if !keep && entry.file_type()?.is_file() {
            std::fs::remove_file(entry.path())?;
            removed += 1;
        }
    }
    Ok(removed)
}

/// The digests that job directories list in their `bundles.txt`.
fn listed_bundles(jobs_dir: &Path) -> HashSet<String> {
    let mut listed = HashSet::new();
    let Ok(dirs) = std::fs::read_dir(jobs_dir) else {
        return listed;
    };
    for dir in dirs.flatten() {
        if let Ok(text) = std::fs::read_to_string(dir.path().join(BUNDLE_LIST_FILE_NAME)) {
            listed.extend(
                text.lines()
                    .map(str::trim)
                    .filter(|line| !line.is_empty())
                    .map(str::to_owned),
            );
        }
    }
    listed
}

/// One entry of a bundle.
struct Entry<'a> {
    /// The relative path, components separated by `/`.
    path: String,
    /// The content; `None` for a directory.
    data: Option<&'a [u8]>,
    /// Whether it is a program (Unix).
    executable: bool,
}

/// Checks a whole bundle and unpacks it into `dest`, that of a `skill` or a directory that
/// goes along with a job, replacing whatever is there (left by
/// an earlier preparation of the same attempt). Nothing is written unless every entry is
/// acceptable, and when writing fails halfway (a full disk, a name this file system
/// refuses) `dest` is removed again, so the job directory holds no part of a skill whose
/// attempt was refused. `max_path_units` is the longest full path, in UTF-16 units, an
/// entry may get (`None`: no limit).
pub(crate) fn unpack(
    archive: &[u8],
    dest: &Path,
    max_path_units: Option<usize>,
    skill: bool,
) -> Result<(), BundleError> {
    let entries = read_entries(archive)?;
    if skill
        && !entries
            .iter()
            .any(|e| e.path == SKILL_FILE_NAME && e.data.is_some())
    {
        return Err(invalid(format!(
            "the bundle has no {SKILL_FILE_NAME} at its root"
        )));
    }
    let target = |path: &str| {
        path.split('/')
            .fold(dest.to_path_buf(), |full, part| full.join(part))
    };
    if let Some(max) = max_path_units {
        for entry in &entries {
            let full = target(&entry.path);
            let units = full.as_os_str().to_string_lossy().encode_utf16().count();
            if units > max {
                return Err(invalid(format!(
                    "entry `{}` would be `{}`, {units} characters long, more than the {max} \
                     programs accept without Windows long path support; shorten its \
                     paths or the node's data directory",
                    entry.path,
                    full.display()
                )));
            }
        }
    }
    match std::fs::remove_dir_all(dest) {
        Ok(()) => {}
        Err(e) if e.kind() == ErrorKind::NotFound => {}
        Err(e) => return Err(e.into()),
    }
    let written = write_entries(&entries, dest);
    if written.is_err() {
        // Nothing of the skill stays behind; failing to remove it changes no answer.
        if let Err(e) = std::fs::remove_dir_all(dest)
            && e.kind() != ErrorKind::NotFound
        {
            tracing::warn!(error = %e, dir = %dest.display(), "cannot remove a partly unpacked skill");
        }
    }
    written
}

/// Writes the checked entries below `dest`.
fn write_entries(entries: &[Entry<'_>], dest: &Path) -> Result<(), BundleError> {
    let target = |path: &str| {
        path.split('/')
            .fold(dest.to_path_buf(), |full, part| full.join(part))
    };
    std::fs::create_dir_all(dest)?;
    for entry in entries {
        let path = target(&entry.path);
        let written = match entry.data {
            None => std::fs::create_dir_all(&path),
            Some(data) => write_new(&path, data).and_then(|()| {
                if entry.executable {
                    make_executable(&path)?;
                }
                Ok(())
            }),
        };
        written.map_err(|e| {
            if e.kind() == ErrorKind::StorageFull {
                BundleError::Io(e)
            } else {
                invalid(format!(
                    "entry `{}` cannot be written on this node: {e}",
                    entry.path
                ))
            }
        })?;
    }
    Ok(())
}

/// Creates `path` with `data`; an existing file (a second entry for the same path on a
/// file system that ignores case) is an error.
fn write_new(path: &Path, data: &[u8]) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)?;
    file.write_all(data)
}

/// Lets a file that was just written be started as a program.
pub(crate) fn make_executable(path: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755))
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        Ok(())
    }
}

/// Reads the entries of a bundle and checks every rule that does not depend on where it
/// is unpacked.
fn read_entries(archive: &[u8]) -> Result<Vec<Entry<'_>>, BundleError> {
    if archive.len() as u64 > MAX_BUNDLE_BYTES {
        return Err(invalid(format!(
            "the bundle is {} bytes, more than the {MAX_BUNDLE_BYTES} a node accepts",
            archive.len()
        )));
    }
    let mut entries = Vec::new();
    let mut seen = HashSet::new();
    let mut files = 0usize;
    let mut offset = 0usize;
    loop {
        let header = offset
            .checked_add(BLOCK)
            .and_then(|end| archive.get(offset..end))
            .ok_or_else(|| invalid("the bundle is truncated (no end-of-archive marker)"))?;
        if header.iter().all(|&b| b == 0) {
            break;
        }
        check_header(header)?;
        let path = entry_path(header)?;
        let size = octal(&header[124..136])
            .and_then(|size| usize::try_from(size).ok())
            .ok_or_else(|| invalid(format!("entry `{path}` has an invalid size")))?;
        let start = offset + BLOCK;
        let data = start
            .checked_add(size)
            .and_then(|end| archive.get(start..end))
            .ok_or_else(|| invalid(format!("the bundle is truncated in entry `{path}`")))?;
        let data = match header[156] {
            b'0' | 0 => {
                files += 1;
                if files > MAX_BUNDLE_FILES {
                    return Err(invalid(format!(
                        "the bundle holds more than {MAX_BUNDLE_FILES} files"
                    )));
                }
                Some(data)
            }
            b'5' => None,
            b'1' | b'2' => {
                return Err(invalid(format!(
                    "entry `{path}` is a link; bundles may only hold regular files and \
                     directories"
                )));
            }
            other => {
                return Err(invalid(format!(
                    "entry `{path}` is not a regular file or directory (type `{}`); bundles \
                     may only hold regular files and directories",
                    char::from(other).escape_default()
                )));
            }
        };
        if !seen.insert(path.clone()) {
            return Err(invalid(format!("entry `{path}` appears twice")));
        }
        let executable = octal(&header[100..108]).is_some_and(|mode| mode & 0o111 != 0);
        entries.push(Entry {
            path,
            data,
            executable,
        });
        offset = start + size.div_ceil(BLOCK) * BLOCK;
    }
    Ok(entries)
}

/// Checks the ustar magic and the header's checksum.
fn check_header(header: &[u8]) -> Result<(), BundleError> {
    if &header[257..262] != b"ustar" {
        return Err(invalid("the bundle is not a POSIX ustar archive"));
    }
    let stored = octal(&header[148..156]);
    let sum: u64 = header
        .iter()
        .enumerate()
        .map(|(i, &b)| {
            if (148..156).contains(&i) {
                u64::from(b' ')
            } else {
                u64::from(b)
            }
        })
        .sum();
    if stored != Some(sum) {
        return Err(invalid(
            "a header of the bundle is damaged (wrong checksum)",
        ));
    }
    Ok(())
}

/// The entry's path (`prefix/name`) as a plain relative path: components separated by
/// `/`, `.` components and a trailing `/` dropped. Refused: an absolute path, a `..`
/// component, an empty component, `\` and control characters, and, on every platform, a
/// component that names another file on Windows: with `:`, ending in a dot or a space, or
/// a device name such as `CON` or `nul.txt`
/// ([`qarig_platform::paths::portable_name_problem`]).
fn entry_path(header: &[u8]) -> Result<String, BundleError> {
    let field =
        |bytes: &[u8]| -> Vec<u8> { bytes.iter().take_while(|&&b| b != 0).copied().collect() };
    let name = field(&header[..100]);
    let prefix = field(&header[345..500]);
    let raw = if prefix.is_empty() {
        name
    } else {
        [prefix.as_slice(), b"/", name.as_slice()].concat()
    };
    let text = String::from_utf8(raw).map_err(|_| invalid("an entry's path is not valid UTF-8"))?;
    let shown = text.escape_debug().to_string();
    if text.starts_with('/') {
        return Err(invalid(format!("entry `{shown}` has an absolute path")));
    }
    if text.contains(['\\', ':']) || text.chars().any(char::is_control) {
        return Err(invalid(format!(
            "entry `{shown}` has `\\`, `:` or a control character in its path"
        )));
    }
    let mut parts = Vec::new();
    for part in text.strip_suffix('/').unwrap_or(&text).split('/') {
        match part {
            "." => {}
            ".." => {
                return Err(invalid(format!(
                    "entry `{shown}` leaves the directory (`..`)"
                )));
            }
            "" => {
                return Err(invalid(format!(
                    "entry `{shown}` has an empty path component"
                )));
            }
            plain => {
                if let Some(why) = portable_name_problem(plain) {
                    return Err(invalid(format!(
                        "entry `{shown}` has a path component that names another file on \
                         Windows: `{}` {why}",
                        plain.escape_debug()
                    )));
                }
                parts.push(plain);
            }
        }
    }
    if parts.is_empty() {
        return Err(invalid("an entry has an empty path"));
    }
    Ok(parts.join("/"))
}

/// A numeric header field: octal digits, possibly padded with spaces and ended by NUL.
/// The base-256 form (for values beyond the octal range) is refused.
fn octal(field: &[u8]) -> Option<u64> {
    if field.first().is_some_and(|b| b & 0x80 != 0) {
        return None;
    }
    let digits: Vec<u8> = field.iter().take_while(|&&b| b != 0).copied().collect();
    let text = std::str::from_utf8(&digits).ok()?.trim();
    if text.is_empty() {
        return Some(0);
    }
    u64::from_str_radix(text, 8).ok()
}

#[cfg(test)]
mod tests;
