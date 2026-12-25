//! The node protocol endpoint on the node port (`docs/protocol.md`): WebSocket
//! connections with mutual authentication, the event stream with cumulative acks,
//! heartbeats and reconciliation, next to the blob endpoint ([`crate::blobs`]).

mod ingest;
pub(crate) mod reconcile;

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::extract::State;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::http::{HeaderMap, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, put};
use qarig_protocol::ids::{InstanceId, Seq};
use qarig_protocol::node::auth::{AuthRole, AuthTranscript, BlobToken, Nonce};
use qarig_protocol::node::blob::BLOBS_PATH;
use qarig_protocol::node::{
    Ack, Authenticate, Challenge, Heartbeat, Hello, HubFrame, NODE_WS_PATH, NodeFrame, NodeInfo,
    NodeSettings, PROTOCOL_VERSION, PauseReason, ProbeResult, ProtocolVersion, RejectCode,
    Rejected, RunningAttempt, Welcome, decode_frame, encode_frame, limits,
};
use rusqlite::{Connection, OptionalExtension, params};
use tokio::sync::mpsc;
use tokio::time::Instant;

use crate::blobs;
use crate::core::{ConnInfo, Core, Effects, Fail, HEARTBEAT_INTERVAL_S, Outgoing, wait_shutdown};
use crate::store;
use crate::util::{enum_str, i64_of, ms_of, now_ms, u64_of};

pub(crate) use ingest::store_info;

/// The router of the node port.
pub(crate) fn router(core: Arc<Core>) -> Router {
    Router::new()
        .route(NODE_WS_PATH, get(ws_handler))
        .route(
            &format!("{BLOBS_PATH}/{{sha256}}/status"),
            get(blobs::status),
        )
        .route(
            &format!("{BLOBS_PATH}/{{sha256}}"),
            put(blobs::upload).get(blobs::download),
        )
        .layer(axum::extract::DefaultBodyLimit::disable())
        .layer(middleware::from_fn(refuse_origin))
        .with_state(core)
}

/// Requests from browsers carry `Origin`; nodes never do (protocol §2).
async fn refuse_origin(request: axum::extract::Request, next: Next) -> Response {
    if request.headers().contains_key(header::ORIGIN) {
        return (
            StatusCode::FORBIDDEN,
            "requests with an Origin header are refused",
        )
            .into_response();
    }
    next.run(request).await
}

/// Counts a connection as unauthenticated until it authenticates or ends.
struct Unauthenticated {
    core: Arc<Core>,
    released: bool,
}

impl Unauthenticated {
    fn release(&mut self) {
        if !self.released {
            self.released = true;
            self.core
                .unauthenticated
                .fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
        }
    }
}

impl Drop for Unauthenticated {
    fn drop(&mut self) {
        self.release();
    }
}

/// Admits a new connection if fewer than 16 are unauthenticated and fewer than 10
/// handshakes started in this second.
fn admit(core: &Arc<Core>) -> Option<Unauthenticated> {
    use std::sync::atomic::Ordering;
    if core.shutting_down() {
        return None;
    }
    let second = now_ms() / 1000;
    {
        let mut window = match core.handshakes.lock() {
            Ok(w) => w,
            Err(p) => p.into_inner(),
        };
        if window.0 != second {
            *window = (second, 0);
        }
        if window.1 >= limits::MAX_HANDSHAKES_PER_SECOND {
            return None;
        }
        let previous = core.unauthenticated.fetch_add(1, Ordering::Relaxed);
        if previous >= limits::MAX_UNAUTHENTICATED_CONNECTIONS {
            core.unauthenticated.fetch_sub(1, Ordering::Relaxed);
            return None;
        }
        window.1 += 1;
    }
    Some(Unauthenticated {
        core: Arc::clone(core),
        released: false,
    })
}

async fn ws_handler(
    State(core): State<Arc<Core>>,
    ws: WebSocketUpgrade,
    _headers: HeaderMap,
) -> Response {
    let Some(guard) = admit(&core) else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            "too many unauthenticated connections",
        )
            .into_response();
    };
    ws.max_message_size(limits::MAX_FRAME_BYTES)
        .max_frame_size(limits::MAX_FRAME_BYTES)
        .on_upgrade(move |socket| async move {
            // A crashed hub (tests) ends the connection where it is: nothing more is sent,
            // written or recorded, as when the process is killed.
            let mut crashed = core.crashed_rx();
            tokio::select! {
                biased;
                _ = crashed.wait_for(|crashed| *crashed) => {}
                () = connection(Arc::clone(&core), socket, guard) => {}
            }
        })
}

