//! Checks: storing what a job was asked to find out and what its agent reported, the report
//! built from it, changed results, and the files shown as evidence (`docs/api.md` §3.5).

use std::collections::HashMap;
use std::path::Path;

use axum::http::{HeaderValue, header};
use axum::response::Response;
use qarig_protocol::Sha256Digest;
use qarig_protocol::api::{
    CheckCounts, CheckReview, CheckView, ErrorDetail, EvidenceState, EvidenceView, JobReport,
    ReviewCheckRequest, TaskReport,
};
use qarig_protocol::domain::{
    Baseline, CheckOutcome, CheckSpec, CheckStatus, Dispatcher, JobState, MAX_CHECK_TITLE_BYTES,
    MAX_CHECKS, Outcome, Verdict, verdict_of,
};
use qarig_protocol::ids::{ArtifactName, CheckId, JobId, NodeName, TaskId};
use qarig_protocol::node::CheckResultEvent;
use qarig_protocol::node::limits::MAX_OBSERVATION_BYTES;
use qarig_protocol::steps::truncate_text;
use rusqlite::{Connection, OptionalExtension, params};

use crate::core::{Core, Fail};
use crate::store;
use crate::util::{enum_str, i64_of, now_ms, parse_enum, ts, u32_of, u64_of};

/// Refuses checks a job cannot have: too many, an id twice, a title that is empty or too long.
pub(crate) fn check_specs(checks: &[CheckSpec]) -> Result<(), Fail> {
    let refuse = |why: String| Err(Fail::invalid(Some("checks"), why));
    if checks.len() > MAX_CHECKS {
        return refuse(format!("a job has at most {MAX_CHECKS} checks"));
    }
    let mut seen = std::collections::HashSet::new();
    for check in checks {
        if !seen.insert(&check.id) {
            return refuse(format!("the check id `{}` is given twice", check.id));
        }
        if check.title.trim().is_empty() || check.title.len() > MAX_CHECK_TITLE_BYTES {
            return refuse(format!(
                "the title of check `{}` must have 1 to {MAX_CHECK_TITLE_BYTES} bytes",
                check.id
            ));
        }
    }
    Ok(())
}

/// Stores the checks of a new job.
pub(crate) fn store_specs(conn: &Connection, job: u64, checks: &[CheckSpec]) -> Result<(), Fail> {
    for (position, check) in checks.iter().enumerate() {
        conn.execute(
            "INSERT INTO job_checks (job, position, check_id, title) VALUES (?1, ?2, ?3, ?4)",
            params![
                i64_of(job),
                i64_of(position as u64),
                check.id.as_str(),
                check.title
            ],
        )?;
    }
    Ok(())
}

/// The checks a job was asked for, in their order.
pub(crate) fn specs(conn: &Connection, job: u64) -> Result<Vec<CheckSpec>, Fail> {
    let mut stmt = conn.prepare_cached(
        "SELECT check_id, title FROM job_checks WHERE job = ?1 ORDER BY position",
    )?;
    let specs = stmt
        .query_map([i64_of(job)], |r| {
            Ok(CheckSpec {
                id: CheckId::new(r.get::<_, String>(0)?),
                title: r.get(1)?,
            })
        })?
        .collect::<Result<_, _>>()?;
    Ok(specs)
}

