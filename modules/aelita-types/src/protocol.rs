//! 跨协议共享的协议类型、推理等级、推理摘要与助手输出阶段定义。

use std::fmt::{Display, Formatter, Result as FmtResult};
use std::ops::{Add, AddAssign};
use std::str::FromStr;
use std::sync::Arc;

use serde::{Deserialize, Deserializer, Serialize};

use crate::error::ParseReasoningEffortError;
use crate::id::{ToolCallId, ToolName};
use crate::macros::{deserialize_try_str, wire_enum};

/// LLM 上游 wire 协议类型。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApiProtocol {
    #[default]
    OpenAiChatCompletions,
    OpenAiResponses,
    AnthropicMessages,
}

impl ApiProtocol {
    #[must_use]
    pub const fn supports_native_compaction(self) -> bool {
        matches!(self, Self::OpenAiResponses | Self::AnthropicMessages)
    }

    #[must_use]
    pub const fn supports_prompt_cache_key(self) -> bool {
        matches!(self, Self::OpenAiChatCompletions | Self::OpenAiResponses)
    }

    #[must_use]
    pub const fn supports_hosted_tools(self) -> bool {
        matches!(self, Self::OpenAiResponses | Self::AnthropicMessages)
    }
}

/// 推理模型的推理强度等级。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ReasoningEffort {
    None,
    Minimal,
    Low,
    #[default]
    Medium,
    High,
    Xhigh,
    Max,
}

impl ReasoningEffort {
    const ALL: [Self; 7] = [
        Self::None,
        Self::Minimal,
        Self::Low,
        Self::Medium,
        Self::High,
        Self::Xhigh,
        Self::Max,
    ];

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Minimal => "minimal",
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::Xhigh => "xhigh",
            Self::Max => "max",
        }
    }

    #[must_use]
    pub const fn to_anthropic_effort(self) -> Option<&'static str> {
        match self {
            Self::None | Self::Minimal => None,
            Self::Low | Self::Medium | Self::High | Self::Xhigh | Self::Max => Some(self.as_str()),
        }
    }
}

impl Display for ReasoningEffort {
    fn fmt(&self, f: &mut Formatter<'_>) -> FmtResult {
        f.write_str(self.as_str())
    }
}

impl FromStr for ReasoningEffort {
    type Err = ParseReasoningEffortError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let trimmed = s.trim();
        Self::ALL
            .into_iter()
            .find(|v| trimmed.eq_ignore_ascii_case(v.as_str()))
            .ok_or_else(|| ParseReasoningEffortError { raw: s.to_owned() })
    }
}

impl<'de> Deserialize<'de> for ReasoningEffort {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        deserialize_try_str(d, "a reasoning effort string", str::parse)
    }
}

/// OpenAI Responses `reasoning.summary` 选项。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ReasoningSummary {
    None,
    Auto,
    #[default]
    Concise,
    Detailed,
}

impl ReasoningSummary {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Auto => "auto",
            Self::Concise => "concise",
            Self::Detailed => "detailed",
        }
    }
}

impl Display for ReasoningSummary {
    fn fmt(&self, f: &mut Formatter<'_>) -> FmtResult {
        f.write_str(self.as_str())
    }
}

/// 供应商原生的助手输出阶段；框架判定的最终输出另由 `final_output` 保存。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssistantPhase {
    Commentary,
    PartialAnswer,
    FinalAnswer,
}

impl AssistantPhase {
    #[must_use]
    pub const fn is_nonterminal(self) -> bool {
        matches!(self, Self::Commentary | Self::PartialAnswer)
    }
}

/// 跨协议归一化的 token 与服务端托管工具用量。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Usage {
    #[serde(default)]
    pub prompt_tokens: u64,
    #[serde(default)]
    pub completion_tokens: u64,
    #[serde(default)]
    pub total_tokens: u64,
    #[serde(default)]
    pub reasoning_tokens: u64,
    #[serde(default)]
    pub cached_prompt_tokens: u64,
    #[serde(default)]
    pub cache_creation_prompt_tokens: u64,
    #[serde(default)]
    pub server_tool_calls: u64,
}

impl Add for Usage {
    type Output = Self;

    fn add(self, rhs: Self) -> Self::Output {
        Self {
            prompt_tokens: self.prompt_tokens.saturating_add(rhs.prompt_tokens),
            completion_tokens: self.completion_tokens.saturating_add(rhs.completion_tokens),
            total_tokens: self.total_tokens.saturating_add(rhs.total_tokens),
            reasoning_tokens: self.reasoning_tokens.saturating_add(rhs.reasoning_tokens),
            cached_prompt_tokens: self
                .cached_prompt_tokens
                .saturating_add(rhs.cached_prompt_tokens),
            cache_creation_prompt_tokens: self
                .cache_creation_prompt_tokens
                .saturating_add(rhs.cache_creation_prompt_tokens),
            server_tool_calls: self.server_tool_calls.saturating_add(rhs.server_tool_calls),
        }
    }
}

impl AddAssign for Usage {
    fn add_assign(&mut self, rhs: Self) {
        *self = *self + rhs;
    }
}

/// 跨协议归一化的模型回复终止原因。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StopReason {
    EndTurn,
    ToolUse,
    MaxTokens,
    PauseTurn,
    Refusal,
    ContentFilter,
}

wire_enum! {
    /// 协议无关的模型流式输出增量帧。
    #[serde(tag = "type", rename_all = "snake_case")]
    pub enum ModelStreamDelta {
        Text { text: Arc<str> },
        Reasoning { text: Arc<str> },
        Narration { text: Arc<str> },
        ToolCall { index: u32, id?: ToolCallId, name?: ToolName, arguments_delta: Arc<str> },
        HostedTool { call_id: ToolCallId, name: ToolName, payload?: Arc<str> },
    }
}
