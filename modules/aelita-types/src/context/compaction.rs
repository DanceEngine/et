//! 上下文压缩条目：融合通用文本摘要压缩与协议原生压缩状态（OpenAI Responses / Anthropic）。

use serde::{Deserialize, Serialize};

use aelita_protocol::anthropic::types::content::CompactionBlock as AnthropicCompactionBlock;
use aelita_protocol::openai::responses::compaction::CompactItem as ResponsesCompactItem;
use crate::id::{CompactionSummaryText, EndpointUrl, ModelId, Timestamp, TokenCount};
use crate::macros::wire_structs;
use crate::protocol::ApiProtocol;

wire_structs! {
    pub struct CompactionOrigin { pub protocol: ApiProtocol, pub base_url: EndpointUrl, pub model_id: ModelId }
    no_eq pub struct NativeCompaction { pub origin: CompactionOrigin, pub payload: CompactionPayload }
    no_eq pub struct CompactionItem {
        pub summary?: CompactionSummaryText, pub native?: Box<NativeCompaction>,
        pub compacted_at?: Timestamp, pub pre_compaction_tokens?: TokenCount,
    }
}

impl CompactionOrigin {
    #[must_use]
    pub fn new(protocol: ApiProtocol, base_url: EndpointUrl, model_id: ModelId) -> Self {
        Self {
            protocol,
            base_url,
            model_id,
        }
    }
    #[must_use]
    pub fn matches_endpoint(&self, protocol: ApiProtocol, base_url: &EndpointUrl) -> bool {
        self.protocol == protocol && self.base_url == *base_url
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "protocol", rename_all = "snake_case")]
pub enum CompactionPayload {
    Responses { output: Vec<ResponsesCompactItem> },
    Anthropic(AnthropicCompactionBlock),
}

impl NativeCompaction {
    #[must_use]
    pub fn responses(origin: CompactionOrigin, output: Vec<ResponsesCompactItem>) -> Self {
        Self {
            origin,
            payload: CompactionPayload::Responses { output },
        }
    }
    #[must_use]
    pub fn anthropic(origin: CompactionOrigin, block: AnthropicCompactionBlock) -> Self {
        Self {
            origin,
            payload: CompactionPayload::Anthropic(block),
        }
    }
}

impl CompactionItem {
    #[must_use]
    pub fn summary(
        summary: CompactionSummaryText,
        compacted_at: Option<Timestamp>,
        pre_compaction_tokens: Option<TokenCount>,
    ) -> Self {
        Self {
            summary: Some(summary),
            native: None,
            compacted_at,
            pre_compaction_tokens,
        }
    }
    #[must_use]
    pub fn native(
        native: NativeCompaction,
        compacted_at: Option<Timestamp>,
        pre_compaction_tokens: Option<TokenCount>,
    ) -> Self {
        Self {
            summary: None,
            native: Some(Box::new(native)),
            compacted_at,
            pre_compaction_tokens,
        }
    }
    #[must_use]
    pub fn native_with_summary(
        native: NativeCompaction,
        summary: CompactionSummaryText,
        compacted_at: Option<Timestamp>,
        pre_compaction_tokens: Option<TokenCount>,
    ) -> Self {
        Self {
            summary: Some(summary),
            native: Some(Box::new(native)),
            compacted_at,
            pre_compaction_tokens,
        }
    }
    #[must_use]
    pub fn text_summary(&self) -> Option<&str> {
        match self.summary.as_ref() {
            Some(summary) => Some(summary.as_str()),
            None => match self.native.as_deref() {
                Some(native) => match &native.payload {
                    CompactionPayload::Anthropic(block) => block.content.as_deref(),
                    CompactionPayload::Responses { .. } => {
                        // Responses 原生压缩载荷为结构化输出条目，无单一明文摘要字段。
                        None
                    }
                },
                None => {
                    // 无通用摘要且无原生压缩载荷。
                    None
                }
            },
        }
    }
}