/// Stores a reported result. Returns whether it is new.
pub(crate) fn store_result(
    conn: &Connection,
    event: &CheckResultEvent,
    node_at_ms: i64,
    now: i64,
) -> Result<bool, Fail> {
    let (job, attempt) = (i64_of(event.job.get()), event.attempt.get());
    let inserted = conn.execute(
        "INSERT INTO check_results (job, attempt, report, check_id, title, status, baseline, observation, git_commit,
                                    changed_files, node_at_ms, received_at_ms)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)
         ON CONFLICT (job, attempt, report) DO NOTHING",
        params![
            job,
            attempt,
            event.report,
            event.check.as_str(),
            event.title.as_deref().map(|t| truncate_text(t, MAX_CHECK_TITLE_BYTES).0),
            enum_str(&event.status),
            event
                .baseline
                .filter(|_| event.status == CheckStatus::Failed)
                .map(|b| enum_str(&b)),
            truncate_text(&event.observation, MAX_OBSERVATION_BYTES).0,
            event.commit.as_deref().filter(|id| store::is_object_id(id)),
            event.changed_files,
            node_at_ms,
            now
        ],
    )?;
    if inserted == 0 {
        return Ok(false);
    }
    for (position, file) in event.evidence.iter().enumerate() {
        conn.execute(
            "INSERT INTO check_evidence (job, attempt, report, position, name, description, sha256, size, media_type)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![
                job,
                attempt,
                event.report,
                i64_of(position as u64),
                file.name.as_str(),
                truncate_text(&file.description, MAX_OBSERVATION_BYTES).0,
                file.blob.sha256.to_hex(),
                i64_of(file.blob.size),
                file.blob.media_type
            ],
        )?;
    }
    Ok(true)
}

/// A check with the facts its counts need.
struct Row {
    id: CheckId,
    title: String,
    added: bool,
    /// The latest report: its number and result.
    latest: Option<(u32, CheckStatus, Option<Baseline>)>,
    reports: u32,
    /// Where the node says the check stood at the end, when the hub does not have that report;
    /// then `latest` is empty.
    lost: Option<(CheckStatus, Option<Baseline>)>,
    review: Option<CheckReview>,
}

impl Row {
    fn new(id: CheckId, title: String, added: bool) -> Self {
        Self {
            id,
            title,
            added,
            latest: None,
            reports: 0,
            lost: None,
            review: None,
        }
    }

    /// Where the check stands, with a changed result if there is one. What the agent said of the
    /// version before the change goes with its own result only.
    fn outcome(&self) -> Option<CheckOutcome> {
        let (status, baseline) = match (&self.review, self.latest, self.lost) {
            (Some(review), ..) => (review.status, None),
            (None, Some((_, status, baseline)), _) => (status, baseline),
            (None, None, Some((status, baseline))) => (status, baseline),
            (None, None, None) => return None,
        };
        Some(CheckOutcome {
            id: self.id.clone(),
            status,
            baseline: baseline.filter(|_| status == CheckStatus::Failed),
        })
    }
}

