//! A running hub or node program as others see it: its status file, the request to stop it,
//! and what it does about an upgrade when it is ready (ADR 0025).
//!
//! The status file (`hub-status.json` in the data directory, `node/node-status.json` for the
//! node) says which process runs, which version, and whether it is ready. It is written
//! atomically and removed by a clean stop. A file whose process is gone means "not running";
//! the program may have been killed. `doctor` and upgrades read it, also those of other
//! versions, so fields are only added.
//!
//! A program in the background has no console to press Ctrl+C in, and its stopper may sit in
//! another session (SSH), so a request to stop is a file too, naming the process it is for. It
//! can ask to stop only if no job would be interrupted; the program decides that, since only
//! it knows of the jobs it is preparing, and answers in a third file.

use std::path::{Path, PathBuf};
use std::time::Duration;

use colonyctl_platform::lock::{HUB_LOCK_FILE_NAME, NODE_LOCK_FILE_NAME};
use colonyctl_platform::service::BackgroundProgram;
use colonyctl_platform::{
    DataDirLock, PlatformError, ProcessIdentity, create_private_dir, process_identity, session_id,
    write_private_file,
};
use colonyctl_protocol::Timestamp;
use serde::{Deserialize, Serialize};

use crate::home::Home;

/// How often a program in the background looks for a request to stop.
const STOP_POLL: Duration = Duration::from_millis(500);

/// Where a program is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum State {
    /// It has not finished starting (opening and migrating its database, for example).
    Starting,
    /// It runs.
    Ready,
    /// It could not start; `lastError` says why.
    Failed,
}

/// An error and when it happened.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LastError {
    /// When.
    pub at: Timestamp,
    /// What.
    pub message: String,
}

/// The status file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProgramStatus {
    /// colonyctl's version.
    pub version: String,
    /// The process id.
    pub pid: u32,
    /// The process's start time as the operating system gives it
    /// ([`ProcessIdentity::start_time`]); tells the process from a later one with its id.
    pub start_time: u64,
    /// The Windows session it runs in.
    pub session_id: Option<u32>,
    /// Whether it runs in the background (`node install`, `up --install`).
    pub background: bool,
    /// Where it is.
    pub state: State,
    /// When it started.
    pub started_at: Timestamp,
    /// The latest error: of this start, or why the run before it ended.
    pub last_error: Option<LastError>,
}

impl ProgramStatus {
    /// The process.
    pub fn process(&self) -> ProcessIdentity {
        ProcessIdentity {
            pid: self.pid,
            start_time: self.start_time,
        }
    }

    /// Whether the process still runs.
    pub fn is_running(&self) -> bool {
        self.process().is_running()
    }
}

/// The files of `program` in its own directory: status, request to stop and answer to it.
fn files(home: &Home, program: BackgroundProgram) -> [PathBuf; 3] {
    let dir = match program {
        BackgroundProgram::Hub => home.dir.clone(),
        BackgroundProgram::Node => home.node_dir(),
    };
    let name = program.name();
    [
        dir.join(format!("{name}-status.json")),
        dir.join(format!("{name}-stop.json")),
        dir.join(format!("{name}-stop-answer.json")),
    ]
}

/// The status file of `program`, whether or not its process still runs; `None` when there is
/// none that can be read.
pub fn read_status(home: &Home, program: BackgroundProgram) -> Option<ProgramStatus> {
    let [status, ..] = files(home, program);
    serde_json::from_str(&std::fs::read_to_string(status).ok()?).ok()
}

/// Removes the files of a program that does not run.
pub fn remove_files(home: &Home, program: BackgroundProgram) {
    for file in files(home, program) {
        let _ = std::fs::remove_file(file);
    }
}

/// Whether a lock in a data directory is held by another process.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Held {
    /// It is.
    Yes,
    /// It is free.
    No,
    /// It cannot be told.
    Unknown,
}

