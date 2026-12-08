//! `aelita-agent-loop` 强类型三级分类内部错误模型（C2 / C5）。

use aelita_compaction::CompactionError;
use aelita_events::{ModelError, ObservationSendError};
use aelita_hooks::HookError;
use aelita_permission::ToolPermissionError;
use aelita_protocol_serialization::SerializationError;
use aelita_sampler::TransportError;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum LoopError {
    #[error("observation receiver closed")]
    ObservationClosed(#[from] ObservationSendError),
    #[error("tool permission infrastructure failed: {source}")]
    Permission {
        #[from]
        source: ToolPermissionError,
    },
    #[error("fatal hook error: {source}")]
    HookFatal {
        #[from]
        source: HookError,
    },
    #[error("request serialization failed: {0}")]
    Serialization(#[from] SerializationError),
    #[error("model call failed: {0}")]
    Model(Box<ModelError>),
    #[error("compaction failed: {0}")]
    Compaction(#[from] Box<CompactionError>),
    #[error("sampler actor unavailable: {0}")]
    SamplerUnavailable(#[from] Box<TransportError>),
    #[error("invalid agent loop configuration: {detail}")]
    InvalidConfig { detail: String },
}

impl LoopError {
    #[must_use]
    pub const fn is_fatal(&self) -> bool {
        !matches!(self, Self::Model(_) | Self::Compaction(_))
    }

    #[must_use]
    pub fn model_error(&self) -> Option<&ModelError> {
        match self {
            Self::Model(err) => Some(err),
            Self::Compaction(src) => match src.as_ref() {
                CompactionError::Model(err) => Some(err),
                _ => None,
            },
            _ => None,
        }
    }
}
