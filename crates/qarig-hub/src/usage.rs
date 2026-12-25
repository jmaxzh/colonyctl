//! Usage reconciliation (`docs/data-model.md` §4, ADR 0023): whether an attempt's
//! per-request usage of record adds up to the cumulative totals its runtime reported,
//! and, for Codex, which telemetry requests match rollout records.
//!
//! [`reconcile`] is a pure function of what is stored for one attempt; the hub runs it
//! ([`reconcile_attempt`]) whenever a batch of events applied a `usage`, `usage_totals`,
//! `usage_summary`, `job_finished` or a `dropped` marker of a `usage` event for the
//! attempt, so the result does not depend on the order in which they arrived. It never
//! corrects anything: a mismatch is recorded as such.
//!
//! 1. Every runtime needs a source of per-request records: Codex its rollout
//!    (`codex_rollout`), Claude Code its telemetry (`otel`). A source is complete when the
//!    node reported it (`usage_sources`) and its rows have arrived. The report overtakes
//!    the rows, and the node may replace unsent `usage` events with `dropped` markers
//!    under backlog pressure, also after it reported the source: markers beyond the
//!    `dropped` counts of the reported sources stand in for missing rows, so a dropped
//!    record ends the wait.
//! 2. The attempt is checked once it ended, its needed source is complete and it has
//!    cumulative totals. A needed source that reported no record at all (no telemetry,
//!    a rollout without usage lines) leaves nothing to check: the job's tokens are its
//!    totals, and it stays unchecked.
//! 3. A record of a needed source that never became a row (dropped under backlog
//!    pressure, before or after the report) makes the attempt a mismatch. Otherwise, per
//!    class (`input_uncached`, `cache_read`, `cache_write`, `output`), the sum of the
//!    attempt's `authoritative` rows must equal its latest totals exactly. For Codex
//!    the rule is wider, because a turn that is stopped can leave the protocol totals
//!    one request behind the rollout without anything being lost: the rollout records
//!    must add up exactly to the last record's `thread_token_usage` (the rollout's own
//!    running total, when it has one), and the protocol totals must equal either their
//!    sum or the sum of the first records in order; the number of records they lag is
//!    recorded and is no mismatch. The order is the rollout's, by the records' running
//!    totals, not the order they arrived in ([`rollout_records`]). `thread_token_usage` counts the whole thread: in
//!    a copy of an earlier attempt's session, what it says before the first record is
//!    subtracted first. Agreement gives `usage_reconciled = 1`, anything else
//!    `0`; `usage_mismatch_json` holds the details either way ([`details`]).
//! 4. Codex telemetry is matched once the rollout and the telemetry are both complete:
//!    in each session, telemetry requests in their order are matched to the next rollout
//!    record, in the rollout's order, with equal token counts. Matched rows become `cross_check` with `matches`
//!    pointing at the rollout row, the others stay `auxiliary` (spike S4's background
//!    request). A rollout record without telemetry is no mismatch: telemetry may be off.

use std::collections::BTreeMap;

use qarig_protocol::domain::RuntimeId;
use qarig_protocol::usage::TokenCounts;
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};

use crate::core::Fail;
use crate::util::{i64_of, u64_of};

/// The usage source of Codex rollout records.
const CODEX_ROLLOUT: &str = "codex_rollout";
/// The usage source of telemetry records.
const OTEL: &str = "otel";
/// The row role of the usage of record.
const AUTHORITATIVE: &str = "authoritative";
/// The row role of a telemetry request matched to a rollout record.
const CROSS_CHECK: &str = "cross_check";
/// The row role of a request that is not billed to the job.
const AUXILIARY: &str = "auxiliary";

/// What the node reported about a usage source of the attempt (`usage_sources`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct SourceReport {
    /// How many records of the source it sent.
    pub records: u64,
    /// How many it had to drop before it reported.
    pub dropped: u64,
}

/// A `usage_requests` row of the attempt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Row {
    /// The row id.
    pub id: i64,
    /// The usage source (`codex_rollout`, `otel`, ...).
    pub source: String,
    /// The request id.
    pub request_id: String,
    /// The role it was stored with.
    pub role: String,
    /// The agent session.
    pub session: Option<String>,
    /// Its token counts.
    pub tokens: TokenCounts,
    /// For a Codex rollout record, the thread's running total after it
    /// (`thread_token_usage` in its raw usage), if it has one.
    pub cumulative: Option<TokenCounts>,
}

/// Everything stored for one attempt that reconciliation reads.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct AttemptUsage {
    /// The job's runtime; `None` when the hub does not know it.
    pub runtime: Option<RuntimeId>,
    /// Whether the attempt ended (the node reported its end, or the hub decided it).
    pub ended: bool,
    /// The reported sources, by source name.
    pub sources: BTreeMap<String, SourceReport>,
    /// The attempt's usage rows, in the order they were stored.
    pub rows: Vec<Row>,
    /// The latest cumulative totals, if any.
    pub totals: Option<TokenCounts>,
    /// Whether the session is a copy of an earlier attempt's: Codex goes on counting from
    /// there in `thread_token_usage`.
    pub copied: bool,
    /// How many `dropped` markers of `usage` events the attempt's node sent for it.
    pub dropped_markers: u64,
}

