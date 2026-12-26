//! The connection to the hub (`docs/protocol.md` §2, §4, §6, §7): one WebSocket at a
//! time, the mutual authentication handshake, the outbox upload with acknowledgements,
//! heartbeats, hub commands, and reconnects with jittered backoff.
//!
//! The node reveals nothing about its state and changes nothing before it has verified
//! the hub's proof: a `rejected` before that is not authenticated, so its code and
//! `retryAfterS` are ignored and the node only reconnects after a backoff of at least
//! [`MIN_RECONNECT_DELAY_S`] seconds. After the proof is verified it records the hub's
//! instance and answers with its own proof and state.

use std::sync::Arc;
use std::time::Duration;

use futures_util::{Sink, SinkExt, Stream, StreamExt};
use qarig_protocol::node::auth::{AuthRole, AuthTranscript, NodeAuthKey, NodeToken, Nonce};
use qarig_protocol::node::limits::{HANDSHAKE_TIMEOUT_S, MAX_FRAME_BYTES, MIN_RECONNECT_DELAY_S};
use qarig_protocol::node::{
    Authenticate, HubFrame, NodeFrame, PROTOCOL_VERSION, ProtocolVersion, RejectCode, Rejected,
    decode_frame, encode_frame,
};
use serde_json::Value;
use tokio::sync::watch;
use tokio::time::{Instant, MissedTickBehavior};
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tokio_tungstenite::tungstenite::{self, Message};
use url::Url;

use crate::context::Context;
use crate::executor::Executor;
use crate::info;
use crate::quota;
use crate::store::{AckOutcome, SendCursor};

/// The first reconnect delay; it doubles up to [`MAX_BACKOFF`].
const INITIAL_BACKOFF: Duration = Duration::from_secs(1);

/// The longest reconnect delay.
const MAX_BACKOFF: Duration = Duration::from_secs(60);

/// How many batches are sent before incoming frames are looked at again.
const BATCHES_PER_TURN: usize = 8;

/// The shortest delay after a `rejected` or a failed handshake.
const MIN_REJECTED_DELAY: Duration = Duration::from_secs(MIN_RECONNECT_DELAY_S as u64);

/// How a connection ended.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Closed {
    /// It never got past the hub's proof (or failed before), or the hub's proof was
    /// wrong: reconnect after a backoff of at least `min_delay`.
    Unauthenticated { min_delay: Duration },
    /// It was established and then closed.
    Established,
    /// An authenticated `rejected`.
    Rejected(Rejected),
    /// The node is shutting down.
    Shutdown,
}

/// Reconnect delays: doubling from [`INITIAL_BACKOFF`] up to [`MAX_BACKOFF`], each
/// drawn from the upper half of the current step so that nodes do not reconnect in step.
#[derive(Debug)]
struct Backoff {
    next: Duration,
}

impl Backoff {
    fn new() -> Self {
        Self {
            next: INITIAL_BACKOFF,
        }
    }

    fn reset(&mut self) {
        self.next = INITIAL_BACKOFF;
    }

    fn next_delay(&mut self) -> Duration {
        let step = self.next;
        self.next = (self.next * 2).min(MAX_BACKOFF);
        step.mul_f64(rand::random_range(0.5..=1.0))
    }
}

/// The node's side of the hub connection.
#[derive(Debug)]
pub(crate) struct Connector {
    ctx: Arc<Context>,
    executor: Arc<Executor>,
    url: Url,
    token: NodeToken,
    key: NodeAuthKey,
    /// How often an agent that cannot be used is looked for again.
    look_again: Duration,
}

enum Next {
    Continue,
    Close(Closed),
}

type WsError = tungstenite::Error;

impl Connector {
    pub fn new(
        ctx: Arc<Context>,
        executor: Arc<Executor>,
        url: Url,
        token: NodeToken,
        look_again: Duration,
    ) -> Self {
        let key = token.auth_key();
        Self {
            ctx,
            executor,
            url,
            token,
            key,
            look_again,
        }
    }

    /// Connects and reconnects until `shutdown` turns true.
    pub async fn run(self, mut shutdown: watch::Receiver<bool>) {
        self.ctx.detect_runtimes().await;
        // The hub gives an account that is used up no job, if it knows.
        if !quota::refresh_unless_stopped(&self.ctx, &mut shutdown).await {
            return;
        }
        let mut stop = shutdown.clone();
        let mut watching = shutdown.clone();
        tokio::join!(
            self.keep_connected(&mut shutdown),
            quota::keep_fresh(&self.ctx, &self.executor, &mut stop),
            watch_machine(&self.ctx, &self.executor, self.look_again, &mut watching),
        );
    }

