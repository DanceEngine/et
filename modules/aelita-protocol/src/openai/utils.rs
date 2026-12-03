use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::macros::define_open_string_enum;

define_open_string_enum! {
    pub enum ServiceTier {
        Auto => "auto",
        Default => "default",
        Flex => "flex",
        Scale => "scale",
        Priority => "priority",
        Fast => "fast",
        Ultrafast => "ultrafast",
    }
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq)]
pub struct ModerationResult {
    pub categories: BTreeMap<String, bool>,
    pub category_applied_input_types: BTreeMap<String, Vec<String>>,
    pub category_scores: BTreeMap<String, f64>,
    pub flagged: bool,
    pub model: String,
    #[serde(rename = "type", default, skip_serializing_if = "Option::is_none")]
    pub ty: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ModerationOutcome {
    ModerationResults {
        model: String,
        results: Vec<ModerationResult>,
    },
    ModerationResult {
        categories: BTreeMap<String, bool>,
        category_applied_input_types: BTreeMap<String, Vec<String>>,
        category_scores: BTreeMap<String, f64>,
        flagged: bool,
        model: String,
    },
    Error {
        code: String,
        message: String,
    },
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq)]
pub struct Moderation {
    pub input: ModerationOutcome,
    pub output: ModerationOutcome,
}

#[must_use]
pub(crate) fn first_non_empty_reasoning<'a>(
    reasoning_content: &'a Option<String>,
    reasoning: &'a Option<String>,
    reasoning_text: &'a Option<String>,
) -> Option<&'a str> {
    [
        reasoning_content.as_deref(),
        reasoning.as_deref(),
        reasoning_text.as_deref(),
    ]
    .into_iter()
    .flatten()
    .find(|value| !value.is_empty())
}
