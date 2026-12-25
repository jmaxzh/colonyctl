//! The whole installation against a service of the test's own: "programs" are text files that
//! say how the program behaves, and starting one does that inside the test's process. Nothing
//! is registered and no process is started or ended.

use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use super::*;
use crate::program::{Reporter, answer_stop, take_stop_request};

const NODE: BackgroundProgram = BackgroundProgram::Node;
const HUB: BackgroundProgram = BackgroundProgram::Hub;

/// What the fake operating system has: its registration, the program that "runs" (its locks)
/// and what it was asked to do.
#[derive(Default)]
struct Machine {
    calls: Vec<&'static str>,
    registered: bool,
    /// `register` fails.
    refuses: bool,
    /// `unregister` fails.
    keeps: bool,
    /// How many times `stop` fails before it works.
    stop_fails: u32,
    /// The service cannot be used at all.
    unusable: bool,
    running: Vec<DataDirLock>,
    /// The programs that were started, by content.
    started: Vec<String>,
    /// Ends the thread that answers requests to stop for the running program.
    listening: Option<Arc<AtomicBool>>,
}

struct FakeService {
    home: Home,
    program: BackgroundProgram,
    state: Mutex<Machine>,
    /// How many jobs the running program is preparing or running.
    jobs: Arc<AtomicUsize>,
    /// The running program does not answer.
    deaf: bool,
}

impl FakeService {
    fn state(&self) -> MutexGuard<'_, Machine> {
        self.state.lock().unwrap_or_else(|e| panic!("{e}"))
    }

    fn calls(&self) -> Vec<&'static str> {
        std::mem::take(&mut self.state().calls)
    }

    fn started(&self) -> Vec<String> {
        std::mem::take(&mut self.state().started)
    }

    /// Answers requests to stop as the real program does. It is the test's process, so it does
    /// not end: `stop` ends it.
    fn listen(&self) -> Arc<AtomicBool> {
        let listening = Arc::new(AtomicBool::new(true));
        let (on, jobs) = (Arc::clone(&listening), Arc::clone(&self.jobs));
        let (home, program) = (self.home.clone(), self.program);
        std::thread::spawn(move || {
            while on.load(Ordering::SeqCst) {
                if let Some(request) = take_stop_request(&home, program)
                    && request.only_if_idle
                {
                    let jobs = jobs.load(Ordering::SeqCst);
                    answer_stop(&home, program, &request, jobs).unwrap_or_else(|e| panic!("{e}"));
                }
                std::thread::sleep(Duration::from_millis(2));
            }
        });
        listening
    }

    fn runs(&self) -> bool {
        !self.state().running.is_empty()
    }
}

/// Adds what a newer version would to the database and leaves its version there.
fn migrate(home: &Home) {
    let path = home.node_dir().join(NODE_DB_FILE_NAME);
    let conn = rusqlite::Connection::open(path).unwrap_or_else(|e| panic!("{e}"));
    conn.execute_batch("CREATE TABLE IF NOT EXISTS newer (x); PRAGMA user_version = 99;")
        .unwrap_or_else(|e| panic!("{e}"));
}

fn database_version(home: &Home) -> u32 {
    let path = home.node_dir().join(NODE_DB_FILE_NAME);
    let conn = rusqlite::Connection::open(path).unwrap_or_else(|e| panic!("{e}"));
    colonyctl_node::db::schema_version(&conn).unwrap_or_else(|e| panic!("{e}"))
}

impl Service for FakeService {
    fn check(&self) -> Result<(), PlatformError> {
        match self.state().unusable {
            true => Err(PlatformError::NoService),
            false => Ok(()),
        }
    }

    fn registered(&self) -> Result<bool, PlatformError> {
        Ok(self.state().registered)
    }

    fn register(&self) -> Result<(), PlatformError> {
        let mut state = self.state();
        state.calls.push("register");
        if state.refuses {
            return Err(PlatformError::NoService);
        }
        state.registered = true;
        Ok(())
    }