    async fn keep_connected(&self, shutdown: &mut watch::Receiver<bool>) {
        let mut backoff = Backoff::new();
        loop {
            if *shutdown.borrow() {
                return;
            }
            let closed = self.connect_once(shutdown).await;
            self.ctx.blobs.set_token(None);
            let delay = match closed {
                Closed::Shutdown => return,
                Closed::Established => {
                    backoff.reset();
                    backoff.next_delay()
                }
                Closed::Unauthenticated { min_delay } => backoff.next_delay().max(min_delay),
                Closed::Rejected(rejected) => match self.after_rejection(&rejected) {
                    Some(delay) => delay,
                    None => {
                        tracing::error!(code = ?rejected.code, message = %rejected.message,
                            "the hub rejected this node and asked it not to retry");
                        stopped(shutdown).await;
                        return;
                    }
                },
            };
            tracing::debug!(?delay, "reconnecting after a delay");
            tokio::select! {
                () = tokio::time::sleep(delay) => {}
                () = stopped(shutdown) => return,
            }
        }
    }

    /// What an authenticated `rejected` means: a new stream for `stale_stream` and
    /// `stale_generation`, otherwise `retryAfterS` (at least the minimum), or `None` for
    /// "do not retry".
    fn after_rejection(&self, rejected: &Rejected) -> Option<Duration> {
        tracing::warn!(code = ?rejected.code, message = %rejected.message, "the hub rejected the connection");
        match rejected.code {
            RejectCode::StaleStream | RejectCode::StaleGeneration => {
                if let Err(e) = self.ctx.store.start_new_stream() {
                    tracing::error!(error = %e, "cannot start a new event stream");
                }
                Some(MIN_REJECTED_DELAY)
            }
            _ => rejected
                .retry_after_s
                .map(|s| Duration::from_secs(u64::from(s)).max(MIN_REJECTED_DELAY)),
        }
    }