/// The checks of a job's latest attempt: those asked for, then those the agent added.
fn rows(conn: &Connection, job: u64, attempt: u32) -> Result<Vec<Row>, Fail> {
    let mut rows: Vec<Row> = specs(conn, job)?
        .into_iter()
        .map(|spec| Row::new(spec.id, spec.title, false))
        .collect();
    let mut index: HashMap<String, usize> = rows
        .iter()
        .enumerate()
        .map(|(i, row)| (row.id.to_string(), i))
        .collect();
    let mut stmt = conn.prepare_cached(
        "SELECT report, check_id, title, status, baseline FROM check_results
          WHERE job = ?1 AND attempt = ?2 ORDER BY report",
    )?;
    let reported = stmt.query_map(params![i64_of(job), attempt], |r| {
        Ok((
            u32_of(r.get(0)?),
            r.get::<_, String>(1)?,
            r.get::<_, Option<String>>(2)?,
            r.get::<_, String>(3)?,
            r.get::<_, Option<String>>(4)?,
        ))
    })?;
    for report in reported {
        let (number, id, title, status, baseline) = report?;
        let Some(status) = parse_enum(&status) else {
            continue;
        };
        let at = *index.entry(id.clone()).or_insert_with(|| {
            let title = title.unwrap_or_else(|| id.clone());
            rows.push(Row::new(CheckId::new(id), title, true));
            rows.len() - 1
        });
        rows[at].latest = Some((number, status, baseline.and_then(|b| parse_enum(&b))));
        rows[at].reports += 1;
    }
    let at_end: Option<String> = conn
        .prepare_cached("SELECT checks_json FROM attempts WHERE job = ?1 AND attempt = ?2")?
        .query_row(params![i64_of(job), attempt], |r| r.get(0))
        .optional()?
        .flatten();
    let at_end: Vec<CheckOutcome> = at_end
        .and_then(|json| serde_json::from_str(&json).ok())
        .unwrap_or_default();
    for outcome in at_end {
        let id = outcome.id.to_string();
        let known = index.get(&id).copied();
        let latest = known.and_then(|at| rows[at].latest.map(|(_, s, b)| (s, b)));
        let same = match latest {
            Some(latest) => latest == (outcome.status, outcome.baseline),
            // Nothing was reported for a check that was asked for.
            None => known.is_some() && outcome.status == CheckStatus::NotTested,
        };
        if same {
            continue;
        }
        let at = known.unwrap_or_else(|| {
            rows.push(Row::new(outcome.id, id.clone(), true));
            rows.len() - 1
        });
        index.insert(id, at);
        rows[at].latest = None;
        rows[at].lost = Some((outcome.status, outcome.baseline));
    }
    let mut stmt = conn.prepare_cached(
        "SELECT check_id, status, reason, by_whom, at_ms FROM check_reviews WHERE job = ?1 ORDER BY id",
    )?;
    let reviews = stmt.query_map([i64_of(job)], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, String>(2)?,
            r.get::<_, String>(3)?,
            r.get::<_, i64>(4)?,
        ))
    })?;
    for review in reviews {
        let (id, status, reason, by, at) = review?;
        if let (Some(i), Some(status)) = (index.get(&id), parse_enum(&status)) {
            rows[*i].review = Some(CheckReview {
                status,
                reason,
                by,
                at: ts(at),
            });
        }
    }
    Ok(rows)
}

/// What the counts of a job depend on besides its checks.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Ended {
    pub finished: bool,
    /// The verdict to show: the job's own, or the one after a result was changed.
    pub verdict: Option<Verdict>,
}

/// The counts of a job's checks; `None` for a job without checks.
pub(crate) fn counts(
    conn: &Connection,
    job: u64,
    attempt: u32,
    ended: Ended,
) -> Result<Option<CheckCounts>, Fail> {
    let rows = rows(conn, job, attempt)?;
    count(conn, job, attempt, &rows, ended)
}

fn count(
    conn: &Connection,
    job: u64,
    attempt: u32,
    rows: &[Row],
    ended: Ended,
) -> Result<Option<CheckCounts>, Fail> {
    if rows.is_empty() {
        return Ok(None);
    }
    let mut counts = CheckCounts {
        total: rows.len() as u32,
        verdict: ended.verdict.filter(|_| ended.finished),
        ..CheckCounts::default()
    };
    for row in rows {
        let Some(outcome) = row.outcome() else {
            counts.not_tested += u32::from(ended.finished);
            continue;
        };
        counts.reported += 1;
        match outcome.status {
            CheckStatus::Passed => counts.passed += 1,
            CheckStatus::Failed if outcome.is_old_problem() => counts.failed_before += 1,
            CheckStatus::Failed => counts.failed += 1,
            CheckStatus::Blocked => counts.blocked += 1,
            CheckStatus::NotTested => counts.not_tested += 1,
        }
    }
    counts.revision = u64_of(conn.query_row(
        "SELECT (SELECT count(*) FROM check_results WHERE job = ?1 AND attempt = ?2)
              + (SELECT count(*) FROM check_reviews WHERE job = ?1)
              + (SELECT count(*) FROM artifacts WHERE job = ?1 AND attempt = ?2 AND kind = 'file')",
        params![i64_of(job), attempt],
        |r| r.get(0),
    )?);
    Ok(Some(counts))
}