    fn unregister(&self) -> Result<(), PlatformError> {
        let mut state = self.state();
        state.calls.push("unregister");
        if state.keeps {
            return Err(PlatformError::NoService);
        }
        state.registered = false;
        Ok(())
    }

    fn start(&self) -> Result<(), PlatformError> {
        let mut state = self.state();
        state.calls.push("start");
        if !state.running.is_empty() {
            return Ok(());
        }
        let program = self.home.dir.join("bin").join(PROGRAM_FILE_NAME);
        let program = std::fs::read_to_string(program).unwrap_or_default();
        state.started.push(program.clone());
        if program.contains("silent") {
            return Ok(());
        }
        let programs: &[BackgroundProgram] = match self.program {
            HUB => &[HUB, NODE],
            NODE => &[NODE],
        };
        let mut reporter = Reporter::starting(&self.home, programs, true);
        for program in programs {
            let (dir, file) = lock_of(&self.home, *program);
            let lock = DataDirLock::acquire(&dir, file).unwrap_or_else(|e| panic!("{e}"));
            state.running.push(lock);
        }
        if program.contains("migrates") {
            migrate(&self.home);
        }
        if program.contains("fails") {
            state.running.clear();
            reporter.failed("the new version is broken");
        } else if program.contains("hangs") {
        } else {
            upgrade::commit(&self.home).unwrap_or_else(|e| panic!("{e}"));
            // Ready a moment too late, or in time.
            if !program.contains("late") {
                reporter.ready();
                if !self.deaf {
                    state.listening = Some(self.listen());
                }
            }
        }
        Ok(())
    }

    fn stop(&self) -> Result<(), PlatformError> {
        let mut state = self.state();
        state.calls.push("stop");
        if state.stop_fails > 0 {
            state.stop_fails -= 1;
            return Err(PlatformError::NoService);
        }
        if let Some(listening) = state.listening.take() {
            listening.store(false, Ordering::SeqCst);
        }
        state.running.clear();
        Ok(())
    }
}

impl Drop for FakeService {
    fn drop(&mut self) {
        if let Some(listening) = self.state().listening.take() {
            listening.store(false, Ordering::SeqCst);
        }
    }
}

/// A data directory with a node database of this version, and the fake service.
struct Setup {
    dir: tempfile::TempDir,
    service: FakeService,
}

impl Setup {
    fn new() -> Self {
        Self::with(NODE)
    }

    fn with(program: BackgroundProgram) -> Self {
        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let home = Home {
            dir: dir.path().join("h"),
            from_env: true,
        };
        create_private_dir(&home.dir).unwrap_or_else(|e| panic!("{e}"));
        create_private_dir(&home.node_dir()).unwrap_or_else(|e| panic!("{e}"));
        drop(
            colonyctl_node::db::open(&home.node_dir().join(NODE_DB_FILE_NAME))
                .unwrap_or_else(|e| panic!("{e}")),
        );
        let service = FakeService {
            home,
            program,
            state: Mutex::default(),
            jobs: Arc::default(),
            deaf: false,
        };
        Self { dir, service }
    }

    fn home(&self) -> &Home {
        &self.service.home
    }

