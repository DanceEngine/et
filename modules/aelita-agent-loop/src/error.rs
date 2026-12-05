//! `aelita-agent-loop` 强类型三级分类内部错误模型（C2 / C5）。

use aelita_compaction::CompactionError;
use aelita_events::{ModelError, ObservationSendError};
use aelita_hooks::HookError;
use aelita_permission::ToolPermissionError;
use aelita_protocol_serialization::SerializationError;
use aelita_sampler::TransportError;
use aelita_types::protocol::Usage;
use thiserror::Error;

/// `aelita-agent-loop` 统一内部错误枚举。
#[derive(Debug, Error)]
pub enum LoopError {
    /// 观测通道接收端已关闭，禁止伪造运行成功（Fail-Closed 严重错误）。
    #[error("observation receiver closed")]
    ObservationClosed(#[from] ObservationSendError),

    /// 权限存储、分析器或自动审查基础设施故障（严重错误，绝不降级为拒绝文案）。
    #[error("tool permission infrastructure failed: {source}")]
    Permission {
        #[source]
        source: ToolPermissionError,
        received_usage: Usage,
    },

    /// Hook 返回 `HookErrorSeverity::Fatal` 致命错误（严重错误）。
    #[error("fatal hook error: {source}")]
    HookFatal {
        #[source]
        source: HookError,
        received_usage: Usage,
    },

    /// 出站请求配置或零拷贝序列化失败（严重错误）。
    #[error("request serialization failed: {source}")]
    Serialization {
        #[source]
        source: SerializationError,
    },

    /// 模型调用不可恢复失败或所有恢复路径耗尽（严重错误）。
    #[error("model call failed: {error}")]
    Model {
        error: Box<ModelError>,
        received_usage: Usage,
    },

    /// 传输重试与语义重试全部耗尽（或非流式回退双侧均失败）。
    #[error("sampling retries exhausted after {attempts} attempts: {last_error}")]
    RetryExhausted {
        attempts: u32,
        last_error: Box<ModelError>,
        fallback_error: Option<Box<ModelError>>,
        received_usage: Usage,
    },

    /// 上下文压缩无法继续（含硬阻塞水位、鉴权失败、快速回填熔断、不可压缩）。
    #[error("compaction failed: {source}")]
    Compaction {
        #[source]
        source: Box<CompactionError>,
        received_usage: Usage,
    },

    /// `SamplerActor` 邮箱已关闭或环形队列拒绝新请求。
    #[error("sampler actor unavailable: {source}")]
    SamplerUnavailable {
        #[source]
        source: Box<TransportError>,
        received_usage: Usage,
    },

    /// 外部运行配置非法（入口校验阶段拦截，C3）。
    #[error("invalid agent loop configuration: {detail}")]
    InvalidConfig { detail: String },
}

impl LoopError {
    /// 提取错误发生前已消耗的累计用量（供成败双路记账使用，L6）。
    #[must_use]
    pub const fn received_usage(&self) -> Usage {
        match self {
            Self::ObservationClosed(_) | Self::Serialization { .. } | Self::InvalidConfig { .. } => {
                Usage {
                    prompt_tokens: 0,
                    completion_tokens: 0,
                    total_tokens: 0,
                    reasoning_tokens: 0,
                    cached_prompt_tokens: 0,
                    cache_creation_prompt_tokens: 0,
                    server_tool_calls: 0,
                }
            }
            Self::Permission { received_usage, .. }
            | Self::HookFatal { received_usage, .. }
            | Self::Model { received_usage, .. }
            | Self::RetryExhausted { received_usage, .. }
            | Self::Compaction { received_usage, .. }
            | Self::SamplerUnavailable { received_usage, .. } => *received_usage,
        }
    }

    /// 是否属于直接短路外层恢复、严禁降级重试的基础设施致命错误。
    #[must_use]
    pub const fn is_fatal(&self) -> bool {
        matches!(
            self,
            Self::ObservationClosed(_)
                | Self::Permission { .. }
                | Self::HookFatal { .. }
                | Self::Serialization { .. }
                | Self::SamplerUnavailable { .. }
                | Self::InvalidConfig { .. }
        )
    }

    /// 提取关联的模型语义错误（如有，用于 `TurnFailed` / `AgentLoopFinished` / `LoopEndContext`）。
    #[must_use]
    pub fn model_error(&self) -> Option<&ModelError> {
        match self {
            Self::Model { error, .. } => Some(error.as_ref()),
            Self::RetryExhausted { last_error, .. } => Some(last_error.as_ref()),
            Self::Compaction { source, .. } => match source.as_ref() {
                CompactionError::Model(err) => Some(err),
                _ => None,
            },
            Self::ObservationClosed(_)
            | Self::Permission { .. }
            | Self::HookFatal { .. }
            | Self::Serialization { .. }
            | Self::SamplerUnavailable { .. }
            | Self::InvalidConfig { .. } => None,
        }
    }
}