/// A job's report.
pub(crate) fn job_report(conn: &Connection, job: u64, now: i64) -> Result<JobReport, Fail> {
    struct Facts {
        task: String,
        title: String,
        state: JobState,
        outcome: Option<Outcome>,
        verdict: Option<Verdict>,
        attempt: u32,
        node: Option<String>,
        commit: Option<String>,
        ended_at: Option<i64>,
    }
    let facts = conn
        .query_row(
            "SELECT j.task, j.title, j.state, j.outcome, coalesce(j.reviewed_verdict, j.verdict), j.attempts, a.node,
                    a.git_commit, a.ended_at_ms
               FROM jobs j LEFT JOIN attempts a ON a.job = j.id AND a.attempt = j.attempts WHERE j.id = ?1",
            [i64_of(job)],
            |r| {
                let text = |i: usize| r.get::<_, Option<String>>(i);
                Ok(Facts {
                    task: r.get(0)?,
                    title: r.get(1)?,
                    state: parse_enum(&r.get::<_, String>(2)?).unwrap_or(JobState::Queued),
                    outcome: text(3)?.and_then(|s| parse_enum(&s)),
                    verdict: text(4)?.and_then(|s| parse_enum(&s)),
                    attempt: u32_of(r.get(5)?),
                    node: text(6)?,
                    commit: text(7)?,
                    ended_at: r.get(8)?,
                })
            },
        )
        .optional()?
        .ok_or_else(|| Fail::not_found("job", job))?;
    let rows = rows(conn, job, facts.attempt)?;
    let finished = facts.state == JobState::Finished;
    let counts = count(
        conn,
        job,
        facts.attempt,
        &rows,
        Ended {
            finished,
            verdict: facts.verdict,
        },
    )?
    .unwrap_or_default();
    // Files are asked for that long after the end.
    let arriving = facts
        .ended_at
        .is_none_or(|ended| now.saturating_sub(ended) < store::COLLECT_WINDOW_MS);
    let checks = rows
        .into_iter()
        .map(|row| check_view(conn, job, facts.attempt, row, arriving))
        .collect::<Result<_, _>>()?;
    Ok(JobReport {
        job: JobId::new(job),
        task: TaskId::new(facts.task),
        title: facts.title,
        node: facts.node.map(NodeName::new),
        local: crate::files::changes(conn, job, facts.commit.as_deref())?,
        commit: facts.commit,
        state: facts.state,
        outcome: facts.outcome,
        counts,
        checks,
    })
}

fn check_view(
    conn: &Connection,
    job: u64,
    attempt: u32,
    row: Row,
    arriving: bool,
) -> Result<CheckView, Fail> {
    let mut view = CheckView {
        id: row.id,
        title: row.title,
        added: row.added,
        status: row.lost.map(|(status, _)| status),
        baseline: row.lost.and_then(|(_, baseline)| baseline),
        reported_at: None,
        reports: row.reports,
        changed_files: None,
        review: row.review,
        evidence: Vec::new(),
        details_missing: row.lost.is_some(),
        untrusted_observation: None,
    };
    let Some((report, status, baseline)) = row.latest else {
        return Ok(view);
    };
    view.status = Some(status);
    view.baseline = baseline;
    let (at, changed, observation): (i64, Option<bool>, String) = conn.query_row(
        "SELECT node_at_ms, changed_files, observation FROM check_results
          WHERE job = ?1 AND attempt = ?2 AND report = ?3",
        params![i64_of(job), attempt, report],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )?;
    view.reported_at = Some(ts(at));
    view.changed_files = changed;
    view.untrusted_observation = Some(observation);
    let mut stmt = conn.prepare_cached(
        "SELECT e.name, e.description, e.sha256, e.size, b.sha256 IS NOT NULL, b.removed_at_ms IS NOT NULL
           FROM check_evidence e LEFT JOIN blobs b ON b.sha256 = e.sha256
          WHERE e.job = ?1 AND e.attempt = ?2 AND e.report = ?3 ORDER BY e.position",
    )?;
    let files = stmt.query_map(params![i64_of(job), attempt, report], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, String>(2)?,
            r.get::<_, i64>(3)?,
            r.get::<_, bool>(4)?,
            r.get::<_, bool>(5)?,
        ))
    })?;
    for file in files {
        let (name, description, sha256, size, known, removed) = file?;
        let sha256 = sha256
            .parse()
            .map_err(|_| Fail::Other("a stored digest is malformed".to_owned()))?;
        view.evidence.push(EvidenceView {
            image: is_image_name(&name),
            name: ArtifactName::new(name),
            untrusted_description: description,
            sha256,
            size: u64_of(size),
            state: match (known, removed) {
                (true, false) => EvidenceState::Available,
                (false, _) if arriving => EvidenceState::Pending,
                _ => EvidenceState::Gone,
            },
        });
    }
    Ok(view)
}

