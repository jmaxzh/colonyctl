//! `fake-program`: stands in for `colonyctl` in tests of `colonyctl-background`. It does
//! nothing but write into its data directory (`COLONYCTL_HOME`) and wait.
//!
//! It appends its pid, start time, arguments and whether it has a console window to
//! `fake-program.log`, starts a grandchild that only waits (logged as well, `"child": true`),
//! and then does what `fake-program.json` says: `{"exit": <code>}` ends it with that code;
//! without `exit` it runs until the file `stop` appears and then ends with code 0. Nothing of
//! it runs longer than two minutes.

use std::io::Write as _;
use std::path::Path;
use std::process::{Command, ExitCode, Stdio};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

const LONGEST: Duration = Duration::from_secs(120);

fn main() -> ExitCode {
    let Some(home) = std::env::var_os("COLONYCTL_HOME") else {
        return ExitCode::from(2);
    };
    let home = Path::new(&home);
    let args: Vec<String> = std::env::args().skip(1).collect();
    let child = args.first().is_some_and(|a| a == "wait");
    let pid = std::process::id();
    let start = colonyctl_testkit::running_process(pid).map(|p| p.start_time);
    let entry = json!({
        "pid": pid, "startTime": start, "args": args, "child": child, "window": has_window(),
    });
    let log = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(home.join("fake-program.log"));
    if let Ok(mut log) = log {
        let _ = writeln!(log, "{entry}");
    }
    if child {
        std::thread::sleep(LONGEST);
        return ExitCode::SUCCESS;
    }
    if let Ok(exe) = std::env::current_exe() {
        let _ = Command::new(exe)
            .arg("wait")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn();
    }
    let scenario: Value = std::fs::read_to_string(home.join("fake-program.json"))
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default();
    if let Some(code) = scenario["exit"].as_u64() {
        return ExitCode::from(u8::try_from(code).unwrap_or(1));
    }
    let started = Instant::now();
    while started.elapsed() < LONGEST {
        if home.join("stop").exists() {
            return ExitCode::SUCCESS;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    ExitCode::FAILURE
}

#[cfg(windows)]
fn has_window() -> bool {
    // SAFETY: plain call without arguments.
    !unsafe { windows_sys::Win32::System::Console::GetConsoleWindow() }.is_null()
}

#[cfg(not(windows))]
fn has_window() -> bool {
    false
}
