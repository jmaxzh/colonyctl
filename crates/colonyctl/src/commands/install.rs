//! `node install`, `node uninstall`, `up --install` and `down`: the hub or the node program
//! in the background, started at login (ADR 0025, `docs/development.md` §4.4).
//!
//! What changes outside the data directory goes through [`Service`], so the tests run all of
//! this against one of their own.

pub mod upgrade;

use std::io::Read as _;
use std::path::PathBuf;
use std::time::Duration;

use anyhow::Context;
use colonyctl_hub::layout::DB_FILE_NAME as HUB_DB_FILE_NAME;
use colonyctl_node::inspect;
use colonyctl_node::layout::{DB_FILE_NAME as NODE_DB_FILE_NAME, NODE_DIR_NAME};
use colonyctl_platform::service::{
    BackgroundProgram, LAUNCHER_FILE_NAME, LAUNCHER_LOCK_FILE_NAME, PROGRAM_FILE_NAME, Service,
    ServiceSpec, system_service,
};
use colonyctl_platform::{DataDirLock, PlatformError, create_private_dir, write_private_file};
use colonyctl_protocol::api::ErrorDetail;
use colonyctl_protocol::node::auth::NodeToken;
use serde_json::json;
use tokio::time::Instant;

use crate::cli::InstallArgs;
use crate::failure::Failure;
use crate::home::Home;
use crate::output::Output;
use crate::program::{
    Held, ProgramStatus, State, StopRequest, lock_of, lock_state, read_status, remove_files,
    request_stop, stop_answer, withdraw_stop,
};
use upgrade::{NewFile, Upgrade};

/// Held while a command installs or uninstalls.
const INSTALL_LOCK_FILE_NAME: &str = "install.lock";

/// How long the steps may take.
#[derive(Debug, Clone, Copy)]
struct Times {
    /// For the program to answer whether it can stop.
    answer: Duration,
    /// For the program to stop when asked, before it is ended.
    stop: Duration,
    /// For an ended program's locks to be free.
    release: Duration,
    /// For a started program to write its first status.
    first_status: Duration,
    /// For a started program to be ready: it may migrate a large database.
    ready: Duration,
    /// Between two looks.
    poll: Duration,
}

impl Default for Times {
    fn default() -> Self {
        Self {
            answer: Duration::from_secs(15),
            stop: Duration::from_secs(45),
            release: Duration::from_secs(20),
            first_status: Duration::from_secs(30),
            ready: Duration::from_secs(180),
            poll: Duration::from_millis(200),
        }
    }
}

/// What `install` did.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Installed {
    /// Whether it replaced an installed program.
    upgraded: bool,
    status: ProgramStatus,
}

/// What an installation changed so far.
#[derive(Default)]
struct Changes {
    /// The programs and databases.
    new: Option<Upgrade>,
    /// The token file and what it held before, if it existed.
    token: Option<(PathBuf, Option<Vec<u8>>)>,
}

/// Why the program was not stopped.
enum NotStopped {
    /// It goes on as before.
    Declined(Failure),
    /// It may have stopped, or partly.
    Failed(anyhow::Error),
}

impl<E: Into<anyhow::Error>> From<E> for NotStopped {
    fn from(e: E) -> Self {
        Self::Failed(e.into())
    }
}

/// Installs and removes one program on one data directory.
struct Installer<'a> {
    home: &'a Home,
    spec: ServiceSpec,
    service: &'a dyn Service,
    times: Times,
}

fn conflict(message: impl Into<String>) -> Failure {
    Failure::new(ErrorDetail::Conflict { job: None }, message)
}