fn is_image_name(name: &str) -> bool {
    let extension = name
        .rsplit_once('.')
        .map(|(_, extension)| extension.to_ascii_lowercase());
    matches!(
        extension.as_deref(),
        Some("png" | "jpg" | "jpeg" | "webp" | "gif")
    )
}

/// The reports of a task's jobs that have checks, in the order they were dispatched.
pub(crate) fn task_report(conn: &Connection, task: &str, now: i64) -> Result<TaskReport, Fail> {
    let title: Option<String> = conn
        .query_row("SELECT title FROM tasks WHERE id = ?1", [task], |r| {
            r.get(0)
        })
        .optional()?
        .ok_or_else(|| Fail::not_found("task", task))?;
    let jobs: Vec<i64> = conn
        .prepare(
            "SELECT id FROM jobs j WHERE task = ?1
                AND (EXISTS (SELECT 1 FROM job_checks c WHERE c.job = j.id)
                     OR EXISTS (SELECT 1 FROM check_results r WHERE r.job = j.id))
              ORDER BY id",
        )?
        .query_map([task], |r| r.get(0))?
        .collect::<Result<_, _>>()?;
    let jobs: Vec<JobReport> = jobs
        .into_iter()
        .map(|job| job_report(conn, u64_of(job), now))
        .collect::<Result<_, _>>()?;
    Ok(TaskReport {
        task: TaskId::new(task),
        title,
        latest_commit: jobs.iter().rev().find_map(|job| job.commit.clone()),
        jobs,
    })
}

