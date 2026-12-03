//! 通用思考内容块（统一展示文本 + Anthropic 验签 + OpenAI Responses 原生推理态）。

use std::sync::Arc;

use serde::{Deserialize, Deserializer, Serialize, de::Error as DeError};

use crate::openai::responses::ReasoningItem as ResponsesReasoning;

/// 通用思考内容块：同时保留可读文本、Anthropic `signature` 及 OpenAI Responses 原生状态。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Thinking {
    pub thinking: Arc<str>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signature: Option<Arc<str>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub responses: Option<ResponsesReasoning>,
}

impl Thinking {
    #[must_use]
    pub fn from_text(thinking: impl Into<Arc<str>>) -> Self {
        Self {
            thinking: thinking.into(),
            signature: None,
            responses: None,
        }
    }

    #[must_use]
    pub fn from_anthropic(
        thinking: impl Into<Arc<str>>,
        signature: Option<impl Into<Arc<str>>>,
    ) -> Self {
        Self {
            thinking: thinking.into(),
            signature: signature.map(Into::into),
            responses: None,
        }
    }

    #[must_use]
    pub fn from_responses(native: ResponsesReasoning) -> Self {
        let thinking = Arc::<str>::from(native.plain_text());
        Self {
            thinking,
            signature: None,
            responses: Some(native),
        }
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.thinking
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.thinking.is_empty()
            && self.signature.is_none()
            && self
                .responses
                .as_ref()
                .is_none_or(ResponsesReasoning::is_empty)
    }
}

#[derive(Deserialize)]
struct ThinkingRecord {
    thinking: Option<String>,
    signature: Option<Arc<str>>,
    responses: Option<ResponsesReasoning>,
}

impl<'de> Deserialize<'de> for Thinking {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let ThinkingRecord {
            thinking,
            signature,
            responses,
        } = ThinkingRecord::deserialize(deserializer)?;

        let mut text = match thinking {
            Some(value) => value,
            None if responses.is_some() => String::new(),
            None => return Err(D::Error::missing_field("thinking")),
        };

        if let Some(native) = responses.as_ref() {
            native.write_plain_text(&mut text);
        }

        Ok(Self {
            thinking: Arc::<str>::from(text),
            signature,
            responses,
        })
    }
}
