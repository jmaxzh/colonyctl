//! Reports of checks: fetching the evidence to this machine, and writing a report as
//! Markdown (`qarig report`, the MCP tool `get_report`).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use qarig_protocol::Sha256Digest;
use qarig_protocol::api::{CheckView, EvidenceState, EvidenceView, JobReport, TaskReport};
use qarig_protocol::domain::{Baseline, CheckOutcome, CheckStatus};
use sha2::{Digest, Sha256};

use crate::client::ApiClient;
use crate::failure::Failure;
use crate::output::{local_code, wire};

/// The directory in the data directory the MCP server fetches evidence to.
pub const DOWNLOADS_DIR_NAME: &str = "downloads";

/// The most `get_report` fetches in one call.
pub const MAX_FETCHED_BYTES: u64 = 256 * 1024 * 1024;

/// How long fetched evidence is kept.
const KEEP: Duration = Duration::from_secs(7 * 24 * 60 * 60);

/// Where each fetched file lies, by digest.
pub type Fetched = BTreeMap<Sha256Digest, PathBuf>;

/// The result of a check as it counts now.
pub fn result_of(check: &CheckView) -> Option<CheckOutcome> {
    let (status, baseline) = match &check.review {
        // What the agent said of the old version goes with its own result only.
        Some(review) => (review.status, None),
        None => (check.status?, check.baseline),
    };
    Some(CheckOutcome {
        id: check.id.clone(),
        status,
        baseline,
    })
}

/// Whether a check passed.
pub fn passed(check: &CheckView) -> bool {
    result_of(check).is_some_and(|o| o.status == CheckStatus::Passed)
}

/// The extension a fetched file gets: a known one of its name, else `bin`. The rest of the
/// name, written by an agent, is not used.
fn extension(file: &EvidenceView) -> &'static str {
    let given = file
        .name
        .as_str()
        .rsplit_once('.')
        .map(|(_, extension)| extension.to_ascii_lowercase())
        .unwrap_or_default();
    [
        "png", "jpg", "jpeg", "webp", "gif", "txt", "log", "md", "json", "har", "csv", "zip", "mp4",
    ]
    .into_iter()
    .find(|known| *known == given)
    .unwrap_or("bin")
}

/// Fetches the evidence of `checks` that the hub has into `dir`, as `<sha256>.<extension>`,
/// at most `limit` bytes. Files that are there already are not fetched again. Returns where
/// each lies, and how many are missing: over the limit, or the hub did not send them. The
/// report is worth having without them.
pub async fn fetch(
    client: &ApiClient,
    checks: impl Iterator<Item = &CheckView>,
    dir: &Path,
    limit: u64,
) -> Result<(Fetched, usize), Failure> {
    let failed = |what: &Path, e: std::io::Error| {
        Failure::internal(format!("cannot write {}: {e}", what.display()))
    };
    std::fs::create_dir_all(dir).map_err(|e| failed(dir, e))?;
    let mut fetched = Fetched::new();
    let (mut bytes, mut left_out) = (0u64, 0);
    for file in checks.flat_map(|check| &check.evidence) {
        if file.state != EvidenceState::Available || fetched.contains_key(&file.sha256) {
            continue;
        }
        let path = dir.join(format!("{}.{}", file.sha256.to_hex(), extension(file)));
        let there = std::fs::metadata(&path).is_ok_and(|meta| meta.len() == file.size);
        if !there {
            if bytes.saturating_add(file.size) > limit {
                left_out += 1;
                continue;
            }
            let content = client
                .get_bytes(&["api", "v1", "files", &file.sha256.to_hex()])
                .await
                .ok()
                .filter(|c| Sha256Digest::from_bytes(Sha256::digest(c).into()) == file.sha256);
            let Some(content) = content else {
                left_out += 1;
                continue;
            };
            bytes += file.size;
            std::fs::write(&path, &content).map_err(|e| failed(&path, e))?;
        }
        fetched.insert(file.sha256, path);
    }
    Ok((fetched, left_out))
}