    fn installer(&self) -> Installer<'_> {
        Installer {
            home: self.home(),
            spec: ServiceSpec::new(self.service.program, &self.home().dir),
            service: &self.service,
            times: Times {
                answer: if self.service.deaf {
                    Duration::from_millis(100)
                } else {
                    Duration::from_secs(20)
                },
                // The test's process is the program's, so it never ends when asked to.
                stop: Duration::from_millis(50),
                release: Duration::from_millis(200),
                first_status: Duration::from_millis(200),
                ready: Duration::from_millis(300),
                poll: Duration::from_millis(10),
            },
        }
    }

    /// A program that behaves as `text` says, as a file to install.
    fn files(&self, text: &str) -> Vec<NewFile> {
        [PROGRAM_FILE_NAME, "helper"]
            .iter()
            .map(|name| {
                let from = self.dir.path().join(format!("{name} from elsewhere"));
                std::fs::write(&from, text).unwrap_or_else(|e| panic!("{e}"));
                NewFile {
                    from,
                    name: (*name).to_owned(),
                }
            })
            .collect()
    }

    /// The program is gone, and its status file does not name the test's process any more.
    fn end_program(&self) {
        self.service.stop().unwrap_or_else(|e| panic!("{e}"));
        remove_files(self.home(), self.service.program);
    }

    async fn install(&self, text: &str) -> Result<Installed, Failure> {
        self.installer()
            .install(&self.files(text), None, false)
            .await
    }

    /// The installed programs' contents.
    fn installed(&self) -> [String; 2] {
        [PROGRAM_FILE_NAME, "helper"].map(|name| {
            std::fs::read_to_string(self.home().dir.join("bin").join(name)).unwrap_or_default()
        })
    }

    /// Files an upgrade left in the data directory.
    fn leftovers(&self) -> Vec<String> {
        let names = |dir: &Path| -> Vec<String> {
            std::fs::read_dir(dir)
                .into_iter()
                .flatten()
                .flatten()
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .collect()
        };
        names(&self.home().dir)
            .into_iter()
            .chain(names(&self.home().dir.join("bin")))
            .chain(names(&self.home().node_dir()))
            .filter(|n| n.contains("upgrade") || n.contains(".new-") || n.contains(".old-"))
            .collect()
    }

    /// Everything is as it was with the program `text`, which runs again.
    fn assert_back(&self, text: &str) {
        assert_eq!(self.installed(), [text, text]);
        assert_eq!(
            database_version(self.home()),
            colonyctl_node::db::SCHEMA_VERSION
        );
        assert_eq!(self.leftovers(), [""; 0]);
        assert!(self.service.runs());
        assert!(self.service.state().registered);
    }
}

fn message<T>(result: Result<T, Failure>) -> String {
    match result {
        Ok(_) => panic!("it succeeded"),
        Err(failure) => failure.error.message,
    }
}

fn ok<T>(result: Result<T, Failure>) -> T {
    result.unwrap_or_else(|e| panic!("{e}"))
}

#[tokio::test]
async fn install_upgrade_and_uninstall() {
    let setup = Setup::new();
    let token = NodeToken::generate();
    let files = setup.files("v1");
    let done = ok(setup.installer().install(&files, Some(&token), false).await);
    assert!(!done.upgraded);
    assert_eq!(setup.installed(), ["v1", "v1"]);
    assert_eq!(setup.service.calls(), ["stop", "register", "start"]);
    let stored = std::fs::read_to_string(setup.home().node_dir().join("node-token"));
    assert_eq!(stored.unwrap_or_default(), token.expose());

    // The upgrade keeps the token, and what it replaced stays for the next start.
    upgrade::clean(setup.home());
    let done = ok(setup.install("v2 migrates").await);
    assert!(done.upgraded);
    assert_eq!(setup.installed(), ["v2 migrates", "v2 migrates"]);
    assert_eq!(database_version(setup.home()), 99);
    assert!(!upgrade::undecided(setup.home()));
    assert_eq!(setup.leftovers().len(), 3, "{:?}", setup.leftovers());
    upgrade::clean(setup.home());
    assert_eq!(setup.leftovers(), [""; 0]);

    setup.service.calls();
    let (changed, left) = ok(setup.installer().uninstall(false).await);
    assert!(changed && left.is_empty());
    assert_eq!(setup.service.calls(), ["stop", "unregister"]);
    assert!(!setup.service.runs());
    assert_eq!(database_version(setup.home()), 99, "the data stays");
    assert_eq!(read_status(setup.home(), NODE), None);
    let (changed, _) = ok(setup.installer().uninstall(false).await);
    assert!(!changed);
}

/// Uninstalling where nothing ever was creates nothing.
#[tokio::test]
async fn nothing_to_uninstall() {
    let setup = Setup::new();
    std::fs::remove_dir_all(&setup.home().dir).unwrap_or_else(|e| panic!("{e}"));
    let (changed, _) = ok(setup.installer().uninstall(false).await);
    assert!(!changed && !setup.home().dir.exists());
    assert_eq!(setup.service.calls(), [""; 0]);
}

