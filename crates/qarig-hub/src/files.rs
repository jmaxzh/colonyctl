//! Code and files the dispatching machine sends along with a job (ADR 0029): checking them at
//! dispatch, and what the job's node and the views get of them. The bytes are blobs
//! ([`crate::blobs`]), uploaded before the dispatch.

use std::collections::HashSet;

use qarig_protocol::Sha256Digest;
use qarig_protocol::api::ErrorDetail;
use qarig_protocol::domain::{
    JobFile, LocalChanges, LocalCode, MAX_CHANGED_FILES, MAX_JOB_FILE_BYTES, MAX_JOB_FILES,
    MAX_REQUIRED_COMMITS, WorkspaceSpec,
};
use qarig_protocol::node::CodeBundle;
use qarig_protocol::node::blob::BlobRef;
use qarig_protocol::node::limits::{MAX_PATH_BYTES, MAX_SKILL_BUNDLE_BYTES};
use rusqlite::{Connection, OptionalExtension, params};

use crate::core::Fail;
use crate::store;
use crate::util::{i64_of, u64_of};

/// The media type of a git bundle.
const BUNDLE_MEDIA_TYPE: &str = "application/x-git-bundle";

/// The longest name of a branch or a file, in bytes.
const MAX_NAME_BYTES: usize = 255;

/// Checks what a request says goes along with the job. Whether the hub has the bytes is checked
/// when the job is created ([`store`]).
pub(crate) fn check(
    workspace: &WorkspaceSpec,
    git_ref: Option<&str>,
    local: Option<&LocalCode>,
    files: &[JobFile],
) -> Result<(), Fail> {
    if local.is_none() && files.is_empty() {
        return Ok(());
    }
    let field = if local.is_some() { "local" } else { "files" };
    if !matches!(workspace, WorkspaceSpec::GitWorktree { .. }) {
        return Err(Fail::invalid(
            Some(field),
            "code and files go only into a worktree of the job's own: dispatch it with a `repo`",
        ));
    }
    if let Some(local) = local {
        if git_ref.is_some() {
            return Err(Fail::invalid(Some("local"), "give either `ref` or `local`"));
        }
        check_code(local).map_err(|why| Fail::invalid(Some("local"), why))?;
    }
    if files.len() > MAX_JOB_FILES {
        return Err(Fail::invalid(
            Some("files"),
            format!("at most {MAX_JOB_FILES} files and directories go with a job"),
        ));
    }
    let mut names = HashSet::new();
    for file in files {
        let shown = file.name.escape_debug();
        let refuse = |why: String| Err(Fail::invalid(Some("files"), why));
        if file.name.eq_ignore_ascii_case(".git") {
            return refuse("a repository does not go along as a file".to_owned());
        }
        if let Some(why) = qarig_platform::paths::portable_name_problem(&file.name) {
            return refuse(format!("`{shown}` is not a usable file name: it {why}"));
        }
        if file.name.len() > MAX_NAME_BYTES {
            return refuse(format!("`{shown}` is longer than {MAX_NAME_BYTES} bytes"));
        }
        if !names.insert(file.name.to_lowercase()) {
            return refuse(format!("two files are named `{shown}`"));
        }
        let most = if file.directory {
            MAX_SKILL_BUNDLE_BYTES
        } else {
            MAX_JOB_FILE_BYTES
        };
        if file.size > most {
            return refuse(format!("`{shown}` is larger than {most} bytes"));
        }
    }
    Ok(())
}

fn check_code(local: &LocalCode) -> Result<(), String> {
    let commits = [&local.commit, &local.changes.base];
    if let Some(id) = commits
        .into_iter()
        .chain(&local.requires)
        .find(|id| !store::is_object_id(id))
    {
        return Err(format!("`{}` is not a full commit id", id.escape_debug()));
    }
    if local.requires.len() > MAX_REQUIRED_COMMITS {
        return Err(format!(
            "the bundle builds on more than {MAX_REQUIRED_COMMITS} commits"
        ));
    }
    if local.bundle_size > MAX_JOB_FILE_BYTES {
        return Err(format!(
            "the bundle is larger than {MAX_JOB_FILE_BYTES} bytes"
        ));
    }
    let changes = &local.changes;
    if changes.changed_files.len() > MAX_CHANGED_FILES
        || changes
            .changed_files
            .iter()
            .any(|p| p.len() > MAX_PATH_BYTES)
        || changes
            .branch
            .as_ref()
            .is_some_and(|b| b.len() > MAX_NAME_BYTES)
    {
        return Err("`changes` is too long".to_owned());
    }
    Ok(())
}

