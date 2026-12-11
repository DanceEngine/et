use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::macros::{define_open_string_enum, wire_structs, wire_tagged_enum};

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum WireNumber {
    Int(i64),
    Uint(u64),
    Float(f64),
}

define_open_string_enum! {
    pub enum ServiceTier {
        Auto => "auto", Default => "default", Flex => "flex", Scale => "scale",
        Priority => "priority", Fast => "fast", Ultrafast => "ultrafast",
    }

    pub enum ModerationInputType {
        Text => "text",
        Image => "image",
    }
}

wire_structs! {
    @no_eq
    pub struct ModerationResult {
        categories: BTreeMap<String, bool>,
        category_applied_input_types: BTreeMap<String, Vec<ModerationInputType>>,
        category_scores: BTreeMap<String, f64>,
        flagged: bool, model: String,
        ? #[serde(rename = "type")] ty: String,
    }

    pub struct Moderation { input: ModerationOutcome, output: ModerationOutcome, }
}

wire_tagged_enum! {
    @no_eq
    #[serde(tag = "type", rename_all = "snake_case")]
    pub enum ModerationOutcome {
        ModerationResults { model: String, results: Vec<ModerationResult>, },
        ModerationResult {
            categories: BTreeMap<String, bool>,
            category_applied_input_types: BTreeMap<String, Vec<ModerationInputType>>,
            category_scores: BTreeMap<String, f64>,
            flagged: bool, model: String,
        },
        Error { code: String, message: String, },
    }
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
