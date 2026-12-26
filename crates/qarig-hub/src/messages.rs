//! Talking to the agents of running jobs: their questions, messages for them, and what makes a
//! job need whoever waits for it (`docs/api.md` §3.6, ADR 0028).

use qarig_protocol::api::{
    AttentionKind, AttentionView, ErrorDetail, MessageView, QuestionView, SendMessageRequest,
};
use qarig_protocol::domain::{Dispatcher, JobState, MessageState};
use qarig_protocol::ids::{AttemptNo, JobId, LeaseEpoch, MessageId};
use qarig_protocol::node::limits::MAX_MESSAGE_BYTES;
use qarig_protocol::node::{
    HubFrame, JobMessage, MessageResultEvent, ProtocolVersion, QuestionAnsweredEvent, QuestionEvent,
};
use qarig_protocol::steps::truncate_text;
use rusqlite::{Connection, OptionalExtension, params};

use crate::core::{Core, Effects, Fail};
use crate::store;
use crate::util::{enum_str, i64_of, now_ms, parse_enum, ts, u32_of, u64_of};

/// The protocol version that knows messages and questions.
const SINCE: ProtocolVersion = ProtocolVersion::new(1, 4);

/// How long a node is offline before that needs attention: short breaks do not.
const OFFLINE_MS: i64 = 60_000;

/// Stores a question. Returns whether it is new.
pub(crate) fn store_question(
    tx: &Connection,
    fx: &mut Effects,
    event: &QuestionEvent,
    live: bool,
    now: i64,
) -> Result<bool, Fail> {
    let (job, attempt) = (i64_of(event.job.get()), event.attempt.get());
    let cut = |text: &str| truncate_text(text, MAX_MESSAGE_BYTES).0.to_owned();
    // Of an attempt that ended meanwhile nobody can answer it any more.
    let (closed, outcome) = if live {
        (None, None)
    } else {
        (Some(now), Some("unanswered"))
    };
    let new = tx.execute(
        "INSERT INTO job_questions (job, attempt, question, text, tried, asked_at_ms, closed_at_ms, outcome)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8) ON CONFLICT DO NOTHING",
        params![
            job,
            attempt,
            event.question,
            cut(&event.text),
            event.tried.as_deref().map(cut),
            now,
            closed,
            outcome
        ],
    )? > 0;
    if new && live {
        note_attention(tx, fx, event.job.get(), AttentionKind::Question, now)?;
    }
    Ok(new)
}

/// The agent got its answer.
pub(crate) fn question_answered(
    tx: &Connection,
    event: &QuestionAnsweredEvent,
    now: i64,
) -> Result<bool, Fail> {
    Ok(tx.execute(
        "UPDATE job_questions SET closed_at_ms = coalesce(closed_at_ms, ?4), outcome = 'answered', waited_ms = ?5
          WHERE job = ?1 AND attempt = ?2 AND question = ?3 AND outcome IS NOT 'answered'",
        params![
            i64_of(event.job.get()),
            event.attempt.get(),
            event.question,
            now,
            i64_of(event.waited_ms)
        ],
    )? > 0)
}

/// What the node says became of a message. What is decided stays.
pub(crate) fn message_result(
    tx: &Connection,
    event: &MessageResultEvent,
    now: i64,
) -> Result<bool, Fail> {
    let states = if event.state == MessageState::Received {
        "('sent')"
    } else {
        "('sent', 'received', 'unknown')"
    };
    Ok(tx.execute(
        &format!(
            "UPDATE job_messages SET state = ?2, detail = ?3, changed_at_ms = ?4
              WHERE id = ?1 AND job = ?5 AND attempt = ?6 AND state IN {states}"
        ),
        params![
            event.message.to_string(),
            enum_str(&event.state),
            event.detail,
            now,
            i64_of(event.job.get()),
            event.attempt.get()
        ],
    )? > 0)
}

