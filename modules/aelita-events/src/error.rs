//! 循环和轮次失败使用可展示的摘要。完整的请求错误由 Sampler 信封持有。

use aelita_sampler::{ApiErrorCode, CanonicalErrorKind, TransportError};
use aelita_types::id::{DurationMs, HttpStatusCode};
use thiserror::Error;

use crate::event::Event;

#[derive(Debug, Error)]
#[error("观测接收端已关闭")]
pub struct ObservationSendError(pub Box<Event>);

#[derive(Debug, Error)]
#[error("{message}")]
pub struct ModelError {
    pub kind: CanonicalErrorKind,
    pub http_status: Option<HttpStatusCode>,
    pub provider_code: Option<ApiErrorCode>,
    pub retryable: bool,
    pub retry_after_ms: Option<DurationMs>,
    pub message: String,
}

impl From<&TransportError> for ModelError {
    fn from(error: &TransportError) -> Self {
        // 展示摘要省略响应头、凭据、原始错误体、代理地址和工具参数预览。
        let (http_status, provider_code, message) = match error {
            TransportError::HttpStatus {
                status, error_code, ..
            } => (
                Some(*status),
                error_code.as_deref().cloned(),
                error.to_string(),
            ),
            TransportError::StreamError { code, message, .. } => {
                (None, code.clone(), message.clone())
            }
            TransportError::InvalidToolArguments(detail) => {
                (None, None, format!("工具参数无效，{}", detail.source))
            }
            TransportError::Proxy(_) => (None, None, "代理配置无效".into()),
            TransportError::Credential(_) => (None, None, "无法取得模型凭据".into()),
            TransportError::RequestTooLarge { .. }
            | TransportError::InvalidRequest { .. }
            | TransportError::Connect { .. }
            | TransportError::ConnectTimeout { .. }
            | TransportError::IdleTimeout { .. }
            | TransportError::StreamBroken { .. }
            | TransportError::BufferOverflow { .. }
            | TransportError::IncompleteStream { .. }
            | TransportError::ProtocolDecode { .. }
            | TransportError::MaxTokensTruncation
            | TransportError::DoomLoopAborted { .. }
            | TransportError::QueueFull { .. }
            | TransportError::EvictedFromQueue
            | TransportError::Cancelled
            | TransportError::ActorClosed => (None, None, error.to_string()),
        };
        Self {
            kind: error.canonical_kind(),
            http_status,
            provider_code,
            retryable: error.is_retryable(),
            retry_after_ms: error.retry_after().map(DurationMs::from),
            message,
        }
    }
}

#[derive(Debug, Error)]
#[error("{code}，{message}")]
pub struct InternalFailure {
    pub code: String,
    pub message: String,
}

/// 模型错误与内部错误均可终止当前轮次或整个循环。
#[derive(Debug, Error)]
pub enum TurnFailure {
    #[error("{0}")]
    Model(#[from] Box<ModelError>),
    #[error("{0}")]
    Internal(InternalFailure),
}
