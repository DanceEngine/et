//! `TransportError -> ModelError` 15 类确定性语义分类器、单调 `RetryAfter` 锚定与确定性 LCG 抖动退避。

use crate::config::{MAX_RETRY_AFTER_WAIT_MS, MAX_RETRY_BACKOFF_MS};
use aelita_events::{ModelError, ModelErrorKind, RetryReason};
use aelita_sampler::{
    ApiErrorCode, RetryReason as SamplerRetryReason, SentCredentialState, TransportError,
};
use aelita_types::id::{DurationMs, HttpStatusCode, MediaUrl, ToolName};
use bytes::Bytes;
use std::{
    sync::Arc,
    time::{Duration, Instant},
};

const MAX_ERROR_BODY_PREVIEW_BYTES: usize = 4_096;

const BILLING_CODE_PATTERNS: &[&str] = &[
    "insufficient_quota",
    "quota_exceeded",
    "billing_hard_limit",
    "billing_not_active",
    "billing_limit",
    "billing_error",
    "credit_balance",
    "insufficient_balance",
    "zero_balance",
    "gousagelimiterror",
    "spending_limit",
    "payment_required",
];
const BILLING_BODY_PATTERNS: &[&str] = &[
    "insufficient_quota",
    "quota_exceeded",
    "billing_hard_limit",
    "billing hard limit",
    "billing_not_active",
    "billing is not active",
    "billing limit",
    "credit balance is too low",
    "insufficient balance",
    "insufficient_balance",
    "zero balance",
    "gousagelimiterror",
    "out of credits",
    "spending limit",
    "spending_limit",
    "exceeded your current quota",
    "check your plan and billing",
];
const IMAGE_REJECT_PATTERNS: &[&str] = &[
    "invalid_image",
    "could not process image",
    "image_parse_error",
    "unsupported image",
    "invalid image",
    "invalid base64",
    "invalid_base64",
    "decode image",
    "download image",
    "process image",
    "image does not match",
    "image exceeds",
    "image is too large",
    "corrupt image",
    "broken image",
];
const IMAGE_URL_FAILURE_KEYWORDS: &[&str] = &[
    "invalid",
    "base64",
    "decode",
    "download",
    "fetch",
    "unsupported",
    "corrupt",
    "format",
    "too large",
    "exceeds",
    "cannot",
    "unable",
    "failed",
    "malformed",
];
const ROUTE_NOT_FOUND_404_PATTERNS: &[&str] = &[
    "invalid url",
    "cannot post",
    "cannot get",
    "page not found",
    "route not found",
    "endpoint not found",
    "unknown endpoint",
    "unknown path",
    "no route",
    "<html>",
    "<!doctype html",
];
const CONTEXT_OVERFLOW_PATTERNS: &[&str] = &[
    "context_length_exceeded",
    "maximum context length",
    "prompt is too long",
    "input is too long",
    "exceeds the context window",
    "context window",
    "too many tokens",
    "reduce the length of the messages",
    "string_above_max_length",
    "request_too_large",
    "payload_too_large",
    "max_prompt_tokens",
];
const CONTENT_POLICY_CODE_PATTERNS: &[&str] = &["content_policy", "safety", "moderation"];
const CONTENT_POLICY_BODY_PATTERNS: &[&str] = &[
    "content_policy_violation",
    "content policy",
    "usage policy",
    "safety filter",
    "safety policy",
];
const MALFORMED_TOOL_PATTERNS: &[&str] = &[
    "tool_use json",
    "tool arguments",
    "function_call",
    "invalid function call",
    "malformed tool",
    "invalid anthropic tool_use",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecoveryHint {
    None,
    DoomLoop,
    MaxTokensToolCut,
    MalformedToolArguments,
    ByteSizeOverflow,
}

#[derive(Debug)]
pub struct ClassifiedModelError {
    pub error: ModelError,
    pub hint: RecoveryHint,
    pub retryable: bool,
    pub retry_after_deadline: Option<Instant>,
    pub should_retry: Option<bool>,
}

#[inline]
pub(crate) fn contains_ascii_ci(haystack: &str, needle: &str) -> bool {
    let (h, n) = (haystack.as_bytes(), needle.as_bytes());
    n.is_empty() || h.windows(n.len()).any(|w| w.eq_ignore_ascii_case(n))
}

#[inline]
fn any_ascii_ci(haystack: &str, needles: &[&str]) -> bool {
    needles.iter().any(|&n| contains_ascii_ci(haystack, n))
}

#[inline]
fn overflow_hint(code: Option<&ApiErrorCode>) -> RecoveryHint {
    if code.is_some_and(ApiErrorCode::is_byte_size_overflow) {
        RecoveryHint::ByteSizeOverflow
    } else {
        RecoveryHint::None
    }
}

fn classified(
    kind: ModelErrorKind,
    provider_code: Option<&str>,
    message: String,
    hint: RecoveryHint,
    retryable: bool,
) -> ClassifiedModelError {
    ClassifiedModelError {
        error: ModelError {
            kind,
            http_status: None,
            provider_code: provider_code.map(str::to_owned),
            retry_after_ms: None,
            message,
        },
        hint,
        retryable,
        retry_after_deadline: None,
        should_retry: None,
    }
}

#[must_use]
pub fn classify_empty_response() -> ClassifiedModelError {
    classified(
        ModelErrorKind::StreamIncomplete,
        None,
        "model returned an empty response with no text, thinking, refusal, or tool blocks"
            .to_owned(),
        RecoveryHint::None,
        true,
    )
}

#[must_use]
pub fn classify_malformed_tool_arguments(
    tool_name: &ToolName,
    detail: &str,
) -> ClassifiedModelError {
    classified(
        ModelErrorKind::ProtocolDecode,
        None,
        format!("malformed JSON arguments for tool `{tool_name}`: {detail}"),
        RecoveryHint::MalformedToolArguments,
        false,
    )
}

#[must_use]
pub fn classify_transport_error(err: &TransportError, now: Instant) -> ClassifiedModelError {
    classify_transport_error_for_mode(err, false, now)
}

#[must_use]
pub(crate) fn classify_transport_error_for_mode(
    err: &TransportError,
    is_unary: bool,
    now: Instant,
) -> ClassifiedModelError {
    match err {
        TransportError::HttpStatus {
            status,
            headers,
            body,
            sent_credential,
            should_retry,
            retry_after_secs,
            error_code,
            ..
        } => classify_http_status(
            *status,
            headers,
            body,
            sent_credential,
            *should_retry,
            *retry_after_secs,
            error_code.as_deref(),
            now,
        ),
        TransportError::RequestTooLarge {
            actual_bytes,
            max_bytes,
        } => classified(
            ModelErrorKind::ContextOverflow,
            Some("request_too_large"),
            format!("request body {actual_bytes} bytes exceeds limit {max_bytes} bytes"),
            RecoveryHint::ByteSizeOverflow,
            false,
        ),
        TransportError::Credential(cred) => classified(
            ModelErrorKind::Authentication,
            None,
            cred.to_string(),
            RecoveryHint::None,
            false,
        ),
        TransportError::InvalidRequest { detail } => classified(
            ModelErrorKind::BadRequest,
            None,
            detail.clone(),
            RecoveryHint::None,
            false,
        ),
        TransportError::Connect { detail } => classified(
            ModelErrorKind::Network,
            None,
            format!("connect failed: {detail}"),
            RecoveryHint::None,
            true,
        ),
        TransportError::ConnectTimeout { timeout_ms } => classified(
            ModelErrorKind::Network,
            None,
            format!("connect timed out after {}ms", timeout_ms.into_inner()),
            RecoveryHint::None,
            true,
        ),
        TransportError::IdleTimeout {
            timeout_ms,
            frames_delivered,
        } => classified(
            ModelErrorKind::Timeout,
            None,
            if is_unary {
                format!(
                    "unary response timed out after {}ms",
                    timeout_ms.into_inner()
                )
            } else {
                format!(
                    "stream idle timed out after {}ms (frames_delivered={frames_delivered})",
                    timeout_ms.into_inner()
                )
            },
            RecoveryHint::None,
            true,
        ),
        TransportError::StreamBroken {
            frames_delivered,
            detail,
        } => classified(
            ModelErrorKind::StreamIncomplete,
            None,
            if is_unary {
                format!("unary response read failed: {detail}")
            } else {
                format!("stream broken after {frames_delivered} frames: {detail}")
            },
            RecoveryHint::None,
            true,
        ),
        TransportError::IncompleteStream {
            frames_delivered,
            detail,
        } => classified(
            ModelErrorKind::StreamIncomplete,
            None,
            if is_unary {
                format!("incomplete unary response: {detail}")
            } else {
                format!("incomplete protocol stream after {frames_delivered} frames: {detail}")
            },
            RecoveryHint::None,
            true,
        ),
        TransportError::DoomLoopAborted {
            triggers,
            aborted_at_frame,
        } => classified(
            ModelErrorKind::StreamIncomplete,
            Some("doom_loop_aborted"),
            format!(
                "doom loop detected ({} triggers) and aborted at frame {aborted_at_frame}",
                triggers.len()
            ),
            RecoveryHint::DoomLoop,
            true,
        ),
        TransportError::MaxTokensTruncation => classified(
            ModelErrorKind::StreamIncomplete,
            Some("max_tokens_truncation"),
            "response truncated by max_tokens during tool call generation".to_owned(),
            RecoveryHint::MaxTokensToolCut,
            true,
        ),
        TransportError::StreamError {
            error_type,
            message,
            code,
            retryable,
        } => classify_stream_error(error_type, message, code.as_ref(), *retryable),
        TransportError::ProtocolDecode { detail } => classified(
            ModelErrorKind::ProtocolDecode,
            None,
            detail.clone(),
            if any_ascii_ci(detail, MALFORMED_TOOL_PATTERNS) {
                RecoveryHint::MalformedToolArguments
            } else {
                RecoveryHint::None
            },
            false,
        ),
        TransportError::BufferOverflow { limit } => classified(
            ModelErrorKind::ProtocolDecode,
            Some("buffer_overflow"),
            format!("stream buffer exceeded {limit} byte limit"),
            RecoveryHint::None,
            false,
        ),
        TransportError::QueueFull { .. }
        | TransportError::EvictedFromQueue
        | TransportError::ActorClosed
        | TransportError::Cancelled => classified(
            ModelErrorKind::Network,
            None,
            err.to_string(),
            RecoveryHint::None,
            false,
        ),
    }
}

#[allow(clippy::too_many_arguments)]
fn classify_http_status(
    status: HttpStatusCode,
    headers: &[(String, String)],
    body: &Bytes,
    sent_credential: &SentCredentialState,
    should_retry: Option<bool>,
    retry_after_secs: Option<u64>,
    error_code: Option<&ApiErrorCode>,
    now: Instant,
) -> ClassifiedModelError {
    let code = status.into_inner();
    let provider_code = error_code.map(|c| c.as_str().to_owned());
    let body_preview = preview_body(body);
    let raw_retry_after_ms = extract_retry_after_ms(retry_after_secs, headers);
    let clamped_ms = raw_retry_after_ms.map(|ms| ms.min(MAX_RETRY_AFTER_WAIT_MS));
    let retry_allowed = should_retry != Some(false);
    let mut message = if body_preview.is_empty() {
        format!("HTTP {code}")
    } else {
        format!("HTTP {code}: {body_preview}")
    };

    let (kind, hint, retryable, keep_ra) = if matches!(error_code, Some(ApiErrorCode::InvalidImage))
        || (matches!(code, 400 | 422 | 500)
            && is_image_rejection(provider_code.as_deref(), &body_preview))
    {
        (
            ModelErrorKind::ImageRejected,
            RecoveryHint::None,
            false,
            false,
        )
    } else if code == 401 {
        let cred = match sent_credential {
            SentCredentialState::Missing => "credential=missing".to_owned(),
            SentCredentialState::Present(s) => format!("credential=...{}", s.as_str()),
            SentCredentialState::PresentRedacted => "credential=redacted".to_owned(),
        };
        message = if body_preview.is_empty() {
            format!("HTTP 401 authentication failed ({cred})")
        } else {
            format!("HTTP 401 authentication failed ({cred}): {body_preview}")
        };
        (
            ModelErrorKind::Authentication,
            RecoveryHint::None,
            false,
            false,
        )
    } else if code == 403 {
        (
            ModelErrorKind::PermissionDenied,
            RecoveryHint::None,
            false,
            false,
        )
    } else if code == 402 || is_billing_or_quota(provider_code.as_deref(), &body_preview) {
        (
            ModelErrorKind::BillingOrQuota,
            RecoveryHint::None,
            false,
            false,
        )
    } else if code == 404 {
        (
            if is_route_not_found_404(provider_code.as_deref(), &body_preview) {
                ModelErrorKind::BadRequest
            } else {
                ModelErrorKind::ModelNotFound
            },
            RecoveryHint::None,
            false,
            false,
        )
    } else if code == 413 {
        (
            ModelErrorKind::ContextOverflow,
            RecoveryHint::ByteSizeOverflow,
            false,
            false,
        )
    } else if code == 429 {
        if raw_retry_after_ms.is_none() && error_code.is_some_and(ApiErrorCode::is_size_overflow) {
            (
                ModelErrorKind::ContextOverflow,
                overflow_hint(error_code),
                false,
                false,
            )
        } else {
            (
                ModelErrorKind::RateLimited,
                RecoveryHint::None,
                retry_allowed,
                true,
            )
        }
    } else if error_code.is_some_and(ApiErrorCode::is_size_overflow)
        || (matches!(code, 400 | 422) && any_ascii_ci(&body_preview, CONTEXT_OVERFLOW_PATTERNS))
    {
        (
            ModelErrorKind::ContextOverflow,
            overflow_hint(error_code),
            false,
            false,
        )
    } else if code == 400 && is_content_policy(provider_code.as_deref(), &body_preview) {
        (
            ModelErrorKind::ContentPolicy,
            RecoveryHint::None,
            false,
            false,
        )
    } else if matches!(code, 529 | 503)
        || provider_code
            .as_deref()
            .is_some_and(|c| c.eq_ignore_ascii_case("overloaded_error"))
    {
        (
            ModelErrorKind::Overloaded,
            RecoveryHint::None,
            retry_allowed,
            true,
        )
    } else if matches!(code, 525 | 526) {
        (
            ModelErrorKind::ServerError,
            RecoveryHint::None,
            false,
            false,
        )
    } else if (500..600).contains(&code) {
        (
            ModelErrorKind::ServerError,
            RecoveryHint::None,
            retry_allowed,
            true,
        )
    } else {
        (ModelErrorKind::BadRequest, RecoveryHint::None, false, false)
    };

    let eff_ra = keep_ra.then_some(clamped_ms).flatten();
    ClassifiedModelError {
        error: ModelError {
            kind,
            http_status: Some(status),
            provider_code,
            retry_after_ms: eff_ra.map(DurationMs::new),
            message,
        },
        hint,
        retryable,
        retry_after_deadline: eff_ra.map(|ms| now + Duration::from_millis(ms)),
        should_retry,
    }
}

fn classify_stream_error(
    error_type: &str,
    message: &str,
    code: Option<&ApiErrorCode>,
    transport_retryable: bool,
) -> ClassifiedModelError {
    let provider_code = code
        .map(|c| c.as_str().to_owned())
        .or_else(|| (!error_type.is_empty()).then(|| error_type.to_owned()));
    let code_str = provider_code.as_deref();
    const AUTH_CODES: &[&str] = &[
        "authentication_error",
        "invalid_api_key",
        "unauthorized",
        "unauthenticated",
        "auth_error",
    ];
    const PERM_CODES: &[&str] = &[
        "permission_error",
        "permission_denied",
        "forbidden",
        "access_denied",
    ];
    const NOT_FOUND_CODES: &[&str] = &["not_found_error", "model_not_found", "resource_not_found"];
    let matches_any = |pats: &[&str]| {
        any_ascii_ci(error_type, pats) || code_str.is_some_and(|c| any_ascii_ci(c, pats))
    };
    let (kind, hint, retryable) = if matches!(code, Some(ApiErrorCode::InvalidImage))
        || is_image_rejection(code_str, message)
    {
        (ModelErrorKind::ImageRejected, RecoveryHint::None, false)
    } else if matches_any(AUTH_CODES)
        || contains_ascii_ci(message, "invalid api key")
        || contains_ascii_ci(message, "authentication failed")
    {
        (ModelErrorKind::Authentication, RecoveryHint::None, false)
    } else if matches_any(PERM_CODES) {
        (ModelErrorKind::PermissionDenied, RecoveryHint::None, false)
    } else if is_billing_or_quota(code_str, message)
        || is_billing_or_quota(Some(error_type), message)
    {
        (ModelErrorKind::BillingOrQuota, RecoveryHint::None, false)
    } else if matches_any(NOT_FOUND_CODES) && !is_route_not_found_404(code_str, message) {
        (ModelErrorKind::ModelNotFound, RecoveryHint::None, false)
    } else if code.is_some_and(ApiErrorCode::is_byte_size_overflow)
        || matches!(error_type, "413")
        || error_type.eq_ignore_ascii_case("request_too_large")
        || error_type.eq_ignore_ascii_case("payload_too_large")
    {
        (
            ModelErrorKind::ContextOverflow,
            RecoveryHint::ByteSizeOverflow,
            false,
        )
    } else if code.is_some_and(ApiErrorCode::is_size_overflow)
        || (!error_type.eq_ignore_ascii_case("rate_limit_error")
            && any_ascii_ci(message, CONTEXT_OVERFLOW_PATTERNS))
    {
        (ModelErrorKind::ContextOverflow, overflow_hint(code), false)
    } else if error_type.eq_ignore_ascii_case("overloaded_error")
        || code_str.is_some_and(|c| c.eq_ignore_ascii_case("overloaded_error"))
    {
        (ModelErrorKind::Overloaded, RecoveryHint::None, true)
    } else if error_type.eq_ignore_ascii_case("rate_limit_error")
        || code_str.is_some_and(|c| {
            c.eq_ignore_ascii_case("rate_limit_exceeded") || c.eq_ignore_ascii_case("slow_down")
        })
    {
        (ModelErrorKind::RateLimited, RecoveryHint::None, true)
    } else if error_type.eq_ignore_ascii_case("timeout_error") {
        (ModelErrorKind::Timeout, RecoveryHint::None, true)
    } else if error_type.eq_ignore_ascii_case("server_error")
        || error_type.eq_ignore_ascii_case("api_error")
        || transport_retryable
    {
        (ModelErrorKind::ServerError, RecoveryHint::None, true)
    } else if is_content_policy(code_str, message) {
        (ModelErrorKind::ContentPolicy, RecoveryHint::None, false)
    } else {
        (ModelErrorKind::BadRequest, RecoveryHint::None, false)
    };
    let msg = if message.is_empty() {
        format!("stream error ({error_type})")
    } else {
        format!("stream error ({error_type}): {message}")
    };
    ClassifiedModelError {
        error: ModelError {
            kind,
            http_status: None,
            provider_code,
            retry_after_ms: None,
            message: msg,
        },
        hint,
        retryable,
        retry_after_deadline: None,
        should_retry: None,
    }
}

fn preview_body(body: &Bytes) -> String {
    let slice = body
        .get(..MAX_ERROR_BODY_PREVIEW_BYTES)
        .unwrap_or(body.as_ref());
    String::from_utf8_lossy(slice).trim().to_owned()
}

fn extract_retry_after_ms(
    retry_after_secs: Option<u64>,
    headers: &[(String, String)],
) -> Option<u64> {
    if let Some(secs) = retry_after_secs {
        return Some(secs.saturating_mul(1_000));
    }
    for (name, value) in headers {
        if name.eq_ignore_ascii_case("retry-after-ms") {
            match value.trim().parse::<u64>() {
                Ok(ms) => return Some(ms),
                Err(err) => tracing::debug!(%err, header = %value, "invalid retry-after-ms header"),
            }
        }
    }
    None
}

fn is_billing_or_quota(code: Option<&str>, body: &str) -> bool {
    code.is_some_and(|c| {
        c.eq_ignore_ascii_case("billing") || any_ascii_ci(c, BILLING_CODE_PATTERNS)
    }) || any_ascii_ci(body, BILLING_BODY_PATTERNS)
}

fn is_content_policy(code: Option<&str>, body: &str) -> bool {
    code.is_some_and(|c| any_ascii_ci(c, CONTENT_POLICY_CODE_PATTERNS))
        || any_ascii_ci(body, CONTENT_POLICY_BODY_PATTERNS)
}

fn is_image_rejection(code: Option<&str>, body: &str) -> bool {
    code.is_some_and(|c| any_ascii_ci(c, IMAGE_REJECT_PATTERNS))
        || any_ascii_ci(body, IMAGE_REJECT_PATTERNS)
        || (contains_ascii_ci(body, "image_url") && any_ascii_ci(body, IMAGE_URL_FAILURE_KEYWORDS))
        || (contains_ascii_ci(body, "\"param\"")
            && (contains_ascii_ci(body, "\"image_url\"") || contains_ascii_ci(body, "\"image\"")))
}

fn is_route_not_found_404(code: Option<&str>, body: &str) -> bool {
    !code.is_some_and(|c| c.eq_ignore_ascii_case("model_not_found"))
        && !contains_ascii_ci(body, "model")
        && any_ascii_ci(body, ROUTE_NOT_FOUND_404_PATTERNS)
}

#[must_use]
pub fn extract_rejected_image_urls(message: &str) -> Vec<MediaUrl> {
    let (mut urls, mut rest) = (Vec::new(), message);
    while let Some(pos) = rest.find("http") {
        let Some(s) = rest.get(pos..) else { break };
        let min_len = if s.starts_with("https://") {
            8
        } else if s.starts_with("http://") {
            7
        } else {
            let Some(next) = s.get(4..) else { break };
            rest = next;
            continue;
        };
        let end = s
            .find(|c: char| {
                c.is_whitespace()
                    || matches!(
                        c,
                        '"' | '\'' | '\\' | '<' | '>' | '[' | ']' | '{' | '}' | '(' | ')'
                    )
            })
            .unwrap_or(s.len());
        if let Some(trimmed) = s
            .get(..end)
            .map(|r| r.trim_end_matches([',', ';', '.', ':']))
            && trimmed.len() > min_len
            && let Ok(url) = MediaUrl::try_new(Arc::<str>::from(trimmed))
            && !urls.contains(&url)
        {
            urls.push(url);
        }
        let Some(next) = s.get(end.max(min_len)..) else {
            break;
        };
        rest = next;
    }
    urls
}

#[must_use]
pub const fn map_sampler_retry_reason(reason: SamplerRetryReason) -> RetryReason {
    match reason {
        SamplerRetryReason::RateLimited { retry_after_secs } => {
            RetryReason::RateLimited { retry_after_secs }
        }
        SamplerRetryReason::ServerError { status } => RetryReason::ServerError { status },
        SamplerRetryReason::Connect => RetryReason::Connect,
        SamplerRetryReason::ConnectTimeout => RetryReason::ConnectTimeout,
        SamplerRetryReason::IdleTimeout => RetryReason::IdleTimeout,
        SamplerRetryReason::PreBodyStreamError => RetryReason::PreBodyStreamError,
        SamplerRetryReason::Http1RebuildRequired => RetryReason::Http1RebuildRequired,
    }
}

#[must_use]
pub fn model_error_to_retry_reason(err: &ModelError) -> RetryReason {
    match err.kind {
        ModelErrorKind::RateLimited => RetryReason::RateLimited {
            retry_after_secs: err.retry_after_ms.map(|ms| ms.into_inner().div_ceil(1_000)),
        },
        ModelErrorKind::Overloaded => RetryReason::Overloaded,
        ModelErrorKind::ServerError => {
            err.http_status
                .map_or(RetryReason::Other, |status| RetryReason::ServerError {
                    status,
                })
        }
        ModelErrorKind::Network => RetryReason::Connect,
        ModelErrorKind::Timeout => RetryReason::IdleTimeout,
        ModelErrorKind::StreamIncomplete => RetryReason::StreamIncomplete,
        ModelErrorKind::ContextOverflow => RetryReason::ContextOverflow,
        ModelErrorKind::ImageRejected => RetryReason::ImageRejected,
        _ => RetryReason::Other,
    }
}

#[must_use]
pub fn compute_backoff_ms(base_ms: u64, attempt: u32, seed: u64) -> u64 {
    let exp = base_ms
        .saturating_mul(1_u64 << attempt.min(16))
        .min(MAX_RETRY_BACKOFF_MS);
    let mixed = seed
        .wrapping_add(u64::from(attempt))
        .wrapping_mul(6_364_136_223_846_793_005_u64)
        .wrapping_add(1_442_695_040_888_963_407_u64);
    exp.saturating_add(exp.saturating_mul((mixed >> 32) % 251) / 1_000)
}
