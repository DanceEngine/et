//! OpenAI Responses API 原生推理条目与文本块。

use crate::macros::{deserialize_null_default, wire_structs, write_non_empty};

fn default_summary_text_type() -> String {
    "summary_text".to_owned()
}
fn default_reasoning_text_type() -> String {
    "reasoning_text".to_owned()
}

wire_structs! {
    pub struct SummaryTextContent { #[serde(rename = "type", default = "default_summary_text_type")] pub ty: String, pub text: String }
    pub struct ReasoningTextContent { #[serde(rename = "type", default = "default_reasoning_text_type")] pub ty: String, pub text: String }
    #[derive(Default)]
    pub struct ReasoningItem {
        pub id: String,
        #[serde(default, deserialize_with = "deserialize_null_default")] pub summary: Vec<SummaryTextContent>,
        #[serde(default, deserialize_with = "deserialize_null_default", skip_serializing_if = "Vec::is_empty")] pub content: Vec<ReasoningTextContent>,
        pub encrypted_content?: String,
        pub status?: String,
    }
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

impl ReasoningTextContent {
    #[must_use]
    pub fn new(text: impl Into<String>) -> Self {
        Self {
            ty: default_reasoning_text_type(),
            text: text.into(),
        }
    }
}

impl ReasoningItem {
    #[must_use]
    pub fn synthesized(text: impl Into<String>) -> Self {
        Self {
            summary: vec![SummaryTextContent::new(text)],
            ..Self::default()
        }
    }

    pub fn write_plain_text(&self, output: &mut String) {
        write_non_empty(
            output,
            self.summary
                .iter()
                .map(|p| p.text.as_str())
                .chain(self.content.iter().map(|p| p.text.as_str())),
        );
    }

    #[must_use]
    pub fn plain_text(&self) -> String {
        let mut out = String::new();
        self.write_plain_text(&mut out);
        out
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.summary.iter().all(|p| p.text.is_empty())
            && self.content.iter().all(|p| p.text.is_empty())
            && self.encrypted_content.is_none()
    }

    #[must_use]
    pub fn for_input_replay(&self) -> Self {
        let mut cloned = self.clone();
        cloned.status = None;
        cloned
    }
}
