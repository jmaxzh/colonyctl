use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use ts_rs::TS;

use super::job::{Verdict, VerdictReport};
use crate::ids::CheckId;

/// The most checks a job may have.
pub const MAX_CHECKS: usize = 200;

/// The longest title of a check.
pub const MAX_CHECK_TITLE_BYTES: usize = 500;

/// One thing a job has to find out, for example "close the tab and open it again: still
/// signed in".
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CheckSpec {
    /// The check's id, unique in the job, for example `A1`.
    pub id: CheckId,
    /// What has to hold, in one sentence (at most 500 bytes).
    pub title: String,
}

/// What came out of a check.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize, JsonSchema, TS,
)]
#[serde(rename_all = "snake_case")]
pub enum CheckStatus {
    /// It holds.
    Passed,
    /// It does not hold.
    Failed,
    /// It could not be tested because of the environment (missing access, a broken setup).
    Blocked,
    /// It was left out.
    NotTested,
}

/// How the version before the change does on a check that failed.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize, JsonSchema, TS,
)]
#[serde(rename_all = "snake_case")]
pub enum Baseline {
    /// It passes there: the change broke it.
    Passed,
    /// It fails there too: an old problem.
    Failed,
    /// Nobody looked.
    NotCompared,
}

/// Where a check stood when the job ended.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
pub struct CheckOutcome {
    /// The check.
    pub id: CheckId,
    /// Its latest result; `not_tested` when none was reported.
    pub status: CheckStatus,
    /// For a failed check, how the old version does.
    #[serde(default)]
    pub baseline: Option<Baseline>,
}

impl CheckOutcome {
    /// Failed, but the old version fails too: listed, and not held against the change.
    pub fn is_old_problem(&self) -> bool {
        self.status == CheckStatus::Failed && self.baseline == Some(Baseline::Failed)
    }
}

/// The verdict that follows from a job's checks: `failed` when a check failed that is not
/// shown to fail in the old version too; otherwise `blocked` when one is blocked or not
/// tested; otherwise `passed`. `None` without checks.
pub fn verdict_of(outcomes: &[CheckOutcome]) -> Option<Verdict> {
    if outcomes.is_empty() {
        return None;
    }
    let broken = |o: &CheckOutcome| o.status == CheckStatus::Failed && !o.is_old_problem();
    let open = |o: &CheckOutcome| matches!(o.status, CheckStatus::Blocked | CheckStatus::NotTested);
    Some(if outcomes.iter().any(broken) {
        Verdict::Failed
    } else if outcomes.iter().any(open) {
        Verdict::Blocked
    } else {
        Verdict::Passed
    })
}

/// [`verdict_of`] with the counts in words, for example `5 of 7 passed, 1 failed, 1 failed
/// before too`.
pub fn verdict_report_of(outcomes: &[CheckOutcome]) -> Option<VerdictReport> {
    let verdict = verdict_of(outcomes)?;
    let count = |test: &dyn Fn(&CheckOutcome) -> bool| outcomes.iter().filter(|o| test(o)).count();
    let of = |status: CheckStatus| count(&|o| o.status == status);
    let old = count(&CheckOutcome::is_old_problem);
    let mut summary = format!("{} of {} passed", of(CheckStatus::Passed), outcomes.len());
    for (n, what) in [
        (of(CheckStatus::Failed) - old, "failed"),
        (old, "failed before too"),
        (of(CheckStatus::Blocked), "blocked"),
        (of(CheckStatus::NotTested), "not tested"),
    ] {
        if n > 0 {
            summary.push_str(&format!(", {n} {what}"));
        }
    }
    Some(VerdictReport { verdict, summary })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn outcome(status: CheckStatus, baseline: Option<Baseline>) -> CheckOutcome {
        CheckOutcome {
            id: CheckId::new("A1"),
            status,
            baseline,
        }
    }

    #[test]
    fn the_verdict_follows_from_the_checks() {
        use CheckStatus::{Blocked, Failed, NotTested, Passed};
        let passed = outcome(Passed, None);
        let broken = outcome(Failed, Some(Baseline::Passed));
        let unknown = outcome(Failed, Some(Baseline::NotCompared));
        let old = outcome(Failed, Some(Baseline::Failed));
        let blocked = outcome(Blocked, None);
        let left = outcome(NotTested, None);
        let of = |all: &[&CheckOutcome]| {
            verdict_of(&all.iter().map(|o| (*o).clone()).collect::<Vec<_>>())
        };
        assert_eq!(of(&[]), None);
        assert_eq!(of(&[&passed]), Some(Verdict::Passed));
        assert_eq!(of(&[&passed, &old]), Some(Verdict::Passed));
        assert_eq!(of(&[&old, &broken, &blocked]), Some(Verdict::Failed));
        assert_eq!(of(&[&unknown]), Some(Verdict::Failed));
        assert_eq!(of(&[&passed, &blocked]), Some(Verdict::Blocked));
        assert_eq!(of(&[&passed, &old, &left]), Some(Verdict::Blocked));
        let report = verdict_report_of(&[passed, broken, old, left]);
        assert_eq!(
            report.map(|r| r.summary).unwrap_or_default(),
            "1 of 4 passed, 1 failed, 1 failed before too, 1 not tested"
        );
    }
}
