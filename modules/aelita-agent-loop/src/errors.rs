//! 单轮和外层循环共用流程错误。业务结果随各自的结束状态交付。

use aelita_compaction::CompactionError;
use aelita_events::{InternalFailure, ModelError, ObservationSendError, TurnFailure};
use aelita_protocol_serialization::SerializationError;
use aelita_sampler::TransportError;
use aelita_tool_executor::{AddError, WaitError};
use aelita_types::id::ToolCallId;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum LoopError {
    #[error("单轮请求需要协议解码")]
    RawResponse,
    #[error("推理配置和采样配置的模型或流模式不一致")]
    RequestMismatch,
    #[error("请求序列化失败，{0}")]
    Serialization(#[from] SerializationError),
    #[error("采样调度失败，{0}")]
    Sampler(#[from] TransportError),
    #[error("采样通道在终态前关闭")]
    ResponseClosed,
    #[error("轮次编号已耗尽")]
    TurnIndexExhausted,
    #[error("上下文压缩失败，{0}")]
    Compaction(#[from] CompactionError),
    #[error("工具 {0} 权限检查失败，{1}")]
    Permission(ToolCallId, String),
    #[error("工具提交失败，{0}")]
    SubmitTool(#[from] AddError),
    #[error("工具回收失败，{0}")]
    CollectTools(#[from] WaitError),
    #[error(transparent)]
    Observation(#[from] ObservationSendError),
}

impl From<&LoopError> for InternalFailure {
    fn from(error: &LoopError) -> Self {
        let code = match error {
            LoopError::RawResponse | LoopError::RequestMismatch => "request_config",
            LoopError::Serialization(_) => "serialization",
            LoopError::Sampler(_) => "sampler",
            LoopError::ResponseClosed => "response_closed",
            LoopError::TurnIndexExhausted => "turn_index",
            LoopError::Compaction(_) => "compaction",
            LoopError::Permission(..) => "permission",
            LoopError::SubmitTool(_) => "tool_submit",
            LoopError::CollectTools(_) => "tool_result",
            LoopError::Observation(_) => "observation_closed",
        };
        Self {
            code: code.into(),
            message: error.to_string(),
        }
    }
}

/// 观测事件独立拥有可展示的模型错误摘要，完整响应留在采样信封。
pub(crate) fn model_failure(error: &ModelError) -> Box<TurnFailure> {
    let summary = ModelError {
        kind: error.kind,
        http_status: error.http_status,
        provider_code: error.provider_code.clone(),
        retryable: error.retryable,
        retry_after_ms: error.retry_after_ms,
        message: error.message.clone(),
    };
    Box::new(TurnFailure::Model(Box::new(summary)))
}
