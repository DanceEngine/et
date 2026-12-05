//! Anthropic Messages 原生服务端压缩块。

use serde_json::Value;

use crate::macros::wire_struct;

wire_struct! {
    pub struct CompactionBlock {
        pub content?: String, pub encrypted_content?: String,
        pub signature?: String, pub tool_changes?: Vec<Value>,
    }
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
