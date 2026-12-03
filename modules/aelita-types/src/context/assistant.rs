//! 助手回复上下文条目。

use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::anthropic::MessagesContentBlock;
use crate::basic_types::{ContentBlock, ToolUse};
use crate::id::{ModelFingerprint, ModelId, ProviderMessageId, ResponseId, Timestamp};
use crate::macros::is_false;
use crate::openai::completions::AudioReference;
use crate::protocol::{AssistantPhase, ReasoningEffort};

/// 一次模型回复条目；用量统计不进入 `Context`。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AssistantItem {
    /// 本方收到响应时记录的唯一标识。
    pub response_id: ResponseId,
    /// 首个响应事件到达时间（UTC 毫秒时间戳）。
    pub received_at: Timestamp,
    /// 厂商返回的消息 ID（未返回时为 `None`）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<ProviderMessageId>,
    /// 生成该回复的模型标识（响应未报告时取请求模型标识）。
    pub model_id: ModelId,
    /// 请求时设定的推理等级。
    pub reasoning_effort: ReasoningEffort,
    /// 响应报告的实际推理等级（未报告时取请求推理等级）。
    pub reply_reasoning_effort: ReasoningEffort,
    /// 模型指纹（可选功能，未开启时为 `None`）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_fingerprint: Option<ModelFingerprint>,
    /// 供应商原生输出阶段（与框架认定的 `final_output` 分离保存）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub phase: Option<AssistantPhase>,
    /// 框架认定的最终输出标记。
    #[serde(default, skip_serializing_if = "is_false")]
    pub final_output: bool,
    /// 协议无关的有序回复内容块（文本、思考、脱敏思考、工具调用、拒绝等）。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub content: Vec<ContentBlock>,
    /// 有序的 Anthropic Messages 原生助手内容块，用于高保真原样续轮。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub messages_content: Option<Arc<[MessagesContentBlock]>>,
    /// Chat Completions 多轮音频输出引用。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audio: Option<AudioReference>,
}

impl AssistantItem {
    /// 构造标准助手回复条目。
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

    #[must_use]
    pub fn with_provider_id(mut self, id: ProviderMessageId) -> Self {
        self.id = Some(id);
        self
    }

    #[must_use]
    pub fn with_reply_reasoning_effort(mut self, effort: ReasoningEffort) -> Self {
        self.reply_reasoning_effort = effort;
        self
    }

    #[must_use]
    pub fn with_model_fingerprint(mut self, fingerprint: ModelFingerprint) -> Self {
        self.model_fingerprint = Some(fingerprint);
        self
    }

    #[must_use]
    pub fn with_phase(mut self, phase: AssistantPhase) -> Self {
        self.phase = Some(phase);
        self
    }

    #[must_use]
    pub fn with_final_output(mut self, final_output: bool) -> Self {
        self.final_output = final_output;
        self
    }

    #[must_use]
    pub fn with_messages_content(
        mut self,
        blocks: impl Into<Arc<[MessagesContentBlock]>>,
    ) -> Self {
        self.messages_content = Some(blocks.into());
        self
    }

    #[must_use]
    pub fn with_audio(mut self, audio: AudioReference) -> Self {
        self.audio = Some(audio);
        self
    }

    /// 迭代本回复发出的全部本地工具调用。
    pub fn tool_uses(&self) -> impl Iterator<Item = &ToolUse> {
        self.content.iter().filter_map(|block| match block {
            ContentBlock::ToolUse(tool_use) => Some(tool_use),
            _ => None,
        })
    }

    /// 迭代本回复中的安全拒绝文本。
    pub fn refusals(&self) -> impl Iterator<Item = &str> {
        self.content.iter().filter_map(|block| match block {
            ContentBlock::Refusal(refusal) => Some(refusal.as_str()),
            _ => None,
        })
    }

    /// 是否包含本地工具调用。
    #[must_use]
    pub fn has_tool_uses(&self) -> bool {
        self.tool_uses().next().is_some()
    }

    /// 提取全部可见回复文本（优先取 `content` 中的文本块；若为空则回退读取 `messages_content`）。
    #[must_use]
    pub fn text_content(&self) -> String {
        let mut out = String::new();
        for block in &self.content {
            if let ContentBlock::Text(text) = block
                && !text.is_empty()
            {
                if !out.is_empty() {
                    out.push('\n');
                }
                out.push_str(text.as_str());
            }
        }
        if !out.is_empty() {
            return out;
        }
        if let Some(blocks) = self.messages_content.as_ref() {
            for block in blocks.iter() {
                if let Some(text) = block.plain_text()
                    && !text.is_empty()
                {
                    if !out.is_empty() {
                        out.push('\n');
                    }
                    out.push_str(text);
                }
            }
        }
        out
    }

    /// 是否包含可见输出（非空文本、拒绝或工具调用）。
    #[must_use]
    pub fn has_visible_content(&self) -> bool {
        !self.text_content().is_empty()
            || self.has_tool_uses()
            || self.refusals().any(|text| !text.is_empty())
    }
}
