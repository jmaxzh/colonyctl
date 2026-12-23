//! The raw archive (`protocol.ndjson`): every line read from or written to the agent,
//! with its direction and the node's receive time (architecture §8, ADR 0016).
//!
//! The archive is what makes `colonyctl reprocess` possible when vendor formats change,
//! and steps point into it ([`RawSpan`]). It is not a source of truth for job state.
//!
//! # Format (`colonyctl-raw/1`)
//!
//! UTF-8 NDJSON, one JSON object per line. The first line is a header:
//!
//! ```json
//! {"format":"colonyctl-raw/1","job":12,"attempt":1,"leaseEpoch":57,"runtime":"codex","createdAt":"2026-12-22T14:58:03.120Z"}
//! ```
//!
//! Each attempt has its own archive; a later attempt that continues the same agent
//! session writes a new one.
//!
//! Known secrets are masked in the raw bytes of each line, before the line is encoded.
//! A secret that is short or purely numeric can therefore turn the agent's JSON line into
//! invalid JSON (`"port":*****`); the archive record itself stays valid and `reprocess`
//! records such a line as unparsable.
//!
//! Every other line is one line of agent I/O, without its line terminator (`\n`; a `\r`
//! before it is kept):
//!
//! ```json
//! {"at":"2026-12-22T14:58:04.001Z","dir":"recv","text":"{\"jsonrpc\":\"2.0\",...}"}
//! ```
//!
//! - `dir`: `recv` (read from the agent's stdout), `sent` (written to its stdin),
//!   `stderr` (read from its stderr).
//! - `text` holds the line exactly when it is valid UTF-8; otherwise `base64` holds the
//!   bytes. Decoding gives the line byte for byte, except that known secret values are
//!   masked with the same number of `*` bytes ([`Redactor`]), and so is the e-mail address
//!   in Codex's answer to `account/read`.
//! - A record's [`RawSpan`] is its byte offset and length in the file, without the
//!   newline. Readers skip lines they cannot parse (for example a line cut short by a
//!   crash).

use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use colonyctl_protocol::Timestamp;
use colonyctl_protocol::domain::RuntimeId;
use colonyctl_protocol::ids::{AttemptNo, JobId, LeaseEpoch};
use colonyctl_protocol::steps::RawSpan;
use serde::{Deserialize, Serialize};

use crate::RuntimeError;
use crate::redact::Redactor;

/// The format identifier in the header line.
pub const RAW_FORMAT: &str = "colonyctl-raw/1";

/// The media type of the archive when uploaded.
pub const RAW_MEDIA_TYPE: &str = "application/x-ndjson";

/// Which way a line went.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum Direction {
    /// Read from the agent's stdout.
    Recv,
    /// Written to the agent's stdin.
    Sent,
    /// Read from the agent's stderr.
    Stderr,
}

/// The first line of an archive.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RawHeader {
    /// Always [`RAW_FORMAT`].
    pub format: String,
    /// The job.
    pub job: JobId,
    /// The attempt.
    pub attempt: AttemptNo,
    /// The attempt's lease epoch.
    pub lease_epoch: LeaseEpoch,
    /// The runtime that wrote the archive.
    pub runtime: RuntimeId,
    /// When the archive was created (node clock).
    pub created_at: Timestamp,
}

impl RawHeader {
    /// A header for a new archive, created now.
    pub fn new(
        job: JobId,
        attempt: AttemptNo,
        lease_epoch: LeaseEpoch,
        runtime: RuntimeId,
    ) -> Self {
        Self {
            format: RAW_FORMAT.to_owned(),
            job,
            attempt,
            lease_epoch,
            runtime,
            created_at: Timestamp::now(),
        }
    }
}

/// One line of agent I/O as stored.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RawLine {
    /// When the node read or wrote it (node clock).
    pub at: Timestamp,
    /// Which way it went.
    pub dir: Direction,
    /// The line, when it is valid UTF-8.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    /// The line's bytes in standard base64, when it is not valid UTF-8.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base64: Option<String>,
}

impl RawLine {
    /// The line's bytes. `None` if neither field is usable.
    pub fn bytes(&self) -> Option<Vec<u8>> {
        match (&self.text, &self.base64) {
            (Some(text), _) => Some(text.as_bytes().to_vec()),
            (None, Some(encoded)) => BASE64.decode(encoded).ok(),
            (None, None) => None,
        }
    }
}

/// A parsed archive line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RawRecord {
    /// The header.
    Header(RawHeader),
    /// A line of agent I/O.
    Line(RawLine),
}

/// A record and where it is in the file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawEntry {
    /// The record's bytes in the file, without the newline.
    pub span: RawSpan,
    /// The record, or why it could not be parsed.
    pub record: Result<RawRecord, String>,
}