/// Each way a new version can fail to become ready, also after it migrated the database.
#[tokio::test]
async fn a_new_version_that_does_not_start_is_replaced_by_the_old_one() {
    for (new, why) in [
        ("v2 fails", "the new version is broken"),
        ("v2 migrates fails", "the new version is broken"),
        ("v2 migrates hangs", "not ready"),
        ("v2 silent", "no sign of life"),
    ] {
        let setup = Setup::new();
        ok(setup.install("v1").await);
        setup.service.started();
        let text = message(setup.install(new).await);
        assert!(text.contains(why), "{new}: {text}");
        assert!(text.contains("It runs again"), "{new}: {text}");
        assert_eq!(setup.service.started(), [new, "v1"]);
        setup.assert_back("v1");
    }
}

/// Puts `rows` rows into the node's database, all of them only in its write-ahead log, as a
/// program that was killed leaves them.
fn write_like_a_killed_program(home: &Home, rows: i64) {
    let database = home.node_dir().join(NODE_DB_FILE_NAME);
    let log = home.node_dir().join("node.db-wal");
    let conn = rusqlite::Connection::open(&database).unwrap_or_else(|e| panic!("{e}"));
    conn.execute_batch(
        "PRAGMA journal_mode = WAL; PRAGMA wal_autocheckpoint = 0;
         CREATE TABLE IF NOT EXISTS t (x);",
    )
    .unwrap_or_else(|e| panic!("{e}"));
    for _ in 0..rows {
        conn.execute("INSERT INTO t VALUES (1)", [])
            .unwrap_or_else(|e| panic!("{e}"));
    }
    let files = [&database, &log].map(|f| std::fs::read(f).unwrap_or_else(|e| panic!("{e}")));
    drop(conn);
    std::fs::write(&database, &files[0]).unwrap_or_else(|e| panic!("{e}"));
    std::fs::write(&log, &files[1]).unwrap_or_else(|e| panic!("{e}"));
}

fn rows(home: &Home) -> Option<i64> {
    rusqlite::Connection::open(home.node_dir().join(NODE_DB_FILE_NAME))
        .and_then(|conn| conn.query_row("SELECT count(*) FROM t", [], |r| r.get(0)))
        .ok()
}

/// A stage of an upgrade whose new program wrote to the database and was killed.
fn killed_upgrade(setup: &Setup) -> Upgrade {
    let home = setup.home();
    let database = PathBuf::from("node").join("node.db");
    let mut new = Upgrade::stage(home, &setup.files("v2")).unwrap_or_else(|e| panic!("{e:#}"));
    new.apply(home, &[database])
        .unwrap_or_else(|e| panic!("{e:#}"));
    write_like_a_killed_program(home, 5);
    new
}

/// The write-ahead log belongs to the database: what is only there is backed up, and the new
/// version's log does not stay with the old database.
#[test]
fn the_write_ahead_log_is_part_of_the_backup() {
    let setup = Setup::new();
    write_like_a_killed_program(setup.home(), 2);
    let new = killed_upgrade(&setup);
    new.undo(setup.home()).unwrap_or_else(|e| panic!("{e:#}"));
    assert_eq!(rows(setup.home()), Some(2));
}

/// A full disk is one reason why a new version fails: putting the old one back copies
/// nothing. The backup cannot be read here, only renamed.
#[cfg(windows)]
#[test]
fn undoing_needs_no_space() {
    use std::os::windows::fs::OpenOptionsExt as _;
    const FILE_SHARE_DELETE: u32 = 4;
    let setup = Setup::new();
    write_like_a_killed_program(setup.home(), 2);
    let new = killed_upgrade(&setup);
    let backup = std::fs::read_dir(&setup.home().dir)
        .into_iter()
        .flatten()
        .flatten()
        .find(|e| e.file_name().to_string_lossy().starts_with("upgrade-"))
        .unwrap_or_else(|| panic!("no backup"))
        .path()
        .join("node.db");
    let unreadable = std::fs::OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_DELETE)
        .open(&backup)
        .unwrap_or_else(|e| panic!("{e}"));
    assert!(std::fs::copy(&backup, setup.dir.path().join("copy")).is_err());
    new.undo(setup.home()).unwrap_or_else(|e| panic!("{e:#}"));
    drop(unreadable);
    assert_eq!(rows(setup.home()), Some(2));
}

