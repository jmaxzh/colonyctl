//! Starting the hub or the node program at login, in the user's desktop session (ADR 0025):
//! a scheduled task on Windows ([`TaskScheduler`]), a LaunchAgent on macOS
//! ([`LaunchAgent`]). Nothing on Linux.
//!
//! [`Service`] is everything `colonyctl node install` and `colonyctl up --install` change
//! outside colonyctl's data directory; tests implement it themselves. The two
//! implementations build on every platform and reach the operating system only through
//! [`CommandRunner`], so tests check what would be registered without registering it.

use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use crate::{HOME_ENV_VAR, PlatformError};

/// The directory of the installed programs in the data directory.
pub const BIN_DIR_NAME: &str = "bin";

/// The directory of the log files in the data directory.
pub const LOG_DIR_NAME: &str = "logs";

/// The installed colonyctl.
pub const PROGRAM_FILE_NAME: &str = if cfg!(windows) {
    "colonyctl.exe"
} else {
    "colonyctl"
};

/// The installed launcher (Windows).
pub const LAUNCHER_FILE_NAME: &str = "colonyctl-background.exe";

/// The lock the launcher holds in its program's directory ([`ServiceSpec::program_dir`])
/// while it runs.
pub const LAUNCHER_LOCK_FILE_NAME: &str = "launcher.lock";

/// The program that runs in the background.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackgroundProgram {
    /// The hub with its local node (`colonyctl up`).
    Hub,
    /// The node program (`colonyctl node run`).
    Node,
}

impl BackgroundProgram {
    /// `hub` or `node`.
    pub fn name(self) -> &'static str {
        match self {
            Self::Hub => "hub",
            Self::Node => "node",
        }
    }

    /// The program called `name`.
    pub fn from_name(name: &str) -> Option<Self> {
        match name {
            "hub" => Some(Self::Hub),
            "node" => Some(Self::Node),
            _ => None,
        }
    }

    /// The arguments colonyctl gets.
    pub fn arguments(self) -> &'static [&'static str] {
        match self {
            Self::Hub => &["up", "--background"],
            Self::Node => &["node", "run", "--background"],
        }
    }
}

/// What to start at login, for which data directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServiceSpec {
    program: BackgroundProgram,
    data_dir: PathBuf,
}

impl ServiceSpec {
    /// `program` on colonyctl's data directory `data_dir` (absolute).
    pub fn new(program: BackgroundProgram, data_dir: impl Into<PathBuf>) -> Self {
        Self {
            program,
            data_dir: data_dir.into(),
        }
    }

    /// The program.
    pub fn program(&self) -> BackgroundProgram {
        self.program
    }

    /// colonyctl's data directory.
    pub fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    /// Where the installed programs are: `<data dir>/bin`.
    pub fn bin_dir(&self) -> PathBuf {
        self.data_dir.join(BIN_DIR_NAME)
    }

    /// The installed colonyctl.
    pub fn program_path(&self) -> PathBuf {
        self.bin_dir().join(PROGRAM_FILE_NAME)
    }

    /// Where the program logs: `<data dir>/logs`.
    pub fn log_dir(&self) -> PathBuf {
        self.data_dir.join(LOG_DIR_NAME)
    }

    /// The program's own directory: the data directory for the hub, `node/` in it for the
    /// node.
    pub fn program_dir(&self) -> PathBuf {
        match self.program {
            BackgroundProgram::Hub => self.data_dir.clone(),
            BackgroundProgram::Node => self.data_dir.join("node"),
        }
    }

    /// What the program is called at the operating system: `<program>-<hash of the data
    /// directory>`, so that several data directories (another user's, one for development)
    /// do not replace each other's registration.
    pub fn id(&self) -> String {
        // FNV-1a: stable across versions, and nothing here needs a cryptographic hash.
        let mut hash = 0x811c_9dc5_u32;
        for byte in self.data_dir.to_string_lossy().to_lowercase().bytes() {
            hash = (hash ^ u32::from(byte)).wrapping_mul(0x0100_0193);
        }
        format!("{}-{hash:08x}", self.program.name())
    }
}

/// Starts a program at login and now, and ends it.
pub trait Service: Send + Sync {
    /// Whether the program can be registered at all, before anything is changed for it.
    fn check(&self) -> Result<(), PlatformError> {
        Ok(())
    }