impl Installer<'_> {
    fn program(&self) -> BackgroundProgram {
        self.spec.program()
    }

    /// The databases the program uses, relative to the data directory.
    fn databases(&self) -> Vec<PathBuf> {
        let node = PathBuf::from(NODE_DIR_NAME).join(NODE_DB_FILE_NAME);
        match self.program() {
            BackgroundProgram::Hub => vec![PathBuf::from(HUB_DB_FILE_NAME), node],
            BackgroundProgram::Node => vec![node],
        }
    }

    /// Refuses when a program runs on the data directory that is not this one in the
    /// background. One started by hand is somebody's terminal, and is not stopped.
    fn refuse_others(&self) -> Result<(), Failure> {
        let held = |program| {
            let (dir, file) = lock_of(self.home, program);
            lock_state(&dir, file) == Held::Yes
        };
        let (hub, node) = (held(BackgroundProgram::Hub), held(BackgroundProgram::Node));
        match self.program() {
            BackgroundProgram::Node if hub => {
                return Err(conflict(
                    "the hub runs on this data directory, and it runs this machine's node itself",
                ));
            }
            BackgroundProgram::Hub if node && !hub => {
                return Err(conflict(
                    "a node program runs on this data directory, and the hub runs a node itself; \
                     stop it first (`colonyctl node uninstall` if it was installed)",
                ));
            }
            _ => {}
        }
        if !(hub || node) || self.running().is_some() {
            return Ok(());
        }
        Err(conflict(format!(
            "the {} already runs on this data directory, started by hand; stop it first \
                 (Ctrl+C where it runs)",
            self.program().name()
        )))
    }

    /// The status of the program if it runs in the background.
    fn running(&self) -> Option<ProgramStatus> {
        read_status(self.home, self.program())
            .filter(|status| status.background && status.is_running())
    }

    /// Asks the program that `status` describes whether it can stop without interrupting a job.
    /// If it can, it takes no new job from then on and stops.
    async fn ask_to_stop(&self, status: &ProgramStatus) -> Result<(), Failure> {
        let request = StopRequest::new(status.process(), true);
        request_stop(self.home, self.program(), &request)?;
        let mut deadline = Instant::now() + self.times.answer;
        let mut withdrawn = false;
        loop {
            match stop_answer(self.home, self.program(), &request) {
                Some(0) => return Ok(()),
                Some(jobs) => {
                    return Err(conflict(format!(
                        "{jobs} job(s) run on this machine and would be lost; wait for them with \
                         `colonyctl node drain <name> --wait` on the hub, or use --force"
                    )));
                }
                None if !status.is_running() => return Ok(()),
                None => {}
            }
            if Instant::now() >= deadline {
                // Not to be obeyed later. If it was taken just now, the answer is on its way.
                if withdrawn || withdraw_stop(self.home, self.program()) {
                    return Err(conflict(format!(
                        "the {} (pid {}) does not say whether jobs run here; --force stops it all \
                         the same",
                        self.program().name(),
                        status.pid
                    )));
                }
                withdrawn = true;
                deadline = Instant::now() + self.times.answer;
            }
            tokio::time::sleep(self.times.poll).await;
        }
    }

    /// Stops the program and returns the locks that keep it from starting again. It is asked
    /// to stop first, so that it ends its agents and its database in order. Without `force` it
    /// declines while jobs run, and then nothing has changed.
    async fn stop(&self, force: bool) -> Result<Vec<DataDirLock>, NotStopped> {
        let mut running = self.running();
        if !force {
            // One that is starting does not listen yet, but may take jobs in a moment.
            let deadline = Instant::now() + self.times.first_status;
            while running.as_ref().is_some_and(|s| s.state != State::Ready)
                && Instant::now() < deadline
            {
                tokio::time::sleep(self.times.poll).await;
                running = self.running();
            }
        }
        if let Some(status) = running.filter(|status| status.state == State::Ready) {
            if !force {
                self.ask_to_stop(&status)
                    .await
                    .map_err(NotStopped::Declined)?;
            } else if let Err(e) = request_stop(
                self.home,
                self.program(),
                &StopRequest::new(status.process(), false),
            ) {
                // A full disk, for example. It is ended below.
                tracing::warn!("cannot ask the program to stop: {e:#}");
            }
            let deadline = Instant::now() + self.times.stop;
            while status.is_running() && Instant::now() < deadline {
                tokio::time::sleep(self.times.poll).await;
            }
        }
        self.service.stop()?;
        create_private_dir(&self.home.node_dir())?;
        let mut wanted = vec![(self.spec.program_dir(), LAUNCHER_LOCK_FILE_NAME)];
        if self.program() == BackgroundProgram::Hub {
            wanted.push(lock_of(self.home, BackgroundProgram::Hub));
        }
        wanted.push(lock_of(self.home, BackgroundProgram::Node));
        let deadline = Instant::now() + self.times.release;
        let mut locks = Vec::new();
        for (dir, file) in wanted {
            loop {
                match DataDirLock::acquire(&dir, file) {
                    Ok(lock) => {
                        locks.push(lock);
                        break;
                    }
                    Err(PlatformError::Locked { .. }) if Instant::now() < deadline => {
                        tokio::time::sleep(self.times.poll).await;
                    }
                    Err(e) => {
                        let what = format!("the {} did not stop", self.program().name());
                        return Err(anyhow::Error::from(e).context(what).into());
                    }
                }
            }
        }
        self.forget_status();
        Ok(locks)
    }

    fn forget_status(&self) {
        remove_files(self.home, self.program());
        if self.program() == BackgroundProgram::Hub {
            remove_files(self.home, BackgroundProgram::Node);
        }
    }

    /// Starts the program and waits until it is ready; otherwise says why it is not.
    async fn start(&self) -> Result<ProgramStatus, String> {
        self.service.start().map_err(|e| e.to_string())?;
        let started = Instant::now();
        let mut runs = Vec::new();
        let mut why = None;
        loop {
            let status = read_status(self.home, self.program());
            if let Some(status) = &status {
                let alive = status.is_running();
                if alive && status.state == State::Ready {
                    return Ok(status.clone());
                }
                if !runs.contains(&status.process()) {
                    runs.push(status.process());
                }
                if let Some(error) = &status.last_error {
                    why = Some(error.message.clone());
                }
                // It is started again when it fails, which may help once, but not for good.
                let over = !alive || status.state == State::Failed;
                if runs.len() > 2 || (runs.len() == 2 && over) {
                    return Err(why.unwrap_or_else(|| "it ended while starting".to_owned()));
                }
            } else if started.elapsed() >= self.times.first_status {
                return Err(why.unwrap_or_else(|| no_sign(self.times.first_status)));
            }
            if started.elapsed() >= self.times.ready {
                return Err(why.unwrap_or_else(|| {
                    format!("it was not ready after {} s", self.times.ready.as_secs())
                }));
            }
            tokio::time::sleep(self.times.poll).await;
        }
    }

    /// Installs `files` (none: the installed program itself runs this), registers the start
    /// at login and starts the program; the way to upgrade as well.
    ///
    /// Once the program was stopped, every failure goes through [`Installer::put_back`], which
    /// starts it again.
    async fn install(
        &self,
        files: &[NewFile],
        token: Option<&NodeToken>,
        force: bool,
    ) -> Result<Installed, Failure> {
        let _lock = self.lock()?;
        self.service.check().map_err(anyhow::Error::from)?;
        let was_registered = self.service.registered().map_err(anyhow::Error::from)?;
        self.refuse_others()?;
        let earlier = Upgrade::read(self.home)?;
        let mut changes = Changes::default();
        if earlier.is_none() && !files.is_empty() {
            // The slow part, and one that can fail, while the program still runs.
            changes.new = Some(Upgrade::stage(self.home, files)?);
        }
        let why = match self.stop(force).await {
            Ok(locks) => {
                let changed = self.change(&mut changes, earlier, files, token);
                drop(locks);
                match changed {
                    Ok(()) => match self.start().await {
                        Ok(status) => return Ok(changes.installed(status)),
                        Err(why) => format!("the program did not become ready: {why}"),
                    },
                    Err(e) => format!("{e:#}"),
                }
            }
            Err(NotStopped::Declined(failure)) => {
                if let Some(new) = &changes.new {
                    new.discard(self.home);
                }
                return Err(failure);
            }
            Err(NotStopped::Failed(e)) => format!("{e:#}"),
        };
        match self.put_back(&changes, was_registered).await {
            Back::Ready(status) => Ok(changes.installed(status)),
            Back::Old(what) => Err(Failure::internal(format!("{why}. {what}"))),
        }
    }

    /// Everything that has to happen while no program uses the data directory.
    fn change(
        &self,
        changes: &mut Changes,
        earlier: Option<Upgrade>,
        files: &[NewFile],
        token: Option<&NodeToken>,
    ) -> anyhow::Result<()> {
        if let Some(earlier) = earlier {
            // The program may have become ready just before it was stopped.
            if upgrade::undecided(self.home) {
                tracing::warn!("putting back what an interrupted upgrade left behind");
                earlier.undo(self.home)?;
            }
            if !files.is_empty() {
                changes.new = Some(Upgrade::stage(self.home, files)?);
            }
        }
        if let Some(token) = token {
            let config = self.home.read_node_config()?.unwrap_or_default();
            let path = self.home.node_token_path(&config);
            changes.token = Some((path.clone(), std::fs::read(&path).ok()));
            write_private_file(&path, token.expose().as_bytes())?;
        }
        if let Some(new) = &mut changes.new {
            new.apply(self.home, &self.databases())?;
        }
        self.service
            .register()
            .context("cannot register the start at login")
    }

    /// The way out of an installation that failed after the program was stopped: undoes
    /// `changes` and starts the program again if it was registered.
    async fn put_back(&self, changes: &Changes, was_registered: bool) -> Back {
        let undone = self.undo(changes).await;
        let late = matches!(undone, Ok(Undone::Late));
        let (what, token) = match undone {
            Ok(Undone::Late) => (
                "The new program stays: it had taken over the database".to_owned(),
                None,
            ),
            Ok(Undone::All { token }) => (
                if changes.new.as_ref().is_some_and(Upgrade::applied) {
                    "The old program and its database were put back"
                } else {
                    "The program was not changed"
                }
                .to_owned(),
                token,
            ),
            Err(e) => (
                format!(
                    "Putting the old program and database back failed as well: {e:#}. Run the \
                     command again once that is solved: it starts with putting them back"
                ),
                None,
            ),
        };
        let token = token
            .map(|problem| format!(". The new token stays, since {problem}"))
            .unwrap_or_default();
        if !was_registered && !late {
            return Back::Old(match self.service.unregister() {
                Ok(()) => format!("{what}{token}. Nothing starts at login"),
                Err(e) => format!("{what}{token}. The start at login may remain: {e}"),
            });
        }
        match self.start().await {
            Ok(status) if late => Back::Ready(status),
            Ok(_) => Back::Old(format!("{what}{token}. It runs again")),
            Err(e) => Back::Old(format!("{what}{token}. It does not run: {e}")),
        }
    }

    /// Undoes `changes` while no program runs.
    async fn undo(&self, changes: &Changes) -> anyhow::Result<Undone> {
        let _locks = self.stop(true).await.map_err(|e| match e {
            NotStopped::Failed(e) => e,
            NotStopped::Declined(failure) => anyhow::anyhow!("{failure}"),
        })?;
        if let Some(new) = &changes.new {
            // Without the file it was ready after all, a moment too late. Its database counts.
            if new.applied() && !upgrade::undecided(self.home) {
                return Ok(Undone::Late);
            }
            new.undo(self.home)?;
        }
        let token = changes.token.as_ref().and_then(|(path, before)| {
            let restored = match before {
                Some(before) => write_private_file(path, before).map_err(anyhow::Error::from),
                None => std::fs::remove_file(path).map_err(anyhow::Error::from),
            };
            restored.err().map(|e| format!("{e:#}"))
        });
        Ok(Undone::All { token })
    }

    /// Stops the program and removes the start at login; the data stays. Returns whether
    /// there was anything to remove, and the jobs whose processes may still run.
    async fn uninstall(&self, force: bool) -> Result<(bool, Vec<u64>), Failure> {
        let registered = self.service.registered().map_err(anyhow::Error::from)?;
        if !registered && !self.home.node_dir().is_dir() {
            return Ok((false, Vec::new()));
        }
        let _lock = self.lock()?;
        self.refuse_others()?;
        let was_running = self.running().is_some();
        let removed = match self.stop(force).await {
            // The locks are released before the program is started again.
            Ok(_locks) => self.remove().await,
            Err(NotStopped::Declined(failure)) => return Err(failure),
            Err(NotStopped::Failed(e)) => Err(e),
        };
        match removed {
            Ok(left) => Ok((registered || was_running, left)),
            Err(e) if registered => Err(Failure::internal(match self.start().await {
                Ok(_) => format!("{e:#}. The program runs again and still starts at login"),
                Err(why) => format!("{e:#}. The program still starts at login; now: {why}"),
            })),
            Err(e) => Err(e.into()),
        }
    }

    async fn remove(&self) -> anyhow::Result<Vec<u64>> {
        let left = inspect::end_left_behind(&self.home.node_dir()).await?;
        if self.program() == BackgroundProgram::Hub {
            colonyctl_hub::end_left_behind_tunnels(&self.home.dir).await;
        }
        self.service.unregister()?;
        Ok(left)
    }

    fn lock(&self) -> Result<DataDirLock, Failure> {
        if !self.home.dir.is_dir() {
            create_private_dir(&self.home.dir).map_err(anyhow::Error::from)?;
        }
        DataDirLock::acquire(&self.home.dir, INSTALL_LOCK_FILE_NAME).map_err(|e| match e {
            PlatformError::Locked { .. } => {
                conflict("another command is installing or uninstalling colonyctl here")
            }
            e => anyhow::Error::from(e).into(),
        })
    }
}

