//! 传输层与协议解码统一错误、结构化错误码、动态凭据错误、重试原因与语义分类（基于 `thiserror`）。

use std::result::Result as StdResult;
use std::str::Utf8Error;
use std::time::Duration;

use aelita_protocol::openai::errors::RetryAfterHeaders;
use aelita_types::protocol::Usage;
use bytes::Bytes;
use reqwest::Response;
use reqwest::header::{HeaderMap, InvalidHeaderName, InvalidHeaderValue, RETRY_AFTER};
use serde::de::{DeserializeOwned, IgnoredAny};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use thiserror::Error;

use crate::client::{MAX_ERROR_BODY_BYTES, read_response_body};
use crate::doom_loop::DoomLoopSignal;
use crate::endpoint::error_detail;
use crate::metadata::extract_response_model_metadata;
use crate::retry::parse_should_retry_header;
use crate::types::{CredentialSuffix, DurationMs, HttpStatusCode, QueueCapacity};

pub const INVALID_IMAGE_ERROR_CODE: &str = "invalid_image";

/// 跨协议统一的错误恢复语义分类。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CanonicalErrorKind {
    BadRequest,
    AuthError,
    PermissionDenied,
    NotFound,
    QuotaOrBalance,
    RateLimit,
    ContextLength,
    ContentPolicy,
    ConflictOrState,
    ServerError,
    StreamError,
    Cancelled,
    Unknown,
}

