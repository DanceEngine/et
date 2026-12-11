//! 同级助手推理条目（与 `AssistantItem` 并列按发射顺序存放以保持前缀 KV-Cache 稳定）。

use std::sync::Arc;

use serde::{Deserialize, Serialize};

use aelita_protocol::anthropic::types::content::{RedactedThinkingBlock, ThinkingBlock};
use aelita_protocol::openai::responses::items::ReasoningItem as ResponsesReasoningItem;

use crate::basic_types::Thinking;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "protocol", rename_all = "snake_case")]
pub enum ReasoningItem {
    Responses(ResponsesReasoningItem),
    Anthropic(ThinkingBlock),
    AnthropicRedacted(RedactedThinkingBlock),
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

    #[must_use]
    pub fn text_content(&self) -> String {
        match self {
            Self::Responses(item) => item.plain_text(),
            Self::Anthropic(block) => block.thinking.clone(),
            Self::AnthropicRedacted(_) => String::new(),
            Self::Text { text } => text.as_ref().to_owned(),
        }
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        match self {
            Self::Responses(item) => item.is_empty(),
            Self::Anthropic(block) => block.thinking.is_empty() && block.signature.is_none(),
            Self::AnthropicRedacted(block) => block.data.is_empty(),
            Self::Text { text } => text.is_empty(),
        }
    }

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
