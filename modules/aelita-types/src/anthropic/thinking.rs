//! Anthropic Messages 思考与脱敏思考块。

use serde::{Deserialize, Serialize};

/// Anthropic 原生思考块（含验签 `signature`）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThinkingBlock {
    pub thinking: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signature: Option<String>,
}

impl ThinkingBlock {
    #[must_use]
    pub fn new(thinking: impl Into<String>, signature: Option<String>) -> Self {
        Self {
            thinking: thinking.into(),
            signature,
        }
    }
}

/// Anthropic 已脱敏思考内容块（不透明 `data` 原样回传）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RedactedThinkingBlock {
    pub data: String,
}

impl RedactedThinkingBlock {
    #[must_use]
    pub fn new(data: impl Into<String>) -> Self {
        Self { data: data.into() }
    }
}