/// What the connection task knows after authentication.
struct Session {
    node: String,
    conn_id: u64,
    stream_id: qarig_protocol::ids::StreamId,
    generation: qarig_protocol::ids::Generation,
    compatible: bool,
    backlog_upto: u64,
    auth_running: Vec<RunningAttempt>,
    /// The backlog from before the connection is applied, so the hub may reconcile.
    reconciled: bool,
    /// The first reconciliation after that succeeded and its end is recorded.
    settled: bool,
    unpause_after_reconcile: bool,
}

enum End {
    /// Send this `rejected`, then close.
    Reject(RejectCode, String, Option<u32>),
    /// Close without a word.
    Close,
}

fn rejected(code: RejectCode, message: impl Into<String>, retry: Option<u32>) -> HubFrame {
    HubFrame::Rejected(Rejected {
        code,
        message: message.into(),
        retry_after_s: retry,
    })
}

async fn send(socket: &mut WebSocket, frame: &HubFrame) -> bool {
    match encode_frame(frame) {
        Ok(text) => socket.send(Message::text(text)).await.is_ok(),
        Err(e) => {
            tracing::warn!(error = %e, "cannot encode a frame");
            true
        }
    }
}

/// Receives the next text frame within the handshake timeout.
async fn recv_handshake(socket: &mut WebSocket) -> Result<NodeFrame, End> {
    let deadline = Instant::now() + Duration::from_secs(limits::HANDSHAKE_TIMEOUT_S);
    loop {
        let next = tokio::time::timeout_at(deadline, socket.recv()).await;
        match next {
            Err(_) => {
                return Err(End::Reject(
                    RejectCode::HandshakeTimeout,
                    "handshake frame did not arrive in time".into(),
                    Some(limits::MIN_RECONNECT_DELAY_S),
                ));
            }
            Ok(None | Some(Err(_))) | Ok(Some(Ok(Message::Close(_)))) => return Err(End::Close),
            Ok(Some(Ok(Message::Text(text)))) => {
                return decode_frame::<NodeFrame>(text.as_str()).map_err(|e| {
                    End::Reject(
                        RejectCode::ProtocolError,
                        format!("unreadable frame: {e}"),
                        Some(limits::MIN_RECONNECT_DELAY_S),
                    )
                });
            }
            Ok(Some(Ok(Message::Binary(_)))) => {
                return Err(End::Reject(
                    RejectCode::ProtocolError,
                    "binary frames are not used".into(),
                    Some(limits::MIN_RECONNECT_DELAY_S),
                ));
            }
            Ok(Some(Ok(_))) => {}
        }
    }
}

async fn connection(core: Arc<Core>, mut socket: WebSocket, mut guard: Unauthenticated) {
    let (tx, rx) = mpsc::unbounded_channel();
    let session = match handshake(&core, &mut socket, tx).await {
        Ok(session) => session,
        Err(End::Reject(code, message, retry)) => {
            let _ = send(&mut socket, &rejected(code, message, retry)).await;
            let _ = socket.send(Message::Close(None)).await;
            return;
        }
        Err(End::Close) => return,
    };
    guard.release();
    let node = session.node.clone();
    let conn_id = session.conn_id;
    run(&core, &mut socket, session, rx).await;
    let _ = socket.send(Message::Close(None)).await;
    disconnected(&core, &node, conn_id);
}

