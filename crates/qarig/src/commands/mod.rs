//! The commands. Each returns the process's exit code on success (0, or 9 for a `wait`
//! that timed out) or a [`Failure`], whose exit code is fixed by its API error code
//! (`docs/api.md` §8).

pub mod doctor;
pub mod install;
pub mod jobs;
pub mod local;
pub mod nodes;

use std::sync::Arc;

use qarig_platform::service::BackgroundProgram;
use rmcp::ServiceExt;

use crate::cli::{Cli, Command, InstallArgs, NodeCommand};
use crate::failure::Failure;
use crate::home::Home;
use crate::identity::Environment;
use crate::mcp::{ClientSource, QarigMcp};
use crate::output::Output;

/// Runs the command `cli` names.
pub async fn run(cli: Cli, env: Environment) -> Result<u8, Failure> {
    let out = Output { json: cli.json };
    match cli.command {
        Command::Up(args) if args.install => {
            let install = InstallArgs {
                force: args.force,
                ..InstallArgs::default()
            };
            install::install(&Home::locate()?, BackgroundProgram::Hub, install, out).await
        }
        Command::Up(args) => local::up(&Home::locate()?, args, out).await,
        Command::Node { command } => match command {
            NodeCommand::Run(args) => local::node_run(&Home::locate()?, args.background, out).await,
            NodeCommand::Install(args) => {
                install::install(&Home::locate()?, BackgroundProgram::Node, args, out).await
            }
            NodeCommand::Uninstall(args) => {
                let home = Home::locate()?;
                install::uninstall(&home, BackgroundProgram::Node, args.force, out).await
            }
            NodeCommand::Add(args) => nodes::add(&Home::locate()?.api_client()?, args, out).await,
            NodeCommand::Drain(args) => {
                nodes::drain(&Home::locate()?.api_client()?, args, out).await
            }
            NodeCommand::Resume(args) => {
                nodes::resume(&Home::locate()?.api_client()?, args, out).await
            }
            NodeCommand::Forget(args) => {
                nodes::forget(&Home::locate()?.api_client()?, args, out).await
            }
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
        Command::Down(args) => {
            install::uninstall(&Home::locate()?, BackgroundProgram::Hub, args.force, out).await
        }
        Command::Report(args) => jobs::report(&Home::locate()?.api_client()?, args, out).await,
        Command::Review(args) => {
            let client = Home::locate()?.api_client()?;
            jobs::review(&client, &env, args, out).await
        }
        Command::Answer(args) => {
            let client = Home::locate()?.api_client()?;
            jobs::answer(&client, &env, args, out).await
        }
        Command::Message(args) => {
            let client = Home::locate()?.api_client()?;
            jobs::message(&client, &env, args, out).await
        }
        Command::Run(args) => {
            env.refuse_inside_job()?;
            let client = Home::locate()?.api_client()?;
            jobs::run(&client, &env, *args, out).await
        }
        Command::Continue(args) => {
            env.refuse_inside_job()?;
            let client = Home::locate()?.api_client()?;
            jobs::continue_job(&client, &env, *args, out).await
        }
        Command::Label(_) => Err(not_yet("label", "planned")),
        Command::Exp(_) => Err(not_yet("exp", "planned")),
        Command::Reprocess(_) => Err(not_yet("reprocess", "planned")),
        Command::Purge(_) => Err(not_yet("purge", "planned")),
        Command::SelfUpdate(_) => Err(not_yet("self-update", "planned for v0.1.0")),
    }
}

/// The failure of a command that a later milestone adds (`invalid_request`, exit 2).
pub fn not_yet(command: &str, when: &str) -> Failure {
    Failure::invalid(
        None,
        format!("`qarig {command}` is not available yet ({when})"),
    )
}

/// `qarig mcp`: serves the tools on stdin and stdout until the client disconnects.
async fn serve_mcp(env: Environment) -> Result<u8, Failure> {
    let clients: ClientSource = Arc::new(|| Home::locate()?.api_client());
    let mut server = QarigMcp::new(clients, env);
    if let Ok(home) = Home::locate() {
        server = server.with_downloads(home.dir.join(crate::reports::DOWNLOADS_DIR_NAME));
    }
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
