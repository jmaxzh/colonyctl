//! Managing nodes (ADR 0025, `docs/api.md` §3): registering them, their tokens, draining
//! and forgetting them.

use colonyctl_protocol::api::{
    AddNodeResponse, ErrorDetail, ForgetNodeResponse, NodeActionResponse,
};
use colonyctl_protocol::domain::Outcome;
use colonyctl_protocol::ids::NodeName;
use colonyctl_protocol::node::auth::NodeToken;
use colonyctl_protocol::node::{RejectCode, Rejected};
use rusqlite::{Connection, OptionalExtension, params};

use crate::core::{Core, Effects, Fail, NodeLive, Outgoing};
use crate::hub::LOCAL_NODE_NAME;
use crate::store::{self, Ending};
use crate::util::now_ms;
use crate::{HubError, sched, views};

fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

fn name_error(name: &NodeName) -> Option<String> {
    (!valid_name(name.as_str()))
        .then(|| format!("invalid node name `{name}`: use 1-64 letters, digits, `.`, `_` or `-`"))
}

/// Revokes every token of `node`; returns their ids.
fn revoke_tokens(tx: &Connection, node: &str, now: i64) -> Result<Vec<String>, Fail> {
    let mut stmt =
        tx.prepare("SELECT token_id FROM node_tokens WHERE node = ?1 AND revoked_at_ms IS NULL")?;
    let revoked = stmt
        .query_map([node], |r| r.get(0))?
        .collect::<Result<Vec<String>, _>>()?;
    tx.execute(
        "UPDATE node_tokens SET revoked_at_ms = ?2 WHERE node = ?1 AND revoked_at_ms IS NULL",
        params![node, now],
    )?;
    Ok(revoked)
}

fn insert_token(tx: &Connection, node: &str, token: &NodeToken, now: i64) -> Result<(), Fail> {
    tx.execute(
        "INSERT INTO node_tokens (token_id, node, created_at_ms) VALUES (?1, ?2, ?3)",
        params![token.id().as_str(), node, now],
    )?;
    Ok(())
}

/// Ends `node`'s connection, if it has one, with `auth_failed`: its token no longer works.
fn disconnect(live: &NodeLive, message: &str) {
    if let Some(conn) = &live.conn {
        let _ = conn.tx.send(Outgoing::Close(Rejected {
            code: RejectCode::AuthFailed,
            message: message.into(),
            retry_after_s: None,
        }));
    }
}

/// Creates the node `name` if it is unknown and gives it a new token, revoking the previous
/// one ([`crate::HubHandle::provision_node`]).
pub(crate) fn provision(core: &Core, name: &NodeName) -> Result<NodeToken, HubError> {
    if let Some(problem) = name_error(name) {
        return Err(HubError::InvalidOptions(problem));
    }
    let token = NodeToken::generate();
    let now = now_ms();
    let node = name.as_str();
    let revoked = core
        .write(|tx, fx| {
            tx.execute(
                "INSERT INTO nodes (name, local, created_at_ms) VALUES (?1, ?2, ?3) ON CONFLICT (name) DO NOTHING",
                params![node, i64::from(node == LOCAL_NODE_NAME), now],
            )?;
            let revoked = revoke_tokens(tx, node, now)?;
            insert_token(tx, node, &token, now)?;
            store::log_event(tx, "node", node, "provisioned", None, now)?;
            fx.nodes.insert(node.to_owned());
            Ok(revoked)
        })
        .map_err(crate::startup::db_fail)?;
    core.node_keys
        .replace(&revoked, Some((token.id().as_str(), token.auth_key())))?;
    if !revoked.is_empty()
        && let Some(live) = core.live().get(node)
    {
        disconnect(live, "the node's token was replaced");
    }
    Ok(token)
}

/// `POST /api/v1/nodes`: registers a node. A name in use is refused, so that a second
/// machine cannot take over the first one's by mistake; a forgotten name starts afresh.
pub(crate) fn add(core: &Core, name: &NodeName) -> Result<AddNodeResponse, Fail> {
    if let Some(problem) = name_error(name) {
        return Err(Fail::invalid(Some("name"), problem));
    }
    let in_use = |message: String| Fail::api(ErrorDetail::Conflict { job: None }, message);
    if name.as_str() == LOCAL_NODE_NAME {
        return Err(in_use(format!(
            "`{LOCAL_NODE_NAME}` is the hub's own node, which `colonyctl up` registers itself"
        )));
    }
    let token = NodeToken::generate();
    let now = now_ms();
    let node = name.as_str();
    core.write(|tx, fx| {
        // What the forgotten machine reported says nothing about the new one.
        let added = tx.execute(
            "INSERT INTO nodes (name, local, created_at_ms) VALUES (?1, 0, ?2)
             ON CONFLICT (name) DO UPDATE SET
                 enabled = 1, draining = 0, forgotten_at_ms = NULL, instance_id = NULL, boot_id = NULL,
                 protocol_version = NULL, software_version = NULL, info_json = NULL,
                 clock_skew_ms = NULL, last_seen_at_ms = NULL, created_at_ms = excluded.created_at_ms
             WHERE nodes.forgotten_at_ms IS NOT NULL",
            params![node, now],
        )?;
        if added == 0 {
            return Err(in_use(format!(
                "a node named `{node}` is registered already (`colonyctl node forget {node}` first \
                 to register it again)"
            )));
        }
        insert_token(tx, node, &token, now)?;
        store::log_event(tx, "node", node, "added", None, now)?;
        fx.nodes.insert(node.to_owned());
        fx.kick = true;
        // Before the commit: a node without a working token could not be added again.
        core.node_keys
            .replace(&[], Some((token.id().as_str(), token.auth_key())))
            .map_err(|e| Fail::Other(format!("cannot store the node's key: {e}")))
    })?;
    // Nor does what the hub remembers of it (quotas read at the hub's start).
    core.live().remove(node);
    Ok(AddNodeResponse {
        node: name.clone(),
        token: token.expose().to_owned(),
    })
}