/// Appends records to an attempt's raw archive. Cheap to clone; clones share the file.
///
/// Writes are small and go straight to the file (no buffering), so a crash loses at
/// most the line being written. The archive is not a source of truth, so it is not
/// synced to disk on every line.
#[derive(Debug, Clone)]
pub struct RawArchive {
    inner: Arc<Mutex<Inner>>,
    path: Arc<PathBuf>,
}

#[derive(Debug)]
struct Inner {
    file: File,
    len: u64,
    redactor: Redactor,
}

impl RawArchive {
    /// Creates a new archive with its header. Fails if the file exists.
    pub fn create(
        path: &Path,
        header: &RawHeader,
        redactor: Redactor,
    ) -> Result<Self, RuntimeError> {
        let file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path)
            .map_err(|e| RuntimeError::io("create", path, e))?;
        let archive = Self {
            inner: Arc::new(Mutex::new(Inner {
                file,
                len: 0,
                redactor,
            })),
            path: Arc::new(path.to_path_buf()),
        };
        let json = serde_json::to_vec(header).map_err(|e| {
            RuntimeError::Protocol(format!("cannot encode the archive header: {e}"))
        })?;
        archive.write_record(&json)?;
        Ok(archive)
    }

    /// Opens an existing archive of the same attempt for appending, for example to add the
    /// node's own records after the writer was closed. Never used for another attempt: a
    /// continued session gets a new archive. If the last line was cut short, a newline is
    /// added so the next record starts on a line of its own.
    pub fn open_append(path: &Path, redactor: Redactor) -> Result<Self, RuntimeError> {
        let mut file = OpenOptions::new()
            .read(true)
            .append(true)
            .open(path)
            .map_err(|e| RuntimeError::io("open", path, e))?;
        let mut len = file
            .metadata()
            .map_err(|e| RuntimeError::io("inspect", path, e))?
            .len();
        if len > 0 {
            let mut last = [0u8; 1];
            file.seek(SeekFrom::End(-1))
                .and_then(|_| file.read_exact(&mut last))
                .map_err(|e| RuntimeError::io("read", path, e))?;
            if last[0] != b'\n' {
                file.write_all(b"\n")
                    .map_err(|e| RuntimeError::io("write", path, e))?;
                len += 1;
            }
        }
        Ok(Self {
            inner: Arc::new(Mutex::new(Inner {
                file,
                len,
                redactor,
            })),
            path: Arc::new(path.to_path_buf()),
        })
    }

    /// The archive's path.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The archive's current length in bytes.
    pub fn len(&self) -> u64 {
        self.inner
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .len
    }

    /// Whether nothing has been written yet (not even the header).
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Appends one line of agent I/O, stamped with the current time, and returns where
    /// the record is. `line` is the line without its terminating `\n`.
    pub fn append(&self, dir: Direction, line: &[u8]) -> Result<RawSpan, RuntimeError> {
        self.append_at(dir, line, Timestamp::now())
    }

    /// Like [`RawArchive::append`] with an explicit receive time.
    pub fn append_at(
        &self,
        dir: Direction,
        line: &[u8],
        at: Timestamp,
    ) -> Result<RawSpan, RuntimeError> {
        let redactor = self
            .inner
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .redactor
            .clone();
        let line = redactor.redact(line);
        let record = match std::str::from_utf8(&line) {
            Ok(text) => RawLine {
                at,
                dir,
                text: Some(text.to_owned()),
                base64: None,
            },
            Err(_) => RawLine {
                at,
                dir,
                text: None,
                base64: Some(BASE64.encode(&line)),
            },
        };
        let json = serde_json::to_vec(&record)
            .map_err(|e| RuntimeError::Protocol(format!("cannot encode an archive line: {e}")))?;
        self.write_record(&json)
    }

    /// Flushes the file to disk (call when the attempt ends, before uploading).
    pub fn sync(&self) -> Result<(), RuntimeError> {
        let inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        inner
            .file
            .sync_all()
            .map_err(|e| RuntimeError::io("sync", self.path.as_path(), e))
    }

    fn write_record(&self, json: &[u8]) -> Result<RawSpan, RuntimeError> {
        let mut inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        let mut buf = Vec::with_capacity(json.len() + 1);
        buf.extend_from_slice(json);
        buf.push(b'\n');
        inner
            .file
            .write_all(&buf)
            .map_err(|e| RuntimeError::io("write", self.path.as_path(), e))?;
        let span = RawSpan {
            offset: inner.len,
            length: json.len() as u64,
        };
        inner.len += buf.len() as u64;
        Ok(span)
    }
}

