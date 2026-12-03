//! 同级助手推理条目（与 `AssistantItem` 并列按发射顺序存放以保持前缀 KV-Cache 稳定）。

use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::anthropic::{RedactedThinkingBlock, ThinkingBlock};
use crate::basic_types::Thinking;
use crate::openai::responses::ReasoningItem as ResponsesReasoningItem;

/// 助手推理兄弟项，无损保留各协议原生推理载荷。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "protocol", rename_all = "snake_case")]
pub enum ReasoningItem {
    /// OpenAI Responses 原生推理条目（含 `id` / `summary` / `content` / `encrypted_content`）。
    Responses(ResponsesReasoningItem),
    /// Anthropic Messages 原生思考块（含明文与 `signature`）。
    Anthropic(ThinkingBlock),
    /// Anthropic Messages 脱敏思考块（不透明 `data` 原样回传）。
    AnthropicRedacted(RedactedThinkingBlock),
    /// 纯文本推理（Chat Completions `reasoning_content` 或跨协议降级文本）。
    Text { text: Arc<str> },
}

impl ReasoningItem {
    #[must_use]
    pub fn from_responses(item: ResponsesReasoningItem) -> Self {
        Self::Responses(item)
    }

    #[must_use]
    pub fn from_anthropic(block: ThinkingBlock) -> Self {
        Self::Anthropic(block)
    }

    #[must_use]
    pub fn from_anthropic_redacted(block: RedactedThinkingBlock) -> Self {
        Self::AnthropicRedacted(block)
    }

    #[must_use]
    pub fn from_text(text: impl Into<Arc<str>>) -> Self {
        Self::Text { text: text.into() }
    }

    /// 提取可读推理文本；仅加密态或脱敏态返回空字符串。
    #[must_use]
    pub fn text_content(&self) -> String {
        match self {
            Self::Responses(item) => item.plain_text(),
            Self::Anthropic(block) => block.thinking.clone(),
            Self::AnthropicRedacted(_) => String::new(),
            Self::Text { text } => text.as_ref().to_owned(),
        }
    }

    /// 是否不含任何文本、签名或加密载荷。
    #[must_use]
    pub fn is_empty(&self) -> bool {
        match self {
            Self::Responses(item) => item.is_empty(),
            Self::Anthropic(block) => block.thinking.is_empty() && block.signature.is_none(),
            Self::AnthropicRedacted(block) => block.data.is_empty(),
            Self::Text { text } => text.is_empty(),
        }
    }

    /// 转换为通用 [`Thinking`] 视图；脱敏思考块无明文视图，返回 `None`。
    #[must_use]
    pub fn to_thinking(&self) -> Option<Thinking> {
        match self {
            Self::Responses(item) => Some(Thinking::from_responses(item.clone())),
            Self::Anthropic(block) => Some(Thinking::from_anthropic(
                block.thinking.as_str(),
                block.signature.as_deref(),
            )),
            Self::AnthropicRedacted(_) => None,
            Self::Text { text } => Some(Thinking::from_text(Arc::clone(text))),
        }
    }
}
