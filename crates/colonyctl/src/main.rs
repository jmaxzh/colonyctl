//! The `colonyctl` command: one binary that holds the CLI, the MCP server (stdio) and the
//! hub and node programs as subcommands (architecture §12, `docs/api.md` §8,
//! `docs/development.md` §3).
//!
//! The binary is thin wiring: `up` and `node run` start the hub and the node through
//! their entry points (`colonyctl_hub::Hub::start`, `colonyctl_node::Node::start`); the
//! other commands and the MCP server call the hub's HTTP API on `127.0.0.1`. Logs go to
//! stderr, so stdout carries only results (and the MCP protocol).

#![forbid(unsafe_code)]

mod cli;
mod client;
mod commands;
mod failure;
mod home;
mod identity;
mod mcp;
mod output;

use std::process::ExitCode;
use std::time::Duration;

use clap::Parser;
use tracing_subscriber::EnvFilter;

use crate::cli::{Cli, Command, NodeCommand};
use crate::failure::Failure;
use crate::identity::Environment;
use crate::output::Output;

fn main() -> ExitCode {
    let mut cli = match Cli::try_parse() {
        Ok(cli) => cli,
        Err(e) => return usage_error(&e),
    };
    cli.json = cli.wants_json();
    init_logging(&cli.command);
    let out = Output { json: cli.json };
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(e) => {
            out.print_failure(&Failure::internal(format!("cannot start the runtime: {e}")));
            return ExitCode::from(1);
        }
    };
    let result = runtime.block_on(commands::run(cli, Environment::capture()));
    // Do not wait for a blocked stdin read (the MCP transport) when leaving.
    runtime.shutdown_timeout(Duration::from_secs(1));
    match result {
        Ok(code) => ExitCode::from(code),
        Err(failure) => {
            out.print_failure(&failure);
            ExitCode::from(failure.exit_code())
        }
    }
}

/// A command line clap cannot parse. With `--json` anywhere on it, the failure is the
/// usual `ApiError` JSON (`invalid_request`, exit 2, api §8); help and version requests
/// and everything else are printed by clap as usual.
fn usage_error(error: &clap::Error) -> ExitCode {
    use clap::error::ErrorKind;
    let informational = matches!(
        error.kind(),
        ErrorKind::DisplayHelp
            | ErrorKind::DisplayVersion
            | ErrorKind::DisplayHelpOnMissingArgumentOrSubcommand
    );
    if !informational && std::env::args().skip(1).any(|a| a == "--json") {
        let message = error.render().to_string();
        let message = message.trim().trim_start_matches("error: ").to_owned();
        Output { json: true }.print_failure(&Failure::invalid(None, message));
        return ExitCode::from(2);
    }
    let _ = error.print();
    ExitCode::from(u8::try_from(error.exit_code()).unwrap_or(2))
}

/// Logs to stderr: `RUST_LOG` if set, otherwise `info` for the long-running programs and
/// `warn` for everything else.
fn init_logging(command: &Command) {
    let default = match command {
        Command::Up(_)
        | Command::Node {
            command: NodeCommand::Run,
        } => "info",
        _ => "warn",
    };
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new(default));
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .with_target(false)
        .try_init();
}
