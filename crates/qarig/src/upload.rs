//! Sending code and files of this machine to the hub before a dispatch that names them
//! (`--local`, `--file`; `docs/api.md` §3.7).

use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::time::Duration;

use qarig_hub::pack;
use qarig_platform::paths::portable_name_problem;
use qarig_protocol::Sha256Digest;
use qarig_protocol::api::{ErrorDetail, MAX_UPLOAD_CHUNK_BYTES, UploadQuery, UploadStatus};
use qarig_protocol::domain::{JobFile, LocalCode, MAX_JOB_FILE_BYTES, MAX_JOB_FILES};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncSeekExt};

use crate::client::{ApiClient, decode, query_pairs};
use crate::failure::Failure;
use crate::snapshot;

/// How long one chunk may take: the hub writes it to disk, and checks all of the file with the
/// last one.
const CHUNK_TIMEOUT: Duration = Duration::from_secs(300);

/// How often in a row a chunk is sent without getting further.
const TRIES: u32 = 3;

/// The code to test.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Code {
    /// The remote has it: this commit.
    Pushed(String),
    /// It was sent to the hub.
    Sent(LocalCode),
}

fn internal(path: &Path, e: &std::io::Error) -> Failure {
    Failure::internal(format!("{}: {e}", path.display()))
}

/// Runs work that blocks.
async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, Failure> + Send + 'static,
) -> Result<T, Failure> {
    tokio::task::spawn_blocking(work)
        .await
        .unwrap_or_else(|e| Err(Failure::internal(e.to_string())))
}

/// Takes the code of the working directory `dir` as it is now and sends it to the hub.
pub async fn code(client: &ApiClient, dir: &Path) -> Result<Code, Failure> {
    let temp = Temp::new()?;
    let (dir, into) = (dir.to_path_buf(), temp.0.clone());
    let taken = blocking(move || snapshot::take(&dir, &into)).await?;
    let Some(bundle) = &taken.bundle else {
        return Ok(Code::Pushed(taken.commit));
    };
    let (sha256, size) = send(client, bundle).await?;
    Ok(Code::Sent(LocalCode {
        commit: taken.commit,
        requires: taken.requires,
        bundle: sha256,
        bundle_size: size,
        changes: taken.changes,
    }))
}

/// Sends files and directories to the hub.
pub async fn files(client: &ApiClient, paths: &[PathBuf]) -> Result<Vec<JobFile>, Failure> {
    let refuse = |why: String| Err(Failure::invalid(Some("files"), why));
    if paths.len() > MAX_JOB_FILES {
        return refuse(format!(
            "at most {MAX_JOB_FILES} files and directories go along with a job"
        ));
    }
    // All of them are looked at before the first is sent.
    let mut found: Vec<(String, PathBuf, bool)> = Vec::new();
    for given in paths {
        let shown = given.display();
        let path = match std::path::absolute(given) {
            Ok(path) => path,
            Err(e) => return refuse(format!("{shown}: {e}")),
        };
        let meta = match std::fs::metadata(&path) {
            Ok(meta) => meta,
            Err(e) => return refuse(format!("{shown}: {e}")),
        };
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            return refuse(format!("{shown} has no name that can be sent"));
        };
        if name.eq_ignore_ascii_case(".git") {
            return refuse(format!("{shown} is a repository: use --local for its code"));
        }
        if let Some(why) = portable_name_problem(name) {
            return refuse(format!("{shown}: the name {why}"));
        }
        if found
            .iter()
            .any(|(known, ..)| known.to_lowercase() == name.to_lowercase())
        {
            return refuse(format!("two of the files are named `{name}`"));
        }
        if !meta.is_dir() && !meta.is_file() {
            return refuse(format!("{shown} is neither a file nor a directory"));
        }
        if meta.is_file() && meta.len() > MAX_JOB_FILE_BYTES {
            return refuse(format!(
                "{shown} has {} bytes, more than the {MAX_JOB_FILE_BYTES} a file may have",
                meta.len()
            ));
        }
        found.push((name.to_owned(), path, meta.is_dir()));
    }
    let mut sent = Vec::new();
    for (name, path, directory) in found {
        let (sha256, size) = if directory {
            let temp = Temp::new()?;
            let archive = temp.0.join("directory.tar");
            let (from, to) = (path.clone(), archive.clone());
            blocking(move || {
                let packed = pack::directory(&from, pack::Content::Files)
                    .map_err(|why| Failure::invalid(Some("files"), why))?;
                std::fs::write(&to, packed).map_err(|e| internal(&to, &e))
            })
            .await?;
            send(client, &archive).await?
        } else {
            send(client, &path).await?
        };
        sent.push(JobFile {
            name,
            sha256,
            size,
            directory,
            executable: !directory && pack::is_executable(&path),
        });
    }
    Ok(sent)
}

