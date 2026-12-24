//! The commands that manage the hub's nodes: `node add`, `node drain`, `node resume` and
//! `node forget` (`docs/api.md` §8). They are for people and scripts, not MCP tools.

use std::io::Write as _;
use std::path::Path;
use std::time::Duration;

use colonyctl_platform::create_private_file;
use colonyctl_protocol::api::{
    AddNodeRequest, AddNodeResponse, ForgetNodeResponse, NodeActionRequest, NodeActionResponse,
    NodeView,
};
use colonyctl_protocol::ids::NodeName;
use serde_json::json;

use crate::cli::{AddNodeArgs, DrainArgs, NodeNameArgs};
use crate::client::{ApiClient, REQUEST_TIMEOUT, decode};
use crate::commands::jobs::is_transient;
use crate::failure::Failure;
use crate::output::Output;

/// How often `node drain --wait` looks at the node.
const DRAIN_POLL: Duration = Duration::from_secs(1);

/// `colonyctl node add`: registers a node and writes its token to a new file only the
/// user can read. The token is never printed.
pub async fn add(client: &ApiClient, args: AddNodeArgs, out: Output) -> Result<u8, Failure> {
    let path = std::path::absolute(&args.token_file).map_err(|e| {
        Failure::invalid(
            Some("token-file"),
            format!("invalid path {}: {e}", args.token_file.display()),
        )
    })?;
    // Before the node is registered: the hub gives the token out only once.
    let mut file = create_private_file(&path).map_err(|e| {
        Failure::invalid(
            Some("token-file"),
            format!("cannot create the token file, which must not exist yet: {e}"),
        )
    })?;
    let request = AddNodeRequest { name: args.name };
    let added: Result<AddNodeResponse, Failure> = client
        .post(&["api", "v1", "nodes"], &request, REQUEST_TIMEOUT)
        .await
        .and_then(decode);
    let added = match added {
        Ok(added) => added,
        Err(failure) => {
            drop(file);
            remove(&path);
            return Err(failure);
        }
    };
    let written = file
        .write_all(added.token.as_bytes())
        .and_then(|()| file.sync_all());
    drop(file);
    if let Err(e) = written {
        remove(&path);
        return Err(Failure::internal(format!(
            "node `{0}` is registered, but its token could not be written to {1}: {e}. The token \
             is lost: run `colonyctl node forget {0}` and add the node again",
            added.node,
            path.display()
        )));
    }
    if out.json {
        out.print_json(&json!({ "node": added.node, "tokenFile": path }));
    } else {
        println!(
            "added node {}; its token is in {}\n\
             Copy that file to the machine as the node's token file, then delete it here.",
            added.node,
            path.display()
        );
    }
    Ok(0)
}

/// Removes the token file this command created.
fn remove(path: &Path) {
    if let Err(e) = std::fs::remove_file(path) {
        tracing::warn!("cannot remove {}: {e}", path.display());
    }
}

/// `colonyctl node drain`: no new jobs for the node; with `--wait`, returns once nothing
/// runs on it. The node stays draining also when the wait is interrupted.
pub async fn drain(client: &ApiClient, args: DrainArgs, out: Output) -> Result<u8, Failure> {
    let mut response = action(client, &args.name, "drain").await?;
    if args.wait {
        if response.node.running > 0 && !out.json {
            eprintln!(
                "waiting for {} running job(s) on {}",
                response.node.running, args.name
            );
        }
        while response.node.running > 0 {
            tokio::time::sleep(DRAIN_POLL).await;
            match view(client, &args.name).await {
                Ok(node) => response.node = node,
                // A restarting hub keeps the node draining.
                Err(failure) if is_transient(&failure) => tracing::warn!("{failure}; retrying"),
                Err(failure) => return Err(failure),
            }
            if !response.node.draining {
                return Err(Failure::new(
                    colonyctl_protocol::api::ErrorDetail::Conflict { job: None },
                    format!("node `{}` was resumed while waiting", args.name),
                ));
            }
        }
    }
    let text = match response.node.running {
        0 => format!("{} is draining; nothing runs on it", args.name),
        running => format!("{} is draining; {running} job(s) still run", args.name),
    };
    print(out, &response, &text)
}

/// `colonyctl node resume`: ends `drain`.
pub async fn resume(client: &ApiClient, args: NodeNameArgs, out: Output) -> Result<u8, Failure> {
    let response = action(client, &args.name, "resume").await?;
    let text = if response.changed {
        format!("{} takes new jobs again", args.name)
    } else {
        format!("{} was not draining", args.name)
    };
    print(out, &response, &text)
}

/// `colonyctl node forget`: revokes the node's token.
pub async fn forget(client: &ApiClient, args: NodeNameArgs, out: Output) -> Result<u8, Failure> {
    let value = client
        .post(
            &["api", "v1", "nodes", args.name.as_str(), "forget"],
            &NodeActionRequest::default(),
            REQUEST_TIMEOUT,
        )
        .await?;
    let response: ForgetNodeResponse = decode(value)?;
    let text = if response.changed {
        format!(
            "forgot {}: its token no longer works, and its history stays",
            args.name
        )
    } else {
        format!("{} was already forgotten", args.name)
    };
    print(out, &response, &text)
}

async fn action(
    client: &ApiClient,
    name: &NodeName,
    action: &str,
) -> Result<NodeActionResponse, Failure> {
    let value = client
        .post(
            &["api", "v1", "nodes", name.as_str(), action],
            &NodeActionRequest::default(),
            REQUEST_TIMEOUT,
        )
        .await?;
    decode(value)
}

async fn view(client: &ApiClient, name: &NodeName) -> Result<NodeView, Failure> {
    let nodes: Vec<NodeView> = decode(client.get(&["api", "v1", "nodes"], &[]).await?)?;
    nodes.into_iter().find(|n| n.name == *name).ok_or_else(|| {
        Failure::new(
            colonyctl_protocol::api::ErrorDetail::NotFound {
                entity: "node".to_owned(),
                id: name.to_string(),
            },
            format!("node `{name}` was forgotten while waiting"),
        )
    })
}

fn print<T: serde::Serialize>(out: Output, response: &T, text: &str) -> Result<u8, Failure> {
    if out.json {
        let value = serde_json::to_value(response)
            .map_err(|e| Failure::internal(format!("cannot encode the result: {e}")))?;
        out.print_json(&value);
    } else {
        println!("{text}");
    }
    Ok(0)
}
