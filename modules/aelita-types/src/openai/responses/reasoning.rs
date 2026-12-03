//! OpenAI Responses API 原生推理条目与文本块。

use serde::{Deserialize, Serialize};

use crate::macros::deserialize_null_default;

fn default_summary_text_type() -> String {
    "summary_text".to_owned()
}

fn default_reasoning_text_type() -> String {
    "reasoning_text".to_owned()
}

/// Responses 推理摘要块，始终携带 `"type": "summary_text"`。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SummaryTextContent {
    #[serde(rename = "type", default = "default_summary_text_type")]
    pub ty: String,
    pub text: String,
}

impl SummaryTextContent {
    #[must_use]
    pub fn new(text: impl Into<String>) -> Self {
        Self {
            ty: default_summary_text_type(),
            text: text.into(),
        }
    }
}

/// Responses 原始推理正文块，始终携带 `"type": "reasoning_text"`。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReasoningTextContent {
    #[serde(rename = "type", default = "default_reasoning_text_type")]
    pub ty: String,
    pub text: String,
}

impl ReasoningTextContent {
    #[must_use]
    pub fn new(text: impl Into<String>) -> Self {
        Self {
            ty: default_reasoning_text_type(),
            text: text.into(),
        }
    }
}

/// OpenAI Responses API 原生推理条目（含摘要、正文与加密态）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReasoningItem {
    pub id: String,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub summary: Vec<SummaryTextContent>,
    #[serde(
        default,
        deserialize_with = "deserialize_null_default",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub content: Vec<ReasoningTextContent>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub encrypted_content: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
}

impl ReasoningItem {
    /// 构造仅含单段摘要文本的合成推理条目。
    #[must_use]
    pub fn synthesized(text: impl Into<String>) -> Self {
        Self {
            id: String::new(),
            summary: vec![SummaryTextContent::new(text)],
            content: Vec::new(),
            encrypted_content: None,
            status: None,
        }
    }

    /// 写入全部可见推理文本到 `output`（依次拼接 `summary` 与 `content`，以换行分隔）。
    pub fn write_plain_text(&self, output: &mut String) {
        let parts = self
            .summary
            .iter()
            .map(|part| part.text.as_str())
            .chain(self.content.iter().map(|part| part.text.as_str()))
            .filter(|part| !part.is_empty());
        let count = parts.clone().count();
        let bytes = parts.clone().map(str::len).sum::<usize>() + count.saturating_sub(1);
        output.clear();
        output.reserve(bytes);
        for (index, part) in parts.enumerate() {
            if index != 0 {
                output.push('\n');
            }
            output.push_str(part);
        }
    }

    /// 提取全部可见推理文本；仅含加密态时返回空字符串。
    #[must_use]
    pub fn plain_text(&self) -> String {
        let mut out = String::new();
        self.write_plain_text(&mut out);
        out
    }

    /// 是否不含任何可见文本与加密内容。
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.summary.iter().all(|part| part.text.is_empty())
            && self.content.iter().all(|part| part.text.is_empty())
            && self.encrypted_content.is_none()
    }

    /// 构造用于下轮 Responses 请求 `input` 回放的副本（移除输出专用 `status` 字段）。
    #[must_use]
    pub fn for_input_replay(&self) -> Self {
        let mut cloned = self.clone();
        cloned.status = None;
        cloned
    }
}
