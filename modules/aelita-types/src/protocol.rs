//! 跨协议共享的协议类型、推理等级、推理摘要与助手输出阶段定义。

use std::fmt::{Display, Formatter, Result as FmtResult};
use std::str::FromStr;

use serde::{Deserialize, Deserializer, Serialize, de::Error as DeError};

use crate::error::ParseReasoningEffortError;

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