/// The state of the lock `file` in `dir`.
pub fn lock_state(dir: &Path, file: &str) -> Held {
    if !dir.is_dir() {
        return Held::No;
    }
    match DataDirLock::acquire(dir, file) {
        Ok(lock) => {
            drop(lock);
            Held::No
        }
        Err(PlatformError::Locked { .. }) => Held::Yes,
        Err(_) => Held::Unknown,
    }
}

/// The lock `program` holds while it runs: its directory and file name.
pub fn lock_of(home: &Home, program: BackgroundProgram) -> (PathBuf, &'static str) {
    match program {
        BackgroundProgram::Hub => (home.dir.clone(), HUB_LOCK_FILE_NAME),
        BackgroundProgram::Node => (home.node_dir(), NODE_LOCK_FILE_NAME),
    }
}

/// Reports what this process does as the hub, the node or both (`colonyctl up`).
#[derive(Debug)]
pub struct Reporter {
    files: Vec<(PathBuf, ProgramStatus)>,
}

impl Reporter {
    /// Reports that `programs` are starting in this process. One that runs already is left
    /// out: its status is its own, and starting it again is about to fail.
    pub fn starting(home: &Home, programs: &[BackgroundProgram], background: bool) -> Self {
        let Ok(Some(me)) = process_identity(std::process::id()) else {
            tracing::warn!("this process's identity cannot be read; no status file is written");
            return Self { files: Vec::new() };
        };
        let files = programs
            .iter()
            .filter(|program| {
                let (dir, lock) = lock_of(home, **program);
                create_private_dir(&dir).is_ok() && lock_state(&dir, lock) != Held::Yes
            })
            .map(|program| {
                let status = ProgramStatus {
                    version: env!("CARGO_PKG_VERSION").to_owned(),
                    pid: me.pid,
                    start_time: me.start_time,
                    session_id: session_id(),
                    background,
                    state: State::Starting,
                    started_at: Timestamp::now(),
                    last_error: read_status(home, *program).map(why_it_ended),
                };
                let [status_file, stop_file, answer_file] = files(home, *program);
                // About an earlier process.
                let _ = std::fs::remove_file(stop_file);
                let _ = std::fs::remove_file(answer_file);
                (status_file, status)
            })
            .collect();
        let reporter = Self { files };
        reporter.write();
        reporter
    }

    /// The program runs.
    pub fn ready(&mut self) {
        for (_, status) in &mut self.files {
            status.state = State::Ready;
        }
        self.write();
    }

    /// The program could not start.
    pub fn failed(mut self, message: &str) {
        for (_, status) in &mut self.files {
            status.state = State::Failed;
            status.last_error = Some(LastError {
                at: Timestamp::now(),
                message: message.to_owned(),
            });
        }
        self.write();
    }

    /// The program stopped as it was asked to.
    pub fn stopped(self) {
        for (file, _) in &self.files {
            let _ = std::fs::remove_file(file);
        }
    }

    fn write(&self) {
        for (file, status) in &self.files {
            let written = serde_json::to_vec_pretty(status)
                .map_err(std::io::Error::from)
                .and_then(|text| write_private_file(file, &text).map_err(std::io::Error::other));
            if let Err(e) = written {
                tracing::warn!("cannot write {}: {e}", file.display());
            }
        }
    }
}

/// Why the run that left `previous` behind ended: a clean stop removes the file.
fn why_it_ended(previous: ProgramStatus) -> LastError {
    match previous {
        ProgramStatus {
            state: State::Failed,
            last_error: Some(error),
            ..
        } => error,
        previous => LastError {
            at: Timestamp::now(),
            message: format!(
                "the run before this one (pid {}, started {}) ended without being stopped",
                previous.pid, previous.started_at
            ),
        },
    }
}

/// A request to stop a program that runs in the background.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StopRequest {
    /// The process it is for.
    pid: u32,
    start_time: u64,
    /// Only if no job is being prepared or runs in the program. It answers then: see
    /// [`StopAnswer`]. Without this it stops at once and answers nothing.
    #[serde(default)]
    pub only_if_idle: bool,
    /// Tells the answer to this request from one to an earlier request.
    #[serde(default)]
    id: String,
}