    /// Whether the start at login is registered.
    fn registered(&self) -> Result<bool, PlatformError>;

    /// Registers the start at login, replacing an earlier registration. Starts nothing.
    fn register(&self) -> Result<(), PlatformError>;

    /// Removes the registration; fine when there is none. The program must have been stopped.
    fn unregister(&self) -> Result<(), PlatformError>;

    /// Starts the registered program now.
    fn start(&self) -> Result<(), PlatformError>;

    /// Ends the program and what starts it again; fine when it does not run. Its processes
    /// may take a moment longer to go: callers wait for the programs' locks.
    fn stop(&self) -> Result<(), PlatformError>;
}

/// The [`Service`] of this platform.
pub fn system_service(spec: ServiceSpec) -> Result<Box<dyn Service>, PlatformError> {
    imp::system_service(spec)
}

/// What a command printed (both streams) and its exit code.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandOutput {
    /// The exit code; `None` when a signal ended it.
    pub code: Option<i32>,
    /// What it printed.
    pub text: String,
}

impl CommandOutput {
    fn success(&self) -> bool {
        self.code == Some(0)
    }
}

/// Runs the operating system's commands.
pub trait CommandRunner: Send + Sync {
    /// Runs `program` with `args` to its end.
    fn run(&self, program: &str, args: &[&str]) -> io::Result<CommandOutput>;
}

/// Really runs them.
#[derive(Debug, Clone, Copy, Default)]
pub struct SystemCommands;

impl CommandRunner for SystemCommands {
    fn run(&self, program: &str, args: &[&str]) -> io::Result<CommandOutput> {
        let output = Command::new(program)
            .args(args)
            .stdin(Stdio::null())
            .output()?;
        let mut text = decode(&output.stdout);
        text.push_str(&decode(&output.stderr));
        Ok(CommandOutput {
            code: output.status.code(),
            text: text.trim().to_owned(),
        })
    }
}

/// The text a command printed: UTF-8, or on Windows the console's code page, in which
/// `schtasks` writes its (translated) messages.
fn decode(bytes: &[u8]) -> String {
    match std::str::from_utf8(bytes) {
        Ok(text) => text.to_owned(),
        Err(_) => imp::decode(bytes),
    }
}

fn run(
    runner: &dyn CommandRunner,
    program: &'static str,
    args: &[&str],
) -> Result<CommandOutput, PlatformError> {
    runner
        .run(program, args)
        .map_err(|source| PlatformError::Spawn {
            program: program.to_owned(),
            source,
        })
}

fn expect_success(
    runner: &dyn CommandRunner,
    program: &'static str,
    args: &[&str],
) -> Result<(), PlatformError> {
    let output = run(runner, program, args)?;
    if output.success() {
        return Ok(());
    }
    Err(failed(program, args, &output))
}

fn failed(program: &str, args: &[&str], output: &CommandOutput) -> PlatformError {
    let code = output
        .code
        .map_or("a signal".to_owned(), |code| format!("code {code}"));
    PlatformError::Command {
        command: format!("{program} {}", args.first().unwrap_or(&"")),
        problem: format!("ended with {code}: {}", output.text),
    }
}

fn xml_escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

const SCHTASKS: &str = "schtasks";

/// Windows: a scheduled task that starts `colonyctl-background.exe` when the user logs on.
pub struct TaskScheduler<R> {
    spec: ServiceSpec,
    /// The user's SID, as text.
    user: String,
    runner: R,
}

impl<R: CommandRunner> TaskScheduler<R> {
    /// The task for the user with the SID `user`.
    pub fn new(spec: ServiceSpec, user: impl Into<String>, runner: R) -> Self {
        Self {
            spec,
            user: user.into(),
            runner,
        }
    }

    fn task_name(&self) -> String {
        format!("colonyctl-{}", self.spec.id())
    }

