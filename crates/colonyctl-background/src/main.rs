//! `colonyctl-background <data directory> <node|hub>`: what the scheduled task of
//! `colonyctl node install` and `colonyctl up --install` starts on Windows (ADR 0025).
//!
//! A scheduled task that starts a console program shows its console window. This program has
//! none, and starts `colonyctl` (next to it, in the data directory's `bin/`) without one. It
//! puts itself into a job object that ends every process in it when it closes: ending this
//! program, in whatever way, ends colonyctl and every agent it started.
//!
//! It starts colonyctl again when it ends unexpectedly, waiting longer each time, and ends
//! itself when colonyctl ended with code 0, which it only does when it was asked to stop.
//!
//! The command line is a contract: the task may have been registered by another version.
//!
//! On macOS launchd does all of this, and on Linux colonyctl installs nothing.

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
    eprintln!("colonyctl-background is only used on Windows");
    std::process::ExitCode::from(2)
}