impl Changes {
    fn installed(&self, status: ProgramStatus) -> Installed {
        Installed {
            upgraded: self.new.as_ref().is_some_and(Upgrade::replaces),
            status,
        }
    }
}

/// What undoing an installation did.
enum Undone {
    /// Everything is as before, except for the token if `token` says why not.
    All { token: Option<String> },
    /// Nothing: the new program was ready after all.
    Late,
}

/// How an installation that failed ended.
enum Back {
    /// What was there before is back; the text says how it is.
    Old(String),
    /// The new program is ready after all.
    Ready(ProgramStatus),
}

fn no_sign(waited: Duration) -> String {
    let hint = if cfg!(windows) {
        "; the scheduled task only runs while you are logged on to the desktop"
    } else {
        ""
    };
    format!("it gave no sign of life for {} s{hint}", waited.as_secs())
}

/// The programs next to the one that runs now, unless it is the installed one.
fn own_files(spec: &ServiceSpec) -> anyhow::Result<Vec<NewFile>> {
    let exe = std::env::current_exe().context("cannot find this program's file")?;
    let dir = exe.parent().context("this program has no directory")?;
    let same = |a: &std::path::Path, b: &std::path::Path| matches!((a.canonicalize(), b.canonicalize()), (Ok(a), Ok(b)) if a == b);
    if same(dir, &spec.bin_dir()) {
        return Ok(Vec::new());
    }
    let mut files = vec![NewFile {
        from: exe.clone(),
        name: PROGRAM_FILE_NAME.to_owned(),
    }];
    if cfg!(windows) {
        let launcher = dir.join(LAUNCHER_FILE_NAME);
        anyhow::ensure!(
            launcher.is_file(),
            "{LAUNCHER_FILE_NAME} is missing next to {}; it comes with colonyctl and starts it \
             in the background",
            exe.display()
        );
        files.push(NewFile {
            from: launcher,
            name: LAUNCHER_FILE_NAME.to_owned(),
        });
    }
    Ok(files)
}