/// Changes the result of a check, and the job's verdict with it if the agent completed its
/// work.
pub(crate) fn review(
    core: &Core,
    job: u64,
    check: &str,
    request: &ReviewCheckRequest,
) -> Result<JobReport, Fail> {
    let reason = request.reason.trim();
    if reason.is_empty() || reason.len() > MAX_OBSERVATION_BYTES {
        return Err(Fail::invalid(
            Some("reason"),
            format!("`reason` must have 1 to {MAX_OBSERVATION_BYTES} bytes"),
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
    let now = now_ms();
    core.write(|tx, fx| {
        let found = store::job(tx, job)?.ok_or_else(|| Fail::not_found("job", job))?;
        if !rows(tx, job, found.attempts)?
            .iter()
            .any(|row| row.id.as_str() == check)
        {
            return Err(Fail::not_found("check", check));
        }
        tx.execute(
            "INSERT INTO check_reviews (job, check_id, status, reason, by_whom, at_ms) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![i64_of(job), check, enum_str(&request.status), reason, by, now],
        )?;
        update_verdict(tx, job, found.attempts)?;
        store::touch_task(tx, &found.task, now)?;
        fx.job(job);
        job_report(tx, job, now)
    })
}

/// Sets the verdict after changed results of a job whose agent completed its work.
fn update_verdict(conn: &Connection, job: u64, attempt: u32) -> Result<(), Fail> {
    let completed: bool = conn.query_row(
        "SELECT outcome IS 'completed' FROM jobs WHERE id = ?1",
        [i64_of(job)],
        |r| r.get(0),
    )?;
    let rows = rows(conn, job, attempt)?;
    if !completed || !rows.iter().any(|row| row.review.is_some()) {
        return Ok(());
    }
    let outcomes: Vec<CheckOutcome> = rows
        .iter()
        .map(|row| {
            row.outcome().unwrap_or(CheckOutcome {
                id: row.id.clone(),
                status: CheckStatus::NotTested,
                baseline: None,
            })
        })
        .collect();
    conn.execute(
        "UPDATE jobs SET reviewed_verdict = ?2 WHERE id = ?1",
        params![i64_of(job), verdict_of(&outcomes).map(|v| enum_str(&v))],
    )?;
    Ok(())
}

/// A job ended: results may have been changed before.
pub(crate) fn job_ended(conn: &Connection, job: u64, attempt: u32) -> Result<(), Fail> {
    update_verdict(conn, job, attempt)
}

/// Whether `sha` was shown as evidence, and, unless only that counts, whether it is a file of
/// any attempt.
pub(crate) fn may_fetch(
    conn: &Connection,
    sha: &Sha256Digest,
    evidence_only: bool,
) -> Result<bool, Fail> {
    Ok(conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM check_evidence WHERE sha256 = ?1)
             OR (?2 = 0 AND EXISTS (SELECT 1 FROM artifacts WHERE sha256 = ?1))",
        params![sha.to_hex(), evidence_only],
        |r| r.get(0),
    )?)
}

/// What a browser may show itself: images, judged by the file's first bytes, and plain text.
/// Everything else an agent produced is only downloaded, whatever its name says: HTML and SVG
/// could run scripts as the board.
fn shown_as(head: &[u8]) -> Option<&'static str> {
    if head.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("image/png")
    } else if head.starts_with(b"\xff\xd8\xff") {
        Some("image/jpeg")
    } else if head.starts_with(b"GIF87a") || head.starts_with(b"GIF89a") {
        Some("image/gif")
    } else if head.len() >= 12 && head.starts_with(b"RIFF") && &head[8..12] == b"WEBP" {
        Some("image/webp")
    } else if is_text(head) {
        // `nosniff` keeps it text, also when it looks like HTML.
        Some("text/plain; charset=utf-8")
    } else {
        None
    }
}

/// Whether the start of a file is UTF-8 text without control characters.
fn is_text(head: &[u8]) -> bool {
    let valid = match std::str::from_utf8(head) {
        Ok(text) => text,
        // The head may end inside a character.
        Err(e) if e.error_len().is_none() => {
            std::str::from_utf8(&head[..e.valid_up_to()]).unwrap_or_default()
        }
        Err(_) => return false,
    };
    valid
        .chars()
        .all(|c| !c.is_control() || matches!(c, '\n' | '\r' | '\t' | '\u{1b}'))
}

/// Sets the headers that keep a file of an agent's from doing anything but being looked at.
pub(crate) fn guard_file(response: &mut Response, path: &Path) {
    use std::io::Read;
    let mut head = Vec::new();
    let read = std::fs::File::open(path).and_then(|file| file.take(4096).read_to_end(&mut head));
    let shown = read.ok().and_then(|_| shown_as(&head));
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static(shown.unwrap_or("application/octet-stream")),
    );
    headers.insert(
        header::CONTENT_DISPOSITION,
        HeaderValue::from_static(if shown.is_some() {
            "inline"
        } else {
            "attachment"
        }),
    );
    headers.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static("default-src 'none'; sandbox"),
    );
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    // The name is the content's digest.
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, max-age=86400, immutable"),
    );
}