    async fn connect_once(&self, shutdown: &mut watch::Receiver<bool>) -> Closed {
        let unauthenticated = Closed::Unauthenticated {
            min_delay: MIN_REJECTED_DELAY,
        };
        let config = WebSocketConfig::default()
            .max_message_size(Some(MAX_FRAME_BYTES))
            .max_frame_size(Some(MAX_FRAME_BYTES));
        let handshake_timeout = Duration::from_secs(HANDSHAKE_TIMEOUT_S);
        let connect = tokio::time::timeout(
            handshake_timeout,
            tokio_tungstenite::connect_async_with_config(self.url.as_str(), Some(config), true),
        );
        let ws = match connect.await {
            Ok(Ok((ws, _))) => ws,
            Ok(Err(e)) => {
                tracing::debug!(error = %e, "cannot reach the hub");
                return Closed::Unauthenticated {
                    min_delay: Duration::ZERO,
                };
            }
            Err(_) => {
                return Closed::Unauthenticated {
                    min_delay: Duration::ZERO,
                };
            }
        };
        let (mut sink, mut stream) = ws.split();

        let store = &self.ctx.store;
        let stream_identity = store.stream();
        let hello = qarig_protocol::node::Hello {
            protocol: PROTOCOL_VERSION,
            token_id: self.token.id().clone(),
            node_nonce: Nonce::random(),
            node_instance: store.instance_id(),
            boot_id: store.boot_id().clone(),
            stream_id: stream_identity.stream_id,
            generation: stream_identity.generation,
            software: info::software(),
        };
        if send(&mut sink, &NodeFrame::Hello(hello.clone()))
            .await
            .is_err()
        {
            return unauthenticated;
        }
        let challenge = match read_frame(&mut stream, handshake_timeout).await {
            Some(HubFrame::Challenge(challenge)) => challenge,
            Some(HubFrame::Rejected(rejected)) => {
                // Not authenticated: its code and retryAfterS mean nothing yet.
                tracing::info!(code = ?rejected.code, "unauthenticated rejection ignored");
                return unauthenticated;
            }
            _ => return unauthenticated,
        };
        let transcript = AuthTranscript {
            token_id: hello.token_id.clone(),
            node_version: hello.protocol,
            hub_version: challenge.protocol,
            node_nonce: hello.node_nonce,
            hub_nonce: challenge.hub_nonce,
            node_instance: hello.node_instance,
            hub_instance: challenge.hub_instance,
            boot_id: hello.boot_id.clone(),
            stream_id: hello.stream_id,
            generation: hello.generation,
        };
        if transcript
            .verify(&self.key, AuthRole::Hub, &challenge.hub_proof)
            .is_err()
        {
            tracing::warn!("the hub's proof is wrong; closing without answering");
            let _ = sink.close().await;
            return unauthenticated;
        }
        // The hub is authenticated: from here on the node may reveal and change state.
        match store.set_hub_instance(challenge.hub_instance) {
            Ok(Some(previous)) if previous != challenge.hub_instance.to_string() => {
                tracing::info!("the hub's instance changed; resending from its acknowledgement");
            }
            Ok(_) => {}
            Err(e) => tracing::error!(error = %e, "cannot record the hub instance"),
        }
        let Ok(node_proof) = transcript.prove(&self.key, AuthRole::Node) else {
            return unauthenticated;
        };
        let position = match store.position() {
            Ok(position) => position,
            Err(e) => {
                tracing::error!(error = %e, "cannot read the outbox position");
                return unauthenticated;
            }
        };
        // The hub negotiates the same way; `node_info` must be readable for its version
        // before `welcome` confirms it (protocol §5.1).
        let expected = ProtocolVersion::negotiate(challenge.protocol, hello.protocol);
        let mut highest_lease_epoch = position.highest_lease_epoch;
        if expected.is_some_and(|v| v < ProtocolVersion::new(1, 2)) {
            // An older hub ignores `foreignLeaseEpoch`. Told this way it also reconciles
            // needlessly, but it does not use an epoch again that this node knows.
            highest_lease_epoch = highest_lease_epoch.max(position.foreign_lease_epoch);
        }
        let authenticate = Authenticate {
            node_proof,
            highest_seq: position.highest_seq,
            acked_seq: position.acked_seq,
            highest_lease_epoch,
            highest_job_id: position.highest_job_id,
            foreign_lease_epoch: position.foreign_lease_epoch,
            info: info::node_info(&self.ctx, expected),
            running: self.executor.running(),
        };
        if send(&mut sink, &NodeFrame::Authenticate(authenticate))
            .await
            .is_err()
        {
            return unauthenticated;
        }
        let welcome = match read_frame(&mut stream, handshake_timeout).await {
            Some(HubFrame::Welcome(welcome)) => welcome,
            Some(HubFrame::Rejected(rejected)) => return Closed::Rejected(rejected),
            _ => return unauthenticated,
        };
        tracing::info!(node = %welcome.node, "connected to the hub");
        self.ctx.blobs.set_token(Some(welcome.blob_token));
        self.ctx.set_account_hmac_key(welcome.account_hmac_key);
        match store.welcome(welcome.last_acked_seq) {
            Ok(AckOutcome::Acked { upto, .. }) => self.executor.on_ack(upto),
            Ok(_) => {}
            Err(e) => tracing::error!(error = %e, "cannot apply the hub's acknowledgement"),
        }
        let negotiated = welcome.protocol;
        if let Some(version) = negotiated {
            // From now on only event kinds this version defines are committed.
            self.ctx.events.set_negotiated(version);
        } else {
            tracing::warn!("the hub speaks another major protocol version: uploading only");
        }
        let mut cursor = store.cursor(welcome.last_acked_seq);
        let mut interval = heartbeat_interval(welcome.heartbeat_interval_s);
        let mut heartbeat = tokio::time::interval(interval);
        heartbeat.set_missed_tick_behavior(MissedTickBehavior::Delay);
        let mut last_seen = Instant::now();
        store.committed().notify_one();

        loop {
            tokio::select! {
                () = stopped(shutdown) => {
                    let _ = sink.close().await;
                    return Closed::Shutdown;
                }
                message = stream.next() => {
                    let text = match message {
                        Some(Ok(Message::Text(text))) => text,
                        Some(Ok(Message::Ping(_))) => {
                            last_seen = Instant::now();
                            let _ = sink.flush().await;
                            continue;
                        }
                        Some(Ok(Message::Close(_))) | None | Some(Err(_)) => {
                            return Closed::Established;
                        }
                        Some(Ok(_)) => {
                            last_seen = Instant::now();
                            continue;
                        }
                    };
                    last_seen = Instant::now();
                    let next = self
                        .handle_frame(text.as_str(), negotiated, &mut sink, &mut interval)
                        .await;
                    if heartbeat.period() != interval {
                        heartbeat = tokio::time::interval(interval);
                        heartbeat.set_missed_tick_behavior(MissedTickBehavior::Delay);
                    }
                    if let Next::Close(closed) = next {
                        let _ = sink.close().await;
                        return closed;
                    }
                }
                () = store.committed().notified() => {
                    if self.send_batches(&mut sink, &mut cursor).await.is_err() {
                        return Closed::Established;
                    }
                }
                () = self.ctx.info_due.notified() => {
                    let frame = NodeFrame::NodeInfo(info::node_info(&self.ctx, negotiated));
                    if send(&mut sink, &frame).await.is_err() {
                        return Closed::Established;
                    }
                }
                () = self.ctx.heartbeat_due.notified() => {
                    let frame = NodeFrame::Heartbeat(info::heartbeat(&self.ctx, &self.executor));
                    if send(&mut sink, &frame).await.is_err() {
                        return Closed::Established;
                    }
                }
                _ = heartbeat.tick() => {
                    if last_seen.elapsed() > interval * 3 {
                        tracing::warn!("no frame from the hub for three heartbeat intervals");
                        return Closed::Established;
                    }
                    let frame = NodeFrame::Heartbeat(info::heartbeat(&self.ctx, &self.executor));
                    if send(&mut sink, &frame).await.is_err()
                        || sink.send(Message::Ping(Default::default())).await.is_err()
                    {
                        return Closed::Established;
                    }
                }
            }
        }
    }