/// `(local, forgotten)` of a node.
fn flags(tx: &Connection, node: &str) -> Result<(bool, bool), Fail> {
    tx.query_row(
        "SELECT local, forgotten_at_ms IS NOT NULL FROM nodes WHERE name = ?1",
        [node],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )
    .optional()?
    .ok_or_else(|| Fail::not_found("node", node))
}

/// `POST /api/v1/nodes/{name}/drain` and `/resume`: whether the node gets new jobs. Its
/// running jobs go on.
pub(crate) fn set_draining(
    core: &Core,
    node: &str,
    draining: bool,
) -> Result<NodeActionResponse, Fail> {
    let now = now_ms();
    let changed = core.write(|tx, fx| {
        if flags(tx, node)?.1 {
            return Err(Fail::not_found("node", node));
        }
        let changed = tx.execute(
            "UPDATE nodes SET draining = ?2 WHERE name = ?1 AND draining <> ?2",
            params![node, draining],
        )? > 0;
        if changed {
            let kind = if draining { "draining" } else { "resumed" };
            store::log_event(tx, "node", node, kind, None, now)?;
            fx.nodes.insert(node.to_owned());
            fx.kick = true;
        }
        Ok(changed)
    })?;
    let view = core
        .read(|conn| views::node(core, conn, node))?
        .ok_or_else(|| Fail::not_found("node", node))?;
    Ok(NodeActionResponse {
        node: view,
        changed,
    })
}

/// `POST /api/v1/nodes/{name}/forget`: revokes the node's token and stops offering it jobs.
/// Its history stays. Nothing can arrive from it any more, so its attempts end as `lost`
/// now, and so do queued jobs only it could run, with an explanation.
pub(crate) fn forget(core: &Core, name: &str) -> Result<ForgetNodeResponse, Fail> {
    let now = now_ms();
    let revoked = core.write(|tx, fx| {
        let (local, forgotten) = flags(tx, name)?;
        if local {
            return Err(Fail::invalid(
                Some("name"),
                "the hub's own node cannot be forgotten; `colonyctl node drain` keeps jobs off it",
            ));
        }
        if forgotten {
            return Ok(None);
        }
        give_up(core, tx, fx, name, now)?;
        // Jobs that named this node, and those it could still run: others are not this
        // command's business.
        let mut concerned = Vec::new();
        for job in store::queued_jobs(tx)? {
            if job.target_node.as_deref() == Some(name) || sched::any_eligible_node(core, tx, &job)?
            {
                concerned.push(job);
            }
        }
        let revoked = revoke_tokens(tx, name, now)?;
        tx.execute(
            "UPDATE nodes SET enabled = 0, forgotten_at_ms = ?2, draining = 0, online_since_ms = NULL,
                    accepts_new_work = 0, paused_reason = NULL
             WHERE name = ?1",
            params![name, now],
        )?;
        store::log_event(tx, "node", name, "forgotten", None, now)?;
        for job in concerned {
            if sched::any_eligible_node(core, tx, &job)? {
                continue;
            }
            let error = if job.target_node.as_deref() == Some(name) {
                format!("the job was to run on node `{name}`, which was forgotten")
            } else {
                format!("no node can run the job any more: node `{name}` was forgotten")
            };
            let ending = Ending {
                error: Some(error),
                ..Ending::default()
            };
            store::finish_job(tx, fx, job.id, Outcome::InfraError, &ending, now)?;
        }
        fx.nodes.insert(name.to_owned());
        fx.kick = true;
        Ok(Some(revoked))
    })?;
    if let Some(revoked) = &revoked {
        // The token is refused already (`node_tokens`); the key goes with it.
        if let Err(e) = core.node_keys.replace(revoked, None) {
            tracing::warn!(node = name, error = %e, "cannot remove the forgotten node's key");
        }
        if let Some(live) = core.live().remove(name) {
            disconnect(&live, "the node was forgotten on the hub");
        }
    }
    Ok(ForgetNodeResponse {
        node: NodeName::new(name),
        changed: revoked.is_some(),
    })
}

/// Ends everything the hub still expects from a node that will never report again, as for a
/// node that stays offline beyond `lost_after_s` ([`sched::tick`]).
fn give_up(
    core: &Core,
    tx: &Connection,
    fx: &mut Effects,
    node: &str,
    now: i64,
) -> Result<(), Fail> {
    let pending = store::reconcile_pending(tx)?;
    if let Some(pending) = pending.iter().find(|p| p.node == node) {
        sched::record_reported_attempts(core, tx, fx, pending, now)?;
    }
    for attempt in store::live_attempts(tx, node)? {
        store::end_attempt_unreported(tx, fx, &attempt, store::Unreported::NodeForgotten, now)?;
    }
    store::give_up_reconcile_pending(core, tx, fx, node, now)?;
    Ok(())
}