impl StopRequest {
    /// A request to `process`.
    pub fn new(process: ProcessIdentity, only_if_idle: bool) -> Self {
        Self {
            pid: process.pid,
            start_time: process.start_time,
            only_if_idle,
            id: format!(
                "{}-{:x}",
                std::process::id(),
                Timestamp::now().unix_millis()
            ),
        }
    }
}

/// What a program says to a request to stop only if it is idle.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct StopAnswer {
    id: String,
    /// The jobs that keep it from stopping; it goes on as before. 0: it takes no new job from
    /// now on and stops.
    jobs: usize,
}

/// Leaves `request` for `program`.
pub fn request_stop(
    home: &Home,
    program: BackgroundProgram,
    request: &StopRequest,
) -> anyhow::Result<()> {
    let [_, file, _] = files(home, program);
    Ok(write_private_file(&file, &serde_json::to_vec(request)?)?)
}

/// Takes the latest request back; false when the program has taken it already.
pub fn withdraw_stop(home: &Home, program: BackgroundProgram) -> bool {
    let [_, file, _] = files(home, program);
    std::fs::remove_file(file).is_ok()
}

/// The answer to `request`, once there is one: the jobs that keep the program from stopping.
pub fn stop_answer(
    home: &Home,
    program: BackgroundProgram,
    request: &StopRequest,
) -> Option<usize> {
    let [_, _, file] = files(home, program);
    let answer: StopAnswer = serde_json::from_str(&std::fs::read_to_string(file).ok()?).ok()?;
    (answer.id == request.id).then_some(answer.jobs)
}

/// Answers `request`: `jobs` keep the program from stopping, or it stops now (0).
pub fn answer_stop(
    home: &Home,
    program: BackgroundProgram,
    request: &StopRequest,
    jobs: usize,
) -> anyhow::Result<()> {
    let [_, _, file] = files(home, program);
    let answer = StopAnswer {
        id: request.id.clone(),
        jobs,
    };
    Ok(write_private_file(&file, &serde_json::to_vec(&answer)?)?)
}

/// Takes the request to stop this process, which runs `program`, if there is one.
pub fn take_stop_request(home: &Home, program: BackgroundProgram) -> Option<StopRequest> {
    let [_, file, _] = files(home, program);
    let request: StopRequest = serde_json::from_str(&std::fs::read_to_string(&file).ok()?).ok()?;
    let me = process_identity(std::process::id()).ok().flatten()?;
    if (request.pid, request.start_time) != (me.pid, me.start_time) {
        return None;
    }
    // One that was withdrawn meanwhile does not count.
    std::fs::remove_file(&file).ok()?;
    Some(request)
}