    async fn send_batches<S>(&self, sink: &mut S, cursor: &mut SendCursor) -> Result<(), WsError>
    where
        S: Sink<Message, Error = WsError> + Unpin,
    {
        for _ in 0..BATCHES_PER_TURN {
            match self.ctx.store.next_batch(cursor) {
                Ok(Some(batch)) => match encode_frame(&NodeFrame::EventBatch(batch)) {
                    Ok(text) => sink.send(Message::text(text)).await?,
                    Err(e) => {
                        tracing::error!(error = %e, "an event batch cannot be encoded");
                        return Ok(());
                    }
                },
                Ok(None) => return Ok(()),
                Err(e) => {
                    tracing::error!(error = %e, "cannot read the outbox");
                    return Ok(());
                }
            }
        }
        // More may be waiting; come back after looking at incoming frames.
        self.ctx.store.committed().notify_one();
        Ok(())
    }

    async fn handle_frame<S>(
        &self,
        text: &str,
        negotiated: Option<ProtocolVersion>,
        sink: &mut S,
        interval: &mut Duration,
    ) -> Next
    where
        S: Sink<Message, Error = WsError> + Unpin,
    {
        let compatible = negotiated.is_some();
        let value: Value = match decode_frame(text) {
            Ok(value) => value,
            Err(e) => {
                tracing::warn!(error = %e, "an unreadable frame from the hub was ignored");
                return Next::Continue;
            }
        };
        if value.get("type").and_then(Value::as_str) == Some("start_job") {
            if compatible {
                self.executor.start_job(&value);
            }
            return Next::Continue;
        }
        let frame: HubFrame = match serde_json::from_value(value) {
            Ok(frame) => frame,
            Err(e) => {
                tracing::warn!(error = %e, "an unknown or malformed frame from the hub was ignored");
                return Next::Continue;
            }
        };
        match frame {
            HubFrame::Ack(ack) => match self.ctx.store.ack(&ack) {
                Ok(AckOutcome::Acked { upto, .. }) => self.executor.on_ack(upto),
                Ok(AckOutcome::Ignored) => {
                    tracing::debug!(?ack, "an acknowledgement for another stream was ignored");
                }
                Ok(AckOutcome::Unchanged) => {}
                Err(e) => tracing::error!(error = %e, "cannot apply an acknowledgement"),
            },
            HubFrame::StopJob(stop) if compatible => self.executor.stop_job(&stop).await,
            HubFrame::Message(message) if compatible => {
                if let Err(e) = self.executor.message(message) {
                    // The hub counts a message as on its way for as long as the connection
                    // lasts, and refuses another answer to the same question meanwhile. On a
                    // new one it tells the sender that this one failed.
                    tracing::error!(error = %e, "cannot record a message for an agent; connecting again");
                    return Next::Close(Closed::Established);
                }
            }
            HubFrame::Collect(collect) if compatible => self.executor.collect(collect).await,
            HubFrame::Probe(probe) => {
                let (result, changed) = info::probe(&self.ctx, &self.executor, &probe).await;
                if send(sink, &NodeFrame::ProbeResult(result)).await.is_err() {
                    return Next::Close(Closed::Established);
                }
                if changed
                    && send(
                        sink,
                        &NodeFrame::NodeInfo(info::node_info(&self.ctx, negotiated)),
                    )
                    .await
                    .is_err()
                {
                    return Next::Close(Closed::Established);
                }
            }
            HubFrame::Config(settings) => {
                tracing::info!(accepts_new_work = settings.accepts_new_work,
                    paused = ?settings.paused_reason, "the hub changed this node's settings");
                *interval = heartbeat_interval(settings.heartbeat_interval_s);
            }
            HubFrame::Rejected(rejected) => return Next::Close(Closed::Rejected(rejected)),
            _ => {}
        }
        Next::Continue
    }
}

