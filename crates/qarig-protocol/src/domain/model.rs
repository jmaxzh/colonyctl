//! Models an agent CLI offers, and the one a job gets when nobody named one.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use ts_rs::TS;

use super::Effort;

/// The longest name of a model.
pub const MAX_MODEL_BYTES: usize = 128;

/// A model an agent account can use.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
pub struct ModelInfo {
    /// Its name, as a dispatch gives it.
    pub id: String,
    /// The reasoning efforts it takes, from the least to the most.
    #[serde(default)]
    pub efforts: Vec<Effort>,
    /// The effort it uses when none is given.
    #[serde(default)]
    pub default_effort: Option<Effort>,
}

/// The newest model of OpenAI's Sol family in `models`: `gpt-<version>-sol` with the highest
/// version, compared number by number (`gpt-6.10-sol` is newer than `gpt-6.2-sol`, and
/// `gpt-6-sol` is version 6.0). `None` when there is none.
pub fn newest_sol(models: &[ModelInfo]) -> Option<&ModelInfo> {
    models
        .iter()
        .filter_map(|model| Some((sol_version(&model.id)?, model)))
        .max_by(|(a, _), (b, _)| a.cmp(b))
        .map(|(_, model)| model)
}

fn sol_version(id: &str) -> Option<(u32, u32)> {
    let version = id.strip_prefix("gpt-")?.strip_suffix("-sol")?;
    let (major, minor) = version.split_once('.').unwrap_or((version, "0"));
    Some((major.parse().ok()?, minor.parse().ok()?))
}

/// Why `name` cannot name a model, if it cannot. Only what no model's name can be; whether
/// there is such a model, the machines know.
pub fn model_name_problem(name: &str) -> Option<&'static str> {
    if name.is_empty() || name.len() > MAX_MODEL_BYTES {
        Some("must have 1 to 128 bytes")
    } else if name.starts_with('-') || name.chars().any(|c| c.is_whitespace() || c.is_control()) {
        Some("must not start with `-` or contain spaces")
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn models(ids: &[&str]) -> Vec<ModelInfo> {
        ids.iter()
            .map(|id| ModelInfo {
                id: (*id).to_owned(),
                efforts: Vec::new(),
                default_effort: None,
            })
            .collect()
    }

    #[test]
    fn the_newest_sol_is_the_one_with_the_highest_version() {
        let newest = |ids: &[&str]| newest_sol(&models(ids)).map(|m| m.id.clone());
        let listed = [
            "gpt-6.3-astra",
            "gpt-6-sol",
            "gpt-6.2-sol",
            "gpt-6.1-sol",
            "gpt-6-luna",
        ];
        assert_eq!(newest(&listed).as_deref(), Some("gpt-6.2-sol"));
        assert_eq!(
            newest(&["gpt-6.9-sol", "gpt-6.10-sol"]).as_deref(),
            Some("gpt-6.10-sol")
        );
        assert_eq!(
            newest(&["gpt-7-sol", "gpt-6.10-sol"]).as_deref(),
            Some("gpt-7-sol")
        );
        // Names that only look alike.
        assert_eq!(
            newest(&["gpt-6.2-sol-mini", "sol", "gpt-x-sol", "gpt-6.2.1-sol"]),
            None
        );
        assert_eq!(newest(&[]), None);
    }

    #[test]
    fn names_that_no_model_has_are_refused() {
        assert_eq!(model_name_problem("gpt-6.2-sol"), None);
        assert_eq!(model_name_problem("us.anthropic.claude-sonnet[1m]"), None);
        for bad in ["", "--config", "a b", "a\n", &"x".repeat(129)] {
            assert!(model_name_problem(bad).is_some(), "{bad:?}");
        }
    }
}
