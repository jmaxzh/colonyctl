//! `fake-codex`: a scripted stand-in for the `codex` executable in colonyctl's tests.
//!
//! Status: M1a scaffolding. It answers `--version`; the `app-server` JSON-RPC protocol
//! (as far as the Codex runtime uses it) is added together with the runtime. It reads its
//! scenario from `fake-codex.json` in `CODEX_HOME` (see the crate documentation).

use std::process::ExitCode;

use colonyctl_testkit::FAKE_CODEX_VERSION;

fn main() -> ExitCode {
    match std::env::args().nth(1).as_deref() {
        Some("--version") => {
            println!("codex-cli {FAKE_CODEX_VERSION}");
            ExitCode::SUCCESS
        }
        _ => {
            eprintln!("fake-codex: only `--version` is implemented yet");
            ExitCode::from(2)
        }
    }
}