/// Undoing was interrupted after any of its steps: the next call finishes it, and never puts
/// something over what is back already.
#[test]
fn undoing_can_be_interrupted_anywhere() {
    for steps in 0..=4 {
        let setup = Setup::new();
        put_in_place(&setup);
        write_like_a_killed_program(setup.home(), 2);
        let new = killed_upgrade(&setup);
        let home = setup.home();
        let bin = home.dir.join("bin");
        let id = std::fs::read_dir(&home.dir)
            .into_iter()
            .flatten()
            .flatten()
            .find_map(|e| {
                let name = e.file_name().to_string_lossy().into_owned();
                (e.path().is_dir()).then(|| name.strip_prefix("upgrade-").map(str::to_owned))?
            })
            .unwrap_or_else(|| panic!("no backup"));
        let database = home.node_dir().join("node.db");
        let program = |kind: &str| bin.join(format!("{PROGRAM_FILE_NAME}{kind}"));
        let done: [&dyn Fn() -> std::io::Result<()>; 4] = [
            &|| std::fs::remove_file(home.node_dir().join("node.db-wal")),
            &|| {
                let saved = home.dir.join(format!("upgrade-{id}")).join("node.db");
                std::fs::rename(saved, &database)
            },
            &|| std::fs::rename(program(""), program(&format!(".old-failed-{id}"))),
            &|| std::fs::rename(program(&format!(".old-{id}")), program("")),
        ];
        for step in &done[..steps] {
            step().unwrap_or_else(|e| panic!("{steps}: {e}"));
        }
        for _ in 0..2 {
            new.undo(home).unwrap_or_else(|e| panic!("{steps}: {e:#}"));
            assert_eq!(rows(home), Some(2), "{steps}");
            assert_eq!(setup.installed(), ["v1", "v1"], "{steps}");
            assert_eq!(setup.leftovers(), [""; 0], "{steps}");
        }
    }
}

/// Puts `v1` into place without starting anything.
fn put_in_place(setup: &Setup) {
    let mut first =
        Upgrade::stage(setup.home(), &setup.files("v1")).unwrap_or_else(|e| panic!("{e:#}"));
    first
        .apply(setup.home(), &[])
        .unwrap_or_else(|e| panic!("{e:#}"));
    upgrade::commit(setup.home()).unwrap_or_else(|e| panic!("{e:#}"));
    upgrade::clean(setup.home());
}