/// The data directory's `program` at the operating system.
pub fn service_of(
    home: &Home,
    program: BackgroundProgram,
) -> Result<(ServiceSpec, Box<dyn Service>), PlatformError> {
    // Without a separator at its end, so that one directory has one registration.
    let dir: PathBuf = home.dir.components().collect();
    let spec = ServiceSpec::new(program, dir);
    Ok((spec.clone(), system_service(spec)?))
}

fn supported(
    home: &Home,
    program: BackgroundProgram,
) -> Result<(ServiceSpec, Box<dyn Service>), Failure> {
    service_of(home, program).map_err(|e| match e {
        PlatformError::NoService => Failure::invalid(
            None,
            format!(
                "colonyctl does not install itself on this platform; run `colonyctl {}`, for \
                 example from a systemd user service",
                match program {
                    BackgroundProgram::Hub => "up",
                    BackgroundProgram::Node => "node run",
                }
            ),
        ),
        e => anyhow::Error::from(e).into(),
    })
}

/// Reads a node token from a file, or from stdin for `-`.
fn read_token(from: &std::path::Path) -> Result<NodeToken, Failure> {
    let mut text = String::new();
    let (read, name) = if from.as_os_str() == "-" {
        let read = std::io::stdin().lock().take(4096).read_to_string(&mut text);
        (read, "stdin".to_owned())
    } else {
        let read = std::fs::File::open(from).and_then(|f| f.take(4096).read_to_string(&mut text));
        (read, from.display().to_string())
    };
    let invalid = |problem: String| Failure::invalid(Some("token-file"), problem);
    read.map_err(|e| invalid(format!("cannot read the node token from {name}: {e}")))?;
    text.trim()
        .parse()
        .map_err(|e| invalid(format!("{name} holds no node token: {e}")))
}