/// A job ended: its question stays unanswered, and nobody knows of messages still on their way.
pub(crate) fn job_ended(conn: &Connection, job: u64, now: i64) -> Result<(), Fail> {
    conn.execute(
        "UPDATE job_questions SET closed_at_ms = ?2, outcome = 'unanswered' WHERE job = ?1 AND closed_at_ms IS NULL",
        params![i64_of(job), now],
    )?;
    conn.execute(
        "UPDATE job_messages SET state = 'unknown', detail = 'the job ended first', changed_at_ms = ?2
          WHERE job = ?1 AND state IN ('sent', 'received')",
        params![i64_of(job), now],
    )?;
    Ok(())
}

/// A node connected again and its backlog is in: what it does not know of was lost with the
/// earlier connection. It is not sent again, since it may not hold any more; whoever sent it
/// decides.
pub(crate) fn connection_replaced(tx: &Connection, node: &str, now: i64) -> Result<(), Fail> {
    tx.execute(
        "UPDATE job_messages SET state = 'failed', changed_at_ms = ?2,
                detail = 'the connection to the node broke before the message arrived'
          WHERE node = ?1 AND state = 'sent'",
        params![node, now],
    )?;
    Ok(())
}

/// The question the job's latest attempt waits for an answer to.
pub(crate) fn open_question(
    core: &Core,
    conn: &Connection,
    job: u64,
) -> Result<Option<QuestionView>, Fail> {
    let wait_ms = i64::from(core.config.hub.question_wait_s) * 1000;
    Ok(conn
        .prepare_cached(
            "SELECT question, asked_at_ms, text, tried FROM job_questions
              WHERE job = ?1 AND closed_at_ms IS NULL ORDER BY attempt DESC, question DESC LIMIT 1",
        )?
        .query_row([i64_of(job)], |r| {
            let asked: i64 = r.get(1)?;
            Ok(QuestionView {
                question: u32_of(r.get(0)?),
                asked_at: ts(asked),
                expires_at: ts(asked.saturating_add(wait_ms)),
                untrusted_text: r.get(2)?,
                untrusted_tried: r.get(3)?,
            })
        })
        .optional()?)
}

fn view(
    conn: &Connection,
    column: &str,
    value: &str,
) -> Result<Option<(MessageView, String)>, Fail> {
    let row = conn
        .query_row(
            &format!(
                "SELECT id, job, question, state, detail, sent_at_ms, text FROM job_messages WHERE {column} = ?1"
            ),
            [value],
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, Option<i64>>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, Option<String>>(4)?,
                    r.get::<_, i64>(5)?,
                    r.get::<_, String>(6)?,
                ))
            },
        )
        .optional()?;
    let Some((id, job, question, state, detail, sent_at, text)) = row else {
        return Ok(None);
    };
    let malformed = || Fail::Other("a stored message is malformed".to_owned());
    Ok(Some((
        MessageView {
            id: id.parse().map_err(|_| malformed())?,
            job: JobId::new(u64_of(job)),
            question: question.map(u32_of),
            state: parse_enum(&state).ok_or_else(malformed)?,
            detail,
            sent_at: ts(sent_at),
        },
        text,
    )))
}

/// A message by its id.
pub(crate) fn message(conn: &Connection, id: &MessageId) -> Result<MessageView, Fail> {
    view(conn, "id", &id.to_string())?
        .map(|(view, _)| view)
        .ok_or_else(|| Fail::not_found("message", id))
}

