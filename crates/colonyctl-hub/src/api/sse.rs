//! `GET /api/v1/events`: server-sent board events (`docs/api.md` §5). Every connection
//! starts with a full snapshot; then `job`, `task`, `node` and `counts` updates follow,
//! and with `?job=<id>` the job's new steps. A comment every 15 seconds keeps the
//! connection open. A subscriber that falls behind gets a fresh snapshot, and so does
//! every subscriber when the hub's pause (`hubPaused`) begins, changes or ends, or its
//! storage warnings change.

use std::collections::VecDeque;
use std::convert::Infallible;
use std::sync::Arc;
use std::time::Duration;

use axum::extract::State;
use axum::http::Uri;
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use colonyctl_protocol::api::{BoardCounts, BoardEvent, ErrorDetail};
use futures_util::stream::{self, Stream};
use serde::Deserialize;
use tokio::sync::broadcast::error::RecvError;
use tokio::sync::{broadcast, watch};

use super::ApiFail;
use crate::core::{Change, Core, Fail};
use crate::views;

const KEEP_ALIVE: Duration = Duration::from_secs(15);

#[derive(Debug, Deserialize)]
struct EventsQuery {
    #[serde(default)]
    job: Option<String>,
}

struct Feed {
    core: Arc<Core>,
    changes: broadcast::Receiver<(u64, Change)>,
    shutdown: watch::Receiver<bool>,
    queue: VecDeque<Event>,
    counts: Option<BoardCounts>,
    job: Option<u64>,
}

fn event(id: u64, board_event: &BoardEvent) -> Option<Event> {
    let data = serde_json::to_string(board_event).ok()?;
    Some(
        Event::default()
            .id(id.to_string())
            .event(board_event.event_name())
            .data(data),
    )
}

impl Feed {
    fn snapshot(&mut self) -> Result<(), Fail> {
        let id = self.core.change_id();
        let snapshot = self.core.read(|conn| views::board(&self.core, conn))?;
        self.counts = Some(snapshot.counts);
        if let Some(e) = event(id, &BoardEvent::Snapshot { snapshot }) {
            self.queue.push_back(e);
        }
        Ok(())
    }

    fn change(&mut self, id: u64, change: Change) -> Result<(), Fail> {
        if matches!(change, Change::HubPaused | Change::Storage) {
            // Rare (after a restore from a backup, or when the hub runs out of room): a fresh
            // snapshot carries the pause, every node's `pausedReason` and the warnings.
            return self.snapshot();
        }
        let core = Arc::clone(&self.core);
        let mut out = Vec::new();
        let mut gone = false;
        core.read(|conn| {
            match &change {
                Change::Job(job) => {
                    if let Some(view) = views::job(&core, conn, *job)? {
                        let task = views::task(conn, view.task.as_str())?;
                        out.push(BoardEvent::Job { job: view });
                        if let Some(task) = task {
                            out.push(BoardEvent::Task { task });
                        }
                    }
                    let counts = views::counts(conn)?;
                    if self.counts != Some(counts) {
                        self.counts = Some(counts);
                        out.push(BoardEvent::Counts { counts });
                    }
                }
                Change::Node(name) => match views::node(&core, conn, name)? {
                    Some(node) => out.push(BoardEvent::Node { node }),
                    None => gone = true,
                },
                Change::HubPaused | Change::Storage => {}
                Change::Step { job, attempt, seq } => {
                    if self.job == Some(*job)
                        && let Some(step) = views::step(conn, *job, *attempt, *seq)?
                    {
                        out.push(BoardEvent::Step { step });
                    }
                }
            }
            Ok(())
        })?;
        if gone {
            // The node was forgotten, which no event says: a fresh snapshot leaves it out.
            return self.snapshot();
        }
        self.queue.extend(out.iter().filter_map(|e| event(id, e)));
        Ok(())
    }
}

/// `GET /api/v1/events`.
pub(crate) async fn events(State(core): State<Arc<Core>>, uri: Uri) -> Response {
    let query = match axum::extract::Query::<EventsQuery>::try_from_uri(&uri) {
        Ok(axum::extract::Query(q)) => q,
        Err(e) => {
            return ApiFail::new(
                ErrorDetail::InvalidRequest {
                    field: Some("job".into()),
                },
                e.to_string(),
            )
            .into_response();
        }
    };
    let job = match query
        .job
        .as_deref()
        .map(|j| j.trim_start_matches('#').parse::<u64>())
    {
        None => None,
        Some(Ok(job)) => Some(job),
        Some(Err(_)) => {
            return ApiFail::new(
                ErrorDetail::InvalidRequest {
                    field: Some("job".into()),
                },
                "`job` is not a job id",
            )
            .into_response();
        }
    };
    let mut feed = Feed {
        changes: core.subscribe(),
        shutdown: core.shutdown_rx(),
        core,
        queue: VecDeque::new(),
        counts: None,
        job,
    };
    if let Err(e) = feed.snapshot() {
        return ApiFail::from(e).into_response();
    }
    Sse::new(feed_stream(feed))
        .keep_alive(KeepAlive::new().interval(KEEP_ALIVE))
        .into_response()
}

fn feed_stream(feed: Feed) -> impl Stream<Item = Result<Event, Infallible>> {
    stream::unfold(feed, |mut feed| async move {
        loop {
            if let Some(next) = feed.queue.pop_front() {
                return Some((Ok(next), feed));
            }
            if *feed.shutdown.borrow() {
                return None;
            }
            let received = tokio::select! {
                received = feed.changes.recv() => received,
                _ = feed.shutdown.changed() => return None,
            };
            let result = match received {
                Ok((id, change)) => feed.change(id, change),
                Err(RecvError::Lagged(_)) => feed.snapshot(),
                Err(RecvError::Closed) => return None,
            };
            if let Err(e) = result {
                tracing::warn!(error = %e, "board stream update failed");
            }
        }
    })
}