/// `colonyctl node install` and `colonyctl up --install`.
pub async fn install(
    home: &Home,
    program: BackgroundProgram,
    args: InstallArgs,
    out: Output,
) -> Result<u8, Failure> {
    let (spec, service) = supported(home, program)?;
    let other = match program {
        BackgroundProgram::Hub => BackgroundProgram::Node,
        BackgroundProgram::Node => BackgroundProgram::Hub,
    };
    let (_, other_service) = supported(home, other)?;
    if other_service.registered().map_err(anyhow::Error::from)? {
        return Err(conflict(match other {
            BackgroundProgram::Hub => {
                "the hub is installed on this data directory, and it runs this machine's node \
                 itself; there is no node to install"
            }
            BackgroundProgram::Node => {
                "a node is installed on this data directory, and the hub runs a node itself; run \
                 `colonyctl node uninstall` first"
            }
        }));
    }
    // A file that cannot be read would only show in the background.
    let node_config = home.read_node_config()?;
    if program == BackgroundProgram::Hub {
        home.read_hub_config()?;
    }
    let token = args.token_file.as_deref().map(read_token).transpose()?;
    if program == BackgroundProgram::Node && token.is_none() {
        let path = home.node_token_path(&node_config.clone().unwrap_or_default());
        if !path.is_file() {
            return Err(Failure::invalid(
                Some("token-file"),
                "this node has no token yet: run `colonyctl node add <name> --token-file <file>` \
                 on the hub, copy the file here and pass it with --token-file",
            ));
        }
    }
    let files = own_files(&spec)?;
    let installer = Installer {
        home,
        spec: spec.clone(),
        service: service.as_ref(),
        times: Times::default(),
    };
    let done = installer
        .install(&files, token.as_ref(), args.force)
        .await?;
    let name = program.name();
    if out.json {
        out.print_json(&json!({
            "program": name,
            "version": done.status.version,
            "upgraded": done.upgraded,
            "pid": done.status.pid,
            "dataDir": home.dir,
            "logDir": spec.log_dir(),
        }));
        return Ok(0);
    }
    println!(
        "{} the colonyctl {name} {} in {}. It runs now (pid {}) and starts when you log in.\n\
         Logs: {}",
        if done.upgraded {
            "upgraded"
        } else {
            "installed"
        },
        done.status.version,
        home.dir.display(),
        done.status.pid,
        spec.log_dir().display()
    );
    match program {
        BackgroundProgram::Hub => println!("`colonyctl board` prints a login link for the board."),
        BackgroundProgram::Node if node_config.is_none() => println!(
            "It runs no jobs yet: `colonyctl init` writes a starting {}; run `colonyctl node \
             install` again after changing it.",
            home.node_config_path().display()
        ),
        BackgroundProgram::Node => {}
    }
    Ok(0)
}

/// `colonyctl node uninstall` and `colonyctl down`.
pub async fn uninstall(
    home: &Home,
    program: BackgroundProgram,
    force: bool,
    out: Output,
) -> Result<u8, Failure> {
    let (spec, service) = supported(home, program)?;
    let installer = Installer {
        home,
        spec,
        service: service.as_ref(),
        times: Times::default(),
    };
    let (changed, left) = installer.uninstall(force).await?;
    if !left.is_empty() {
        let jobs: Vec<String> = left.iter().map(|job| format!("#{job}")).collect();
        tracing::warn!("processes of {} may still run", jobs.join(", "));
    }
    let name = program.name();
    if out.json {
        out.print_json(&json!({ "program": name, "changed": changed, "mayStillRun": left }));
    } else if changed {
        println!(
            "the colonyctl {name} is stopped and no longer starts when you log in; its data stays \
             in {}",
            home.dir.display()
        );
    } else {
        println!("the colonyctl {name} was not installed");
    }
    Ok(0)
}

#[cfg(test)]
mod tests;
