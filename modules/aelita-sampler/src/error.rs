//! 传输层与协议解码统一错误、结构化错误码、动态凭据错误与重试原因定义。

use std::result::Result as StdResult;

use bytes::Bytes;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use thiserror::Error;

use crate::doom_loop::DoomLoopSignal;
use crate::types::{CredentialSuffix, DurationMs, HttpStatusCode, QueueCapacity};

pub const INVALID_IMAGE_ERROR_CODE: &str = "invalid_image";

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResponseModelMetadata {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_window: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_completion_tokens: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub models_etag: Option<String>,
}

impl ResponseModelMetadata {
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.context_window.is_none()
            && self.max_completion_tokens.is_none()
            && self.models_etag.is_none()
    }
}

fn is_byte_size_overflow_error_code(code: &str) -> bool {
    code == "413"
        || code.eq_ignore_ascii_case("payload_too_large")
        || code.eq_ignore_ascii_case("request_too_large")
}

fn is_size_overflow_error_code(code: &str) -> bool {
    is_byte_size_overflow_error_code(code)
        || code.eq_ignore_ascii_case("context_length_exceeded")
        || code.eq_ignore_ascii_case("string_above_max_length")
        || code.eq_ignore_ascii_case("max_prompt_tokens")
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum ApiErrorCode {
    InvalidImage,
    ContextOverflow(String),
    Other(String),
}

impl ApiErrorCode {
    #[must_use]
    pub fn parse(code: &str) -> Self {
        match code {
            INVALID_IMAGE_ERROR_CODE => Self::InvalidImage,
            c if is_size_overflow_error_code(c) => Self::ContextOverflow(c.to_owned()),
            _ => Self::Other(code.to_owned()),
        }
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        match self {
            Self::InvalidImage => INVALID_IMAGE_ERROR_CODE,
            Self::ContextOverflow(code) | Self::Other(code) => code,
        }
    }

    #[must_use]
    pub fn is_size_overflow(&self) -> bool {
        matches!(self, Self::ContextOverflow(_))
    }

    #[must_use]
    pub fn is_byte_size_overflow(&self) -> bool {
        matches!(self, Self::ContextOverflow(code) if is_byte_size_overflow_error_code(code))
    }
}

impl Serialize for ApiErrorCode {
    fn serialize<S: Serializer>(&self, s: S) -> StdResult<S::Ok, S::Error> {
        s.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for ApiErrorCode {
    fn deserialize<D: Deserializer<'de>>(d: D) -> StdResult<Self, D::Error> {
        Ok(Self::parse(&String::deserialize(d)?))
    }
}

pub(crate) fn is_recoverable_stream_error(error_type: &str, code: Option<&ApiErrorCode>) -> bool {
    if matches!(code, Some(ApiErrorCode::InvalidImage))
        || code.is_some_and(ApiErrorCode::is_byte_size_overflow)
    {
        return false;
    }
    matches!(
        error_type,
        "overloaded_error" | "api_error" | "server_error" | "rate_limit_error" | "timeout_error"
    ) || matches!(
        code.map(ApiErrorCode::as_str),
        Some(
            "server_error"
                | "overloaded_error"
                | "internal_error"
                | "rate_limit_exceeded"
                | "slow_down"
                | "unavailable"
        )
    )
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum SentCredentialState {
    Missing,
    Present(CredentialSuffix),
    PresentRedacted,
}

impl SentCredentialState {
    #[must_use]
    pub fn from_suffix(s: Option<CredentialSuffix>) -> Self {
        s.map_or(Self::Missing, Self::Present)
    }
    #[must_use]
    pub fn from_present_suffix(s: Option<CredentialSuffix>) -> Self {
        s.map_or(Self::PresentRedacted, Self::Present)
    }
}

#[derive(Debug, Error)]
pub enum CredentialError {
    #[error("credential provider channel closed")]
    ChannelClosed,
    #[error("credential provider dropped reply channel")]
    ReplyDropped,
    #[error("credential fetch failed: {message}")]
    Rejected { message: String },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RetryReason {
    RateLimited { retry_after_secs: Option<u64> },
    ServerError { status: HttpStatusCode },
    Connect,
    ConnectTimeout,
    IdleTimeout,
    PreBodyStreamError,
    Http1RebuildRequired,
}

#[derive(Debug, Error)]
pub enum TransportError {
    #[error("http status {status}")]
    HttpStatus {
        status: HttpStatusCode,
        headers: Vec<(String, String)>,
        body: Bytes,
        sent_credential: SentCredentialState,
        should_retry: Option<bool>,
        retry_after_secs: Option<u64>,
        error_code: Option<Box<ApiErrorCode>>,
        model_metadata: Option<Box<ResponseModelMetadata>>,
    },
    #[error("request body {actual_bytes} bytes exceeds limit {max_bytes} bytes")]
    RequestTooLarge { actual_bytes: u64, max_bytes: u64 },
    #[error(transparent)]
    Credential(#[from] CredentialError),
    #[error("invalid transport request: {detail}")]
    InvalidRequest { detail: String },
    #[error("connect failed: {detail}")]
    Connect { detail: String },
    #[error("connect timed out after {timeout_ms}ms")]
    ConnectTimeout { timeout_ms: DurationMs },
    #[error("stream idle timed out after {timeout_ms}ms (frames_delivered={frames_delivered})")]
    IdleTimeout {
        timeout_ms: DurationMs,
        frames_delivered: u64,
    },
    #[error("stream broken after {frames_delivered} frames: {detail}")]
    StreamBroken {
        frames_delivered: u64,
        detail: String,
    },
    #[error("stream buffer exceeded {limit} byte limit")]
    BufferOverflow { limit: usize },
    #[error("incomplete protocol stream after {frames_delivered} frames: {detail}")]
    IncompleteStream {
        frames_delivered: u64,
        detail: String,
    },
    #[error("stream error ({error_type}): {message}")]
    StreamError {
        error_type: String,
        message: String,
        code: Option<ApiErrorCode>,
        retryable: bool,
    },
    #[error("protocol decode error: {detail}")]
    ProtocolDecode { detail: String },
    #[error("response truncated by max_tokens during tool call generation")]
    MaxTokensTruncation,
    #[error("doom loop detected and aborted at frame {aborted_at_frame}")]
    DoomLoopAborted {
        triggers: Vec<DoomLoopSignal>,
        aborted_at_frame: u64,
    },
    #[error("sampler ring buffer full (capacity={capacity})")]
    QueueFull { capacity: QueueCapacity },
    #[error("request evicted from sampler ring buffer")]
    EvictedFromQueue,
    #[error("request cancelled")]
    Cancelled,
    #[error("sampler actor closed")]
    ActorClosed,
}
