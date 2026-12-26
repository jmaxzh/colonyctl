//! Platform differences: data directories, files readable only by the current user,
//! interactive session checks and process trees that die with their owner (Windows Job
//! Objects with kill-on-close, process groups elsewhere), and starting a program at login,
//! in the user's session.
//!
//! This crate depends on nothing else in the workspace. See `docs/architecture.md` §7
//! (execution semantics) and §11 (cross-platform).
//!
//! # Modules
//!
//! - [`paths`]: the data directory (`QARIG_HOME` or the platform default) and
//!   containment checks on resolved paths.
//! - [`lock`]: the exclusive lock that keeps a second hub or node program off a data
//!   directory.
//! - [`logfile`]: daily log files of programs in the background.
//! - [`private_file`]: the data directory and token files only the current user can
//!   read.
//! - [`session`]: whether the program runs in an interactive desktop session.
//! - [`process`]: process trees, process identities that survive pid reuse, attempt
//!   markers, and ending a recorded tree after a restart.
//! - [`service`]: starting the hub or the node program at login (Task Scheduler, launchd).
//! - [`system`]: the machine's boot id and free disk space.
//! - [`clock`]: judging ages without trusting one reading of the clock.

#![warn(missing_docs)]
#![deny(unsafe_op_in_unsafe_fn)]

pub mod clock;
pub mod console;
pub mod desktop;
mod error;
pub mod lock;
pub mod logfile;
pub mod paths;
pub mod private_file;
pub mod process;
pub mod service;
pub mod session;
pub mod system;

pub use clock::AgeClock;
pub use console::console_text;
pub use desktop::{KeepAwake, screen_locked};
pub use error::PlatformError;
pub use lock::DataDirLock;
pub use logfile::DailyLog;
pub use paths::{HOME_ENV_VAR, data_dir};
pub use private_file::{
    create_private_dir, create_private_file, is_private_file, write_private_file,
};
pub use process::{
    ATTEMPT_MARKER_ENV_VAR, AttemptMarker, ProcessIdentity, ProcessTree, RecordedLaunch,
    RecordedTree, kill_recorded_tree, process_identity, recorded_tree_alive,
};
pub use session::{interactive_session, session_id};
pub use system::{boot_id, free_disk_bytes};