async fn handshake(
    core: &Arc<Core>,
    socket: &mut WebSocket,
    tx: mpsc::UnboundedSender<Outgoing>,
) -> Result<Session, End> {
    let hello = match recv_handshake(socket).await? {
        NodeFrame::Hello(hello) => hello,
        _ => {
            return Err(End::Reject(
                RejectCode::ProtocolError,
                "expected hello".into(),
                Some(limits::MIN_RECONNECT_DELAY_S),
            ));
        }
    };
    // Token ids are public: an unknown one is rejected before `challenge`.
    let key = core.node_keys.get(hello.token_id.as_str());
    let node = core
        .read(|conn| token_node(conn, hello.token_id.as_str()))
        .ok()
        .flatten();
    let (Some(key), Some(node)) = (key, node) else {
        return Err(End::Reject(
            RejectCode::AuthFailed,
            format!("unknown token id {}", hello.token_id),
            None,
        ));
    };
    let hub_instance = core.read(hub_instance).map_err(|_| End::Close)?;
    let transcript = AuthTranscript {
        token_id: hello.token_id.clone(),
        node_version: hello.protocol,
        hub_version: PROTOCOL_VERSION,
        node_nonce: hello.node_nonce,
        hub_nonce: Nonce::random(),
        node_instance: hello.node_instance,
        hub_instance,
        boot_id: hello.boot_id.clone(),
        stream_id: hello.stream_id,
        generation: hello.generation,
    };
    let hub_proof = transcript
        .prove(&key, AuthRole::Hub)
        .map_err(|_| End::Close)?;
    let challenge = HubFrame::Challenge(Challenge {
        protocol: PROTOCOL_VERSION,
        hub_instance,
        hub_nonce: transcript.hub_nonce,
        hub_proof,
    });
    if !send(socket, &challenge).await {
        return Err(End::Close);
    }
    let auth = match recv_handshake(socket).await? {
        NodeFrame::Authenticate(auth) => auth,
        _ => {
            return Err(End::Reject(
                RejectCode::ProtocolError,
                "expected authenticate".into(),
                Some(limits::MIN_RECONNECT_DELAY_S),
            ));
        }
    };
    if transcript
        .verify(&key, AuthRole::Node, &auth.node_proof)
        .is_err()
    {
        return Err(End::Reject(
            RejectCode::AuthFailed,
            "the node's proof does not match".into(),
            None,
        ));
    }
    // Authenticated: only now does the hub look at and change state.
    let negotiated = ProtocolVersion::negotiate(PROTOCOL_VERSION, hello.protocol);
    let conn_id = core.next_conn_id();
    let blob_token = BlobToken::random();
    let token_revoked = || {
        End::Reject(
            RejectCode::AuthFailed,
            "the node's token was revoked".into(),
            None,
        )
    };
    let outcome = authenticated(core, &node, &hello, &auth, negotiated.is_some()).map_err(|e| {
        tracing::warn!(node = %node, error = %e, "cannot record the node's connection");
        End::Reject(
            RejectCode::HubShuttingDown,
            "the hub cannot record the connection".into(),
            Some(30),
        )
    })?;
    let welcome_state = match outcome {
        AuthOutcome::Reject(RejectCode::AuthFailed, _) => return Err(token_revoked()),
        AuthOutcome::Reject(code, message) => {
            return Err(End::Reject(
                code,
                message,
                Some(limits::MIN_RECONNECT_DELAY_S),
            ));
        }
        AuthOutcome::Welcome(state) => state,
    };
    // One connection per node: supersede the older one.
    {
        let mut live = core.live();
        let entry = live.entry(node.clone()).or_default();
        if let Some(old) = entry.conn.take() {
            let _ = old.tx.send(Outgoing::Close(Rejected {
                code: RejectCode::Superseded,
                message: "a newer connection of this node replaced this one".into(),
                retry_after_s: Some(limits::MIN_RECONNECT_DELAY_S),
            }));
        }
        entry.conn = Some(ConnInfo {
            id: conn_id,
            tx,
            blob_token,
            compatible: negotiated.is_some(),
            protocol: negotiated,
            ready: false,
            online_since_ms: now_ms(),
            revoked_sent: Default::default(),
            lost_state_sign: welcome_state.lost_state || welcome_state.instance_changed,
            highest_lease_epoch: auth.highest_lease_epoch.map_or(0, |e| e.get()),
        });
    }
    // A token revoked since `authenticated` looked (`node forget`) found no connection to
    // close then: it is this one.
    if !matches!(core.read(|conn| token_node(conn, hello.token_id.as_str())), Ok(Some(n)) if n == node)
    {
        disconnected(core, &node, conn_id);
        return Err(token_revoked());
    }
    let welcome = HubFrame::Welcome(Welcome {
        node: qarig_protocol::ids::NodeName::new(node.clone()),
        protocol: negotiated,
        last_acked_seq: (welcome_state.last_acked > 0).then(|| Seq::new(welcome_state.last_acked)),
        accepts_new_work: welcome_state.paused.is_none(),
        paused_reason: welcome_state.paused,
        heartbeat_interval_s: HEARTBEAT_INTERVAL_S,
        hub_time: qarig_protocol::Timestamp::now(),
        blob_token,
        // Defined from 1.1 on (protocol §4).
        account_hmac_key: negotiated
            .filter(|v| *v >= ProtocolVersion::new(1, 1))
            .map(|_| core.account_hmac_key),
    });
    if !send(socket, &welcome).await {
        // The connection is registered (and the node recorded online): undo that, or the
        // node would stay online, and its attempts never become lost, until it reconnects.
        disconnected(core, &node, conn_id);
        return Err(End::Close);
    }
    core.publish(crate::core::Change::Node(node.clone()));
    Ok(Session {
        node,
        conn_id,
        stream_id: hello.stream_id,
        generation: hello.generation,
        compatible: negotiated.is_some(),
        backlog_upto: auth.highest_seq.map_or(0, Seq::get),
        auth_running: auth.running,
        reconciled: false,
        settled: false,
        unpause_after_reconcile: welcome_state.paused == Some(PauseReason::Reconciling),
    })
}

