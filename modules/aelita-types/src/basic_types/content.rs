//! 协议无关的统一消息内容块枚举。

use std::sync::Arc;

use serde::{Deserialize, Serialize};

use aelita_protocol::anthropic::types::content::RedactedThinkingBlock;
use aelita_protocol::anthropic::types::tools::CacheControlEphemeral;
use aelita_protocol::openai::completions::input::RefusalContentPart;
use crate::context::NativeCompaction;

use super::{Audio, File, Image, Text, Thinking, ToolCallResult, ToolUse, Video};

/// 统一内容块：跨协议表示文本、多模态、思考、工具调用/结果、拒绝及原生压缩状态。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ContentBlock {
    Text(Text),
    Image(Image),
    Audio(Audio),
    Video(Video),
    File(File),
    Thinking(Thinking),
    RedactedThinking(RedactedThinkingBlock),
    ToolUse(ToolUse),
    ToolResult(ToolCallResult),
    Refusal(RefusalContentPart),
    Compaction(Box<NativeCompaction>),
}

impl ContentBlock {
    #[must_use]
    pub fn text(text: impl Into<Arc<str>>, cache_control: Option<CacheControlEphemeral>) -> Self {
        Self::Text(Text::new(text, cache_control))
    }

    #[must_use]
    pub fn as_text(&self) -> Option<&str> {
        match self {
            Self::Text(text) => Some(text.as_str()),
            _ => None,
        }
    }
}
