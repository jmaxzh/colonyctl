//! The commands. Each returns the process's exit code on success (0, or 9 for a `wait`
//! that timed out) or a [`Failure`], whose exit code is fixed by its API error code
//! (`docs/api.md` §8).

pub mod doctor;
pub mod jobs;
pub mod local;

use std::sync::Arc;

use rmcp::ServiceExt;

use crate::cli::{Cli, Command, NodeCommand};
use crate::failure::Failure;
use crate::home::Home;
use crate::identity::Environment;
use crate::mcp::{ClientSource, ColonyMcp};
use crate::output::Output;

/// Runs the command `cli` names.
pub async fn run(cli: Cli, env: Environment) -> Result<u8, Failure> {
    let out = Output { json: cli.json };
    match cli.command {
        Command::Up(args) if args.install => Err(not_yet("up --install", "M2")),
        Command::Up(_) => local::up(&Home::locate()?, out).await,
        Command::Node { command } => match command {
            NodeCommand::Run => local::node_run(&Home::locate()?, out).await,
            NodeCommand::Install(_) => Err(not_yet("node install", "M2")),
            NodeCommand::Drain(_) => Err(not_yet("node drain", "M2")),
            NodeCommand::Forget(_) => Err(not_yet("node forget", "M2")),
        },
        Command::Init(args) => local::init(&Home::locate()?, args, out),
        Command::Doctor => doctor::doctor(&Home::locate()?, out).await,
        Command::Board => jobs::board_link(&Home::locate()?.api_client()?, out).await,
        Command::Mcp => serve_mcp(env).await,
        Command::Dispatch(args) => {
            // Refuse before touching the data directory.
            env.refuse_inside_job()?;
            let client = Home::locate()?.api_client()?;
            jobs::dispatch(&client, &env, *args, out).await
        }
        Command::Wait(args) => jobs::wait(&Home::locate()?.api_client()?, args, out).await,
        Command::Stop(args) => {
            let client = Home::locate()?.api_client()?;
            jobs::stop_or_cancel(&client, &env, args, "stop", out).await
        }
        Command::Cancel(args) => {
            let client = Home::locate()?.api_client()?;
            jobs::stop_or_cancel(&client, &env, args, "cancel", out).await
        }
        Command::Status(args) => jobs::status(&Home::locate()?.api_client()?, args, out).await,
        Command::Logs(args) => jobs::logs(&Home::locate()?.api_client()?, args, out).await,
        Command::Down(_) => Err(not_yet("down", "it comes with `up --install` in M2")),
        Command::Label(_) => Err(not_yet("label", "a later milestone")),
        Command::Exp(_) => Err(not_yet("exp", "M3")),
        Command::Reprocess(_) => Err(not_yet("reprocess", "a later milestone")),
        Command::Purge(_) => Err(not_yet("purge", "a later milestone")),
        Command::SelfUpdate(_) => Err(not_yet("self-update", "M2")),
    }
}

/// The failure of a command that a later milestone adds (`invalid_request`, exit 2).
pub fn not_yet(command: &str, when: &str) -> Failure {
    Failure::invalid(
        None,
        format!("`colonyctl {command}` is not available yet ({when})"),
    )
}

/// `colonyctl mcp`: serves the tools on stdin and stdout until the client disconnects.
async fn serve_mcp(env: Environment) -> Result<u8, Failure> {
    let clients: ClientSource = Arc::new(|| Home::locate()?.api_client());
    let server = ColonyMcp::new(clients, env);
    let service = server
        .serve(rmcp::transport::stdio())
        .await
        .map_err(|e| Failure::internal(format!("the MCP session did not start: {e}")))?;
    service
        .waiting()
        .await
        .map_err(|e| Failure::internal(format!("the MCP server failed: {e}")))?;
    Ok(0)
}
