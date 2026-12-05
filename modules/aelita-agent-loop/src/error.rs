//! `aelita-agent-loop` 强类型三级分类内部错误模型（C2 / C5）。

use aelita_compaction::CompactionError;
use aelita_events::{ModelError, ObservationSendError};
use aelita_hooks::HookError;
use aelita_permission::ToolPermissionError;
use aelita_protocol_serialization::SerializationError;
use aelita_sampler::TransportError;
use aelita_types::protocol::Usage;
use thiserror::Error;

const ZERO_USAGE: Usage = Usage {
    prompt_tokens: 0,
    completion_tokens: 0,
    total_tokens: 0,
    reasoning_tokens: 0,
    cached_prompt_tokens: 0,
    cache_creation_prompt_tokens: 0,
    server_tool_calls: 0,
};

#[derive(Debug, Error)]
pub enum LoopError {
    #[error("observation receiver closed")]
    ObservationClosed(#[from] ObservationSendError),
    #[error("tool permission infrastructure failed: {source}")]
    Permission {
        #[source]
        source: ToolPermissionError,
        received_usage: Usage,
    },
    #[error("fatal hook error: {source}")]
    HookFatal {
        #[source]
        source: HookError,
        received_usage: Usage,
    },
    #[error("request serialization failed: {source}")]
    Serialization {
        #[source]
        source: SerializationError,
    },
    #[error("model call failed: {error}")]
    Model {
        error: Box<ModelError>,
        received_usage: Usage,
    },
    #[error("sampling retries exhausted after {attempts} attempts: {last_error}")]
    RetryExhausted {
        attempts: u32,
        last_error: Box<ModelError>,
        fallback_error: Option<Box<ModelError>>,
        received_usage: Usage,
    },
    #[error("compaction failed: {source}")]
    Compaction {
        #[source]
        source: Box<CompactionError>,
        received_usage: Usage,
    },
    #[error("sampler actor unavailable: {source}")]
    SamplerUnavailable {
        #[source]
        source: Box<TransportError>,
        received_usage: Usage,
    },
    #[error("invalid agent loop configuration: {detail}")]
    InvalidConfig { detail: String },
}

impl LoopError {
    #[must_use]
    pub const fn received_usage(&self) -> Usage {
        match self {
            Self::ObservationClosed(_)
            | Self::Serialization { .. }
            | Self::InvalidConfig { .. } => ZERO_USAGE,
            Self::Permission { received_usage, .. }
            | Self::HookFatal { received_usage, .. }
            | Self::Model { received_usage, .. }
            | Self::RetryExhausted { received_usage, .. }
            | Self::Compaction { received_usage, .. }
            | Self::SamplerUnavailable { received_usage, .. } => *received_usage,
        }
    }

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

    #[must_use]
    pub fn model_error(&self) -> Option<&ModelError> {
        match self {
            Self::Model { error, .. } => Some(error.as_ref()),
            Self::RetryExhausted { last_error, .. } => Some(last_error.as_ref()),
            Self::Compaction { source, .. } => match source.as_ref() {
                CompactionError::Model(err) => Some(err),
                _ => None,
            },
            _ => None,
        }
    }
}