/// Sends a file unless the hub has it; returns its digest and size.
async fn send(client: &ApiClient, path: &Path) -> Result<(Sha256Digest, u64), Failure> {
    let (of, size) = {
        let path = path.to_path_buf();
        blocking(move || digest(&path).map_err(|e| internal(&path, &e))).await?
    };
    let route = ["api", "v1", "uploads", &of.to_hex()].map(str::to_owned);
    let mut file = tokio::fs::File::open(path)
        .await
        .map_err(|e| internal(path, &e))?;
    let mut status: UploadStatus = decode(client.get(&route, &[]).await?)?;
    let mut stuck = 0;
    while !status.complete {
        let offset = status.received;
        let length = size.saturating_sub(offset).min(MAX_UPLOAD_CHUNK_BYTES);
        let mut chunk = vec![0u8; usize::try_from(length).unwrap_or(usize::MAX)];
        file.seek(std::io::SeekFrom::Start(offset))
            .await
            .map_err(|e| internal(path, &e))?;
        if let Err(e) = file.read_exact(&mut chunk).await {
            return Err(changed(path, &e.to_string()));
        }
        let query = query_pairs(&UploadQuery { offset, size })?;
        let result = client.put(&route, &query, chunk, CHUNK_TIMEOUT).await;
        status = match result {
            Ok(value) => decode(value)?,
            Err(e) => {
                match e.error.detail {
                    // The whole file arrived, and it is another one than was announced.
                    ErrorDetail::InvalidRequest { .. } => {
                        return Err(changed(path, &e.error.message));
                    }
                    // Somebody else sends the same file, or an answer was lost.
                    ErrorDetail::Conflict { .. } | ErrorDetail::Unavailable => {}
                    ErrorDetail::HubUnreachable if e.connection_lost => {}
                    _ => return Err(e),
                }
                stuck += 1;
                if stuck >= TRIES {
                    return Err(e);
                }
                tokio::time::sleep(Duration::from_secs(1)).await;
                decode(client.get(&route, &[]).await?)?
            }
        };
        if status.received > offset {
            stuck = 0;
        }
    }
    Ok((of, size))
}

fn changed(path: &Path, why: &str) -> Failure {
    Failure::invalid(
        Some("files"),
        format!("{} changed while it was sent: {why}", path.display()),
    )
}

fn digest(path: &Path) -> std::io::Result<(Sha256Digest, u64)> {
    let mut file = std::fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buffer = vec![0u8; 1024 * 1024];
    let mut size = 0u64;
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
        size += read as u64;
    }
    Ok((Sha256Digest::from_bytes(hasher.finalize().into()), size))
}

/// A temporary directory only this user can read, removed when dropped.
struct Temp(PathBuf);

impl Temp {
    fn new() -> Result<Self, Failure> {
        let name = format!("qarig-{}", qarig_protocol::node::JobKey::random().to_hex());
        let dir = std::env::temp_dir().join(name);
        qarig_platform::create_private_dir(&dir)
            .map_err(|e| Failure::internal(format!("{}: {e}", dir.display())))?;
        Ok(Self(dir))
    }
}

impl Drop for Temp {
    fn drop(&mut self) {
        // git makes its objects read-only, which Windows does not delete.
        if std::fs::remove_dir_all(&self.0).is_err() {
            make_writable(&self.0);
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
}

fn make_writable(dir: &Path) {
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let path = entry.path();
        if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            make_writable(&path);
        } else if let Ok(meta) = path.symlink_metadata() {
            let mut permissions = meta.permissions();
            #[allow(clippy::permissions_set_readonly_false, reason = "deleted right after")]
            permissions.set_readonly(false);
            let _ = std::fs::set_permissions(&path, permissions);
        }
    }
}
