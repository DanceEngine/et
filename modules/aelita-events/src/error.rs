//! 协议语义层模型错误分类与统一模型错误。

use aelita_types::id::{DurationMs, HttpStatusCode};
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::event::Event;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelErrorKind {
    ContextOverflow,
    ImageRejected,
    StreamIncomplete,
    Authentication,
    PermissionDenied,
    BillingOrQuota,
    RateLimited,
    Overloaded,
    ServerError,
    Network,
    Timeout,
    ModelNotFound,
    ContentPolicy,
    BadRequest,
    ProtocolDecode,
}

impl ModelErrorKind {
    #[must_use]
    pub const fn is_transient(self) -> bool {
        matches!(
            self,
            Self::RateLimited
                | Self::Overloaded
                | Self::ServerError
                | Self::Network
                | Self::Timeout
                | Self::StreamIncomplete
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Error)]
#[error("model error ({kind:?}): {message}")]
pub struct ModelError {
    pub kind: ModelErrorKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub http_status: Option<HttpStatusCode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_code: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_after_ms: Option<DurationMs>,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error("observation receiver closed")]
pub struct ObservationSendError(pub Box<Event>);