/// HTTP 响应头上报的模型能力元数据（用于能力探测与错误响应回传）。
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
    pub const fn is_empty(&self) -> bool {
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
        || code.eq_ignore_ascii_case("context_window_exceeded")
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
    pub const fn is_size_overflow(&self) -> bool {
        match self {
            Self::ContextOverflow(_) => true,
            Self::InvalidImage | Self::Other(_) => false,
        }
    }

    #[must_use]
    pub fn is_byte_size_overflow(&self) -> bool {
        match self {
            Self::ContextOverflow(code) => is_byte_size_overflow_error_code(code),
            Self::InvalidImage | Self::Other(_) => false,
        }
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
    match code {
        Some(ApiErrorCode::InvalidImage) => return false,
        Some(code_ref) if code_ref.is_byte_size_overflow() => return false,
        Some(_) | None => {}
    }
    let recoverable_type = matches_recoverable_error_type(error_type);
    let recoverable_code = match code {
        Some(c) => matches_recoverable_error_code(c.as_str()),
        None => false,
    };
    recoverable_type || recoverable_code
}

fn matches_recoverable_error_type(error_type: &str) -> bool {
    matches!(
        error_type,
        "overloaded_error" | "api_error" | "server_error" | "rate_limit_error" | "timeout_error"
    )
}

fn matches_recoverable_error_code(code: &str) -> bool {
    matches!(
        code,
        "server_error"
            | "overloaded_error"
            | "server_overloaded"
            | "server_is_overloaded"
            | "internal_error"
            | "internal_server_error"
            | "rate_limit_exceeded"
            | "slow_down"
            | "unavailable"
            | "vector_store_timeout"
            | "429"
            | "500"
            | "502"
            | "503"
            | "504"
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

#[derive(Debug)]
pub struct UnsupportedProxySchemeError {
    pub url: String,
}

#[derive(Debug, Error)]
#[error("invalid proxy URL `{url}`: {source}")]
pub struct InvalidProxyUrlError {
    pub url: String,
    #[source]
    pub source: reqwest::Error,
}

#[derive(Debug, Error)]
pub enum ProxyError {
    #[error("proxy URL is empty")]
    EmptyUrl,
    #[error("proxy URL `{}` uses unsupported scheme", .0.url)]
    UnsupportedScheme(UnsupportedProxySchemeError),
    #[error(transparent)]
    InvalidUrl(#[from] InvalidProxyUrlError),
}

#[derive(Debug, Error)]
#[error("invalid tool arguments JSON: {source}; raw (truncated): {raw_preview}")]
pub struct InvalidToolArgumentsError {
    #[source]
    pub source: serde_json::Error,
    pub raw_preview: String,
    pub usage: Option<Usage>,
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
    #[error(transparent)]
    Proxy(#[from] ProxyError),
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
        retry_after: Option<Duration>,
    },
    #[error("protocol decode error: {detail}")]
    ProtocolDecode { detail: String },
    #[error(transparent)]
    InvalidToolArguments(#[from] InvalidToolArgumentsError),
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

impl From<reqwest::Error> for TransportError {
    fn from(err: reqwest::Error) -> Self {
        Self::Connect {
            detail: error_detail(&err),
        }
    }
}

impl From<serde_json::Error> for TransportError {
    fn from(err: serde_json::Error) -> Self {
        Self::ProtocolDecode {
            detail: format!("JSON error: {err}"),
        }
    }
}

impl From<Utf8Error> for TransportError {
    fn from(err: Utf8Error) -> Self {
        Self::ProtocolDecode {
            detail: format!("UTF-8 decode error: {err}"),
        }
    }
}

impl From<InvalidHeaderName> for TransportError {
    fn from(err: InvalidHeaderName) -> Self {
        Self::InvalidRequest {
            detail: format!("invalid HTTP header name: {err}"),
        }
    }
}

impl From<InvalidHeaderValue> for TransportError {
    fn from(err: InvalidHeaderValue) -> Self {
        Self::InvalidRequest {
            detail: format!("invalid HTTP header value: {err}"),
        }
    }
}

impl TransportError {
    #[must_use]
    pub fn canonical_kind(&self) -> CanonicalErrorKind {
        match self {
            Self::HttpStatus {
                status,
                body,
                error_code,
                ..
            } => classify_http_status_kind(*status, body, error_code.as_deref()),
            Self::RequestTooLarge { .. } => CanonicalErrorKind::ContextLength,
            Self::Credential(_) => CanonicalErrorKind::AuthError,
            Self::Proxy(_) | Self::InvalidRequest { .. } => CanonicalErrorKind::BadRequest,
            Self::Connect { .. }
            | Self::ConnectTimeout { .. }
            | Self::IdleTimeout { .. }
            | Self::StreamBroken { .. }
            | Self::IncompleteStream { .. } => CanonicalErrorKind::ServerError,
            Self::BufferOverflow { .. }
            | Self::ProtocolDecode { .. }
            | Self::InvalidToolArguments(_)
            | Self::MaxTokensTruncation
            | Self::DoomLoopAborted { .. } => CanonicalErrorKind::StreamError,
            Self::StreamError {
                error_type, code, ..
            } => classify_stream_error_kind(error_type, code.as_ref()),
            Self::QueueFull { .. } | Self::EvictedFromQueue | Self::ActorClosed => {
                CanonicalErrorKind::ConflictOrState
            }
            Self::Cancelled => CanonicalErrorKind::Cancelled,
        }
    }

    #[must_use]
    pub fn is_retryable(&self) -> bool {
        match self {
            Self::HttpStatus {
                status,
                should_retry,
                body,
                error_code,
                ..
            } => {
                if *should_retry == Some(false) {
                    return false;
                }
                let kind = classify_http_status_kind(*status, body, error_code.as_deref());
                kind == CanonicalErrorKind::RateLimit || kind == CanonicalErrorKind::ServerError
            }
            Self::Connect { .. }
            | Self::ConnectTimeout { .. }
            | Self::IdleTimeout { .. }
            | Self::StreamBroken { .. }
            | Self::IncompleteStream { .. } => true,
            Self::StreamError { retryable, .. } => *retryable,
            Self::RequestTooLarge { .. }
            | Self::Credential(_)
            | Self::Proxy(_)
            | Self::InvalidRequest { .. }
            | Self::BufferOverflow { .. }
            | Self::ProtocolDecode { .. }
            | Self::InvalidToolArguments(_)
            | Self::MaxTokensTruncation
            | Self::DoomLoopAborted { .. }
            | Self::QueueFull { .. }
            | Self::EvictedFromQueue
            | Self::Cancelled
            | Self::ActorClosed => false,
        }
    }

    #[must_use]
    pub fn is_overloaded(&self) -> bool {
        match self {
            Self::HttpStatus { status, .. } => status.into_inner() == 529,
            Self::StreamError {
                error_type, code, ..
            } => {
                error_type == "overloaded_error"
                    || match code.as_ref().map(ApiErrorCode::as_str) {
                        Some("overloaded_error" | "server_overloaded" | "server_is_overloaded") => {
                            true
                        }
                        Some(_) | None => false,
                    }
            }
            Self::RequestTooLarge { .. }
            | Self::Credential(_)
            | Self::Proxy(_)
            | Self::InvalidRequest { .. }
            | Self::Connect { .. }
            | Self::ConnectTimeout { .. }
            | Self::IdleTimeout { .. }
            | Self::StreamBroken { .. }
            | Self::BufferOverflow { .. }
            | Self::IncompleteStream { .. }
            | Self::ProtocolDecode { .. }
            | Self::InvalidToolArguments(_)
            | Self::MaxTokensTruncation
            | Self::DoomLoopAborted { .. }
            | Self::QueueFull { .. }
            | Self::EvictedFromQueue
            | Self::Cancelled
            | Self::ActorClosed => false,
        }
    }

    #[must_use]
    pub fn retry_after(&self) -> Option<Duration> {
        match self {
            Self::HttpStatus {
                retry_after_secs, ..
            } => retry_after_secs.map(Duration::from_secs),
            Self::StreamError { retry_after, .. } => *retry_after,
            Self::RequestTooLarge { .. }
            | Self::Credential(_)
            | Self::Proxy(_)
            | Self::InvalidRequest { .. }
            | Self::Connect { .. }
            | Self::ConnectTimeout { .. }
            | Self::IdleTimeout { .. }
            | Self::StreamBroken { .. }
            | Self::BufferOverflow { .. }
            | Self::IncompleteStream { .. }
            | Self::ProtocolDecode { .. }
            | Self::InvalidToolArguments(_)
            | Self::MaxTokensTruncation
            | Self::DoomLoopAborted { .. }
            | Self::QueueFull { .. }
            | Self::EvictedFromQueue
            | Self::Cancelled
            | Self::ActorClosed => None,
        }
    }

    #[must_use]
    pub const fn received_usage(&self) -> Option<Usage> {
        match self {
            Self::InvalidToolArguments(err) => err.usage,
            Self::HttpStatus { .. }
            | Self::RequestTooLarge { .. }
            | Self::Credential(_)
            | Self::Proxy(_)
            | Self::InvalidRequest { .. }
            | Self::Connect { .. }
            | Self::ConnectTimeout { .. }
            | Self::IdleTimeout { .. }
            | Self::StreamBroken { .. }
            | Self::BufferOverflow { .. }
            | Self::IncompleteStream { .. }
            | Self::StreamError { .. }
            | Self::ProtocolDecode { .. }
            | Self::MaxTokensTruncation
            | Self::DoomLoopAborted { .. }
            | Self::QueueFull { .. }
            | Self::EvictedFromQueue
            | Self::Cancelled
            | Self::ActorClosed => None,
        }
    }
}

fn contains_ci_body_or_code(body: &[u8], code: Option<&ApiErrorCode>, needle: &str) -> bool {
    let lower_needle = needle.to_ascii_lowercase();
    let in_code = match code {
        Some(c) => c.as_str().to_ascii_lowercase().contains(&lower_needle),
        None => false,
    };
    if in_code {
        return true;
    }
    String::from_utf8_lossy(body)
        .to_ascii_lowercase()
        .contains(&lower_needle)
}

fn classify_http_status_kind(
    status: HttpStatusCode,
    body: &[u8],
    error_code: Option<&ApiErrorCode>,
) -> CanonicalErrorKind {
    match status.into_inner() {
        400 | 422 => {
            if match error_code {
                Some(c) => c.is_size_overflow(),
                None => false,
            } || contains_ci_body_or_code(body, error_code, "context_length_exceeded")
                || contains_ci_body_or_code(body, error_code, "prompt is too long")
                || contains_ci_body_or_code(body, error_code, "maximum context length")
            {
                CanonicalErrorKind::ContextLength
            } else if contains_ci_body_or_code(body, error_code, "content_policy_violation")
                || contains_ci_body_or_code(body, error_code, "content_filter")
            {
                CanonicalErrorKind::ContentPolicy
            } else {
                CanonicalErrorKind::BadRequest
            }
        }
        401 => CanonicalErrorKind::AuthError,
        402 => CanonicalErrorKind::QuotaOrBalance,
        403 => {
            if contains_ci_body_or_code(body, error_code, "content_policy_violation") {
                CanonicalErrorKind::ContentPolicy
            } else {
                CanonicalErrorKind::PermissionDenied
            }
        }
        404 => CanonicalErrorKind::NotFound,
        408 | 500..=599 => CanonicalErrorKind::ServerError,
        409 => CanonicalErrorKind::ConflictOrState,
        413 => CanonicalErrorKind::ContextLength,
        429 => {
            if contains_ci_body_or_code(body, error_code, "insufficient_quota")
                || contains_ci_body_or_code(body, error_code, "spend_limit")
                || contains_ci_body_or_code(body, error_code, "spend limit")
                || contains_ci_body_or_code(body, error_code, "billing")
            {
                CanonicalErrorKind::QuotaOrBalance
            } else {
                CanonicalErrorKind::RateLimit
            }
        }
        _ => CanonicalErrorKind::Unknown,
    }
}

fn classify_stream_error_kind(error_type: &str, code: Option<&ApiErrorCode>) -> CanonicalErrorKind {
    match code {
        Some(ApiErrorCode::ContextOverflow(_)) => return CanonicalErrorKind::ContextLength,
        Some(ApiErrorCode::InvalidImage) => return CanonicalErrorKind::BadRequest,
        Some(ApiErrorCode::Other(raw)) => match raw.as_str() {
            "rate_limit_error" | "rate_limit_exceeded" | "slow_down" | "429" => {
                return CanonicalErrorKind::RateLimit;
            }
            "api_error"
            | "overloaded_error"
            | "server_overloaded"
            | "server_is_overloaded"
            | "server_error"
            | "internal_error"
            | "internal_server_error"
            | "timeout_error"
            | "vector_store_timeout"
            | "unavailable"
            | "500"
            | "502"
            | "503"
            | "504" => return CanonicalErrorKind::ServerError,
            "authentication_error" | "invalid_api_key" | "401" => {
                return CanonicalErrorKind::AuthError;
            }
            "permission_error" | "permission_denied" | "403" => {
                return CanonicalErrorKind::PermissionDenied;
            }
            "not_found_error" | "404" => return CanonicalErrorKind::NotFound,
            "billing_error"
            | "insufficient_quota"
            | "quota_exceeded"
            | "billing_hard_limit_reached"
            | "402" => return CanonicalErrorKind::QuotaOrBalance,
            "content_filter"
            | "content_policy_violation"
            | "policy_violation"
            | "bio_policy"
            | "misalignment_policy_violation" => {
                return CanonicalErrorKind::ContentPolicy;
            }
            "invalid_request_error" | "invalid_prompt" | "400" | "422" => {
                return CanonicalErrorKind::BadRequest;
            }
            _ => {}
        },
        None => {}
    }
    match error_type {
        "rate_limit_error" | "rate_limit_exceeded" => CanonicalErrorKind::RateLimit,
        "overloaded_error" | "api_error" | "server_error" | "timeout_error" => {
            CanonicalErrorKind::ServerError
        }
        "authentication_error" => CanonicalErrorKind::AuthError,
        "permission_error" => CanonicalErrorKind::PermissionDenied,
        "not_found_error" => CanonicalErrorKind::NotFound,
        "billing_error" => CanonicalErrorKind::QuotaOrBalance,
        "invalid_request_error" => CanonicalErrorKind::BadRequest,
        _ => CanonicalErrorKind::StreamError,
    }
}

pub(crate) fn protocol_error(provider: &'static str, detail: impl Into<String>) -> TransportError {
    TransportError::ProtocolDecode {
        detail: format!("{provider}: {}", detail.into()),
    }
}

pub(crate) fn incomplete_stream(
    provider: &'static str,
    frames_delivered: u64,
    detail: impl Into<String>,
) -> TransportError {
    TransportError::IncompleteStream {
        frames_delivered,
        detail: format!("{provider}: {}", detail.into()),
    }
}

pub(crate) fn parse_retry_after_header_map(headers: &HeaderMap) -> Option<u64> {
    if let Some(val) = headers.get(RETRY_AFTER) {
        match val.to_str() {
            Ok(text) => match text.trim().parse::<u64>() {
                Ok(secs) => return Some(secs),
                Err(err) => {
                    tracing::debug!(%err, raw = text, "ignoring non-integer retry-after header");
                }
            },
            Err(err) => {
                tracing::debug!(%err, "ignoring non-ASCII retry-after header");
            }
        }
    }
    match headers.get("retry-after-ms") {
        Some(val) => match val.to_str() {
            Ok(text) => match text.trim().parse::<u64>() {
                Ok(ms) => Some(ms.div_ceil(1000)),
                Err(err) => {
                    tracing::debug!(%err, raw = text, "ignoring non-integer retry-after-ms header");
                    None
                }
            },
            Err(err) => {
                tracing::debug!(%err, "ignoring non-ASCII retry-after-ms header");
                None
            }
        },
        None => None,
    }
}

pub(crate) fn parse_retry_after_struct(headers: Option<&RetryAfterHeaders>) -> Option<Duration> {
    let headers = headers?;
    if let Some(raw) = headers.retry_after_ms.as_deref() {
        match raw.trim().parse::<u64>() {
            Ok(ms) => return Some(Duration::from_millis(ms)),
            Err(err) => {
                tracing::debug!(%err, raw, "ignoring unparseable retry-after-ms in error payload");
            }
        }
    }
    match headers.retry_after.as_deref() {
        Some(raw) => match raw.trim().parse::<u64>() {
            Ok(secs) => Some(Duration::from_secs(secs)),
            Err(err) => {
                tracing::debug!(%err, raw, "ignoring non-integer retry-after in error payload");
                None
            }
        },
        None => None,
    }
}

pub(crate) fn collect_header_pairs(headers: &HeaderMap) -> Vec<(String, String)> {
    headers
        .iter()
        .map(|(k, v)| {
            let text = match v.to_str() {
                Ok(t) => t.to_owned(),
                Err(err) => {
                    tracing::trace!(header = %k, %err, "lossy-decoding non-ASCII response header");
                    String::from_utf8_lossy(v.as_bytes()).into_owned()
                }
            };
            (k.as_str().to_owned(), text)
        })
        .collect()
}

pub(crate) async fn decode_http_error(
    response: Response,
    sent_credential: SentCredentialState,
) -> Result<TransportError, TransportError> {
    let raw_status = response.status().as_u16();
    let status = match HttpStatusCode::try_new(raw_status) {
        Ok(code) => code,
        Err(err) => {
            return Err(TransportError::InvalidRequest {
                detail: format!("invalid HTTP status {raw_status}: {err}"),
            });
        }
    };
    let should_retry = parse_should_retry_header(response.headers());
    let retry_after_secs = parse_retry_after_header_map(response.headers());
    let headers = collect_header_pairs(response.headers());
    let model_metadata = extract_response_model_metadata(&headers).map(Box::new);
    let body = match read_response_body(response, MAX_ERROR_BODY_BYTES, true, None).await {
        Ok(body) => body,
        Err(error) => {
            // 即使错误正文中途断开，仍保留 HTTP 状态、重试提示与请求标识。
            tracing::debug!(status = raw_status, %error, "failed reading error body");
            Bytes::new()
        }
    };
    let error_code = parse_error_code(&body).map(Box::new);
    Ok(TransportError::HttpStatus {
        status,
        headers,
        body,
        sent_credential,
        should_retry,
        retry_after_secs,
        error_code,
        model_metadata,
    })
}

#[derive(Deserialize)]
#[serde(untagged)]
enum WireErrorCode {
    Text(String),
    Number(i64),
    Other(IgnoredAny),
}

impl WireErrorCode {
    fn into_non_empty(self) -> Option<String> {
        match self {
            Self::Text(s) if !s.is_empty() => Some(s),
            Self::Text(_) => None,
            Self::Number(n) => Some(n.to_string()),
            Self::Other(_) => None,
        }
    }
}

#[derive(Deserialize)]
#[serde(untagged)]
enum WireText {
    Text(String),
    Other(IgnoredAny),
}

impl WireText {
    fn into_string(self) -> Option<String> {
        match self {
            Self::Text(s) => Some(s),
            Self::Other(_) => None,
        }
    }
}

#[derive(Deserialize)]
struct WireErrorDetails {
    #[serde(default)]
    error_code: Option<String>,
}

#[derive(Deserialize)]
struct WireErrorMetadata {
    #[serde(default)]
    error_type: Option<String>,
    #[serde(default)]
    provider_name: Option<String>,
    #[serde(default)]
    detail: Option<String>,
}

#[derive(Deserialize)]
struct WireErrorBody {
    #[serde(default)]
    code: Option<WireErrorCode>,
    #[serde(default)]
    message: Option<WireText>,
    #[serde(default, rename = "type")]
    kind: Option<String>,
    #[serde(default)]
    details: Option<WireErrorDetails>,
    #[serde(default)]
    metadata: Option<WireErrorMetadata>,
    #[serde(default)]
    headers: Option<RetryAfterHeaders>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum WireErrorField {
    Object(Box<WireErrorBody>),
    Other(IgnoredAny),
}

#[derive(Deserialize)]
struct WireErrorEnvelope {
    #[serde(default)]
    error: Option<WireErrorField>,
    #[serde(default)]
    code: Option<WireErrorCode>,
    #[serde(default)]
    message: Option<WireText>,
    #[serde(default, rename = "type")]
    kind: Option<String>,
    #[serde(default)]
    metadata: Option<WireErrorMetadata>,
    #[serde(default)]
    headers: Option<RetryAfterHeaders>,
}

/// 从上游非 2xx JSON 错误体提取结构化错误码（`error.details.error_code` / `error.code` / `error.type` / 顶层 `code`）。
#[must_use]
pub fn parse_error_code(body: &[u8]) -> Option<ApiErrorCode> {
    let env = match serde_json::from_slice::<WireErrorEnvelope>(body) {
        Ok(env) => env,
        Err(err) => {
            tracing::trace!(%err, "HTTP error body is not a JSON error envelope");
            return None;
        }
    };
    let raw_code = match env.error {
        Some(WireErrorField::Object(inner)) => extract_raw_code(*inner),
        Some(WireErrorField::Other(_)) | None => extract_raw_code(WireErrorBody {
            code: env.code,
            message: env.message,
            kind: env.kind,
            details: None,
            metadata: env.metadata,
            headers: env.headers,
        }),
    };
    raw_code.map(|c| ApiErrorCode::parse(&c))
}

fn extract_raw_code(body: WireErrorBody) -> Option<String> {
    if let Some(detail_code) = body
        .details
        .and_then(|d| d.error_code)
        .filter(|s| !s.is_empty())
    {
        return Some(detail_code);
    }
    if let Some(primary) = body.code.and_then(WireErrorCode::into_non_empty) {
        return Some(primary);
    }
    if let Some(kind) = body.kind.filter(|s| !s.is_empty()) {
        return Some(kind);
    }
    body.metadata
        .and_then(|m| m.error_type)
        .filter(|s| !s.is_empty())
}

fn format_wire_error(mut body: WireErrorBody) -> (String, Option<ApiErrorCode>, Option<String>) {
    let detail_code = body
        .details
        .and_then(|d| d.error_code)
        .filter(|s| !s.is_empty());
    let primary_code = body.code.and_then(WireErrorCode::into_non_empty);
    let raw_kind = body.kind.take().filter(|s| !s.is_empty());
    let meta_type = body
        .metadata
        .as_mut()
        .and_then(|m| m.error_type.take())
        .filter(|s| !s.is_empty());
    let code_str = match detail_code {
        Some(c) => Some(c),
        None => match primary_code {
            Some(c) => Some(c),
            None => match raw_kind.as_ref() {
                Some(k) => Some(k.clone()),
                None => meta_type.clone(),
            },
        },
    };
    let error_type = match raw_kind {
        Some(k) => k,
        None => match meta_type {
            Some(t) => t,
            None => match code_str.as_ref() {
                Some(c) => c.clone(),
                None => "stream_error".to_owned(),
            },
        },
    };
    let parsed_code = code_str.map(|c| ApiErrorCode::parse(&c));
    let mut message = match body.message.and_then(WireText::into_string) {
        Some(msg) if !msg.is_empty() => msg,
        Some(_) | None => return (error_type, parsed_code, None),
    };
    if let Some(meta) = body.metadata {
        for (label, value) in [("provider", meta.provider_name), ("detail", meta.detail)] {
            match value {
                Some(v) if !v.is_empty() => {
                    message.push_str(" | ");
                    message.push_str(label);
                    message.push('=');
                    message.push_str(&v);
                }
                Some(_) | None => {}
            }
        }
    }
    (error_type, parsed_code, Some(message))
}

fn has_error_object_key(data: &[u8]) -> bool {
    const KEY: &[u8] = b"\"error\"";
    let mut rest = data;
    while let Some(pos) = rest.windows(KEY.len()).position(|w| w == KEY) {
        let after = match rest.get(pos + KEY.len()..) {
            Some(slice) => slice,
            None => return false,
        };
        match after.trim_ascii_start().strip_prefix(b":") {
            Some(colon) if colon.trim_ascii_start().first() == Some(&b'{') => return true,
            Some(_) | None => {}
        }
        rest = after;
    }
    false
}

pub(crate) fn probe_wire_error(data: &[u8]) -> Option<TransportError> {
    let env = match serde_json::from_slice::<WireErrorEnvelope>(data) {
        Ok(env) => env,
        Err(err) => {
            tracing::trace!(%err, "payload is not a JSON error envelope");
            return None;
        }
    };
    match env.error {
        Some(WireErrorField::Object(inner)) => {
            let retry_after = parse_retry_after_struct(inner.headers.as_ref());
            let (error_type, code, message) = format_wire_error(*inner);
            message.map(|msg| {
                let retryable = is_recoverable_stream_error(&error_type, code.as_ref());
                TransportError::StreamError {
                    error_type,
                    message: msg,
                    code,
                    retryable,
                    retry_after,
                }
            })
        }
        Some(WireErrorField::Other(_)) | None => {
            let retry_after = parse_retry_after_struct(env.headers.as_ref());
            let body = WireErrorBody {
                code: env.code,
                message: env.message,
                kind: env.kind,
                details: None,
                metadata: env.metadata,
                headers: env.headers,
            };
            let (error_type, code, message) = format_wire_error(body);
            message.map(|msg| {
                let retryable = is_recoverable_stream_error(&error_type, code.as_ref());
                TransportError::StreamError {
                    error_type,
                    message: msg,
                    code,
                    retryable,
                    retry_after,
                }
            })
        }
    }
}

/// 解码 OpenAI 系响应或 SSE 帧；先探测错误对象防止被兼容正文中的空 `choices` 遮蔽。
pub(crate) fn decode_openai_wire<T: DeserializeOwned>(data: &[u8]) -> Result<T, TransportError> {
    if has_error_object_key(data)
        && let Some(err) = probe_wire_error(data)
    {
        return Err(err);
    }
    match serde_json::from_slice::<T>(data) {
        Ok(value) => Ok(value),
        Err(err) => match probe_wire_error(data) {
            Some(remote) => Err(remote),
            None => Err(TransportError::from(err)),
        },
    }
}
