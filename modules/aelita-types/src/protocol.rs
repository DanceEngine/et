//! 跨协议共享的协议类型、推理等级、推理摘要与助手输出阶段定义。

use std::fmt::{Display, Formatter, Result as FmtResult};
use std::ops::{Add, AddAssign};
use std::str::FromStr;
use std::sync::Arc;

use serde::{Deserialize, Deserializer, Serialize, de::Error as DeError};

use crate::error::ParseReasoningEffortError;
use crate::id::{ToolCallId, ToolName};

/// LLM 上游 wire 协议类型。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApiProtocol {
    /// OpenAI Chat Completions (`/v1/chat/completions`)。
    #[default]
    OpenAiChatCompletions,
    /// OpenAI Responses (`/v1/responses`)。
    OpenAiResponses,
    /// Anthropic Messages (`/v1/messages`)。
    AnthropicMessages,
}

impl ApiProtocol {
    /// 协议是否支持服务端原生上下文压缩载荷。
    #[must_use]
    pub const fn supports_native_compaction(self) -> bool {
        matches!(self, Self::OpenAiResponses | Self::AnthropicMessages)
    }

    /// 协议是否支持请求级 `prompt_cache_key` 粘性路由。
    #[must_use]
    pub const fn supports_prompt_cache_key(self) -> bool {
        matches!(self, Self::OpenAiResponses)
    }

    /// 协议是否支持原生服务端托管工具条目。
    #[must_use]
    pub const fn supports_hosted_tools(self) -> bool {
        matches!(self, Self::OpenAiResponses | Self::AnthropicMessages)
    }
}

/// 推理模型的推理强度等级（跨 OpenAI Responses / Chat Completions / Anthropic Messages 统一）。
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
    /// 规范小写字符串表示。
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

    /// 映射到 Anthropic Messages `output_config.effort`；`None` / `Minimal` 在该协议下省略。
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
        match s.trim().to_ascii_lowercase().as_str() {
            "none" => Ok(Self::None),
            "minimal" => Ok(Self::Minimal),
            "low" => Ok(Self::Low),
            "medium" => Ok(Self::Medium),
            "high" => Ok(Self::High),
            "xhigh" => Ok(Self::Xhigh),
            "max" => Ok(Self::Max),
            _ => Err(ParseReasoningEffortError { raw: s.to_owned() }),
        }
    }
}

impl<'de> Deserialize<'de> for ReasoningEffort {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let raw = String::deserialize(deserializer)?;
        raw.parse().map_err(D::Error::custom)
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
    /// 过程说明与部分答复允许后续输出或工具调用，不能视作终态输出。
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
    /// 模型自然结束本轮回复或命中停止序列。
    EndTurn,
    /// 模型发出客户端工具调用，等待工具执行结果。
    ToolUse,
    /// 达到输出长度或上下文窗口上限。
    MaxTokens,
    /// Anthropic `pause_turn` 服务端工具长循环暂停，需原样续传。
    PauseTurn,
    /// 模型安全拒答。
    Refusal,
    /// 触发内容审核过滤。
    ContentFilter,
}

/// 协议无关的模型流式输出增量帧。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ModelStreamDelta {
    /// 可见正文增量。
    Text { text: Arc<str> },
    /// 推理/思考增量。
    Reasoning { text: Arc<str> },
    /// 模型在工具调用间输出的进度叙述。
    Narration { text: Arc<str> },
    /// 本地工具调用分片增量。
    ToolCall {
        index: u32,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<ToolCallId>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<ToolName>,
        arguments_delta: Arc<str>,
    },
    /// 服务端托管工具调用状态或载荷更新。
    HostedTool {
        call_id: ToolCallId,
        name: ToolName,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        payload: Option<Arc<str>>,
    },
}
