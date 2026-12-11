//! 通用思考内容块（统一展示文本 + Anthropic 验签 + OpenAI Responses 原生推理态）。

use std::sync::Arc;

use serde::{Deserialize, Deserializer, Serialize, de::Error as DeError};

use aelita_protocol::openai::responses::items::ReasoningItem as ResponsesReasoning;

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
        Self {
            thinking: Arc::<str>::from(native.plain_text()),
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
        let responses_empty = match self.responses.as_ref() {
            Some(native) => native.is_empty(),
            None => {
                // 未附带 Responses 原生推理条目时视为该部分为空。
                true
            }
        };
        self.thinking.is_empty() && self.signature.is_none() && responses_empty
    }
}

#[derive(Deserialize)]
struct ThinkingRecord {
    thinking: Option<String>,
    signature: Option<Arc<str>>,
    responses: Option<ResponsesReasoning>,
}

impl<'de> Deserialize<'de> for Thinking {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let ThinkingRecord {
            thinking,
            signature,
            responses,
        } = ThinkingRecord::deserialize(deserializer)?;
        let text = match (thinking, responses.as_ref()) {
            (Some(value), _) if !value.is_empty() => value,
            (_, Some(native)) => native.plain_text(),
            (Some(value), None) => value,
            (None, None) => return Err(D::Error::missing_field("thinking")),
        };
        Ok(Self {
            thinking: Arc::<str>::from(text),
            signature,
            responses,
        })
    }
}