/// Records what goes along with a new job.
pub(crate) fn store(
    tx: &Connection,
    job: u64,
    local: Option<&LocalCode>,
    files: &[JobFile],
) -> Result<(), Fail> {
    let mut position = 0;
    let mut add = |kind: &str, name: &str, sha256: &Sha256Digest, size: u64, executable: bool| {
        let stored: Option<i64> = tx
            .query_row(
                "SELECT size FROM blobs WHERE sha256 = ?1 AND removed_at_ms IS NULL",
                [sha256.to_hex()],
                |r| r.get(0),
            )
            .optional()?;
        if stored.map(u64_of) != Some(size) {
            return Err(Fail::invalid(
                Some(if kind == "code" { "local" } else { "files" }),
                format!("the hub does not have `{name}` ({sha256}): upload it first"),
            ));
        }
        tx.execute(
            "INSERT INTO job_files (job, position, kind, name, executable, sha256, size)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                i64_of(job),
                position,
                kind,
                name,
                executable,
                sha256.to_hex(),
                i64_of(size)
            ],
        )?;
        position += 1;
        Ok(())
    };
    if let Some(local) = local {
        add("code", "code", &local.bundle, local.bundle_size, false)?;
        tx.execute(
            "UPDATE jobs SET local_json = ?2 WHERE id = ?1",
            params![i64_of(job), serde_json::to_string(local)?],
        )?;
    }
    for file in files {
        let kind = if file.directory { "directory" } else { "file" };
        add(kind, &file.name, &file.sha256, file.size, file.executable)?;
    }
    Ok(())
}

/// The files that go along with a job.
pub(crate) fn of_job(conn: &Connection, job: u64) -> Result<Vec<JobFile>, Fail> {
    let mut stmt = conn.prepare_cached(
        "SELECT name, sha256, size, kind = 'directory', executable FROM job_files
          WHERE job = ?1 AND kind <> 'code' ORDER BY position",
    )?;
    let rows = stmt.query_map([i64_of(job)], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, i64>(2)?,
            r.get::<_, bool>(3)?,
            r.get::<_, bool>(4)?,
        ))
    })?;
    rows.map(|row| {
        let (name, sha256, size, directory, executable) = row?;
        Ok(JobFile {
            name,
            sha256: sha256
                .parse()
                .map_err(|_| Fail::Other("a stored digest is malformed".to_owned()))?,
            size: u64_of(size),
            directory,
            executable,
        })
    })
    .collect()
}

fn local(conn: &Connection, job: u64) -> Result<Option<LocalCode>, Fail> {
    let json: Option<String> = conn
        .query_row(
            "SELECT local_json FROM jobs WHERE id = ?1",
            [i64_of(job)],
            |r| r.get(0),
        )
        .optional()?
        .flatten();
    Ok(json.map(|json| serde_json::from_str(&json)).transpose()?)
}

/// How the code a job tests differs from what was pushed. One that went on from an earlier job
/// without a version of its own tests that job's code, if `commit` is still what it checked out.
pub(crate) fn changes(
    conn: &Connection,
    job: u64,
    commit: Option<&str>,
) -> Result<Option<LocalChanges>, Fail> {
    let mut at = job;
    loop {
        if let Some(local) = local(conn, at)? {
            let same = commit.is_some_and(|commit| commit.eq_ignore_ascii_case(&local.commit));
            return Ok((at == job || same).then_some(local.changes));
        }
        let earlier: Option<i64> = conn
            .query_row(
                "SELECT continues_job FROM jobs WHERE id = ?1 AND continues_ref IS NULL",
                [i64_of(at)],
                |r| r.get(0),
            )
            .optional()?
            .flatten();
        // A job only goes on from one with a smaller number, so this ends.
        match earlier.map(u64_of).filter(|earlier| *earlier < at) {
            Some(earlier) => at = earlier,
            None => return Ok(None),
        }
    }
}

/// The code a job's node checks out.
pub(crate) fn code(conn: &Connection, job: u64) -> Result<Option<CodeBundle>, Fail> {
    Ok(local(conn, job)?.map(|local| bundle(&local)))
}

/// What a node gets of `local`.
pub(crate) fn bundle(local: &LocalCode) -> CodeBundle {
    CodeBundle {
        commit: local.commit.clone(),
        base: local.changes.base.clone(),
        requires: local.requires.clone(),
        bundle: BlobRef {
            sha256: local.bundle,
            size: local.bundle_size,
            media_type: Some(BUNDLE_MEDIA_TYPE.to_owned()),
        },
    }
}

/// Whether a job's node has to take code or files.
pub(crate) fn any(conn: &Connection, job: u64) -> Result<bool, Fail> {
    Ok(conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM job_files WHERE job = ?1)",
        [i64_of(job)],
        |r| r.get(0),
    )?)
}

/// A refused upload as the API says it (`docs/api.md` §3.7).
pub(crate) fn upload_error(refusal: crate::blobs::Refusal) -> Fail {
    use qarig_protocol::node::blob::BlobErrorCode as Code;
    match refusal {
        crate::blobs::Refusal::Internal(e) => Fail::Other(e),
        crate::blobs::Refusal::Because { code, message, .. } => {
            let detail = match code {
                Code::TooLarge => ErrorDetail::PayloadTooLarge {
                    limit: MAX_JOB_FILE_BYTES,
                },
                Code::OffsetMismatch | Code::SizeMismatch => ErrorDetail::Conflict { job: None },
                Code::Timeout => ErrorDetail::Unavailable,
                _ => ErrorDetail::InvalidRequest { field: None },
            };
            Fail::api(detail, message)
        }
    }
}
