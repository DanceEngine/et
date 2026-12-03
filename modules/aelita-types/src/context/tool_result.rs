//! 本地工具执行结果上下文条目。

use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::anthropic::CacheControl;
use crate::basic_types::{ToolCallResult, ToolDenialSource, ToolExecOutput};
use crate::id::ToolCallId;
use crate::macros::is_false;

/// 本地工具执行结果条目。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolResultItem {
    /// 关联的客户端工具调用 ID。
    pub tool_call_id: ToolCallId,
    /// 多模态工具输出内容块列表（文本、图片、文件）。
    pub content: Vec<ToolExecOutput>,
    /// 工具执行是否失败或被拒绝。
    #[serde(default, skip_serializing_if = "is_false")]
    pub is_error: bool,
    /// 可选缓存控制断点（Anthropic Messages 协议生效）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_control: Option<CacheControl>,
}

impl ToolResultItem {
    #[must_use]
    pub fn ok_text(tool_call_id: ToolCallId, content: impl Into<Arc<str>>) -> Self {
        Self {
            tool_call_id,
            content: vec![ToolExecOutput::text(content, None)],
            is_error: false,
            cache_control: None,
        }
    }

    #[must_use]
    pub fn error_text(tool_call_id: ToolCallId, content: impl Into<Arc<str>>) -> Self {
        Self {
            tool_call_id,
            content: vec![ToolExecOutput::text(content, None)],
            is_error: true,
            cache_control: None,
        }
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
        Self {
            tool_call_id,
            content: vec![ToolExecOutput::text(source.format_message(why), None)],
            is_error: true,
            cache_control: None,
        }
    }

    #[must_use]
    pub fn with_cache_control(mut self, cache_control: CacheControl) -> Self {
        self.cache_control = Some(cache_control);
        self
    }

    #[must_use]
    pub fn text_content(&self) -> String {
        let mut out = String::new();
        for item in &self.content {
            if let ToolExecOutput::Text(text) = item {
                if !out.is_empty() {
                    out.push('\n');
                }
                out.push_str(text.as_str());
            }
        }
        out
    }

    #[must_use]
    pub fn has_images(&self) -> bool {
        self.content
            .iter()
            .any(|item| matches!(item, ToolExecOutput::Image(_)))
    }
}

impl From<ToolCallResult> for ToolResultItem {
    fn from(result: ToolCallResult) -> Self {
        Self {
            tool_call_id: result.tool_use_id,
            content: result.content,
            is_error: result.is_error.unwrap_or(false),
            cache_control: result.cache_control,
        }
    }
}

impl From<ToolResultItem> for ToolCallResult {
    fn from(item: ToolResultItem) -> Self {
        Self {
            tool_use_id: item.tool_call_id,
            content: item.content,
            is_error: item.is_error.then_some(true),
            cache_control: item.cache_control,
        }
    }
}