/// Sends a message to the agent of a running job.
pub(crate) fn send(
    core: &Core,
    job: u64,
    request: &SendMessageRequest,
) -> Result<MessageView, Fail> {
    let text = request.text.trim();
    if text.is_empty() || text.len() > MAX_MESSAGE_BYTES {
        return Err(Fail::invalid(
            Some("text"),
            format!("`text` must have 1 to {MAX_MESSAGE_BYTES} bytes"),
        ));
    }
    let by = match &request.by {
        Some(Dispatcher {
            kind,
            session_id: Some(session),
            ..
        }) => format!("{kind}:{session}"),
        Some(Dispatcher { kind, .. }) => kind.to_string(),
        None => "api".to_owned(),
    };
    let conflict = |why: String| {
        Fail::api(
            ErrorDetail::Conflict {
                job: Some(JobId::new(job)),
            },
            why,
        )
    };
    let now = now_ms();
    core.write(|tx, fx| {
        if let Some(key) = &request.client_request_id
            && let Some((found, sent)) = view(tx, "client_request_id", key.as_str())?
        {
            return if found.job.get() == job && sent == text && found.question == request.question {
                Ok(found)
            } else {
                Err(conflict(
                    "this clientRequestId was used for a different message".to_owned(),
                ))
            };
        }
        let found = store::job(tx, job)?.ok_or_else(|| Fail::not_found("job", job))?;
        let attempt = match found.state {
            JobState::Finished => {
                return Err(conflict(
                    "the job has ended; to go on from it, continue it".to_owned(),
                ));
            }
            JobState::Running => store::attempt(tx, job, found.attempts)?,
            _ => None,
        };
        let Some(attempt) = attempt.filter(|a| a.is_live() && !a.stop_requested) else {
            return Err(conflict(
                "the job's agent is not running (yet)".to_owned(),
            ));
        };
        let open = open_question(core, tx, job)?;
        match (request.question, &open) {
            (None, Some(open)) => {
                return Err(conflict(format!(
                    "the agent waits for the answer to its question {}: give `question` with the message",
                    open.question
                )));
            }
            (Some(asked), open) if open.as_ref().is_none_or(|open| open.question != asked) => {
                return Err(conflict(format!(
                    "the agent does not wait for an answer to question {asked}"
                )));
            }
            _ => {}
        }
        let on_its_way: bool = tx.query_row(
            "SELECT EXISTS (SELECT 1 FROM job_messages
                             WHERE job = ?1 AND attempt = ?2 AND question = ?3 AND state IN ('sent', 'received'))",
            params![i64_of(job), attempt.attempt, request.question],
            |r| r.get(0),
        )?;
        if on_its_way {
            return Err(conflict("an answer is on its way already".to_owned()));
        }
        let protocol = core
            .live()
            .get(&attempt.node)
            .and_then(|n| n.conn.as_ref())
            .filter(|c| c.ready)
            .and_then(|c| c.protocol);
        match protocol {
            None => {
                return Err(conflict(format!(
                    "node `{}` is not connected; try again when it is back",
                    attempt.node
                )));
            }
            Some(version) if version < SINCE => {
                return Err(conflict(format!(
                    "node `{}` runs a version of qarig that takes no messages; upgrade it",
                    attempt.node
                )));
            }
            Some(_) => {}
        }
        let id = MessageId::new_random();
        tx.execute(
            "INSERT INTO job_messages (id, job, attempt, node, question, text, state, by_whom, client_request_id,
                                       sent_at_ms, changed_at_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'sent', ?7, ?8, ?9, ?9)",
            params![
                id.to_string(),
                i64_of(job),
                attempt.attempt,
                attempt.node,
                request.question,
                text,
                by,
                request.client_request_id.as_ref().map(|k| k.as_str()),
                now
            ],
        )?;
        store::touch_task(tx, &found.task, now)?;
        fx.send(
            &attempt.node,
            HubFrame::Message(JobMessage {
                job: JobId::new(job),
                attempt: AttemptNo::new(attempt.attempt),
                lease_epoch: LeaseEpoch::new(attempt.lease_epoch),
                message: id,
                question: request.question,
                text: text.to_owned(),
            }),
        );
        message(tx, &id)
    })
}

