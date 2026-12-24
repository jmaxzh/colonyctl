//! Starting the hub ([`crate::Hub::start`]) and provisioning nodes.

use std::collections::HashMap;
use std::sync::Arc;

use colonyctl_platform::lock::HUB_LOCK_FILE_NAME;
use colonyctl_platform::{DataDirLock, create_private_dir};
use colonyctl_protocol::ids::{InstanceId, NodeName};
use colonyctl_protocol::node::auth::NodeToken;
use colonyctl_protocol::node::{RejectCode, Rejected};
use rusqlite::params;

use crate::core::{Core, CoreParts, Effects, Outgoing, wait_shutdown};
use crate::hub::{HubHandle, HubOptions, LOCAL_NODE_NAME};
use crate::layout::{ACCOUNT_HMAC_KEY_FILE, API_TOKEN_FILE_NAME, NODE_KEYS_FILE, SECRETS_DIR_NAME};
use crate::util::now_ms;
use crate::{HubError, agents, api, blobs, db, keys, node, sched, store};

fn invalid(message: impl Into<String>) -> HubError {
    HubError::InvalidOptions(message.into())
}

fn db_fail(e: crate::core::Fail) -> HubError {
    match e {
        crate::core::Fail::Sql(e) => HubError::Db(db::DbError::Sqlite(e)),
        other => invalid(other.to_string()),
    }
}

pub(crate) async fn start(options: HubOptions) -> Result<HubHandle, HubError> {
    let HubOptions {
        data_dir,
        config,
        api_addr,
        node_addr,
        after_restore,
    } = options;
    if api_addr.ip() != std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST) {
        return Err(invalid(format!(
            "the API must listen on 127.0.0.1, not {}",
            api_addr.ip()
        )));
    }
    if !node_addr.ip().is_loopback() {
        return Err(invalid(format!(
            "the node port must listen on a loopback address in this version, not {}",
            node_addr.ip()
        )));
    }
    if api_addr.port() != 0 && api_addr.port() == node_addr.port() {
        return Err(invalid("the API and node ports must differ"));
    }
    config.validate().map_err(|e| invalid(e.to_string()))?;

    create_private_dir(&data_dir)?;
    let lock = DataDirLock::acquire(&data_dir, HUB_LOCK_FILE_NAME)?;
    let built = agents::build_all(&config, &data_dir).map_err(invalid)?;

    let mut db = db::open(&data_dir.join(db::DB_FILE_NAME))?;
    let now = now_ms();
    db.execute(
        "INSERT OR IGNORE INTO hub_meta (key, value) VALUES ('instance_id', ?1)",
        [InstanceId::new_random().to_string()],
    )
    .map_err(db::DbError::from)?;
    db.execute(
        "INSERT OR IGNORE INTO hub_meta (key, value) VALUES ('created_at_ms', ?1)",
        [now.to_string()],
    )
    .map_err(db::DbError::from)?;
    // No node is connected to a hub that just started.
    db.execute(
        "UPDATE nodes SET online_since_ms = NULL, accepts_new_work = 0, paused_reason = NULL",
        [],
    )
    .map_err(db::DbError::from)?;
    let job_at_start = store::counter_highest(&db, "job").map_err(db_fail)?;
    if after_restore {
        // Before any node can connect.
        let tx = db.transaction().map_err(db::DbError::from)?;
        store::after_restore(&tx, &mut Effects::default(), now).map_err(db_fail)?;
        tx.commit().map_err(db::DbError::from)?;
        tracing::warn!(
            cutoff = job_at_start,
            "started after a restore from a backup: no new work until every node is \
             reconciled; jobs up to the cutoff that no node reports then end as lost"
        );
    }
    for agent in &built {
        for bundle in &agent.bundles {
            blobs::store_own(&data_dir, &db, &bundle.sha256, &bundle.bytes).map_err(db_fail)?;
        }
    }
    let first_change_id: i64 = db
        .query_row("SELECT coalesce(max(id), 0) FROM events", [], |r| r.get(0))
        .map_err(db::DbError::from)?;

    create_private_dir(&data_dir.join(SECRETS_DIR_NAME))?;
    let api_token = keys::load_or_create_hex32(&data_dir.join(API_TOKEN_FILE_NAME))?;
    let account_hmac_key = keys::load_account_hmac_key(&data_dir.join(ACCOUNT_HMAC_KEY_FILE))?;
    let node_keys = keys::NodeKeys::load(&data_dir.join(NODE_KEYS_FILE))?;
    std::fs::create_dir_all(blobs::blobs_dir(&data_dir)).map_err(|source| HubError::Io {
        operation: "create directory",
        path: blobs::blobs_dir(&data_dir),
        source,
    })?;

    let api_listener = tokio::net::TcpListener::bind(api_addr)
        .await
        .map_err(|source| HubError::Bind {
            addr: api_addr,
            source,
        })?;
    let node_listener = tokio::net::TcpListener::bind(node_addr)
        .await
        .map_err(|source| HubError::Bind {
            addr: node_addr,
            source,
        })?;
    let api_addr = api_listener.local_addr().map_err(|source| HubError::Bind {
        addr: api_addr,
        source,
    })?;
    let node_addr = node_listener
        .local_addr()
        .map_err(|source| HubError::Bind {
            addr: node_addr,
            source,
        })?;

    let agent_hashes: HashMap<String, _> = built
        .iter()
        .map(|b| (b.snapshot.name.to_string(), b.snapshot.hash))
        .collect();
    let core = Arc::new(Core::new(CoreParts {
        data_dir,
        config,
        api_addr,
        db,
        api_token,
        account_hmac_key,
        node_keys,
        first_change_id: crate::util::u64_of(first_change_id),
        job_at_start,
        agent_hashes,
    }));

    let mut tasks = Vec::new();
    let api_router = api::router(Arc::clone(&core));
    let shutdown = core.shutdown_rx();
    tasks.push(tokio::spawn(async move {
        if let Err(e) = axum::serve(api_listener, api_router)
            .with_graceful_shutdown(wait_shutdown(shutdown))
            .await
        {
            tracing::error!(error = %e, "the API server failed");
        }
    }));
    let node_router = node::router(Arc::clone(&core));
    let shutdown = core.shutdown_rx();
    tasks.push(tokio::spawn(async move {
        if let Err(e) = axum::serve(node_listener, node_router)
            .with_graceful_shutdown(wait_shutdown(shutdown))
            .await
        {
            tracing::error!(error = %e, "the node protocol server failed");
        }
    }));
    let scheduler_core = Arc::clone(&core);
    tasks.push(tokio::spawn(async move {
        sched::run(scheduler_core).await;
    }));
    Ok(HubHandle {
        core,
        api_addr,
        node_addr,
        tasks,
        lock: Some(lock),
    })
}