    /// The task's definition: started by the user's logon, with the user's own token in
    /// their desktop session and without elevation, never twice, without a time limit (the
    /// default ends a task after 72 hours), also on battery, at normal priority (tasks run
    /// below it by default, and the agents would too). The task does not start itself again
    /// after a failure: the launcher does that for the program.
    fn definition(&self) -> String {
        let spec = &self.spec;
        let arguments = format!(
            "{} {}",
            quote_argument(&spec.data_dir.to_string_lossy()),
            spec.program.name()
        );
        format!(
            r#"<?xml version="1.0" encoding="UTF-16"?>
<Task version="1.4" xmlns="http://schemas.microsoft.com/windows/2004/02/mit/task">
  <RegistrationInfo>
    <Description>Starts the colonyctl {name} when you log on. Remove it with `colonyctl {remove}`.</Description>
  </RegistrationInfo>
  <Triggers>
    <LogonTrigger>
      <Enabled>true</Enabled>
      <UserId>{user}</UserId>
    </LogonTrigger>
  </Triggers>
  <Principals>
    <Principal id="Author">
      <UserId>{user}</UserId>
      <LogonType>InteractiveToken</LogonType>
      <RunLevel>LeastPrivilege</RunLevel>
    </Principal>
  </Principals>
  <Settings>
    <MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>
    <DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>
    <StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>
    <RunOnlyIfIdle>false</RunOnlyIfIdle>
    <ExecutionTimeLimit>PT0S</ExecutionTimeLimit>
    <Priority>5</Priority>
    <AllowStartOnDemand>true</AllowStartOnDemand>
    <Enabled>true</Enabled>
  </Settings>
  <Actions Context="Author">
    <Exec>
      <Command>{command}</Command>
      <Arguments>{arguments}</Arguments>
      <WorkingDirectory>{directory}</WorkingDirectory>
    </Exec>
  </Actions>
</Task>
"#,
            name = spec.program.name(),
            remove = match spec.program {
                BackgroundProgram::Hub => "down",
                BackgroundProgram::Node => "node uninstall",
            },
            user = xml_escape(&self.user),
            command = xml_escape(&spec.bin_dir().join(LAUNCHER_FILE_NAME).to_string_lossy()),
            arguments = xml_escape(&arguments),
            directory = xml_escape(&spec.data_dir.to_string_lossy()),
        )
    }
}

/// `text` as one argument of a Windows command line: quoted, with the backslashes at its end
/// doubled (they would escape the quote). Paths contain no quotes.
fn quote_argument(text: &str) -> String {
    let slashes = text.len() - text.trim_end_matches('\\').len();
    format!("\"{text}{}\"", "\\".repeat(slashes))
}

impl<R: CommandRunner> Service for TaskScheduler<R> {
    /// The Task Scheduler replaces `%NAME%` by a variable's value and cannot be told not to.
    fn check(&self) -> Result<(), PlatformError> {
        let path = self.spec.data_dir.to_string_lossy();
        if path.matches('%').count() < 2 {
            return Ok(());
        }
        Err(PlatformError::Command {
            command: "Task Scheduler".to_owned(),
            problem: format!(
                "reads `%...%` in a path as a variable, so nothing can be started from {path}; \
                 use another data directory (COLONYCTL_HOME)"
            ),
        })
    }

    fn registered(&self) -> Result<bool, PlatformError> {
        let name = self.task_name();
        Ok(run(&self.runner, SCHTASKS, &["/Query", "/TN", &name])?.success())
    }

    fn register(&self) -> Result<(), PlatformError> {
        self.check()?;
        let name = self.task_name();
        let file = self.spec.data_dir.join(format!("{name}.xml"));
        // `schtasks` reads UTF-16 with a byte order mark, whatever the path contains.
        let mut bytes = vec![0xff, 0xfe];
        bytes.extend(self.definition().encode_utf16().flat_map(u16::to_le_bytes));
        crate::write_private_file(&file, &bytes)?;
        let path = file.to_string_lossy();
        let created = expect_success(
            &self.runner,
            SCHTASKS,
            &["/Create", "/TN", &name, "/XML", &path, "/F"],
        );
        let _ = std::fs::remove_file(&file);
        created
    }

    fn unregister(&self) -> Result<(), PlatformError> {
        if !self.registered()? {
            return Ok(());
        }
        let name = self.task_name();
        expect_success(&self.runner, SCHTASKS, &["/Delete", "/TN", &name, "/F"])
    }

    fn start(&self) -> Result<(), PlatformError> {
        let name = self.task_name();
        expect_success(&self.runner, SCHTASKS, &["/Run", "/TN", &name])
    }