fn token_node(conn: &Connection, token_id: &str) -> Result<Option<String>, Fail> {
    Ok(conn
        .query_row(
            "SELECT node FROM node_tokens WHERE token_id = ?1 AND revoked_at_ms IS NULL",
            [token_id],
            |r| r.get(0),
        )
        .optional()?)
}

/// The hub's instance id (`hub_meta.instance_id`).
pub(crate) fn hub_instance(conn: &Connection) -> Result<InstanceId, Fail> {
    let text = store::meta(conn, "instance_id")?.ok_or(rusqlite::Error::QueryReturnedNoRows)?;
    text.parse()
        .map_err(|_| Fail::Other("hub_meta.instance_id is not a UUID".to_owned()))
}

struct WelcomeState {
    last_acked: u64,
    paused: Option<PauseReason>,
    /// The node reported more than the hub knows (protocol §7.1).
    lost_state: bool,
    /// The node's instance differs from the one the hub knew.
    instance_changed: bool,
}

enum AuthOutcome {
    Reject(RejectCode, String),
    Welcome(WelcomeState),
}

/// Checks the node's state and records the connection (protocol §4, §7.1).
fn authenticated(
    core: &Core,
    node: &str,
    hello: &Hello,
    auth: &Authenticate,
    compatible: bool,
) -> Result<AuthOutcome, Fail> {
    let now = now_ms();
    // Job ids and lease epochs above the largest exact JSON integer would overflow the
    // hub's counters when it raises them to what the node reports.
    let too_large =
        auth.highest_lease_epoch
            .is_some_and(|e| e.get() > store::MAX_COUNTER)
            || auth
                .highest_job_id
                .is_some_and(|j| j.get() > store::MAX_COUNTER)
            || auth
                .foreign_lease_epoch
                .is_some_and(|e| e.get() > store::MAX_COUNTER)
            || auth.running.iter().any(|r| {
                r.job.get() > store::MAX_COUNTER || r.lease_epoch.get() > store::MAX_COUNTER
            });
    if too_large {
        return Ok(AuthOutcome::Reject(
            RejectCode::ProtocolError,
            format!(
                "job ids and lease epochs must not exceed {}",
                store::MAX_COUNTER
            ),
        ));
    }
    core.write(|tx, fx| {
        let (enabled, known_instance): (bool, Option<String>) = tx.query_row(
            "SELECT enabled, instance_id FROM nodes WHERE name = ?1",
            [node],
            |r| Ok((r.get::<_, i64>(0)? != 0, r.get(1)?)),
        )?;
        if !enabled {
            return Ok(AuthOutcome::Reject(
                RejectCode::NodeDisabled,
                "the node is disabled on the hub".into(),
            ));
        }
        // Revoked during the handshake, perhaps for a new registration of the same name.
        if token_node(tx, hello.token_id.as_str())?.as_deref() != Some(node) {
            return Ok(AuthOutcome::Reject(
                RejectCode::AuthFailed,
                "the node's token was revoked".into(),
            ));
        }
        let stream = hello.stream_id.to_string();
        let row: Option<(i64, i64, i64)> = tx
            .query_row(
                "SELECT highest_generation, acked_seq, highest_seq FROM node_streams WHERE node = ?1 AND stream_id = ?2",
                params![node, stream],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;
        let reported_highest = auth.highest_seq.map_or(0, Seq::get);
        let reported_acked = auth.acked_seq.map_or(0, Seq::get);
        if let Some((generation, _, highest)) = row {
            if i64::from(hello.generation.get()) < generation {
                return Ok(AuthOutcome::Reject(
                    RejectCode::StaleGeneration,
                    "a newer generation already spoke for this stream".into(),
                ));
            }
            if u64_of(highest) > reported_highest {
                return Ok(AuthOutcome::Reject(
                    RejectCode::StaleStream,
                    "the hub has received more of this stream than the node reports: start a new stream".into(),
                ));
            }
        }
        let mut lost_state = false;
        let mut acked = row.map_or(0, |r| u64_of(r.1));
        match row {
            Some(_) => {
                tx.execute(
                    "UPDATE node_streams SET highest_generation = max(highest_generation, ?3), updated_at_ms = ?4
                     WHERE node = ?1 AND stream_id = ?2",
                    params![node, stream, hello.generation.get(), now],
                )?;
            }
            None => {
                tx.execute(
                    "INSERT INTO node_streams (node, stream_id, highest_generation, created_at_ms, updated_at_ms)
                     VALUES (?1, ?2, ?3, ?4, ?4)",
                    params![node, stream, hello.generation.get(), now],
                )?;
            }
        }
        if reported_acked > acked {
            // The node deleted (acked, ackedSeq] after a hub acknowledged them: lost here.
            tx.execute(
                "INSERT OR IGNORE INTO node_stream_gaps (node, stream_id, from_seq, to_seq, detected_at_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![node, stream, i64_of(acked + 1), i64_of(reported_acked), now],
            )?;
            acked = reported_acked;
            tx.execute(
                "UPDATE node_streams SET acked_seq = ?3, highest_seq = max(highest_seq, ?3) WHERE node = ?1 AND stream_id = ?2",
                params![node, stream, i64_of(acked)],
            )?;
            lost_state = true;
        }
        let highest_epoch = auth.highest_lease_epoch.map_or(0, |e| e.get());
        let highest_job = auth.highest_job_id.map_or(0, |j| j.get());
        // Epochs of another registration name attempts in the node's records: they must not be
        // given out to it, but this hub never knew them, so they show no loss.
        if let Some(foreign) = auth.foreign_lease_epoch {
            store::raise_counter(tx, "lease_epoch", foreign.get())?;
        }
        if highest_epoch > store::counter_highest(tx, "lease_epoch")?
            || highest_job > store::counter_highest(tx, "job")?
        {
            lost_state = true;
        }
        let instance_changed = known_instance
            .as_deref()
            .is_some_and(|known| known != hello.node_instance.to_string());
        if lost_state {
            store::raise_counter(tx, "lease_epoch", highest_epoch)?;
            store::raise_counter(tx, "job", highest_job)?;
            // No new work for any node until the hub has reconciled with this one and with
            // every other it has not reconciled with since it started: they may run, or have
            // run, jobs that are queued in the hub's records (protocol §7.1). What this one
            // reports running is kept, in case it goes away before the reconciliation.
            // A node the hub already waits for shows the loss that is recorded: the jobs
            // dispatched since stay apart from those of before, also when the hub was
            // restarted in between.
            let added =
                store::add_reconcile_pending(tx, node, now, &auth.running, highest_epoch)?;
            if added || store::restore_cutoff(tx)?.is_none() {
                let reconciled: HashSet<String> = core
                    .live()
                    .iter()
                    .filter(|(_, n)| n.reconciled_at_ms > 0)
                    .map(|(name, _)| name.clone())
                    .collect();
                store::record_lost_state(tx, core.job_at_start, |n| reconciled.contains(n), now)?;
            }
            store::note_may_have_run(tx, node)?;
            fx.hub_paused = true;
            tracing::warn!(
                node,
                "a node reported more than the hub knows: the hub lost state and assigns no \
                 new work until it has reconciled with its nodes"
            );
        }
        if instance_changed && !store::reconcile_pending(tx)?.is_empty() {
            // A new data directory: what the node ran with the old one it cannot show.
            store::note_may_have_run(tx, node)?;
        }
        let paused = if !compatible {
            Some(PauseReason::IncompatibleVersion)
        } else if lost_state || instance_changed {
            Some(PauseReason::Reconciling)
        } else {
            None
        };
        tx.execute(
            "UPDATE nodes SET instance_id = ?2, boot_id = ?3, protocol_version = ?4, software_version = ?5,
                    accepts_new_work = ?6, paused_reason = ?7, online_since_ms = ?8, last_seen_at_ms = ?8
             WHERE name = ?1",
            params![
                node,
                hello.node_instance.to_string(),
                hello.boot_id.as_str(),
                hello.protocol.to_string(),
                format!("{} {}", hello.software.name, hello.software.version),
                i64::from(paused.is_none()),
                paused.as_ref().map(enum_str),
                now
            ],
        )?;
        store_info(tx, fx, node, &auth.info, now)?;
        store::log_event(tx, "node", node, "online", None, now)?;
        fx.nodes.insert(node.to_owned());
        Ok(AuthOutcome::Welcome(WelcomeState {
            last_acked: acked,
            paused,
            lost_state,
            instance_changed,
        }))
    })
}

async fn run(
    core: &Arc<Core>,
    socket: &mut WebSocket,
    mut session: Session,
    mut rx: mpsc::UnboundedReceiver<Outgoing>,
) {
    let interval = Duration::from_secs(u64::from(HEARTBEAT_INTERVAL_S));
    let idle_limit = interval * 3;
    let mut last_rx = Instant::now();
    let mut ping = tokio::time::interval_at(Instant::now() + interval, interval);
    let mut shutdown = core.shutdown_rx();
    if session.backlog_upto == 0 {
        finish_backlog(core, &mut session);
    } else if let Ok(acked) =
        core.read(|conn| ingest::acked_seq(conn, &session.node, &session.stream_id))
        && acked >= session.backlog_upto
    {
        finish_backlog(core, &mut session);
    }
    loop {
        tokio::select! {
            _ = wait_shutdown(shutdown.clone()) => {
                let _ = send(socket, &rejected(RejectCode::HubShuttingDown, "the hub is shutting down", Some(limits::MIN_RECONNECT_DELAY_S))).await;
                let _ = shutdown.borrow_and_update();
                return;
            }
            out = rx.recv() => match out {
                Some(Outgoing::Frame(frame)) => {
                    if !send(socket, &frame).await {
                        return;
                    }
                }
                Some(Outgoing::Close(rejection)) => {
                    let _ = send(socket, &HubFrame::Rejected(rejection)).await;
                    return;
                }
                None => return,
            },
            _ = ping.tick() => {
                if socket.send(Message::Ping(Vec::new().into())).await.is_err() {
                    return;
                }
            }
            msg = tokio::time::timeout_at(last_rx + idle_limit, socket.recv()) => {
                let msg = match msg {
                    Err(_) => {
                        tracing::info!(node = %session.node, "no frame for three heartbeat intervals: closing");
                        return;
                    }
                    Ok(None | Some(Err(_))) => return,
                    Ok(Some(Ok(msg))) => msg,
                };
                last_rx = Instant::now();
                match msg {
                    Message::Text(text) => {
                        let frame = match decode_frame::<NodeFrame>(text.as_str()) {
                            Ok(frame) => frame,
                            Err(e) => {
                                let _ = send(socket, &rejected(RejectCode::ProtocolError, format!("unreadable frame: {e}"), Some(limits::MIN_RECONNECT_DELAY_S))).await;
                                return;
                            }
                        };
                        if let Err(end) = handle(core, socket, &mut session, frame).await {
                            if let End::Reject(code, message, retry) = end {
                                let _ = send(socket, &rejected(code, message, retry)).await;
                            }
                            return;
                        }
                    }
                    Message::Binary(_) => {
                        let _ = send(socket, &rejected(RejectCode::ProtocolError, "binary frames are not used", Some(limits::MIN_RECONNECT_DELAY_S))).await;
                        return;
                    }
                    Message::Close(_) => return,
                    Message::Ping(_) | Message::Pong(_) => {}
                }
            }
        }
    }
}

async fn handle(
    core: &Arc<Core>,
    socket: &mut WebSocket,
    session: &mut Session,
    frame: NodeFrame,
) -> Result<(), End> {
    match frame {
        NodeFrame::EventBatch(batch) => {
            if batch.stream_id != session.stream_id || batch.generation != session.generation {
                return Err(End::Reject(
                    RejectCode::ProtocolError,
                    "the batch names another stream or generation than hello".into(),
                    Some(limits::MIN_RECONNECT_DELAY_S),
                ));
            }
            if batch.events.len() > limits::MAX_EVENTS_PER_BATCH {
                return Err(End::Reject(
                    RejectCode::ProtocolError,
                    "too many events in one batch".into(),
                    Some(limits::MIN_RECONNECT_DELAY_S),
                ));
            }
            let result =
                ingest::ingest(core, &session.node, session.compatible, &batch).map_err(|e| {
                    tracing::warn!(node = %session.node, error = %e, "cannot store events");
                    End::Reject(
                        RejectCode::HubShuttingDown,
                        "the hub cannot store events".into(),
                        Some(30),
                    )
                })?;
            if result.acked > 0 {
                let ack = HubFrame::Ack(Ack {
                    stream_id: session.stream_id,
                    generation: session.generation,
                    upto_seq: Seq::new(result.acked),
                });
                if !send(socket, &ack).await {
                    return Err(End::Close);
                }
            }
            if result.stale_stream {
                return Err(End::Reject(
                    RejectCode::StaleStream,
                    "a resent event differs from the stored one: start a new stream".into(),
                    Some(limits::MIN_RECONNECT_DELAY_S),
                ));
            }
            if !session.reconciled && result.acked >= session.backlog_upto {
                finish_backlog(core, session);
            }
        }
        NodeFrame::Heartbeat(heartbeat) => on_heartbeat(core, session, heartbeat),
        NodeFrame::NodeInfo(info) => on_info(core, &session.node, &info),
        NodeFrame::ProbeResult(result) => on_probe(core, &session.node, result),
        _ => {
            return Err(End::Reject(
                RejectCode::ProtocolError,
                "unexpected handshake frame".into(),
                Some(limits::MIN_RECONNECT_DELAY_S),
            ));
        }
    }
    Ok(())
}

/// The node's backlog from before the connection is applied: reconcile with the
/// attempts it reported in `authenticate`, then let it take new work.
fn finish_backlog(core: &Arc<Core>, session: &mut Session) {
    session.reconciled = true;
    if !session.compatible {
        return;
    }
    let running = std::mem::take(&mut session.auth_running);
    settle(core, session, &running);
}

/// The first reconciliation of a connection, with the attempts `running` the node
/// reports; when it succeeded, the node takes new work and no longer holds up the others'
/// (protocol §7.1). If the database fails meanwhile (a full disk), nothing is settled and
/// the next heartbeat tries again, with what it reports: otherwise every node would wait
/// until this one reconnects.
fn settle(core: &Arc<Core>, session: &mut Session, running: &[RunningAttempt]) {
    if let Err(e) = reconcile::reconcile(core, &session.node, session.conn_id, running, true) {
        tracing::warn!(node = %session.node, error = %e, "reconciliation failed; trying again at the next heartbeat");
        return;
    }
    let unpause = session.unpause_after_reconcile;
    let node = session.node.clone();
    let result = core.write(|tx, fx| {
        if unpause {
            tx.execute(
                "UPDATE nodes SET accepts_new_work = 1, paused_reason = NULL WHERE name = ?1",
                [&node],
            )?;
            fx.nodes.insert(node.clone());
            fx.send(
                &node,
                HubFrame::Config(NodeSettings {
                    accepts_new_work: true,
                    paused_reason: None,
                    heartbeat_interval_s: HEARTBEAT_INTERVAL_S,
                }),
            );
        }
        // The hub has reconciled with a node that showed it lost state: new work may go
        // to every node again once no other such node is pending (protocol §7.1).
        if store::remove_reconcile_pending(core, tx, fx, &node, now_ms())? {
            tracing::info!(node = %node, "reconciled with a node after the hub lost state");
        }
        Ok(())
    });
    if let Err(e) = result {
        tracing::warn!(node = %node, error = %e, "cannot record the end of reconciliation; trying again at the next heartbeat");
        return;
    }
    session.settled = true;
    {
        let mut live = core.live();
        if let Some(conn) = live
            .get_mut(&session.node)
            .and_then(|n| n.conn.as_mut())
            .filter(|c| c.id == session.conn_id)
        {
            conn.ready = true;
        }
    }
    core.kick.notify_one();
}

fn on_heartbeat(core: &Arc<Core>, session: &mut Session, heartbeat: Heartbeat) {
    let now = now_ms();
    let skew = ms_of(&heartbeat.node_time) - now;
    let changed = {
        let mut live = core.live();
        let entry = live.entry(session.node.clone()).or_default();
        let changed = entry.take_heartbeat_resources(&heartbeat.resources)
            || entry.draining != heartbeat.draining
            || entry.rate_limits != heartbeat.rate_limits;
        entry.rate_limits = heartbeat.rate_limits.clone();
        entry.draining = heartbeat.draining;
        entry.clock_skew_ms = skew;
        entry.last_heartbeat_ms = now;
        changed
    };
    let node = session.node.clone();
    let _ = core.write(|tx, fx| {
        tx.execute(
            "UPDATE nodes SET last_seen_at_ms = ?2, clock_skew_ms = ?3 WHERE name = ?1",
            params![node, now, skew],
        )?;
        if changed {
            fx.nodes.insert(node.clone());
        }
        fx.kick = true;
        Ok(())
    });
    if !session.reconciled || !session.compatible {
        return;
    }
    if !session.settled {
        settle(core, session, &heartbeat.running);
    } else if let Err(e) = reconcile::reconcile(
        core,
        &session.node,
        session.conn_id,
        &heartbeat.running,
        false,
    ) {
        tracing::warn!(node = %session.node, error = %e, "reconciliation failed");
    }
}

fn on_info(core: &Arc<Core>, node: &str, info: &NodeInfo) {
    let now = now_ms();
    let _ = core.write(|tx, fx| {
        store_info(tx, fx, node, info, now)?;
        fx.kick = true;
        Ok(())
    });
}

fn on_probe(core: &Arc<Core>, node: &str, result: ProbeResult) {
    {
        let mut live = core.live();
        let entry = live.entry(node.to_owned()).or_default();
        entry.take_probed_resources(result.resources);
        entry.last_heartbeat_ms = now_ms();
    }
    let mut fx = Effects::default();
    fx.nodes.insert(node.to_owned());
    fx.kick = true;
    core.apply(fx);
}

/// The connection ended: the node is offline from now on.
fn disconnected(core: &Arc<Core>, node: &str, conn_id: u64) {
    let now = now_ms();
    let was_current = {
        let mut live = core.live();
        match live.get_mut(node) {
            Some(entry) if entry.conn.as_ref().is_some_and(|c| c.id == conn_id) => {
                entry.conn = None;
                entry.offline_since_ms = now;
                entry.offline_since_awake = core.awake.reading(std::time::Instant::now());
                true
            }
            _ => false,
        }
    };
    if !was_current {
        return;
    }
    let node = node.to_owned();
    let _ = core.write(|tx, fx| {
        tx.execute(
            "UPDATE nodes SET online_since_ms = NULL, last_seen_at_ms = ?2, accepts_new_work = 0, paused_reason = NULL
             WHERE name = ?1",
            params![node, now],
        )?;
        tx.execute(
            "UPDATE jobs SET quiet_since_ms = NULL WHERE quiet_since_ms IS NOT NULL AND id IN
               (SELECT job FROM attempts WHERE node = ?1 AND phase IN ('launching', 'running', 'stopping'))",
            [&node],
        )?;
        store::log_event(tx, "node", &node, "offline", None, now)?;
        for attempt in store::live_attempts(tx, &node)? {
            fx.job(attempt.job);
        }
        fx.nodes.insert(node.clone());
        Ok(())
    });
}