/// Removes fetched files that were not needed for a week.
pub fn forget_old(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let old = entry
            .metadata()
            .and_then(|meta| meta.modified())
            .is_ok_and(|at| at.elapsed().is_ok_and(|age| age > KEEP));
        if old {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

fn result_text(check: &CheckView) -> String {
    let Some(outcome) = result_of(check) else {
        return "no result".to_owned();
    };
    let mut text = match outcome.status {
        CheckStatus::Passed => "passed",
        CheckStatus::Failed if outcome.is_old_problem() => "failed before too",
        CheckStatus::Failed => "failed",
        CheckStatus::Blocked => "blocked",
        CheckStatus::NotTested => "not tested",
    }
    .to_owned();
    if check.review.is_some() {
        text.push_str(" (changed)");
    }
    text
}

/// The first line of a job's report.
fn headline(report: &JobReport) -> String {
    let counts = &report.counts;
    let mut text = format!("{} {}: ", report.job, report.title);
    match (&counts.verdict, &report.outcome) {
        (Some(verdict), _) => text.push_str(&wire(verdict)),
        (None, Some(outcome)) => text.push_str(&wire(outcome)),
        (None, None) => text.push_str(&wire(&report.state)),
    }
    text.push_str(&format!(", {} of {} passed", counts.passed, counts.total));
    for (n, what) in [
        (counts.failed, "failed"),
        (counts.failed_before, "failed before too"),
        (counts.blocked, "blocked"),
        (counts.not_tested, "not tested"),
        (
            counts.total - counts.reported,
            if report.outcome.is_none() {
                "to go"
            } else {
                ""
            },
        ),
    ] {
        if n > 0 && !what.is_empty() {
            text.push_str(&format!(", {n} {what}"));
        }
    }
    text
}

fn place(report: &JobReport) -> String {
    let node = report.node.as_ref().map_or("no node yet", |n| n.as_str());
    match &report.commit {
        Some(commit) => {
            let local = report
                .local
                .as_ref()
                .map(|changes| format!(": {}", local_code(changes)))
                .unwrap_or_default();
            format!("{node}, commit {}{local}", &commit[..commit.len().min(10)])
        }
        None => node.to_owned(),
    }
}

/// A job's report for the terminal.
pub fn text(report: &JobReport) -> String {
    let mut out = format!("{}\n  {}\n", headline(report), place(report));
    for check in &report.checks {
        out.push_str(&format!(
            "  {:<8} {:<18} {}\n",
            check.id.as_str(),
            result_text(check),
            check.title
        ));
        if !passed(check) {
            for line in check.untrusted_observation.iter().flat_map(|o| o.lines()) {
                out.push_str(&format!("           {line}\n"));
            }
        }
    }
    out
}

/// Text an agent wrote, as a Markdown quote that cannot leave it.
fn quote(text: &str) -> String {
    // A lone carriage return ends a line in Markdown, not for `lines`.
    let escaped = text
        .replace("\r\n", "\n")
        .replace('\r', "\n")
        .replace('\\', "\\\\")
        .replace('<', "&lt;");
    escaped
        .lines()
        .map(|line| {
            let mut safe = String::new();
            for c in line.chars() {
                if matches!(c, '[' | ']' | '`' | '!' | '#' | '|' | '*' | '_') {
                    safe.push('\\');
                }
                safe.push(c);
            }
            format!("> {safe}\n")
        })
        .collect()
}

/// Escapes a line of text for Markdown.
fn inline(text: &str) -> String {
    quote(&text.replace(['\r', '\n'], " "))
        .trim_start_matches("> ")
        .trim_end()
        .to_owned()
}

/// A job's report as Markdown; `files` says where the evidence lies, relative to it.
pub fn markdown(report: &JobReport, files: &BTreeMap<Sha256Digest, String>) -> String {
    let mut out = format!(
        "## {}\n\n{}\n\n",
        inline(&headline(report)),
        inline(&place(report))
    );
    if let Some(changes) = report.local.as_ref().filter(|c| c.changed_count > 0) {
        out.push_str("Not committed when it was tested:\n\n");
        for file in &changes.changed_files {
            out.push_str(&format!("- {}\n", inline(file)));
        }
        let more = (changes.changed_count as usize).saturating_sub(changes.changed_files.len());
        if more > 0 {
            out.push_str(&format!("- and {more} more\n"));
        }
        out.push('\n');
    }
    out.push_str("| Check | Result |\n|---|---|\n");
    for check in &report.checks {
        out.push_str(&format!(
            "| {} {} | {} |\n",
            check.id,
            inline(&check.title),
            result_text(check)
        ));
    }
    for check in &report.checks {
        out.push_str(&format!(
            "\n### {} {}: {}\n\n",
            check.id,
            inline(&check.title),
            result_text(check)
        ));
        if check.status == Some(CheckStatus::Failed) {
            out.push_str(match check.baseline {
                Some(Baseline::Passed) => "It works in the version before the change.\n\n",
                Some(Baseline::Failed) => "It fails in the version before the change too.\n\n",
                _ => "Not compared with the version before the change.\n\n",
            });
        }
        if let Some(observation) = &check.untrusted_observation {
            out.push_str(&quote(observation));
        }
        if let Some(review) = &check.review {
            out.push_str(&format!(
                "\nChanged to {} by {}: {}\n",
                wire(&review.status),
                inline(&review.by),
                inline(&review.reason)
            ));
        }
        for file in &check.evidence {
            let description = inline(&file.untrusted_description);
            match files.get(&file.sha256) {
                Some(path) if file.image => {
                    out.push_str(&format!("\n![{description}]({path})\n"));
                }
                Some(path) => out.push_str(&format!("\n[{description}]({path})\n")),
                None => out.push_str(&format!(
                    "\n{description} ({}, not here: {})\n",
                    inline(file.name.as_str()),
                    wire(&file.state)
                )),
            }
        }
    }
    out
}

/// A task's reports as Markdown: a table of every check in every job, then the jobs.
pub fn task_markdown(report: &TaskReport, files: &BTreeMap<Sha256Digest, String>) -> String {
    let title = report.title.as_deref().unwrap_or(report.task.as_str());
    let mut out = format!("# {}\n\n| Check |", inline(title));
    for job in &report.jobs {
        let older = job.commit.is_some() && job.commit != report.latest_commit;
        let note = if older { ", older" } else { "" };
        out.push_str(&format!(" {} {}{note} |", job.job, inline(&place(job))));
    }
    out.push_str(&format!("\n|---|{}\n", "---|".repeat(report.jobs.len())));
    let mut rows: Vec<(&str, &str)> = Vec::new();
    for check in report.jobs.iter().flat_map(|job| &job.checks) {
        let row = (check.id.as_str(), check.title.as_str());
        if !rows.contains(&row) {
            rows.push(row);
        }
    }
    for (id, title) in rows {
        out.push_str(&format!("| {id} {} |", inline(title)));
        for job in &report.jobs {
            let found = job
                .checks
                .iter()
                .find(|c| c.id.as_str() == id && c.title == title);
            out.push_str(&format!(
                " {} |",
                found.map_or_else(|| "–".to_owned(), result_text)
            ));
        }
        out.push('\n');
    }
    for job in &report.jobs {
        out.push('\n');
        out.push_str(&markdown(job, files));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_an_agent_wrote_stays_text() {
        assert_eq!(
            quote("<img src=x>\n# [a](http://x)"),
            "> &lt;img src=x>\n> \\# \\[a\\](http://x)\n"
        );
        assert_eq!(quote("a\r~~~\r\nb"), "> a\n> ~~~\n> b\n");
        assert_eq!(inline("a | b\n`c`"), "a \\| b \\`c\\`");
    }
}