fn valid_node_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

pub(crate) fn provision(core: &Core, name: &NodeName) -> Result<NodeToken, HubError> {
    if !valid_node_name(name.as_str()) {
        return Err(invalid(format!(
            "invalid node name `{name}`: use 1-64 letters, digits, `.`, `_` or `-`"
        )));
    }
    let token = NodeToken::generate();
    let now = now_ms();
    let node = name.as_str().to_owned();
    let revoked = core
        .write(|tx, fx| {
            tx.execute(
                "INSERT INTO nodes (name, local, created_at_ms) VALUES (?1, ?2, ?3) ON CONFLICT (name) DO NOTHING",
                params![node, i64::from(node == LOCAL_NODE_NAME), now],
            )?;
            let mut stmt =
                tx.prepare("SELECT token_id FROM node_tokens WHERE node = ?1 AND revoked_at_ms IS NULL")?;
            let revoked: Vec<String> = stmt
                .query_map([&node], |r| r.get(0))?
                .collect::<Result<_, _>>()?;
            drop(stmt);
            tx.execute(
                "UPDATE node_tokens SET revoked_at_ms = ?2 WHERE node = ?1 AND revoked_at_ms IS NULL",
                params![node, now],
            )?;
            tx.execute(
                "INSERT INTO node_tokens (token_id, node, created_at_ms) VALUES (?1, ?2, ?3)",
                params![token.id().as_str(), node, now],
            )?;
            store::log_event(tx, "node", &node, "provisioned", None, now)?;
            fx.nodes.insert(node.clone());
            Ok(revoked)
        })
        .map_err(db_fail)?;
    core.node_keys
        .replace(&revoked, token.id().as_str(), token.auth_key())?;
    if !revoked.is_empty() {
        let live = core.live();
        if let Some(conn) = live.get(&node).and_then(|n| n.conn.as_ref()) {
            let _ = conn.tx.send(Outgoing::Close(Rejected {
                code: RejectCode::AuthFailed,
                message: "the node's token was replaced".into(),
                retry_after_s: None,
            }));
        }
    }
    Ok(token)
}