/// How often the node looks whether the screen was locked or unlocked.
const SCREEN_INTERVAL: Duration = Duration::from_secs(3);

/// How often a runtime that cannot be used, because it is missing or logged out, is looked for.
pub(crate) const UNUSABLE_INTERVAL: Duration = Duration::from_secs(60);

/// How often the runtimes are looked at otherwise while no attempt runs: versions and models
/// change.
const DETECT_INTERVAL: Duration = Duration::from_secs(60 * 60);

/// Tells the hub at once when the screen is locked or unlocked, and soon when an agent was
/// installed or logged in, until `shutdown` turns true: jobs that wait for it start then.
async fn watch_machine(
    ctx: &Context,
    executor: &Executor,
    look_again: Duration,
    shutdown: &mut watch::Receiver<bool>,
) {
    let mut locked = ctx.screen_locked();
    let mut detected = Instant::now();
    loop {
        tokio::select! {
            () = tokio::time::sleep(SCREEN_INTERVAL) => {}
            () = stopped(shutdown) => return,
        }
        let now = ctx.screen_locked();
        if now != locked {
            locked = now;
            tracing::info!(locked, "the screen was locked or unlocked");
            ctx.heartbeat_due.notify_one();
        }
        let unusable = ctx
            .detected()
            .iter()
            .any(|info| ctx.config.policy.allows_runtime(&info.runtime) && !info.is_usable());
        let due = if unusable {
            look_again
        } else {
            DETECT_INTERVAL
        };
        if detected.elapsed() < due || !executor.running().is_empty() {
            continue;
        }
        // Not given up when the node stops: it starts the agent's program and ends it again.
        if ctx.detect_runtimes().await {
            ctx.info_due.notify_one();
            // Whoever just logged in has a quota.
            if !quota::refresh_unless_stopped(ctx, shutdown).await {
                return;
            }
            ctx.heartbeat_due.notify_one();
        }
        detected = Instant::now();
    }
}

/// Returns once `shutdown` turns true (never if its sender is gone without that).
pub(crate) async fn stopped(shutdown: &mut watch::Receiver<bool>) {
    if shutdown.wait_for(|stop| *stop).await.is_err() {
        std::future::pending::<()>().await;
    }
}

fn heartbeat_interval(seconds: u32) -> Duration {
    Duration::from_secs(u64::from(seconds.max(1)))
}

async fn send<S>(sink: &mut S, frame: &NodeFrame) -> Result<(), WsError>
where
    S: Sink<Message, Error = WsError> + Unpin,
{
    match encode_frame(frame) {
        Ok(text) => sink.send(Message::text(text)).await,
        Err(e) => {
            tracing::error!(error = %e, "a frame cannot be encoded");
            Ok(())
        }
    }
}

/// The next hub frame of the handshake, or `None` when it does not arrive in time, the
/// connection closes or the frame cannot be read.
async fn read_frame<S>(stream: &mut S, timeout: Duration) -> Option<HubFrame>
where
    S: Stream<Item = Result<Message, WsError>> + Unpin,
{
    let read = async {
        loop {
            match stream.next().await? {
                Ok(Message::Text(text)) => return decode_frame::<HubFrame>(text.as_str()).ok(),
                Ok(Message::Ping(_) | Message::Pong(_)) => continue,
                _ => return None,
            }
        }
    };
    tokio::time::timeout(timeout, read).await.ok().flatten()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backoff_doubles_with_jitter_up_to_the_maximum() {
        let mut backoff = Backoff::new();
        let first = backoff.next_delay();
        assert!(first >= INITIAL_BACKOFF / 2 && first <= INITIAL_BACKOFF);
        for _ in 0..20 {
            assert!(backoff.next_delay() <= MAX_BACKOFF);
        }
        let late = backoff.next_delay();
        assert!(late >= MAX_BACKOFF / 2);
        backoff.reset();
        assert!(backoff.next_delay() <= INITIAL_BACKOFF);
    }
}
