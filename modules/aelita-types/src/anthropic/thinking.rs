//! Anthropic Messages 思考与脱敏思考块。

use crate::macros::wire_structs;

wire_structs! {
    pub struct ThinkingBlock { pub thinking: String, pub signature?: String }
    pub struct RedactedThinkingBlock { pub data: String }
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

impl RedactedThinkingBlock {
    #[must_use]
    pub fn new(data: impl Into<String>) -> Self {
        Self { data: data.into() }
    }
}