/// Failures before the new version is started.
#[tokio::test]
async fn failures_on_the_way_change_nothing() {
    let setup = Setup::new();
    ok(setup.install("v1").await);
    setup.service.calls();

    // The new program cannot be read: the old one is not even stopped.
    let mut files = setup.files("v2");
    files[1].from = setup.dir.path().join("missing");
    let text = message(setup.installer().install(&files, None, false).await);
    assert!(text.contains("cannot copy"), "{text}");
    assert_eq!(setup.service.calls(), [""; 0]);
    assert!(setup.service.runs());
    assert_eq!(setup.installed(), ["v1", "v1"]);

    // The database cannot be backed up (its log is a directory here).
    let wal = setup.home().node_dir().join("node.db-wal");
    let _ = std::fs::remove_file(&wal);
    std::fs::create_dir(&wal).unwrap_or_else(|e| panic!("{e}"));
    let failed = setup.install("v2").await;
    std::fs::remove_dir(&wal).unwrap_or_else(|e| panic!("{e}"));
    let text = message(failed);
    assert!(text.contains("cannot back up"), "{text}");
    setup.assert_back("v1");

    // The second program cannot be moved in, after the first one was.
    let helper = setup.home().dir.join("bin").join("helper");
    std::fs::remove_file(&helper).unwrap_or_else(|e| panic!("{e}"));
    let files = setup.files("v2");
    let mut new = Upgrade::stage(setup.home(), &files).unwrap_or_else(|e| panic!("{e:#}"));
    std::fs::create_dir(&helper).unwrap_or_else(|e| panic!("{e}"));
    std::fs::write(helper.join("x"), "").unwrap_or_else(|e| panic!("{e}"));
    assert!(new.apply(setup.home(), &[]).is_err());
    new.undo(setup.home()).unwrap_or_else(|e| panic!("{e:#}"));
    std::fs::remove_dir_all(&helper).unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(setup.installed(), ["v1", ""]);

    // The start at login cannot be registered.
    ok(setup.install("v1").await);
    setup.service.state().refuses = true;
    let text = message(setup.install("v2 migrates").await);
    assert!(text.contains("cannot register"), "{text}");
    upgrade::clean(setup.home());
    setup.assert_back("v1");
}

/// The installing command itself was interrupted (an SSH connection that broke): the next one
/// starts from the old version, wherever the first one stopped.
#[tokio::test]
async fn an_interrupted_upgrade_is_undone_first() {
    let database = PathBuf::from("node").join("node.db");
    for applied in [false, true] {
        let setup = Setup::new();
        ok(setup.install("v1").await);
        setup.end_program();
        let mut interrupted =
            Upgrade::stage(setup.home(), &setup.files("v2")).unwrap_or_else(|e| panic!("{e:#}"));
        if applied {
            interrupted
                .apply(setup.home(), std::slice::from_ref(&database))
                .unwrap_or_else(|e| panic!("{e:#}"));
            migrate(setup.home());
            assert_eq!(setup.installed(), ["v2", "v2"]);
        }
        // The next version fails too: what comes back is v1 with its database, not v2's.
        let text = message(setup.install("v3 fails").await);
        assert!(text.contains("It runs again"), "{text}");
        setup.assert_back("v1");
    }
}

/// The new version became ready when the command had already given up: its database counts,
/// and the old one must not come back over it.
#[tokio::test]
async fn a_late_start_is_not_undone() {
    let setup = Setup::new();
    ok(setup.install("v1").await);
    let done = setup.install("v2 migrates late").await;
    // The fake never says it is ready, so the command reports a failure, but keeps v2.
    let text = message(done);
    assert!(text.contains("The new program stays"), "{text}");
    assert_eq!(setup.installed()[0], "v2 migrates late");
    assert_eq!(database_version(setup.home()), 99);
}

#[tokio::test]
async fn a_first_installation_that_fails_registers_nothing() {
    let setup = Setup::new();
    let text = message(setup.install("v1 fails").await);
    assert!(text.contains("the new version is broken"), "{text}");
    assert!(text.contains("Nothing starts at login"), "{text}");
    assert!(!setup.service.state().registered);
    assert!(!setup.service.runs());
    assert!(!upgrade::undecided(setup.home()));
    // Once solved, it works.
    ok(setup.install("v1").await);
}

/// The installed program itself runs `install` (after a change of the configuration).
#[tokio::test]
async fn the_installed_program_only_restarts() {
    let setup = Setup::new();
    ok(setup.install("v1").await);
    setup.service.started();
    upgrade::clean(setup.home());
    let done = ok(setup.installer().install(&[], None, false).await);
    assert!(!done.upgraded);
    assert_eq!(setup.service.started(), ["v1"]);
    setup.assert_back("v1");
}

