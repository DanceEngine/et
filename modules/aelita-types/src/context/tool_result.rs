//! 本地工具执行结果上下文条目。

use std::sync::Arc;

use aelita_protocol::anthropic::types::tools::CacheControlEphemeral;
use crate::basic_types::{ToolCallResult, ToolDenialSource, ToolExecOutput};
use crate::id::ToolCallId;
use crate::macros::{impl_with_opt, is_false, join_non_empty, wire_struct};

wire_struct! {
    pub struct ToolResultItem {
        pub tool_call_id: ToolCallId,
        pub content: Vec<ToolExecOutput>,
        #[serde(default, skip_serializing_if = "is_false")] pub is_error: bool,
        pub cache_control?: CacheControlEphemeral,
    }
}

impl ToolResultItem {
    #[must_use]
    pub fn ok_text(tool_call_id: ToolCallId, content: impl Into<Arc<str>>) -> Self {
        Self::with_outputs(
            tool_call_id,
            vec![ToolExecOutput::text(content, None)],
            false,
        )
    }
    #[must_use]
    pub fn error_text(tool_call_id: ToolCallId, content: impl Into<Arc<str>>) -> Self {
        Self::with_outputs(
            tool_call_id,
            vec![ToolExecOutput::text(content, None)],
            true,
        )
    }
    #[must_use]
    pub fn with_outputs(
        tool_call_id: ToolCallId,
        content: Vec<ToolExecOutput>,
        is_error: bool,
    ) -> Self {
        Self {
            tool_call_id,
            content,
            is_error,
            cache_control: None,
        }
    }
    #[must_use]
    pub fn deny(tool_call_id: ToolCallId, source: ToolDenialSource, why: &str) -> Self {
        Self::error_text(tool_call_id, source.format_message(why))
    }
    impl_with_opt! { with_cache_control => cache_control: CacheControlEphemeral; }
    #[must_use]
    pub fn text_content(&self) -> String {
        join_non_empty(self.content.iter().filter_map(|item| match item {
            ToolExecOutput::Text(text) => Some(text.as_str()),
            _ => None,
        }))
    }
    #[must_use]
    pub fn has_images(&self) -> bool {
        self.content
            .iter()
            .any(|item| matches!(item, ToolExecOutput::Image(_)))
    }
}

impl From<ToolCallResult> for ToolResultItem {
    fn from(r: ToolCallResult) -> Self {
        Self {
            tool_call_id: r.tool_use_id,
            content: r.content,
            is_error: r.is_error.unwrap_or(false),
            cache_control: r.cache_control,
        }
    }
}

impl From<ToolResultItem> for ToolCallResult {
    fn from(i: ToolResultItem) -> Self {
        Self {
            tool_use_id: i.tool_call_id,
            content: i.content,
            is_error: i.is_error.then_some(true),
            cache_control: i.cache_control,
        }
    }
}