/// Waits until this process, which runs `program` in the background, is asked to stop.
pub async fn stop_requested(home: &Home, program: BackgroundProgram) -> StopRequest {
    loop {
        if let Some(request) = take_stop_request(home, program) {
            return request;
        }
        tokio::time::sleep(STOP_POLL).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NODE: BackgroundProgram = BackgroundProgram::Node;

    fn home(dir: &tempfile::TempDir) -> Home {
        Home {
            dir: dir.path().join("h"),
            from_env: true,
        }
    }

    #[test]
    fn a_program_reports_where_it_is() {
        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let home = home(&dir);
        assert_eq!(read_status(&home, NODE), None);
        let mut reporter = Reporter::starting(&home, &[NODE], true);
        let status = read_status(&home, NODE).unwrap_or_else(|| panic!("no status"));
        assert_eq!(status.state, State::Starting);
        assert!(status.background && status.is_running());
        assert_eq!(status.pid, std::process::id());
        assert_eq!(status.last_error, None);
        reporter.ready();
        let ready = read_status(&home, NODE).unwrap_or_else(|| panic!("no status"));
        assert_eq!(ready.state, State::Ready);
        reporter.stopped();
        assert_eq!(read_status(&home, NODE), None);
        // The hub's is another file.
        let _hub = Reporter::starting(&home, &[BackgroundProgram::Hub], false);
        assert_eq!(read_status(&home, NODE), None);
    }

    #[test]
    fn the_next_start_says_why_the_last_one_ended() {
        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let home = home(&dir);
        let message = |home: &Home| {
            read_status(home, NODE)
                .and_then(|s| s.last_error)
                .map(|e| e.message)
                .unwrap_or_default()
        };
        Reporter::starting(&home, &[NODE], true).failed("the port is in use");
        assert_eq!(message(&home), "the port is in use");
        let mut next = Reporter::starting(&home, &[NODE], true);
        assert_eq!(message(&home), "the port is in use");
        next.ready();
        // Killed: nothing removed the file.
        drop(next);
        let _after = Reporter::starting(&home, &[NODE], true);
        assert!(
            message(&home).contains("ended without being stopped"),
            "{}",
            message(&home)
        );
    }

    /// A second start fails on the lock; it must not take over the status of the first.
    #[test]
    fn a_program_that_runs_keeps_its_status() {
        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let home = home(&dir);
        let (lock_dir, lock_file) = lock_of(&home, NODE);
        let mut first = Reporter::starting(&home, &[NODE], true);
        let _lock = DataDirLock::acquire(&lock_dir, lock_file).unwrap_or_else(|e| panic!("{e}"));
        first.ready();
        Reporter::starting(&home, &[NODE], false).failed("locked");
        let status = read_status(&home, NODE).unwrap_or_else(|| panic!("no status"));
        assert_eq!(status.state, State::Ready);
        assert!(status.background);
    }

    /// Unknown fields and files of a process that is gone.
    #[test]
    fn files_of_others_are_read() {
        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let home = home(&dir);
        std::fs::create_dir_all(home.node_dir()).unwrap_or_else(|e| panic!("{e}"));
        let [file, ..] = files(&home, NODE);
        let text = r#"{"version":"9.0.0","pid":4,"startTime":1,"sessionId":1,"background":true,
            "state":"ready","startedAt":"2026-12-24T08:00:00Z","lastError":null,"later":[1]}"#;
        std::fs::write(&file, text).unwrap_or_else(|e| panic!("{e}"));
        let status = read_status(&home, NODE).unwrap_or_else(|| panic!("not read"));
        assert_eq!(status.version, "9.0.0");
        assert!(!status.is_running());
        std::fs::write(&file, "{").unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(read_status(&home, NODE), None);
    }

    #[tokio::test]
    async fn only_a_request_for_this_process_stops_it() {
        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let home = home(&dir);
        let me = process_identity(std::process::id())
            .ok()
            .flatten()
            .unwrap_or_else(|| panic!("no identity"));
        let earlier = ProcessIdentity {
            start_time: me.start_time - 1,
            ..me
        };
        let ask = |process| {
            let request = StopRequest::new(process, true);
            request_stop(&home, NODE, &request).unwrap_or_else(|e| panic!("{e}"));
            request
        };
        ask(earlier);
        let waiting = tokio::time::timeout(Duration::from_millis(700), stop_requested(&home, NODE));
        assert!(waiting.await.is_err());
        let first = ask(me);
        answer_stop(&home, NODE, &first, 2).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(stop_answer(&home, NODE, &first), Some(2));
        tokio::time::sleep(Duration::from_millis(2)).await;
        let second = ask(me);
        assert_eq!(stop_answer(&home, NODE, &second), None, "an earlier answer");
        let waiting = tokio::time::timeout(Duration::from_secs(10), stop_requested(&home, NODE));
        assert_eq!(waiting.await.ok(), Some(second));
        ask(me);
        assert!(withdraw_stop(&home, NODE));
        assert_eq!(take_stop_request(&home, NODE), None);
    }
}