/// The program itself says whether a job is being prepared or runs, when it is asked to stop.
#[tokio::test]
async fn running_jobs_are_not_interrupted_unless_forced() {
    for program in [NODE, HUB] {
        let setup = Setup::with(program);
        ok(setup.install("v1").await);
        upgrade::clean(setup.home());
        setup.service.jobs.store(1, Ordering::SeqCst);
        setup.service.calls();
        let refused = setup.install("v2").await;
        let code = refused.as_ref().err().map(Failure::code);
        assert_eq!(code.as_deref(), Some("conflict"));
        assert!(message(refused).contains("1 job(s) run on this machine"));
        assert!(message(setup.installer().uninstall(false).await).contains("--force"));
        assert_eq!(setup.service.calls(), [""; 0]);
        setup.assert_back("v1");

        let files = setup.files("v2");
        ok(setup.installer().install(&files, None, true).await);
        assert_eq!(setup.installed()[0], "v2");
        setup.service.jobs.store(0, Ordering::SeqCst);
        ok(setup.install("v3").await);
    }
}

/// A program that does not answer may be running jobs: it is not ended, and the request does
/// not stop it later.
#[tokio::test]
async fn a_program_that_does_not_answer_is_left_alone() {
    let mut setup = Setup::new();
    setup.service.deaf = true;
    ok(setup.install("v1").await);
    upgrade::clean(setup.home());
    setup.service.calls();
    assert!(message(setup.install("v2").await).contains("does not say"));
    assert_eq!(setup.service.calls(), [""; 0]);
    assert_eq!(take_stop_request(setup.home(), NODE), None);
    setup.assert_back("v1");
    let files = setup.files("v2");
    ok(setup.installer().install(&files, None, true).await);
}

/// Whatever fails once the program was stopped, it runs again afterwards.
#[tokio::test]
async fn every_failure_after_the_stop_starts_the_program_again() {
    // It cannot be ended.
    let setup = Setup::new();
    ok(setup.install("v1").await);
    upgrade::clean(setup.home());
    setup.service.state().stop_fails = 1;
    let text = message(setup.install("v2").await);
    assert!(text.contains("It runs again"), "{text}");
    setup.assert_back("v1");

    // An interrupted upgrade cannot be undone: its backup is no file here.
    setup.end_program();
    let database = PathBuf::from("node").join("node.db");
    let mut interrupted =
        Upgrade::stage(setup.home(), &setup.files("v2")).unwrap_or_else(|e| panic!("{e:#}"));
    interrupted
        .apply(setup.home(), std::slice::from_ref(&database))
        .unwrap_or_else(|e| panic!("{e:#}"));
    let log = setup.home().node_dir().join("node.db-wal");
    std::fs::create_dir(&log).unwrap_or_else(|e| panic!("{e}"));
    std::fs::write(log.join("x"), "").unwrap_or_else(|e| panic!("{e}"));
    setup.service.started();
    let text = message(setup.install("v3").await);
    assert!(text.contains("cannot restore"), "{text}");
    assert_eq!(setup.service.started(), ["v2"], "{text}");
    assert!(setup.service.runs());
    std::fs::remove_dir_all(&log).unwrap_or_else(|e| panic!("{e}"));

    // An interrupted upgrade was undone, but the new programs cannot be copied.
    let setup = Setup::new();
    ok(setup.install("v1").await);
    setup.end_program();
    let mut interrupted =
        Upgrade::stage(setup.home(), &setup.files("v2")).unwrap_or_else(|e| panic!("{e:#}"));
    interrupted
        .apply(setup.home(), &[database])
        .unwrap_or_else(|e| panic!("{e:#}"));
    let mut files = setup.files("v3");
    files[1].from = setup.dir.path().join("missing");
    let text = message(setup.installer().install(&files, None, false).await);
    assert!(text.contains("cannot copy"), "{text}");
    setup.assert_back("v1");

    // It stays registered, so it is still what the user has.
    setup.service.state().keeps = true;
    let text = message(setup.installer().uninstall(false).await);
    assert!(text.contains("runs again"), "{text}");
    setup.assert_back("v1");
}