/// What reconciliation decided for an attempt.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Reconciliation {
    /// The role and matched rollout row of every Codex telemetry row: `cross_check` with
    /// the rollout row it matched, or `auxiliary`.
    pub telemetry: Vec<(i64, &'static str, Option<i64>)>,
    /// `usage_reconciled`: `None` not checked, else whether the classes agree.
    pub reconciled: Option<bool>,
    /// `usage_mismatch_json`, when checked.
    pub details: Option<Value>,
}

/// A row's role after reconciliation: the one decided for a Codex telemetry row, else the
/// one it was stored with.
fn final_role(row: &Row, telemetry: &[(i64, &'static str, Option<i64>)]) -> &'static str {
    if let Some((_, role, _)) = telemetry.iter().find(|(id, _, _)| *id == row.id) {
        return role;
    }
    match row.role.as_str() {
        AUTHORITATIVE => AUTHORITATIVE,
        CROSS_CHECK => CROSS_CHECK,
        _ => AUXILIARY,
    }
}

/// The sources of per-request usage of record a runtime's attempts need (ADR 0023).
fn needed_sources(runtime: Option<&RuntimeId>) -> &'static [&'static str] {
    match runtime {
        Some(RuntimeId::Codex) => &[CODEX_ROLLOUT],
        Some(RuntimeId::ClaudeCode) => &[OTEL],
        _ => &[],
    }
}

impl AttemptUsage {
    fn rows_of(&self, source: &str) -> u64 {
        self.rows.iter().filter(|r| r.source == source).count() as u64
    }

    /// `dropped` markers not accounted for by the reported sources' `dropped` counts:
    /// records dropped after their source was reported, or of a source not reported yet.
    fn unaccounted_drops(&self) -> u64 {
        let reported: u64 = self.sources.values().map(|s| s.dropped).sum();
        self.dropped_markers.saturating_sub(reported)
    }

    /// Whether every one of `sources` was reported and its rows have arrived, counting
    /// unaccounted markers as rows that never will.
    fn complete(&self, sources: &[&str]) -> bool {
        let mut missing = 0u64;
        for source in sources {
            let Some(report) = self.sources.get(*source) else {
                return false;
            };
            missing += report.records.saturating_sub(self.rows_of(source));
        }
        missing <= self.unaccounted_drops()
    }
}

/// Reconciles one attempt (the module documentation has the rules).
pub(crate) fn reconcile(usage: &AttemptUsage) -> Reconciliation {
    let codex = usage.runtime == Some(RuntimeId::Codex);
    let matched = (codex && usage.ended && usage.complete(&[CODEX_ROLLOUT, OTEL]))
        .then(|| match_telemetry(&usage.rows));
    let telemetry: Vec<(i64, &'static str, Option<i64>)> = if codex {
        usage
            .rows
            .iter()
            .filter(|r| r.source == OTEL)
            .map(|r| {
                let rollout = matched.as_ref().and_then(|m| m.get(&r.id).copied());
                match rollout {
                    Some(rollout) => (r.id, CROSS_CHECK, Some(rollout)),
                    None => (r.id, AUXILIARY, None),
                }
            })
            .collect()
    } else {
        Vec::new()
    };
    let role_of = |row: &Row| -> &'static str { final_role(row, &telemetry) };

    let needed = needed_sources(usage.runtime.as_ref());
    let unchecked = Reconciliation {
        telemetry: telemetry.clone(),
        reconciled: None,
        details: None,
    };
    let Some(totals) = usage.totals else {
        return unchecked;
    };
    if !usage.ended || needed.is_empty() || !usage.complete(needed) {
        return unchecked;
    }
    let nothing_reported = needed.iter().all(|source| {
        usage
            .sources
            .get(*source)
            .is_some_and(|r| r.records == 0 && r.dropped == 0)
    });
    if nothing_reported {
        return unchecked;
    }

    let authoritative = usage
        .rows
        .iter()
        .filter(|r| role_of(r) == AUTHORITATIVE)
        .fold(TokenCounts::default(), |sum, r| sum + r.tokens);
    // Records of the needed sources that never became rows.
    let lost: u64 = needed
        .iter()
        .map(|source| {
            let report = usage.sources.get(*source).copied().unwrap_or_default();
            report.dropped + report.records.saturating_sub(usage.rows_of(source))
        })
        .sum();
    let codex_check = codex.then(|| codex_totals(usage, totals));
    let agree = lost == 0
        && match &codex_check {
            Some(check) => check.adds_up != Some(false) && check.lag.is_some(),
            None => same_classes(&authoritative, &totals),
        };
    let auxiliary = usage
        .rows
        .iter()
        .filter(|r| role_of(r) == AUXILIARY)
        .count();
    let matches = matched
        .as_ref()
        .map(|m| (m.len(), telemetry.len().saturating_sub(m.len())));
    let mut details = details(usage, needed, authoritative, totals, auxiliary, matches);
    if let Some(check) = codex_check {
        details["rolloutTotals"] = check.cumulative.map_or(Value::Null, |c| classes_json(&c));
        details["rolloutAddsUp"] = json!(check.adds_up);
        details["totalsLag"] = json!(check.lag);
    }
    Reconciliation {
        details: Some(details),
        telemetry,
        reconciled: Some(agree),
    }
}

/// How a Codex attempt's rollout records relate to its own running total and to the
/// protocol totals.
struct CodexCheck {
    /// The last rollout record's `thread_token_usage`, if it has one.
    cumulative: Option<TokenCounts>,
    /// Whether the records add up to it (`None` without one).
    adds_up: Option<bool>,
    /// How many records the protocol totals lag behind: 0 when they equal the sum of the
    /// records, `n` when they equal the sum of all but the last `n`; `None` when neither.
    lag: Option<usize>,
}

/// Checks a Codex attempt's rollout records against the rollout's own running total and
/// the protocol `totals` (rule 3 of the module documentation).
fn codex_totals(usage: &AttemptUsage, totals: TokenCounts) -> CodexCheck {
    let records = rollout_records(&usage.rows);
    let sum = records
        .iter()
        .fold(TokenCounts::default(), |sum, r| sum + r.tokens);
    let mut cumulative = records.last().and_then(|r| r.cumulative);
    if usage.copied {
        // What was used before the first record was used in the session it was copied from.
        let before = records.first().and_then(|r| r.cumulative?.since(&r.tokens));
        cumulative = cumulative.map(|c| before.and_then(|b| c.since(&b)).unwrap_or(c));
    }
    let adds_up = cumulative.map(|c| same_classes(&sum, &c));
    let mut prefix = TokenCounts::default();
    let mut prefixes = vec![prefix];
    for record in &records {
        prefix = prefix + record.tokens;
        prefixes.push(prefix);
    }
    let lag = prefixes
        .iter()
        .rposition(|p| same_classes(p, &totals))
        .map(|k| records.len() - k);
    CodexCheck {
        cumulative,
        adds_up,
        lag,
    }
}

/// The Codex rollout records among `rows`, in the rollout's order: by the thread's
/// running total after each (`thread_token_usage`), which grows with every response, then
/// by row id. Row ids give the order the records arrived in, which is not the rollout's
/// when the node dropped a record under backlog pressure and sent it again after a
/// reconnect. Records without a running total keep their stored order, before the
/// others.
fn rollout_records(rows: &[Row]) -> Vec<&Row> {
    let mut records: Vec<&Row> = rows.iter().filter(|r| r.source == CODEX_ROLLOUT).collect();
    records.sort_by_key(|r| (r.cumulative.as_ref().map(grand_total), r.id));
    records
}

/// The sum of the reconciled classes, for ordering running totals.
fn grand_total(counts: &TokenCounts) -> u64 {
    counts
        .input_uncached
        .saturating_add(counts.cache_read)
        .saturating_add(counts.cache_write)
        .saturating_add(counts.output)
}

/// Whether two counts agree in every class that is reconciled (reasoning is part of
/// output and not compared on its own).
fn same_classes(a: &TokenCounts, b: &TokenCounts) -> bool {
    a.input_uncached == b.input_uncached
        && a.cache_read == b.cache_read
        && a.cache_write == b.cache_write
        && a.output == b.output
}

/// The reconciled classes of `counts` as JSON.
fn classes_json(counts: &TokenCounts) -> Value {
    json!({
        "inputUncached": counts.input_uncached,
        "cacheRead": counts.cache_read,
        "cacheWrite": counts.cache_write,
        "output": counts.output,
    })
}

/// The thread's running total in a Codex rollout record's raw usage
/// (`thread_token_usage`), normalised like the record itself: `input_tokens` include
/// cached tokens. `None` when the record has none or it is not readable.
pub(crate) fn codex_cumulative(raw: &Value) -> Option<TokenCounts> {
    let thread = raw.get("thread_token_usage")?;
    let count = |name: &str| thread.get(name).and_then(Value::as_u64);
    let input = count("input_tokens")?;
    let output = count("output_tokens")?;
    let cached = count("cached_input_tokens").unwrap_or(0);
    Some(TokenCounts {
        input_uncached: input.saturating_sub(cached),
        cache_read: cached,
        cache_write: count("cache_write_input_tokens").unwrap_or(0),
        output,
        reasoning: count("reasoning_output_tokens"),
    })
}

/// `usage_mismatch_json`: per class the authoritative sum, the totals and the difference
/// (authoritative minus totals); per needed source what the node reported, how many rows
/// arrived and how many it dropped; the needed sources without rows; the `usage` records
/// dropped for the attempt; the rows not counted (`auxiliary`); for Codex, once matched,
/// how many telemetry requests matched rollout records and how many did not. For Codex,
/// [`reconcile`] adds the rollout's own running total (`rolloutTotals`), whether the
/// records add up to it (`rolloutAddsUp`) and how many records the protocol totals lag
/// (`totalsLag`).
fn details(
    usage: &AttemptUsage,
    needed: &[&str],
    authoritative: TokenCounts,
    totals: TokenCounts,
    auxiliary: usize,
    matches: Option<(usize, usize)>,
) -> Value {
    let class = |sum: u64, total: u64| {
        json!({
            "authoritative": sum,
            "totals": total,
            "difference": i128::from(sum) - i128::from(total),
        })
    };
    let mut sources = serde_json::Map::new();
    let mut missing = Vec::new();
    for source in needed {
        let report = usage.sources.get(*source).copied().unwrap_or_default();
        let rows = usage.rows_of(source);
        if rows == 0 {
            missing.push(*source);
        }
        sources.insert(
            (*source).to_owned(),
            json!({ "records": report.records, "rows": rows, "dropped": report.dropped }),
        );
    }
    let reported_drops: u64 = usage.sources.values().map(|s| s.dropped).sum();
    let mut details = json!({
        "classes": {
            "inputUncached": class(authoritative.input_uncached, totals.input_uncached),
            "cacheRead": class(authoritative.cache_read, totals.cache_read),
            "cacheWrite": class(authoritative.cache_write, totals.cache_write),
            "output": class(authoritative.output, totals.output),
        },
        "sources": sources,
        "missingSources": missing,
        "droppedRecords": usage.dropped_markers.max(reported_drops),
        "auxiliaryRows": auxiliary,
    });
    if let Some((matched, unmatched)) = matches {
        details["telemetry"] = json!({ "matched": matched, "unmatched": unmatched });
    }
    details
}

/// The position of a Codex telemetry request among the attempt's: the number after the
/// last `:` of its derived id (`<conversation id>:<n>`).
fn position(request_id: &str) -> u64 {
    request_id
        .rsplit_once(':')
        .and_then(|(_, n)| n.parse().ok())
        .unwrap_or(u64::MAX)
}

/// Whether a telemetry request and a rollout record report the same tokens: every class,
/// and reasoning where both report it.
fn same_tokens(a: &TokenCounts, b: &TokenCounts) -> bool {
    same_classes(a, b)
        && match (a.reasoning, b.reasoning) {
            (Some(x), Some(y)) => x == y,
            _ => true,
        }
}

/// Matches Codex telemetry requests to rollout records: per session, telemetry in its
/// order, each to the next rollout record (in the rollout's order, [`rollout_records`])
/// with the same tokens. Returns the rollout row of every matched telemetry row.
fn match_telemetry(rows: &[Row]) -> BTreeMap<i64, i64> {
    let mut rollout: BTreeMap<Option<&str>, Vec<&Row>> = BTreeMap::new();
    for row in rollout_records(rows) {
        rollout.entry(row.session.as_deref()).or_default().push(row);
    }
    let mut telemetry: Vec<&Row> = rows.iter().filter(|r| r.source == OTEL).collect();
    telemetry.sort_by_key(|r| (r.session.clone(), position(&r.request_id), r.id));
    let mut cursors: BTreeMap<Option<&str>, usize> = BTreeMap::new();
    let mut matched = BTreeMap::new();
    for row in telemetry {
        let session = row.session.as_deref();
        let Some(records) = rollout.get(&session) else {
            continue;
        };
        let cursor = cursors.entry(session).or_default();
        if let Some(offset) = records[*cursor..]
            .iter()
            .position(|r| same_tokens(&r.tokens, &row.tokens))
        {
            matched.insert(row.id, records[*cursor + offset].id);
            *cursor += offset + 1;
        }
    }
    matched
}

/// Loads what is stored for an attempt of `node`; `None` when it has no such attempt.
fn load(tx: &Connection, node: &str, job: u64, attempt: u32) -> Result<Option<AttemptUsage>, Fail> {
    let found: Option<(bool, String)> = tx
        .query_row(
            "SELECT a.phase IN ('ended', 'lost') OR a.node_outcome IS NOT NULL, j.runtime
               FROM attempts a JOIN jobs j ON j.id = a.job
              WHERE a.job = ?1 AND a.attempt = ?2 AND a.node = ?3",
            params![i64_of(job), attempt, node],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let Some((ended, runtime)) = found else {
        return Ok(None);
    };
    let mut sources = BTreeMap::new();
    let mut select = tx.prepare(
        "SELECT source, records, dropped FROM usage_sources WHERE job = ?1 AND attempt = ?2",
    )?;
    for row in select.query_map(params![i64_of(job), attempt], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, i64>(1)?,
            r.get::<_, i64>(2)?,
        ))
    })? {
        let (source, records, dropped) = row?;
        sources.insert(
            source,
            SourceReport {
                records: u64_of(records),
                dropped: u64_of(dropped),
            },
        );
    }
    let mut select = tx.prepare(
        "SELECT id, source, request_id, role, session_id, input_uncached, cache_read, cache_write,
                output, reasoning, raw_usage_json
           FROM usage_requests WHERE job = ?1 AND attempt = ?2 ORDER BY id",
    )?;
    let rows = select
        .query_map(params![i64_of(job), attempt], |r| {
            let source: String = r.get(1)?;
            let cumulative = if source == CODEX_ROLLOUT {
                serde_json::from_str::<Value>(&r.get::<_, String>(10)?)
                    .ok()
                    .and_then(|raw| codex_cumulative(&raw))
            } else {
                None
            };
            Ok(Row {
                id: r.get(0)?,
                source,
                request_id: r.get(2)?,
                role: r.get(3)?,
                session: r.get(4)?,
                tokens: TokenCounts {
                    input_uncached: u64_of(r.get(5)?),
                    cache_read: u64_of(r.get(6)?),
                    cache_write: u64_of(r.get(7)?),
                    output: u64_of(r.get(8)?),
                    reasoning: r.get::<_, Option<i64>>(9)?.map(u64_of),
                },
                cumulative,
            })
        })?
        .collect::<Result<Vec<_>, _>>()?;
    let totals = totals(tx, job, attempt)?;
    let copied: bool = tx.query_row(
        "SELECT continues_new_session IS 0 FROM jobs WHERE id = ?1",
        [i64_of(job)],
        |r| r.get(0),
    )?;
    let dropped_markers: i64 = tx.query_row(
        "SELECT count(*) FROM node_events INDEXED BY node_events_dropped
          WHERE job = ?1 AND attempt = ?2 AND node = ?3 AND kind = 'dropped' AND applied = 1
            AND json_extract(body_json, '$.originalKind') = 'usage'",
        params![i64_of(job), attempt, node],
        |r| r.get(0),
    )?;
    Ok(Some(AttemptUsage {
        runtime: runtime.parse().ok(),
        ended,
        sources,
        rows,
        totals,
        copied,
        dropped_markers: u64_of(dropped_markers),
    }))
}

