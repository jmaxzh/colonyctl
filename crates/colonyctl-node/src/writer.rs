//! Batched commits of events to the outbox: up to
//! [`MAX_EVENTS_PER_BATCH`](colonyctl_protocol::node::limits::MAX_EVENTS_PER_BATCH)
//! events per transaction, or whatever arrived within [`BATCH_WINDOW`] of the first
//! (`docs/protocol.md` §6.1; spike S2 measured this on slow disks).
//!
//! Events whose commit must happen together with a state change (`job_accepted` with
//! `launching`, `job_finished` with the end of the launch record) are committed directly
//! through [`crate::store::Store::commit`] after a [`EventQueue::flush`], so that they
//! follow the attempt's earlier output in sequence order.

use std::sync::Arc;
use std::time::Duration;

use colonyctl_protocol::node::limits::MAX_EVENTS_PER_BATCH;
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;

use crate::store::{NewEvent, Store};

/// How long the writer waits for more events after the first one before it commits.
pub(crate) const BATCH_WINDOW: Duration = Duration::from_millis(100);

/// How many queued events the writer buffers before senders wait.
const QUEUE_CAPACITY: usize = 4 * MAX_EVENTS_PER_BATCH;

enum Queued {
    Event(Box<NewEvent>),
    Flush(oneshot::Sender<()>),
}

/// The sending side of the writer. Cheap to clone.
#[derive(Debug, Clone)]
pub(crate) struct EventQueue {
    sender: mpsc::Sender<Queued>,
}

impl std::fmt::Debug for Queued {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Event(event) => f.debug_tuple("Event").field(&event.event.kind()).finish(),
            Self::Flush(_) => f.write_str("Flush"),
        }
    }
}

impl EventQueue {
    /// Starts the writer task on `store`. It ends when every queue clone is dropped,
    /// after committing what is queued.
    pub fn start(store: Arc<Store>) -> (Self, JoinHandle<()>) {
        let (sender, receiver) = mpsc::channel(QUEUE_CAPACITY);
        let task = tokio::spawn(run(store, receiver));
        (Self { sender }, task)
    }

    /// Queues an event; waits while the queue is full. Events queued after the writer
    /// stopped are lost (the node is shutting down).
    pub async fn push(&self, event: NewEvent) {
        if self
            .sender
            .send(Queued::Event(Box::new(event)))
            .await
            .is_err()
        {
            tracing::warn!("an event was queued after the outbox writer stopped");
        }
    }

    /// Commits everything queued before this call.
    pub async fn flush(&self) {
        let (done, wait) = oneshot::channel();
        if self.sender.send(Queued::Flush(done)).await.is_ok() {
            let _ = wait.await;
        }
    }
}

async fn run(store: Arc<Store>, mut receiver: mpsc::Receiver<Queued>) {
    while let Some(first) = receiver.recv().await {
        let mut events = Vec::new();
        let mut flushes = Vec::new();
        match first {
            Queued::Event(event) => events.push(*event),
            Queued::Flush(done) => flushes.push(done),
        }
        let deadline = tokio::time::Instant::now() + BATCH_WINDOW;
        while flushes.is_empty() && events.len() < MAX_EVENTS_PER_BATCH {
            tokio::select! {
                next = receiver.recv() => match next {
                    Some(Queued::Event(event)) => events.push(*event),
                    Some(Queued::Flush(done)) => flushes.push(done),
                    None => break,
                },
                () = tokio::time::sleep_until(deadline) => break,
            }
        }
        if !events.is_empty() {
            let count = events.len();
            if let Err(e) = store.append(events) {
                tracing::error!(error = %e, count, "cannot commit events to the outbox");
            }
        }
        for done in flushes {
            let _ = done.send(());
        }
    }
}

#[cfg(test)]
mod tests {
    use colonyctl_protocol::ids::BootId;
    use colonyctl_protocol::node::{KnownEvent, NoticeEvent, NoticeLevel};
    use colonyctl_runtimes::Redactor;

    use super::*;
    use crate::store::OutboxLimits;

    fn notice(i: usize) -> NewEvent {
        KnownEvent::Notice(NoticeEvent {
            level: NoticeLevel::Info,
            code: "n".into(),
            message: i.to_string(),
            job: None,
            attempt: None,
            lease_epoch: None,
            truncated: false,
        })
        .into()
    }

    fn store() -> Arc<Store> {
        let conn = crate::db::open_in_memory().unwrap_or_else(|e| panic!("{e}"));
        Arc::new(
            Store::open(
                conn,
                BootId::new("b"),
                Redactor::default(),
                OutboxLimits::default(),
            )
            .unwrap_or_else(|e| panic!("{e}")),
        )
    }

    #[tokio::test]
    async fn commits_in_batches_of_128() {
        let store = store();
        let (queue, task) = EventQueue::start(store.clone());
        for i in 0..300 {
            queue.push(notice(i)).await;
        }
        queue.flush().await;
        assert_eq!(store.stats().map(|s| s.pending_events).ok(), Some(300));
        assert_eq!(store.commits(), 3);
        drop(queue);
        assert!(task.await.is_ok());
    }

    #[tokio::test]
    async fn a_single_event_is_committed_within_the_window() {
        let store = store();
        let (queue, _task) = EventQueue::start(store.clone());
        let started = tokio::time::Instant::now();
        queue.push(notice(1)).await;
        tokio::time::timeout(Duration::from_secs(5), store.committed().notified())
            .await
            .unwrap_or_else(|e| panic!("{e}"));
        assert!(started.elapsed() >= BATCH_WINDOW / 2);
        assert_eq!(store.commits(), 1);
    }
}