/// The old token comes back with the old program.
#[tokio::test]
async fn a_failed_installation_keeps_the_old_token() {
    let setup = Setup::new();
    let file = setup.home().node_dir().join("node-token");
    let stored = || std::fs::read_to_string(&file).ok();
    let (old, new) = (NodeToken::generate(), NodeToken::generate());
    let files = setup.files("v1 fails");
    let failed = setup.installer().install(&files, Some(&old), false).await;
    assert!(failed.is_err());
    assert_eq!(stored(), None, "there was none");
    let files = setup.files("v1");
    ok(setup.installer().install(&files, Some(&old), false).await);
    let files = setup.files("v2 fails");
    let failed = setup.installer().install(&files, Some(&new), false).await;
    assert!(failed.is_err());
    assert_eq!(stored(), Some(old.expose().to_owned()));
}

/// What can never be registered is refused before anything is changed.
#[tokio::test]
async fn an_unusable_service_is_refused_first() {
    let setup = Setup::new();
    setup.service.state().unusable = true;
    assert!(setup.install("v1").await.is_err());
    assert_eq!(setup.service.calls(), [""; 0]);
    assert!(!setup.home().dir.join("bin").exists());
}

/// A program somebody started in a terminal is not stopped, and hub and node do not mix.
#[tokio::test]
async fn programs_started_by_hand_are_left_alone() {
    let setup = Setup::new();
    let (dir, file) = lock_of(setup.home(), NODE);
    let by_hand = DataDirLock::acquire(&dir, file).unwrap_or_else(|e| panic!("{e}"));
    let mut reporter = Reporter::starting(setup.home(), &[NODE], false);
    reporter.ready();
    assert!(message(setup.install("v1").await).contains("started by hand"));
    assert!(message(setup.installer().uninstall(false).await).contains("started by hand"));
    drop(by_hand);

    let (dir, file) = lock_of(setup.home(), HUB);
    let hub = DataDirLock::acquire(&dir, file).unwrap_or_else(|e| panic!("{e}"));
    assert!(message(setup.install("v1").await).contains("the hub runs"));
    drop(hub);
    assert_eq!(setup.service.calls(), [""; 0]);

    let setup = Setup::with(HUB);
    let (dir, file) = lock_of(setup.home(), NODE);
    let node = DataDirLock::acquire(&dir, file).unwrap_or_else(|e| panic!("{e}"));
    assert!(message(setup.install("v1").await).contains("node uninstall"));
    drop(node);
}

/// The hub's upgrade covers both databases.
#[tokio::test]
async fn the_hub_with_its_local_node() {
    let setup = Setup::with(HUB);
    let hub_db = setup.home().dir.join(HUB_DB_FILE_NAME);
    std::fs::write(&hub_db, "the hub's").unwrap_or_else(|e| panic!("{e}"));
    ok(setup.install("v1").await);
    let text = message(setup.install("v2 migrates fails").await);
    assert!(text.contains("It runs again"), "{text}");
    setup.assert_back("v1");
    let hub = std::fs::read_to_string(&hub_db);
    assert_eq!(hub.ok().as_deref(), Some("the hub's"));
    let (changed, _) = ok(setup.installer().uninstall(false).await);
    assert!(changed);
    assert_eq!(read_status(setup.home(), HUB), None);
}

#[tokio::test]
async fn one_installation_at_a_time() {
    let setup = Setup::new();
    let _other = DataDirLock::acquire(&setup.home().dir, INSTALL_LOCK_FILE_NAME)
        .unwrap_or_else(|e| panic!("{e}"));
    assert!(message(setup.install("v1").await).contains("another command"));
}

#[test]
fn tokens_are_read_from_a_file() {
    let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
    let file = dir.path().join("t");
    let token = NodeToken::generate();
    std::fs::write(&file, format!("{}\r\n", token.expose())).unwrap_or_else(|e| panic!("{e}"));
    let read = ok(read_token(&file));
    assert_eq!(read.expose(), token.expose());
    std::fs::write(&file, "secret stuff").unwrap_or_else(|e| panic!("{e}"));
    let text = message(read_token(&file));
    assert!(!text.contains("secret"), "{text}");
    assert!(message(read_token(&dir.path().join("none"))).contains("cannot read"));
}
