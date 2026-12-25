//! Starting colonyctl and starting it again (see the crate documentation).

use std::io::{self, Write as _};
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::os::windows::process::CommandExt as _;
use std::path::PathBuf;
use std::process::{Command, ExitCode, Stdio};
use std::time::{Duration, Instant};

use colonyctl_platform::service::{BackgroundProgram, LAUNCHER_LOCK_FILE_NAME, ServiceSpec};
use colonyctl_platform::{DailyLog, DataDirLock, HOME_ENV_VAR};
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
    SetInformationJobObject,
};
use windows_sys::Win32::System::Threading::{CREATE_NO_WINDOW, GetCurrentProcess};

/// The first wait before colonyctl is started again; it doubles up to [`MAX_WAIT`].
const FIRST_WAIT: Duration = Duration::from_secs(2);

/// The longest wait before colonyctl is started again.
const MAX_WAIT: Duration = Duration::from_secs(300);

/// After a run this long, the next wait is [`FIRST_WAIT`] again.
const STABLE_AFTER: Duration = Duration::from_secs(300);

/// Runs colonyctl until it is asked to stop.
pub fn run() -> ExitCode {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    let spec = match args.as_slice() {
        [data_dir, program] => program
            .to_str()
            .and_then(BackgroundProgram::from_name)
            .map(|program| ServiceSpec::new(program, PathBuf::from(data_dir))),
        _ => None,
    };
    let Some(spec) = spec.filter(|spec| spec.data_dir().is_dir()) else {
        return ExitCode::from(2);
    };
    let mut log = DailyLog::new(spec.log_dir(), "launcher");
    let mut say = |text: String| {
        let _ = writeln!(log, "{} {text}", colonyctl_platform::logfile::utc_now());
        let _ = log.flush();
    };
    // One launcher per program; whoever stops it waits for this lock.
    let _lock = match DataDirLock::acquire(&spec.program_dir(), LAUNCHER_LOCK_FILE_NAME) {
        Ok(lock) => lock,
        Err(e) => {
            say(format!("not started: {e}"));
            return ExitCode::from(3);
        }
    };
    // Kept open until this process ends.
    let _job = match end_everything_with_this_process() {
        Ok(job) => job,
        Err(e) => {
            say(format!("not started: cannot create the job object: {e}"));
            return ExitCode::FAILURE;
        }
    };
    let program = spec.program_path();
    let mut wait = FIRST_WAIT;
    loop {
        let started = Instant::now();
        let ended = Command::new(&program)
            .args(spec.program().arguments())
            .env(HOME_ENV_VAR, spec.data_dir())
            .current_dir(spec.data_dir())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
            .and_then(|mut child| {
                say(format!(
                    "started {} (pid {})",
                    program.display(),
                    child.id()
                ));
                child.wait()
            });
        match ended {
            Ok(status) if status.success() => {
                say("colonyctl was asked to stop".to_owned());
                return ExitCode::SUCCESS;
            }
            Ok(status) => say(format!("colonyctl ended unexpectedly ({status})")),
            Err(e) => say(format!("cannot start {}: {e}", program.display())),
        }
        if started.elapsed() >= STABLE_AFTER {
            wait = FIRST_WAIT;
        }
        say(format!("starting it again in {} s", wait.as_secs()));
        std::thread::sleep(wait);
        wait = (wait * 2).min(MAX_WAIT);
    }
}

/// Puts this process into a new job object that ends all its processes when its last handle
/// closes. The returned handle is the only one: children cannot inherit it, so it closes when
/// this process ends, also when it is killed.
fn end_everything_with_this_process() -> io::Result<OwnedHandle> {
    // SAFETY: null attributes give an unnamed job with a handle that is not inheritable.
    let job = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
    if job.is_null() {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the handle is valid and owned by nothing else.
    let job = unsafe { OwnedHandle::from_raw_handle(job) };
    let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
    limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
    // SAFETY: `limits` is a valid structure of the class named, with its size.
    let ok = unsafe {
        SetInformationJobObject(
            job.as_raw_handle(),
            JobObjectExtendedLimitInformation,
            (&raw const limits).cast(),
            size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: both handles are valid; the pseudo handle of this process needs no closing.
    if unsafe { AssignProcessToJobObject(job.as_raw_handle(), GetCurrentProcess()) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(job)
}