/// Records that a job needs whoever waits for it, and wakes them.
pub(crate) fn note_attention(
    tx: &Connection,
    fx: &mut Effects,
    job: u64,
    kind: AttentionKind,
    now: i64,
) -> Result<(), Fail> {
    tx.execute(
        "INSERT INTO job_attention (job, kind, at_ms) VALUES (?1, ?2, ?3)",
        params![i64_of(job), enum_str(&kind), now],
    )?;
    fx.job(job);
    fx.wake = true;
    Ok(())
}

/// Notes the running jobs on nodes that have been away for a while, once each time.
pub(crate) fn note_offline(
    core: &Core,
    tx: &Connection,
    fx: &mut Effects,
    now: i64,
) -> Result<(), Fail> {
    let away: Vec<(String, i64)> = core
        .live()
        .iter()
        .filter(|(_, node)| !node.online())
        .map(|(name, node)| (name.clone(), node.offline_since_ms.max(core.started_ms)))
        .filter(|(_, since)| now - since >= OFFLINE_MS)
        .collect();
    for (node, since) in away {
        for attempt in store::live_attempts(tx, &node)? {
            let noted: bool = tx.query_row(
                "SELECT EXISTS (SELECT 1 FROM job_attention WHERE job = ?1 AND kind = 'offline' AND at_ms >= ?2)",
                params![i64_of(attempt.job), since],
                |r| r.get(0),
            )?;
            if !noted {
                note_attention(tx, fx, attempt.job, AttentionKind::Offline, now)?;
            }
        }
    }
    Ok(())
}

/// What of `jobs` needs attention now, the cursor after it, and whether any of it is newer than
/// `cursor`.
pub(crate) fn attention(
    core: &Core,
    conn: &Connection,
    jobs: &[JobId],
    cursor: u64,
) -> Result<(Vec<AttentionView>, u64, bool), Fail> {
    let (mut found, mut last, mut new) = (Vec::new(), cursor, false);
    for job in jobs {
        let facts: Option<(Option<i64>, Option<String>)> = conn
            .query_row(
                "SELECT j.quiet_since_ms, a.node FROM jobs j LEFT JOIN attempts a ON a.job = j.id AND a.attempt = j.attempts
                  WHERE j.id = ?1 AND j.state <> 'finished'",
                [i64_of(job.get())],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let Some((quiet, node)) = facts else {
            continue;
        };
        let away_since = node.and_then(|node| {
            let live = core.live();
            let node = live.get(&node).filter(|n| !n.online())?;
            Some(node.offline_since_ms.max(core.started_ms))
        });
        let question = open_question(core, conn, job.get())?;
        let waiting_for = core
            .waiting
            .lock()
            .ok()
            .and_then(|waiting| waiting.get(&job.get()).cloned())
            .filter(|waiting| waiting.reason.needs_person());
        for (kind, holds) in [
            (AttentionKind::Question, question.is_some()),
            (AttentionKind::Quiet, quiet.is_some()),
            (AttentionKind::Offline, away_since.is_some()),
            (AttentionKind::PersonNeeded, waiting_for.is_some()),
        ] {
            if !holds {
                continue;
            }
            let noted: Option<(i64, i64)> = conn
                .query_row(
                    "SELECT id, at_ms FROM job_attention WHERE job = ?1 AND kind = ?2 ORDER BY id DESC LIMIT 1",
                    params![i64_of(job.get()), enum_str(&kind)],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?;
            // Without a note of this time a node has not been away for long enough.
            let since = away_since.filter(|_| kind == AttentionKind::Offline);
            let Some((id, at)) = noted.filter(|(_, at)| since.is_none_or(|since| *at >= since))
            else {
                continue;
            };
            new |= u64_of(id) > cursor;
            last = last.max(u64_of(id));
            found.push(AttentionView {
                job: *job,
                kind,
                at: ts(at),
                question: question.clone().filter(|_| kind == AttentionKind::Question),
                waiting_for: waiting_for
                    .clone()
                    .filter(|_| kind == AttentionKind::PersonNeeded),
            });
        }
    }
    Ok((found, last, new))
}