    fn stop(&self) -> Result<(), PlatformError> {
        let name = self.task_name();
        // It fails when the task does not run or does not exist, in the user's language only.
        run(&self.runner, SCHTASKS, &["/End", "/TN", &name]).map(|_| ())
    }
}

const LAUNCHCTL: &str = "launchctl";

/// How long launchd gives the program to stop before it kills it (`ExitTimeOut`).
const EXIT_TIMEOUT_S: u64 = 60;

/// macOS: a LaunchAgent in the user's graphical session.
pub struct LaunchAgent<R> {
    spec: ServiceSpec,
    /// `~/Library/LaunchAgents`.
    agents_dir: PathBuf,
    uid: u32,
    /// `PATH` for the program: launchd's own has only the system's directories.
    path: String,
    runner: R,
    /// The pause between two looks at what launchd does.
    pause: Duration,
}

impl<R: CommandRunner> LaunchAgent<R> {
    /// The agent of the user `uid`, whose definition goes into `agents_dir`; the program gets
    /// `path` as its `PATH`.
    pub fn new(
        spec: ServiceSpec,
        agents_dir: impl Into<PathBuf>,
        uid: u32,
        path: impl Into<String>,
        runner: R,
    ) -> Self {
        Self {
            spec,
            agents_dir: agents_dir.into(),
            uid,
            path: path.into(),
            runner,
            pause: Duration::from_secs(1),
        }
    }

    fn label(&self) -> String {
        format!("io.github.jmaxzh.colonyctl.{}", self.spec.id())
    }

    fn domain(&self) -> String {
        format!("gui/{}", self.uid)
    }

    fn target(&self) -> String {
        format!("{}/{}", self.domain(), self.label())
    }

    fn file(&self) -> PathBuf {
        self.agents_dir.join(format!("{}.plist", self.label()))
    }

    /// The agent's definition: started when it is loaded (at login), and again after it ended
    /// unexpectedly (with another code than 0), not throttled as background work, since the
    /// agents it starts are what the user waits for.
    fn definition(&self) -> String {
        let spec = &self.spec;
        let program = spec.program_path();
        let arguments = std::iter::once(program.to_string_lossy().into_owned())
            .chain(spec.program.arguments().iter().map(|a| (*a).to_owned()))
            .map(|a| format!("        <string>{}</string>\n", xml_escape(&a)))
            .collect::<String>();
        format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>{label}</string>
    <key>ProgramArguments</key>
    <array>
{arguments}    </array>
    <key>EnvironmentVariables</key>
    <dict>
        <key>{HOME_ENV_VAR}</key>
        <string>{directory}</string>
        <key>PATH</key>
        <string>{path}</string>
    </dict>
    <key>WorkingDirectory</key>
    <string>{directory}</string>
    <key>RunAtLoad</key>
    <true/>
    <key>KeepAlive</key>
    <dict>
        <key>SuccessfulExit</key>
        <false/>
    </dict>
    <key>ProcessType</key>
    <string>Interactive</string>
    <key>LimitLoadToSessionType</key>
    <string>Aqua</string>
    <key>ExitTimeOut</key>
    <integer>{EXIT_TIMEOUT_S}</integer>
</dict>
</plist>
"#,
            label = xml_escape(&self.label()),
            directory = xml_escape(&spec.data_dir.to_string_lossy()),
            path = xml_escape(&self.path),
        )
    }

    fn loaded(&self) -> Result<bool, PlatformError> {
        Ok(run(&self.runner, LAUNCHCTL, &["print", &self.target()])?.success())
    }
}

impl<R: CommandRunner> Service for LaunchAgent<R> {
    fn registered(&self) -> Result<bool, PlatformError> {
        Ok(self.file().is_file())
    }

    fn register(&self) -> Result<(), PlatformError> {
        crate::write_private_file(&self.file(), self.definition().as_bytes())
    }

