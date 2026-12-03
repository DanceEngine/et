//! 上下文压缩条目：融合通用文本摘要压缩与协议原生压缩状态（OpenAI Responses / Anthropic）。

use serde::{Deserialize, Serialize};

use crate::anthropic::CompactionBlock as AnthropicCompactionBlock;
use crate::id::{CompactionSummaryText, EndpointUrl, ModelId, Timestamp, TokenCount};
use crate::openai::responses::CompactItem as ResponsesCompactItem;
use crate::protocol::ApiProtocol;

/// 原生压缩状态的端点与协议归属，防止把加密压缩状态发给不兼容端点。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompactionOrigin {
    pub protocol: ApiProtocol,
    pub base_url: EndpointUrl,
    pub model_id: ModelId,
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

    /// 校验目标协议与端点是否兼容消费本原生压缩状态；不因同部署下模型小版本切换而阻断。
    #[must_use]
    pub fn matches_endpoint(&self, protocol: ApiProtocol, base_url: &EndpointUrl) -> bool {
        self.protocol == protocol && self.base_url == *base_url
    }
}

/// 协议原生压缩载荷。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "protocol", rename_all = "snake_case")]
pub enum CompactionPayload {
    /// OpenAI Responses `/v1/responses/compact` 返回的完整有序压缩窗口。
    Responses { output: Vec<ResponsesCompactItem> },
    /// Anthropic Messages 原生服务端压缩块（含签名或加密内容）。
    Anthropic(AnthropicCompactionBlock),
}

/// 带来源校验的协议原生压缩状态。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NativeCompaction {
    pub origin: CompactionOrigin,
    pub payload: CompactionPayload,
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

/// 上下文压缩条目，替换被压缩的前段历史。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CompactionItem {
    /// 通用文本压缩摘要（摘要型压缩必填；原生压缩可附带用于展示与跨协议回退）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<CompactionSummaryText>,
    /// 协议原生压缩状态（同一兼容端点续轮时优先使用）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub native: Option<Box<NativeCompaction>>,
    /// 压缩完成时间（UTC 毫秒时间戳）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compacted_at: Option<Timestamp>,
    /// 压缩前被替换历史的估算 token 数。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pre_compaction_tokens: Option<TokenCount>,
}

impl CompactionItem {
    /// 构造通用文本摘要压缩条目。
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

    /// 构造协议原生压缩条目。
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

    /// 同时携带协议原生压缩状态与跨协议回退文本摘要。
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

    /// 返回可读摘要文本（优先返回 `summary`，否则尝试取 Anthropic 原生压缩块正文）。
    #[must_use]
    pub fn text_summary(&self) -> Option<&str> {
        if let Some(summary) = self.summary.as_ref() {
            return Some(summary.as_str());
        }
        if let Some(native) = self.native.as_deref()
            && let CompactionPayload::Anthropic(block) = &native.payload
        {
            return block.content.as_deref();
        }
        None
    }
}