/// The latest cumulative totals of an attempt.
pub(crate) fn totals(
    conn: &Connection,
    job: u64,
    attempt: u32,
) -> Result<Option<TokenCounts>, Fail> {
    Ok(conn
        .query_row(
            "SELECT input_uncached, cache_read, cache_write, output, reasoning FROM usage_totals
              WHERE job = ?1 AND attempt = ?2 ORDER BY node_at_ms DESC, id DESC LIMIT 1",
            params![i64_of(job), attempt],
            |r| {
                Ok(TokenCounts {
                    input_uncached: u64_of(r.get(0)?),
                    cache_read: u64_of(r.get(1)?),
                    cache_write: u64_of(r.get(2)?),
                    output: u64_of(r.get(3)?),
                    reasoning: r.get::<_, Option<i64>>(4)?.map(u64_of),
                })
            },
        )
        .optional()?)
}

/// Reconciles the attempt `(job, attempt)` of `node` and stores the result: the roles of
/// Codex telemetry rows, `usage_reconciled` and `usage_mismatch_json`. Returns whether
/// anything changed.
pub(crate) fn reconcile_attempt(
    tx: &Connection,
    node: &str,
    job: u64,
    attempt: u32,
) -> Result<bool, Fail> {
    let Some(usage) = load(tx, node, job, attempt)? else {
        return Ok(false);
    };
    let result = reconcile(&usage);
    let mut changed = false;
    for (id, role, matches) in &result.telemetry {
        changed |= tx.execute(
            "UPDATE usage_requests SET role = ?2, matches = ?3
              WHERE id = ?1 AND (role <> ?2 OR matches IS NOT ?3)",
            params![id, role, matches],
        )? > 0;
    }
    let details = result.details.as_ref().map(Value::to_string);
    changed |= tx.execute(
        "UPDATE attempts SET usage_reconciled = ?3, usage_mismatch_json = ?4
          WHERE job = ?1 AND attempt = ?2
            AND (usage_reconciled IS NOT ?3 OR usage_mismatch_json IS NOT ?4)",
        params![i64_of(job), attempt, result.reconciled, details],
    )? > 0;
    Ok(changed)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tokens(input: u64, cached: u64, output: u64) -> TokenCounts {
        TokenCounts {
            input_uncached: input,
            cache_read: cached,
            cache_write: 0,
            output,
            reasoning: None,
        }
    }

    fn row(id: i64, source: &str, request_id: &str, role: &str, t: TokenCounts) -> Row {
        Row {
            id,
            source: source.to_owned(),
            request_id: request_id.to_owned(),
            role: role.to_owned(),
            session: Some("thr_1".to_owned()),
            tokens: t,
            cumulative: None,
        }
    }

    /// A rollout record with the thread's running total after it.
    fn record(id: i64, request_id: &str, t: TokenCounts, cumulative: TokenCounts) -> Row {
        Row {
            cumulative: Some(cumulative),
            ..row(id, CODEX_ROLLOUT, request_id, AUTHORITATIVE, t)
        }
    }

    fn report(records: u64, dropped: u64) -> SourceReport {
        SourceReport { records, dropped }
    }

    /// A Codex attempt as spike S4 saw it: two rollout records that add up to the totals,
    /// and three telemetry requests, the first a 2-token background request.
    fn codex() -> AttemptUsage {
        AttemptUsage {
            copied: false,
            runtime: Some(RuntimeId::Codex),
            ended: true,
            sources: BTreeMap::from([
                (CODEX_ROLLOUT.to_owned(), report(2, 0)),
                (OTEL.to_owned(), report(3, 0)),
            ]),
            rows: vec![
                row(1, OTEL, "thr_1:1", AUXILIARY, tokens(2, 0, 0)),
                row(2, OTEL, "thr_1:2", AUXILIARY, tokens(800, 200, 50)),
                row(3, OTEL, "thr_1:3", AUXILIARY, tokens(700, 300, 30)),
                record(4, "resp_1", tokens(800, 200, 50), tokens(800, 200, 50)),
                record(5, "resp_2", tokens(700, 300, 30), tokens(1500, 500, 80)),
            ],
            totals: Some(tokens(1500, 500, 80)),
            dropped_markers: 0,
        }
    }

    fn details(result: &Reconciliation) -> &Value {
        result.details.as_ref().unwrap_or(&Value::Null)
    }

    #[test]
    fn codex_rollout_records_that_add_up_reconcile_and_match_the_telemetry() {
        let result = reconcile(&codex());
        assert_eq!(result.reconciled, Some(true));
        assert_eq!(
            result.telemetry,
            vec![
                (1, AUXILIARY, None),
                (2, CROSS_CHECK, Some(4)),
                (3, CROSS_CHECK, Some(5)),
            ]
        );
        let details = details(&result);
        assert_eq!(
            details["classes"]["output"],
            json!({"authoritative": 80, "totals": 80, "difference": 0})
        );
        assert_eq!(
            details["sources"],
            json!({"codex_rollout": {"records": 2, "rows": 2, "dropped": 0}})
        );
        assert_eq!(details["missingSources"], json!([]));
        assert_eq!(details["droppedRecords"], 0);
        assert_eq!(details["auxiliaryRows"], 1);
        assert_eq!(details["telemetry"], json!({"matched": 2, "unmatched": 1}));
        assert_eq!(
            details["rolloutTotals"],
            json!({"inputUncached": 1500, "cacheRead": 500, "cacheWrite": 0, "output": 80})
        );
        assert_eq!(details["rolloutAddsUp"], true);
        assert_eq!(details["totalsLag"], 0);
    }

    /// A rollout record the node dropped under backlog pressure and sent again after a
    /// reconnect is stored after the records that followed it: its running total, not its
    /// row id, gives its place, for the running total, the lag and the telemetry match.
    #[test]
    fn codex_rollout_records_stored_out_of_order_keep_the_rollouts_order() {
        let mut usage = codex();
        // resp_1 arrived after resp_2.
        usage.rows[3].id = 6;
        usage.rows.swap(3, 4);
        let result = reconcile(&usage);
        assert_eq!(result.reconciled, Some(true), "{:?}", result.details);
        assert_eq!(details(&result)["rolloutAddsUp"], true);
        assert_eq!(details(&result)["totalsLag"], 0);
        assert_eq!(
            result.telemetry,
            vec![
                (1, AUXILIARY, None),
                (2, CROSS_CHECK, Some(6)),
                (3, CROSS_CHECK, Some(5)),
            ]
        );
        usage.totals = Some(tokens(800, 200, 50));
        let result = reconcile(&usage);
        assert_eq!(result.reconciled, Some(true));
        assert_eq!(details(&result)["totalsLag"], 1);
    }

    /// A stopped turn can leave the protocol totals behind the rollout: equal to the sum
    /// of the first records in order is a lag, not a mismatch.
    /// A copy of an earlier session: Codex counts on from what that had used.
    #[test]
    fn a_copied_session_leaves_out_what_was_used_before() {
        let before = tokens(500, 100, 50);
        let (a, b) = (tokens(1000, 400, 20), tokens(300, 100, 10));
        let mut usage = AttemptUsage {
            totals: Some(a + b),
            rows: vec![
                record(1, "resp_1", a, before + a),
                record(2, "resp_2", b, before + a + b),
            ],
            sources: [(CODEX_ROLLOUT.to_owned(), report(2, 0))].into(),
            ..codex()
        };
        assert_eq!(reconcile(&usage).reconciled, Some(false));
        usage.copied = true;
        assert_eq!(reconcile(&usage).reconciled, Some(true));
    }

    #[test]
    fn codex_totals_may_lag_the_rollout() {
        let mut usage = codex();
        usage.totals = Some(tokens(800, 200, 50));
        let result = reconcile(&usage);
        assert_eq!(result.reconciled, Some(true));
        assert_eq!(details(&result)["totalsLag"], 1);
        assert_eq!(details(&result)["classes"]["output"]["difference"], 30);
        // Totals before the first record lag by every record.
        usage.totals = Some(TokenCounts::default());
        assert_eq!(details(&reconcile(&usage))["totalsLag"], 2);
        // Totals that are no prefix sum are a mismatch.
        usage.totals = Some(tokens(700, 300, 30));
        let result = reconcile(&usage);
        assert_eq!(result.reconciled, Some(false));
        assert_eq!(details(&result)["totalsLag"], Value::Null);
        // So are totals ahead of the records.
        usage.totals = Some(tokens(1600, 500, 80));
        assert_eq!(reconcile(&usage).reconciled, Some(false));
    }

    /// The records must add up to the rollout's own running total, also when the protocol
    /// totals agree with them; a rollout without running totals skips that check.
    #[test]
    fn codex_records_must_add_up_to_the_rollouts_running_total() {
        let mut usage = codex();
        usage.rows[4].cumulative = Some(tokens(1500, 500, 81));
        let result = reconcile(&usage);
        assert_eq!(result.reconciled, Some(false));
        assert_eq!(details(&result)["rolloutAddsUp"], false);
        assert_eq!(details(&result)["totalsLag"], 0);

        for row in &mut usage.rows {
            row.cumulative = None;
        }
        let result = reconcile(&usage);
        assert_eq!(result.reconciled, Some(true));
        assert_eq!(details(&result)["rolloutTotals"], Value::Null);
        assert_eq!(details(&result)["rolloutAddsUp"], Value::Null);
    }

    #[test]
    fn running_totals_are_read_from_the_raw_usage() {
        let raw = json!({
            "usage": {"input_tokens": 9},
            "thread_token_usage": {"input_tokens": 1000, "cached_input_tokens": 400,
                                   "cache_write_input_tokens": 5, "output_tokens": 20,
                                   "reasoning_output_tokens": 8, "total_tokens": 1020}
        });
        assert_eq!(
            codex_cumulative(&raw),
            Some(TokenCounts {
                input_uncached: 600,
                cache_read: 400,
                cache_write: 5,
                output: 20,
                reasoning: Some(8),
            })
        );
        assert_eq!(codex_cumulative(&json!({"usage": {}})), None);
        assert_eq!(
            codex_cumulative(
                &json!({"thread_token_usage": {"input_tokens": -1, "output_tokens": 1}})
            ),
            None
        );
    }

    #[test]
    fn a_difference_is_a_mismatch_class_by_class() {
        let mut usage = codex();
        usage.rows[4].tokens = tokens(700, 300, 23);
        let result = reconcile(&usage);
        assert_eq!(result.reconciled, Some(false));
        let details = details(&result);
        assert_eq!(
            details["classes"]["output"],
            json!({"authoritative": 73, "totals": 80, "difference": -7})
        );
        assert_eq!(details["classes"]["inputUncached"]["difference"], 0);
        assert_eq!(details["rolloutAddsUp"], false);
        assert_eq!(details["totalsLag"], Value::Null);
        // The changed record no longer matches its telemetry request.
        assert_eq!(details["telemetry"], json!({"matched": 1, "unmatched": 2}));
        assert_eq!(result.telemetry[2], (3, AUXILIARY, None));
    }

    #[test]
    fn nothing_is_checked_before_the_end_the_sources_and_the_totals() {
        let mut usage = codex();
        usage.ended = false;
        let result = reconcile(&usage);
        assert_eq!((result.reconciled, result.details), (None, None));
        assert!(
            result
                .telemetry
                .iter()
                .all(|(_, role, m)| *role == AUXILIARY && m.is_none())
        );

        let mut usage = codex();
        usage.totals = None;
        assert_eq!(reconcile(&usage).reconciled, None);

        let mut usage = codex();
        usage.sources.remove(CODEX_ROLLOUT);
        assert_eq!(reconcile(&usage).reconciled, None);

        // The report overtook the rows: wait for them.
        let mut usage = codex();
        usage.rows.remove(4);
        assert_eq!(reconcile(&usage).reconciled, None);
    }

    /// A source that reported no record leaves nothing to check: totals only.
    #[test]
    fn a_source_without_records_leaves_the_attempt_unchecked() {
        let mut usage = codex();
        usage.rows.retain(|r| r.source != CODEX_ROLLOUT);
        usage.sources.insert(CODEX_ROLLOUT.to_owned(), report(0, 0));
        let result = reconcile(&usage);
        assert_eq!((result.reconciled, result.details), (None, None));
        // Nothing to match the telemetry to either.
        assert!(
            result
                .telemetry
                .iter()
                .all(|(_, role, _)| *role == AUXILIARY)
        );
    }

    #[test]
    fn telemetry_is_matched_only_once_both_sources_are_complete() {
        let mut usage = codex();
        usage.sources.remove(OTEL);
        let result = reconcile(&usage);
        assert_eq!(result.reconciled, Some(true), "the rollout alone decides");
        assert!(
            result
                .telemetry
                .iter()
                .all(|(_, role, _)| *role == AUXILIARY)
        );
        assert!(details(&result).get("telemetry").is_none());
        // An unmatched rollout record is not a mismatch: telemetry may be off.
        let mut usage = codex();
        usage.rows.retain(|r| r.source != OTEL);
        usage.sources.insert(OTEL.to_owned(), report(0, 0));
        let result = reconcile(&usage);
        assert_eq!(result.reconciled, Some(true));
        assert_eq!(
            details(&result)["telemetry"],
            json!({"matched": 0, "unmatched": 0})
        );
    }

    #[test]
    fn telemetry_matches_within_its_session_and_in_order() {
        let mut usage = codex();
        usage.rows[1].session = Some("thr_other".to_owned());
        // Stored out of order: positions decide.
        usage.rows.swap(0, 2);
        let result = reconcile(&usage);
        let mut roles = result.telemetry.clone();
        roles.sort();
        assert_eq!(
            roles,
            vec![
                (1, AUXILIARY, None),
                (2, AUXILIARY, None),
                (3, CROSS_CHECK, Some(5)),
            ]
        );
        // Equal requests match records one by one.
        let mut usage = codex();
        usage.rows[0].tokens = tokens(800, 200, 50);
        usage.rows[2].tokens = tokens(800, 200, 50);
        usage.rows[4].tokens = tokens(800, 200, 50);
        let result = reconcile(&usage);
        assert_eq!(
            result.telemetry,
            vec![
                (1, CROSS_CHECK, Some(4)),
                (2, CROSS_CHECK, Some(5)),
                (3, AUXILIARY, None),
            ]
        );
    }

    /// Records dropped before the report are in its `dropped` count; the attempt is then
    /// checked, and the mismatch says so.
    #[test]
    fn records_dropped_before_the_report_end_the_wait() {
        let mut usage = codex();
        usage.rows.remove(4);
        usage.sources.insert(CODEX_ROLLOUT.to_owned(), report(1, 1));
        usage.dropped_markers = 1;
        let result = reconcile(&usage);
        assert_eq!(result.reconciled, Some(false));
        let details = details(&result);
        assert_eq!(details["droppedRecords"], 1);
        assert_eq!(
            details["sources"]["codex_rollout"],
            json!({"records": 1, "rows": 1, "dropped": 1})
        );
    }

    /// A record dropped after the report arrives as a marker only: it stands in for the
    /// missing row.
    #[test]
    fn records_dropped_after_the_report_end_the_wait() {
        let mut usage = codex();
        usage.rows.remove(4);
        assert_eq!(reconcile(&usage).reconciled, None, "still waiting");
        usage.dropped_markers = 1;
        let result = reconcile(&usage);
        assert_eq!(result.reconciled, Some(false));
        assert_eq!(details(&result)["droppedRecords"], 1);
        // All records dropped: the source has no rows.
        let mut usage = codex();
        usage.rows.retain(|r| r.source != CODEX_ROLLOUT);
        usage.dropped_markers = 2;
        let result = reconcile(&usage);
        assert_eq!(result.reconciled, Some(false));
        assert_eq!(details(&result)["missingSources"], json!(["codex_rollout"]));
    }

    /// Claude Code's telemetry is its usage of record; requests without the vendor's id
    /// are auxiliary and not counted.
    #[test]
    fn claude_code_reconciles_its_telemetry() {
        let usage = AttemptUsage {
            copied: false,
            runtime: Some(RuntimeId::ClaudeCode),
            ended: true,
            sources: BTreeMap::from([(OTEL.to_owned(), report(3, 0))]),
            rows: vec![
                row(1, OTEL, "req_1", AUTHORITATIVE, tokens(10, 100, 5)),
                row(2, OTEL, "req_2", AUTHORITATIVE, tokens(20, 200, 7)),
                row(3, OTEL, "sess:3", AUXILIARY, tokens(1, 0, 1)),
            ],
            totals: Some(tokens(30, 300, 12)),
            dropped_markers: 0,
        };
        let result = reconcile(&usage);
        assert_eq!(result.reconciled, Some(true));
        assert!(result.telemetry.is_empty(), "roles stay as stored");
        assert_eq!(details(&result)["auxiliaryRows"], 1);
        assert!(details(&result).get("telemetry").is_none());

        let mut missing = usage.clone();
        missing.sources.insert(OTEL.to_owned(), report(0, 0));
        missing.rows.clear();
        assert_eq!(
            reconcile(&missing).reconciled,
            None,
            "no telemetry: totals only"
        );
    }

    #[test]
    fn runtimes_without_a_source_of_record_are_not_checked() {
        let mut usage = codex();
        usage.runtime = None;
        let result = reconcile(&usage);
        assert_eq!(result.reconciled, None);
        assert!(result.telemetry.is_empty());
    }

    /// The same rows, reports, markers, totals and end, whatever order they arrive in,
    /// give the same result.
    #[test]
    fn the_order_of_arrival_does_not_matter() {
        #[derive(Clone, Copy, Debug)]
        enum Arrival {
            Row(usize),
            Report(&'static str),
            Totals,
            End,
            Marker,
        }
        let complete = {
            let mut usage = codex();
            // One telemetry record was dropped after its source was reported.
            usage.rows.remove(0);
            usage.dropped_markers = 1;
            usage
        };
        let expected = reconcile(&complete);
        assert_eq!(expected.reconciled, Some(true));
        let all: Vec<Arrival> = (0..complete.rows.len())
            .map(Arrival::Row)
            .chain([
                Arrival::Report(CODEX_ROLLOUT),
                Arrival::Report(OTEL),
                Arrival::Totals,
                Arrival::End,
                Arrival::Marker,
            ])
            .collect();
        // Every rotation and its reverse: lifecycle first, rows first, mixed.
        let mut orders = Vec::new();
        for start in 0..all.len() {
            let mut order = all.clone();
            order.rotate_left(start);
            orders.push(order.clone());
            order.reverse();
            orders.push(order);
        }
        for order in orders {
            let mut state = AttemptUsage {
                copied: false,
                runtime: complete.runtime.clone(),
                ..AttemptUsage::default()
            };
            let mut last = reconcile(&state);
            for arrival in &order {
                match *arrival {
                    Arrival::Row(i) => {
                        state.rows.push(complete.rows[i].clone());
                        state.rows.sort_by_key(|r| r.id);
                    }
                    Arrival::Report(source) => {
                        state
                            .sources
                            .insert(source.to_owned(), complete.sources[source]);
                    }
                    Arrival::Totals => state.totals = complete.totals,
                    Arrival::End => state.ended = true,
                    Arrival::Marker => state.dropped_markers += 1,
                }
                last = reconcile(&state);
            }
            assert_eq!(last, expected, "{order:?}");
        }
    }
}