    fn unregister(&self) -> Result<(), PlatformError> {
        let file = self.file();
        match std::fs::remove_file(&file) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => {
                Err(PlatformError::io("remove", file, e))
            }
            _ => Ok(()),
        }
    }

    fn start(&self) -> Result<(), PlatformError> {
        // A label the user once switched off stays off without this.
        expect_success(&self.runner, LAUNCHCTL, &["enable", &self.target()])?;
        let file = self.file();
        let file = file.to_string_lossy();
        let domain = self.domain();
        let args = ["bootstrap", domain.as_str(), &file];
        // Right after a stop, launchd may refuse for a moment.
        let mut tries = 5;
        loop {
            let output = run(&self.runner, LAUNCHCTL, &args)?;
            if output.success() || self.loaded()? {
                return Ok(());
            }
            tries -= 1;
            if tries == 0 {
                return Err(failed(LAUNCHCTL, &args, &output));
            }
            std::thread::sleep(self.pause);
        }
    }

    fn stop(&self) -> Result<(), PlatformError> {
        if !self.loaded()? {
            return Ok(());
        }
        let target = self.target();
        let args = ["bootout", target.as_str()];
        let output = run(&self.runner, LAUNCHCTL, &args)?;
        // It may answer before the program has ended, also with an error that says so.
        let deadline = Instant::now() + self.pause * (EXIT_TIMEOUT_S as u32 + 15);
        while self.loaded()? {
            if Instant::now() >= deadline {
                return Err(failed(LAUNCHCTL, &args, &output));
            }
            std::thread::sleep(self.pause);
        }
        Ok(())
    }
}

/// The `PATH` for a program launchd starts: this process's, and the usual places of
/// installed programs that it lacks (over SSH it has only the system's).
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn login_path(current: &str, home: &Path) -> String {
    let mut dirs: Vec<PathBuf> = std::env::split_paths(current)
        .filter(|dir| dir.is_absolute())
        .collect();
    for dir in [
        home.join(".local/bin"),
        PathBuf::from("/opt/homebrew/bin"),
        PathBuf::from("/usr/local/bin"),
    ] {
        if dir.is_dir() && !dirs.contains(&dir) {
            dirs.push(dir);
        }
    }
    let dirs: Vec<_> = dirs.iter().map(|dir| dir.to_string_lossy()).collect();
    dirs.join(":")
}

#[cfg(windows)]
mod imp {
    use windows_sys::Win32::Globalization::{CP_OEMCP, MultiByteToWideChar};

    use super::*;

    pub(super) fn system_service(spec: ServiceSpec) -> Result<Box<dyn Service>, PlatformError> {
        let user = crate::private_file::current_user_sid()?;
        Ok(Box::new(TaskScheduler::new(spec, user, SystemCommands)))
    }

    pub(super) fn decode(bytes: &[u8]) -> String {
        let Ok(len) = i32::try_from(bytes.len()) else {
            return String::new();
        };
        // One UTF-16 unit per byte is always enough.
        let mut wide = vec![0u16; bytes.len()];
        // SAFETY: both buffers are valid for the lengths given.
        let written = unsafe {
            MultiByteToWideChar(CP_OEMCP, 0, bytes.as_ptr(), len, wide.as_mut_ptr(), len)
        };
        String::from_utf16_lossy(&wide[..usize::try_from(written).unwrap_or(0)])
    }
}

#[cfg(target_os = "macos")]
mod imp {
    use super::*;

    pub(super) fn system_service(spec: ServiceSpec) -> Result<Box<dyn Service>, PlatformError> {
        let home = directories::BaseDirs::new()
            .map(|dirs| dirs.home_dir().to_path_buf())
            .ok_or(PlatformError::NoDataDir)?;
        // SAFETY: plain call that cannot fail.
        let uid = unsafe { libc::getuid() };
        let path = login_path(&std::env::var("PATH").unwrap_or_default(), &home);
        Ok(Box::new(LaunchAgent::new(
            spec,
            home.join("Library").join("LaunchAgents"),
            uid,
            path,
            SystemCommands,
        )))
    }

    pub(super) fn decode(bytes: &[u8]) -> String {
        String::from_utf8_lossy(bytes).into_owned()
    }
}

#[cfg(not(any(windows, target_os = "macos")))]
mod imp {
    use super::*;

    pub(super) fn system_service(_spec: ServiceSpec) -> Result<Box<dyn Service>, PlatformError> {
        Err(PlatformError::NoService)
    }

    pub(super) fn decode(bytes: &[u8]) -> String {
        String::from_utf8_lossy(bytes).into_owned()
    }
}

#[cfg(test)]
mod tests;