/// The error for a file nobody may fetch, or that does not exist: which of the two is not
/// said.
pub(crate) fn no_file(sha: &str) -> Fail {
    Fail::api(
        ErrorDetail::NotFound {
            entity: "file".to_owned(),
            id: sha.to_owned(),
        },
        format!("file {sha} not found"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A hub restored from a backup may lack reports: what the node named at the end counts.
    #[test]
    fn results_the_hub_lost_still_count() -> Result<(), Fail> {
        let conn = crate::db::open_in_memory().unwrap_or_else(|e| panic!("{e}"));
        conn.execute_batch(&format!(
            "INSERT INTO nodes (name, created_at_ms) VALUES ('n', 1);
             INSERT INTO tasks (id, created_at_ms) VALUES ('t', 1);
             INSERT INTO agent_defs (hash, runtime, permissions, verdict_mode, definition_json, first_used_at_ms)
             VALUES ('{def}', 'codex', 'read-only', 'none', '{{}}', 1);
             INSERT INTO jobs (id, task, title, agent, agent_def, runtime, prompt, workspace_json, requires_json,
                               state, outcome, verdict, attempts, queued_at_ms, finished_at_ms)
             VALUES (1, 't', 'x', 'a', '{def}', 'codex', 'x', '{{}}', '{{}}', 'finished', 'completed', 'passed', 1, 1, 2);
             INSERT INTO attempts (job, attempt, node, lease_epoch, phase, assigned_at_ms, ended_at_ms, outcome,
                                   node_outcome, process_end, checks_json)
             VALUES (1, 1, 'n', 1, 'ended', 1, 2, 'completed', 'completed', 'exited',
                     '[{{\"id\":\"A1\",\"status\":\"passed\"}},{{\"id\":\"A2\",\"status\":\"passed\"}},
                       {{\"id\":\"A3\",\"status\":\"not_tested\"}},{{\"id\":\"X1\",\"status\":\"passed\"}}]');
             INSERT INTO job_checks VALUES (1, 0, 'A1', 'one'), (1, 1, 'A2', 'two'), (1, 2, 'A3', 'three');
             INSERT INTO check_results (job, attempt, report, check_id, status, observation, node_at_ms, received_at_ms)
             VALUES (1, 1, 1, 'A1', 'passed', 'seen', 1, 1), (1, 1, 2, 'A2', 'blocked', 'at first', 1, 1);",
            def = "0".repeat(64)
        ))
        .unwrap_or_else(|e| panic!("{e}"));
        let report = job_report(&conn, 1, 3)?;
        let got: Vec<_> = report
            .checks
            .iter()
            .map(|c| (c.id.as_str(), c.status, c.details_missing))
            .collect();
        let passed = Some(CheckStatus::Passed);
        assert_eq!(
            got,
            [
                ("A1", passed, false),
                ("A2", passed, true),
                ("A3", None, false),
                ("X1", passed, true)
            ]
        );
        assert_eq!((report.counts.passed, report.counts.not_tested), (3, 1));
        Ok(())
    }

    #[test]
    fn only_images_and_text_are_shown() {
        assert_eq!(shown_as(b"\x89PNG\r\n\x1a\nrest"), Some("image/png"));
        assert_eq!(shown_as(b"\xff\xd8\xff\xe0"), Some("image/jpeg"));
        assert_eq!(shown_as(b"RIFF\0\0\0\0WEBPVP8 "), Some("image/webp"));
        assert_eq!(
            shown_as("日志\nok".as_bytes()),
            Some("text/plain; charset=utf-8")
        );
        // Cut inside a character.
        assert!(shown_as(&"日志".as_bytes()[..4]).is_some());
        // Text to the browser as well, never a page.
        for page in ["<!doctype html><script>x()</script>", "<svg onload=x()>"] {
            assert_eq!(shown_as(page.as_bytes()), Some("text/plain; charset=utf-8"));
        }
        assert_eq!(shown_as(b"PK\x03\x04\0\0"), None);
        assert_eq!(shown_as(b"\x7fELF\x02\x01"), None);
    }
}
