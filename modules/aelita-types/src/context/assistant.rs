//! 助手回复上下文条目。

use std::sync::Arc;

use aelita_protocol::anthropic::types::content::ContentBlock as AnthropicContentBlock;
use aelita_protocol::openai::completions::input::AssistantAudioRef;
use aelita_protocol::openai::responses::items::AssistantPhase;
use crate::basic_types::{ContentBlock, ToolUse};
use crate::id::{ModelFingerprint, ModelId, ProviderMessageId, ResponseId, Timestamp};
use crate::macros::{impl_with_opt, is_false, join_non_empty, wire_struct};
use crate::protocol::ReasoningEffort;

wire_struct! {
    no_eq pub struct AssistantItem {
        pub response_id: ResponseId, pub received_at: Timestamp, pub id?: ProviderMessageId,
        pub model_id: ModelId, pub reasoning_effort: ReasoningEffort, pub reply_reasoning_effort: ReasoningEffort,
        pub model_fingerprint?: ModelFingerprint, pub phase?: AssistantPhase,
        #[serde(default, skip_serializing_if = "is_false")] pub final_output: bool,
        #[serde(default, skip_serializing_if = "Vec::is_empty")] pub content: Vec<ContentBlock>,
        pub messages_content?: Arc<[AnthropicContentBlock]>,
        pub audio?: AssistantAudioRef,
    }
}

impl AssistantItem {
    #[must_use]
    pub fn new(
        response_id: ResponseId,
        received_at: Timestamp,
        model_id: ModelId,
        reasoning_effort: ReasoningEffort,
        content: Vec<ContentBlock>,
    ) -> Self {
        Self {
            response_id,
            received_at,
            id: None,
            model_id,
            reasoning_effort,
            reply_reasoning_effort: reasoning_effort,
            model_fingerprint: None,
            phase: None,
            final_output: false,
            content,
            messages_content: None,
            audio: None,
        }
    }

    impl_with_opt! {
        with_provider_id => id: ProviderMessageId;
        with_reply_reasoning_effort = reply_reasoning_effort: ReasoningEffort;
        with_model_fingerprint => model_fingerprint: ModelFingerprint;
        with_phase => phase: AssistantPhase;
        with_final_output = final_output: bool;
        with_messages_content => messages_content: into Arc<[AnthropicContentBlock]>;
        with_audio => audio: AssistantAudioRef;
    }

    pub fn tool_uses(&self) -> impl Iterator<Item = &ToolUse> {
        self.content.iter().filter_map(|b| match b {
            ContentBlock::ToolUse(u) => Some(u),
            _ => None,
        })
    }

    pub fn refusals(&self) -> impl Iterator<Item = &str> {
        self.content.iter().filter_map(|b| match b {
            ContentBlock::Refusal(r) => Some(r.refusal.as_str()),
            _ => None,
        })
    }

    #[must_use]
    pub fn has_tool_uses(&self) -> bool {
        self.tool_uses().next().is_some()
    }

    #[must_use]
    pub fn text_content(&self) -> String {
        let primary = join_non_empty(self.content.iter().filter_map(ContentBlock::as_text));
        if !primary.is_empty() {
            return primary;
        }
        self.messages_content
            .as_deref()
            .map_or_else(String::new, |blocks| {
                join_non_empty(blocks.iter().filter_map(AnthropicContentBlock::plain_text))
            })
    }

    /// 是否包含可见输出（非空文本、拒绝或工具调用）；零分配短路判定。
    #[must_use]
    pub fn has_visible_content(&self) -> bool {
        self.content.iter().any(|block| match block {
            ContentBlock::Text(text) => !text.is_empty(),
            ContentBlock::ToolUse(_) => true,
            ContentBlock::Refusal(refusal) => !refusal.refusal.is_empty(),
            _ => false,
        }) || self.messages_content.as_deref().is_some_and(|blocks| {
            blocks
                .iter()
                .any(|block| block.plain_text().is_some_and(|text| !text.is_empty()))
        })
    }
}
