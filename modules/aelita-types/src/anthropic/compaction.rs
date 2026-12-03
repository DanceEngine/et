//! Anthropic Messages 原生服务端压缩块。

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Anthropic Messages 返回并需原样回传的原生压缩块。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompactionBlock {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub encrypted_content: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signature: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_changes: Option<Vec<Value>>,
}

impl CompactionBlock {
    #[must_use]
    pub fn signed(content: impl Into<String>, signature: impl Into<String>) -> Self {
        Self {
            content: Some(content.into()),
            encrypted_content: None,
            signature: Some(signature.into()),
            tool_changes: None,
        }
    }
}
