//! 协议无关的统一消息内容块枚举。

use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::anthropic::{CacheControl, RedactedThinkingBlock};
use crate::context::NativeCompaction;
use crate::openai::completions::RefusalContent;

use super::audio::Audio;
use super::file::File;
use super::image::Image;
use super::text::Text;
use super::thinking::Thinking;
use super::tool::{ToolCallResult, ToolUse};
use super::video::Video;

/// 统一内容块：跨协议表示文本、多模态、思考、工具调用/结果、拒绝及原生压缩状态。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ContentBlock {
    /// 文本内容（Anthropic 与 OpenAI 通用）。
    Text(Text),
    /// 图片内容（base64 / URL / file_id，Anthropic 与 OpenAI 通用）。
    Image(Image),
    /// 音频输入（OpenAI Responses `input_audio`）。
    Audio(Audio),
    /// 视频输入（URL 或 data URL）。
    Video(Video),
    /// 文件输入（base64 / URL / file_id）。
    File(File),
    /// 思考内容（统一文本 + Anthropic 签名或 Responses 原生推理态）。
    Thinking(Thinking),
    /// 已脱敏思考内容（Anthropic 不透明透传）。
    RedactedThinking(RedactedThinkingBlock),
    /// 模型发起的工具调用。
    ToolUse(ToolUse),
    /// 本地工具执行结果。
    ToolResult(ToolCallResult),
    /// 助手拒绝信息（OpenAI）。
    Refusal(RefusalContent),
    /// 协议原生压缩状态。
    Compaction(Box<NativeCompaction>),
}

impl ContentBlock {
    /// 构造文本内容块。
    #[must_use]
    pub fn text(text: impl Into<Arc<str>>, cache_control: Option<CacheControl>) -> Self {
        Self::Text(Text::new(text, cache_control))
    }

    /// 提取文本内容（非文本块返回 `None`）。
    #[must_use]
    pub fn as_text(&self) -> Option<&str> {
        match self {
            Self::Text(text) => Some(text.as_str()),
            _ => None,
        }
    }
}
