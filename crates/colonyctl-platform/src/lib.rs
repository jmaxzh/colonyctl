//! Platform differences: data directories, process trees that die with their owner
//! (Windows Job Objects with kill-on-close, process groups elsewhere), interactive
//! session checks, autostart in the user's login session (M2) and the credential store.
//! This crate depends on nothing else in the workspace.
//!
//! Status: M1a in progress. See docs/architecture.md §7 and §11.