/// Parses an archive's bytes into entries. Lenient: unparsable lines become entries with
/// an error; a final line without newline is included.
pub fn parse_archive(bytes: &[u8]) -> Vec<RawEntry> {
    let mut entries = Vec::new();
    let mut offset = 0usize;
    for line in bytes.split_inclusive(|&b| b == b'\n') {
        let content = line.strip_suffix(b"\n").unwrap_or(line);
        let span = RawSpan {
            offset: offset as u64,
            length: content.len() as u64,
        };
        offset += line.len();
        if content.is_empty() {
            continue;
        }
        entries.push(RawEntry {
            span,
            record: parse_record(content),
        });
    }
    entries
}

/// Reads and parses an archive file.
pub fn read_archive(path: &Path) -> Result<Vec<RawEntry>, RuntimeError> {
    let bytes = std::fs::read(path).map_err(|e| RuntimeError::io("read", path, e))?;
    Ok(parse_archive(&bytes))
}

fn parse_record(content: &[u8]) -> Result<RawRecord, String> {
    let value: serde_json::Value = serde_json::from_slice(content).map_err(|e| e.to_string())?;
    if value.get("format").is_some() {
        serde_json::from_value(value)
            .map(RawRecord::Header)
            .map_err(|e| e.to_string())
    } else {
        serde_json::from_value(value)
            .map(RawRecord::Line)
            .map_err(|e| e.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn appends_and_reads_back_with_spans() {
        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let path = dir.path().join("protocol.ndjson");
        let redactor = Redactor::default();
        redactor.add("hunter22");
        let header = RawHeader::new(
            JobId::new(7),
            AttemptNo::FIRST,
            LeaseEpoch::new(1),
            RuntimeId::Codex,
        );
        let archive =
            RawArchive::create(&path, &header, redactor.clone()).unwrap_or_else(|e| panic!("{e}"));
        let sent = archive
            .append(
                Direction::Sent,
                br#"{"method":"initialize","token":"hunter22"}"#,
            )
            .unwrap_or_else(|e| panic!("{e}"));
        let recv = archive
            .append(Direction::Recv, b"{\"id\":1}\r")
            .unwrap_or_else(|e| panic!("{e}"));
        let binary = archive
            .append(Direction::Stderr, &[0xff, 0xfe, b'x'])
            .unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(
            archive.len(),
            std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0)
        );

        let bytes = std::fs::read(&path).unwrap_or_default();
        let at = |span: RawSpan| &bytes[span.offset as usize..(span.offset + span.length) as usize];
        assert!(at(sent).starts_with(b"{\"at\""));

        let entries = parse_archive(&bytes);
        assert_eq!(entries.len(), 4);
        assert!(matches!(&entries[0].record, Ok(RawRecord::Header(h)) if h.job == JobId::new(7)));
        let lines: Vec<(RawSpan, RawLine)> = entries[1..]
            .iter()
            .filter_map(|e| match &e.record {
                Ok(RawRecord::Line(line)) => Some((e.span, line.clone())),
                _ => None,
            })
            .collect();
        assert_eq!(lines[0].0, sent);
        assert_eq!(
            lines[0].1.bytes().as_deref(),
            Some(&br#"{"method":"initialize","token":"********"}"#[..])
        );
        assert_eq!(lines[1].0, recv);
        assert_eq!(lines[1].1.bytes().as_deref(), Some(&b"{\"id\":1}\r"[..]));
        assert_eq!(lines[2].0, binary);
        assert_eq!(lines[2].1.dir, Direction::Stderr);
        assert_eq!(lines[2].1.bytes().as_deref(), Some(&[0xff, 0xfe, b'x'][..]));
    }

    #[test]
    fn reopening_repairs_a_cut_line() {
        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let path = dir.path().join("protocol.ndjson");
        let header = RawHeader::new(
            JobId::new(1),
            AttemptNo::FIRST,
            LeaseEpoch::new(1),
            RuntimeId::Codex,
        );
        drop(RawArchive::create(&path, &header, Redactor::default()));
        let mut bytes = std::fs::read(&path).unwrap_or_default();
        bytes.extend_from_slice(b"{\"at\":\"2026-12-22T1");
        std::fs::write(&path, &bytes).unwrap_or_else(|e| panic!("{e}"));

        let archive =
            RawArchive::open_append(&path, Redactor::default()).unwrap_or_else(|e| panic!("{e}"));
        let span = archive
            .append(Direction::Recv, b"after")
            .unwrap_or_else(|e| panic!("{e}"));
        let entries = read_archive(&path).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(entries.len(), 3);
        assert!(entries[1].record.is_err());
        assert_eq!(entries[2].span, span);
        assert!(entries[2].record.is_ok());
    }
}
