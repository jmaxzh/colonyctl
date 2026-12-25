//! `qarig-background <data directory> <node|hub>`: what the scheduled task of
//! `qarig node install` and `qarig up --install` starts on Windows (ADR 0025).
//!
//! A scheduled task that starts a console program shows its console window. This program has
//! none, and starts `qarig` (next to it, in the data directory's `bin/`) without one. It
//! puts itself into a job object that ends every process in it when it closes: ending this
//! program, in whatever way, ends qarig and every agent it started.
//!
//! It starts qarig again when it ends unexpectedly, waiting longer each time, and ends
//! itself when qarig ended with code 0, which it only does when it was asked to stop.
//!
//! The command line is a contract: the task may have been registered by another version.
//!
//! On macOS launchd does all of this, and on Linux qarig installs nothing.

#![cfg_attr(windows, windows_subsystem = "windows")]
#![warn(missing_docs)]

#[cfg(windows)]
mod launcher;

#[cfg(windows)]
fn main() -> std::process::ExitCode {
    launcher::run()
}

#[cfg(not(windows))]
fn main() -> std::process::ExitCode {
    eprintln!("qarig-background is only used on Windows");
    std::process::ExitCode::from(2)
}
