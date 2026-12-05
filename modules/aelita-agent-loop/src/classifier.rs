//! `TransportError -> ModelError` 15 类确定性语义分类器、单调 `RetryAfter` 锚定与确定性 LCG 抖动退避。

use std::sync::Arc;
use std::time::{Duration, Instant};

use aelita_events::{ModelError, ModelErrorKind, RetryReason};
use aelita_sampler::{ApiErrorCode, SentCredentialState, TransportError};
use aelita_types::id::{DurationMs, HttpStatusCode, MediaUrl, ToolName};

use crate::config::{MAX_RETRY_AFTER_WAIT_MS, MAX_RETRY_BACKOFF_MS};

/// 错误响应正文提取用于关键词匹配与诊断消息的最大字节数。
const MAX_ERROR_BODY_PREVIEW_BYTES: usize = 4_096;

/// 内部恢复动作细分提示（不膨胀公开 `ModelErrorKind` 15 变体）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecoveryHint {
    None,
    /// 服务端高置信 Doom-Loop 中止（走独立 `doom_loop_max_retries` 预算）。
    DoomLoop,
    /// `max_tokens` 截断导致末尾工具调用残缺（走 `max_tokens_continuations` 预算）。
    MaxTokensToolCut,
    /// 模型输出了非法工具参数 JSON（走 `malformed_tool_retries` 预算反馈自纠）。
    MalformedToolArguments,
    /// 字节级载荷超限（413 / `payload_too_large` / `RequestTooLarge`，优先剥离内联图）。
    ByteSizeOverflow,
}

/// 语义分类结果：统一 [`ModelError`] + 内部恢复提示 + 单调 `RetryAfter` 截止时间。
#[derive(Debug)]
pub struct ClassifiedModelError {
    pub error: ModelError,
    pub hint: RecoveryHint,
    /// 是否允许进入语义重试 / 非流式回退路径（排除 400/401/402/403/404、Cloudflare 525/526、明确 `x-should-retry: false` 等）。
    pub retryable: bool,
    /// 错误到达瞬间锚定的单调 `Retry-After` 截止时刻（已按 `MAX_RETRY_AFTER_WAIT_MS` 封顶）。
    pub retry_after_deadline: Option<Instant>,
    /// 服务端明确通过 `x-should-retry` 声明的重试意见（如有）。
    pub should_retry: Option<bool>,
}

/// 将彻底空响应（无正文、无思考、无工具、无拒答、无托管块）归类为可重试 `StreamIncomplete`。
#[must_use]
pub fn classify_empty_response() -> ClassifiedModelError {
    ClassifiedModelError {
        error: ModelError {
            kind: ModelErrorKind::StreamIncomplete,
            http_status: None,
            provider_code: None,
            retry_after_ms: None,
            message: "model returned an empty response with no text, thinking, refusal, or tool blocks"
                .to_owned(),
        },
        hint: RecoveryHint::None,
        retryable: true,
        retry_after_deadline: None,
        should_retry: None,
    }
}

/// 将解码器检出的畸形工具参数归类为可自纠 `ProtocolDecode`（保留强类型 `ToolName`）。
#[must_use]
pub fn classify_malformed_tool_arguments(
    tool_name: &ToolName,
    detail: &str,
) -> ClassifiedModelError {
    ClassifiedModelError {
        error: ModelError {
            kind: ModelErrorKind::ProtocolDecode,
            http_status: None,
            provider_code: None,
            retry_after_ms: None,
            message: format!("malformed JSON arguments for tool `{tool_name}`: {detail}"),
        },
        hint: RecoveryHint::MalformedToolArguments,
        retryable: false,
        retry_after_deadline: None,
        should_retry: None,
    }
}

/// 将逃逸到语义层的 [`TransportError`] 确定性映射为 15 类 [`ModelError`]。
#[must_use]
pub fn classify_transport_error(err: &TransportError, now: Instant) -> ClassifiedModelError {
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
            HttpErrorInput {
                status: *status,
                headers,
                body,
                sent_credential,
                should_retry: *should_retry,
                retry_after_secs: *retry_after_secs,
                error_code: error_code.as_deref(),
            },
            now,
        ),
        TransportError::RequestTooLarge {
            actual_bytes,
            max_bytes,
        } => ClassifiedModelError {
            error: ModelError {
                kind: ModelErrorKind::ContextOverflow,
                http_status: None,
                provider_code: Some("request_too_large".to_owned()),
                retry_after_ms: None,
                message: format!(
                    "request body {actual_bytes} bytes exceeds limit {max_bytes} bytes"
                ),
            },
            hint: RecoveryHint::ByteSizeOverflow,
            retryable: false,
            retry_after_deadline: None,
            should_retry: None,
        },
        TransportError::Credential(cred) => ClassifiedModelError {
            error: ModelError {
                kind: ModelErrorKind::Authentication,
                http_status: None,
                provider_code: None,
                retry_after_ms: None,
                message: cred.to_string(),
            },
            hint: RecoveryHint::None,
            retryable: false,
            retry_after_deadline: None,
            should_retry: None,
        },
        TransportError::InvalidRequest { detail } => ClassifiedModelError {
            error: ModelError {
                kind: ModelErrorKind::BadRequest,
                http_status: None,
                provider_code: None,
                retry_after_ms: None,
                message: detail.clone(),
            },
            hint: RecoveryHint::None,
            retryable: false,
            retry_after_deadline: None,
            should_retry: None,
        },
        TransportError::Connect { detail } => ClassifiedModelError {
            error: ModelError {
                kind: ModelErrorKind::Network,
                http_status: None,
                provider_code: None,
                retry_after_ms: None,
                message: format!("connect failed: {detail}"),
            },
            hint: RecoveryHint::None,
            retryable: true,
            retry_after_deadline: None,
            should_retry: None,
        },
        TransportError::ConnectTimeout { timeout_ms } => ClassifiedModelError {
            error: ModelError {
                kind: ModelErrorKind::Network,
                http_status: None,
                provider_code: None,
                retry_after_ms: None,
                message: format!("connect timed out after {}ms", timeout_ms.into_inner()),
            },
            hint: RecoveryHint::None,
            retryable: true,
            retry_after_deadline: None,
            should_retry: None,
        },
        TransportError::IdleTimeout {
            timeout_ms,
            frames_delivered,
        } => ClassifiedModelError {
            error: ModelError {
                kind: ModelErrorKind::Timeout,
                http_status: None,
                provider_code: None,
                retry_after_ms: None,
                message: format!(
                    "stream idle timed out after {}ms (frames_delivered={frames_delivered})",
                    timeout_ms.into_inner()
                ),
            },
            hint: RecoveryHint::None,
            retryable: true,
            retry_after_deadline: None,
            should_retry: None,
        },
        TransportError::StreamBroken {
            frames_delivered,
            detail,
        } => ClassifiedModelError {
            error: ModelError {
                kind: ModelErrorKind::StreamIncomplete,
                http_status: None,
                provider_code: None,
                retry_after_ms: None,
                message: format!("stream broken after {frames_delivered} frames: {detail}"),
            },
            hint: RecoveryHint::None,
            retryable: true,
            retry_after_deadline: None,
            should_retry: None,
        },
        TransportError::IncompleteStream {
            frames_delivered,
            detail,
        } => ClassifiedModelError {
            error: ModelError {
                kind: ModelErrorKind::StreamIncomplete,
                http_status: None,
                provider_code: None,
                retry_after_ms: None,
                message: format!(
                    "incomplete protocol stream after {frames_delivered} frames: {detail}"
                ),
            },
            hint: RecoveryHint::None,
            retryable: true,
            retry_after_deadline: None,
            should_retry: None,
        },
        TransportError::DoomLoopAborted {
            triggers,
            aborted_at_frame,
        } => ClassifiedModelError {
            error: ModelError {
                kind: ModelErrorKind::StreamIncomplete,
                http_status: None,
                provider_code: Some("doom_loop_aborted".to_owned()),
                retry_after_ms: None,
                message: format!(
                    "doom loop detected ({} triggers) and aborted at frame {aborted_at_frame}",
                    triggers.len()
                ),
            },
            hint: RecoveryHint::DoomLoop,
            retryable: true,
            retry_after_deadline: None,
            should_retry: None,
        },
        TransportError::MaxTokensTruncation => ClassifiedModelError {
            error: ModelError {
                kind: ModelErrorKind::StreamIncomplete,
                http_status: None,
                provider_code: Some("max_tokens_truncation".to_owned()),
                retry_after_ms: None,
                message: "response truncated by max_tokens during tool call generation".to_owned(),
            },
            hint: RecoveryHint::MaxTokensToolCut,
            retryable: true,
            retry_after_deadline: None,
            should_retry: None,
        },
        TransportError::StreamError {
            error_type,
            message,
            code,
            retryable,
        } => classify_stream_error(error_type, message, code.as_ref(), *retryable),
        TransportError::ProtocolDecode { detail } => {
            let hint = if is_malformed_tool_decode(detail) {
                RecoveryHint::MalformedToolArguments
            } else {
                RecoveryHint::None
            };
            ClassifiedModelError {
                error: ModelError {
                    kind: ModelErrorKind::ProtocolDecode,
                    http_status: None,
                    provider_code: None,
                    retry_after_ms: None,
                    message: detail.clone(),
                },
                hint,
                retryable: false,
                retry_after_deadline: None,
                should_retry: None,
            }
        }
        TransportError::BufferOverflow { limit } => ClassifiedModelError {
            error: ModelError {
                kind: ModelErrorKind::ProtocolDecode,
                http_status: None,
                provider_code: Some("buffer_overflow".to_owned()),
                retry_after_ms: None,
                message: format!("stream buffer exceeded {limit} byte limit"),
            },
            hint: RecoveryHint::None,
            retryable: false,
            retry_after_deadline: None,
            should_retry: None,
        },
        TransportError::QueueFull { .. }
        | TransportError::EvictedFromQueue
        | TransportError::ActorClosed
        | TransportError::Cancelled => ClassifiedModelError {
            error: ModelError {
                kind: ModelErrorKind::Network,
                http_status: None,
                provider_code: None,
                retry_after_ms: None,
                message: err.to_string(),
            },
            hint: RecoveryHint::None,
            retryable: false,
            retry_after_deadline: None,
            should_retry: None,
        },
    }
}

struct HttpErrorInput<'a> {
    status: HttpStatusCode,
    headers: &'a [(String, String)],
    body: &'a bytes::Bytes,
    sent_credential: &'a SentCredentialState,
    should_retry: Option<bool>,
    retry_after_secs: Option<u64>,
    error_code: Option<&'a ApiErrorCode>,
}

fn classify_http_status(input: HttpErrorInput<'_>, now: Instant) -> ClassifiedModelError {
    let HttpErrorInput {
        status,
        headers,
        body,
        sent_credential,
        should_retry,
        retry_after_secs,
        error_code,
    } = input;
    let code = status.into_inner();
    let provider_code = error_code.map(|c| c.as_str().to_owned());
    let body_preview = preview_body(body);
    let body_lower = body_preview.to_ascii_lowercase();
    let raw_retry_after_ms = extract_retry_after_ms(retry_after_secs, headers);
    let clamped_retry_after_ms = raw_retry_after_ms.map(|ms| ms.min(MAX_RETRY_AFTER_WAIT_MS));
    let deadline = clamped_retry_after_ms.map(|ms| now + Duration::from_millis(ms));
    let retry_after_duration = clamped_retry_after_ms.map(DurationMs::new);

    let (kind, hint, retryable, include_retry_after, message) =
        // 1. InvalidImage 优先于 5xx 与 x-should-retry: false（§8.1）
        if matches!(error_code, Some(ApiErrorCode::InvalidImage))
            || (matches!(code, 400 | 500) && is_image_rejection_message(&body_lower))
        {
            (
                ModelErrorKind::ImageRejected,
                RecoveryHint::None,
                false,
                false,
                format_http_message(code, &body_preview),
            )
        } else if code == 401 {
            // 2. 401 鉴权失败（绝不与 403 混淆，绝不盲目重试）
            let cred_note = match sent_credential {
                SentCredentialState::Missing => "credential=missing".to_owned(),
                SentCredentialState::Present(suffix) => format!("credential=...{}", suffix.as_str()),
                SentCredentialState::PresentRedacted => "credential=redacted".to_owned(),
            };
            let msg = if body_preview.is_empty() {
                format!("HTTP 401 authentication failed ({cred_note})")
            } else {
                format!("HTTP 401 authentication failed ({cred_note}): {body_preview}")
            };
            (ModelErrorKind::Authentication, RecoveryHint::None, false, false, msg)
        } else if code == 403 {
            // 3. 403 权限不足（不可恢复）
            (
                ModelErrorKind::PermissionDenied,
                RecoveryHint::None,
                false,
                false,
                format_http_message(code, &body_preview),
            )
        } else if code == 402 || is_billing_or_quota(provider_code.as_deref(), &body_lower) {
            // 4. 402 或账单/额度耗尽关键词（含带超长 Retry-After 的 429）：零等待、绝不重试
            (
                ModelErrorKind::BillingOrQuota,
                RecoveryHint::None,
                false,
                false,
                format_http_message(code, &body_preview),
            )
        } else if code == 404 {
            // 5. 404 模型不存在
            (
                ModelErrorKind::ModelNotFound,
                RecoveryHint::None,
                false,
                false,
                format_http_message(code, &body_preview),
            )
        } else if code == 413 {
            // 6. 413 字节级超限
            (
                ModelErrorKind::ContextOverflow,
                RecoveryHint::ByteSizeOverflow,
                false,
                false,
                format_http_message(code, &body_preview),
            )
        } else if code == 429 {
            // 7. 429 TPM 隔离：非额度耗尽且无结构化 size overflow code（尤其带 Retry-After）严格归 RateLimited
            if raw_retry_after_ms.is_none()
                && error_code.is_some_and(ApiErrorCode::is_size_overflow)
            {
                let hint = if error_code.is_some_and(ApiErrorCode::is_byte_size_overflow) {
                    RecoveryHint::ByteSizeOverflow
                } else {
                    RecoveryHint::None
                };
                (
                    ModelErrorKind::ContextOverflow,
                    hint,
                    false,
                    false,
                    format_http_message(code, &body_preview),
                )
            } else {
                (
                    ModelErrorKind::RateLimited,
                    RecoveryHint::None,
                    should_retry != Some(false),
                    true,
                    format_http_message(code, &body_preview),
                )
            }
        } else if error_code.is_some_and(ApiErrorCode::is_size_overflow)
            || (matches!(code, 400 | 422) && is_context_overflow_message(&body_lower))
        {
            // 8. 结构化溢出码或 400/422 溢出文本模式
            let hint = if error_code.is_some_and(ApiErrorCode::is_byte_size_overflow) {
                RecoveryHint::ByteSizeOverflow
            } else {
                RecoveryHint::None
            };
            (
                ModelErrorKind::ContextOverflow,
                hint,
                false,
                false,
                format_http_message(code, &body_preview),
            )
        } else if code == 400 && is_content_policy(provider_code.as_deref(), &body_lower) {
            // 9. 400 内容安全/审核策略拒绝
            (
                ModelErrorKind::ContentPolicy,
                RecoveryHint::None,
                false,
                false,
                format_http_message(code, &body_preview),
            )
        } else if code == 529
            || code == 503
            || provider_code
                .as_deref()
                .is_some_and(|c| c.eq_ignore_ascii_case("overloaded_error"))
        {
            // 10. 529 / 503 或显式 overloaded_error -> 独立 Overloaded 预算
            (
                ModelErrorKind::Overloaded,
                RecoveryHint::None,
                should_retry != Some(false),
                true,
                format_http_message(code, &body_preview),
            )
        } else if code == 525 || code == 526 {
            // 11. Cloudflare TLS 525 / 526 不可恢复
            (
                ModelErrorKind::ServerError,
                RecoveryHint::None,
                false,
                false,
                format_http_message(code, &body_preview),
            )
        } else if (500..600).contains(&code) {
            // 12. 其余 5xx 服务端错误
            (
                ModelErrorKind::ServerError,
                RecoveryHint::None,
                should_retry != Some(false),
                true,
                format_http_message(code, &body_preview),
            )
        } else {
            // 13. 其余 4xx 归 BadRequest
            (
                ModelErrorKind::BadRequest,
                RecoveryHint::None,
                false,
                false,
                format_http_message(code, &body_preview),
            )
        };

    ClassifiedModelError {
        error: ModelError {
            kind,
            http_status: Some(status),
            provider_code,
            retry_after_ms: if include_retry_after {
                retry_after_duration
            } else {
                None
            },
            message,
        },
        hint,
        retryable,
        retry_after_deadline: if include_retry_after { deadline } else { None },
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
    let msg_lower = message.to_ascii_lowercase();
    let type_lower = error_type.to_ascii_lowercase();

    let (kind, hint, retryable) = if matches!(code, Some(ApiErrorCode::InvalidImage))
        || is_image_rejection_message(&msg_lower)
    {
        (ModelErrorKind::ImageRejected, RecoveryHint::None, false)
    } else if is_billing_or_quota(provider_code.as_deref(), &msg_lower)
        || is_billing_or_quota(Some(type_lower.as_str()), &msg_lower)
    {
        (ModelErrorKind::BillingOrQuota, RecoveryHint::None, false)
    } else if code.is_some_and(ApiErrorCode::is_size_overflow)
        || (type_lower != "rate_limit_error" && is_context_overflow_message(&msg_lower))
    {
        let hint = if code.is_some_and(ApiErrorCode::is_byte_size_overflow) {
            RecoveryHint::ByteSizeOverflow
        } else {
            RecoveryHint::None
        };
        (ModelErrorKind::ContextOverflow, hint, false)
    } else if type_lower == "overloaded_error"
        || provider_code
            .as_deref()
            .is_some_and(|c| c.eq_ignore_ascii_case("overloaded_error"))
    {
        (ModelErrorKind::Overloaded, RecoveryHint::None, true)
    } else if type_lower == "rate_limit_error"
        || provider_code.as_deref().is_some_and(|c| {
            c.eq_ignore_ascii_case("rate_limit_exceeded") || c.eq_ignore_ascii_case("slow_down")
        })
    {
        (ModelErrorKind::RateLimited, RecoveryHint::None, true)
    } else if type_lower == "timeout_error" {
        (ModelErrorKind::Timeout, RecoveryHint::None, true)
    } else if matches!(type_lower.as_str(), "server_error" | "api_error") || transport_retryable {
        (ModelErrorKind::ServerError, RecoveryHint::None, true)
    } else if is_content_policy(provider_code.as_deref(), &msg_lower) {
        (ModelErrorKind::ContentPolicy, RecoveryHint::None, false)
    } else {
        (ModelErrorKind::BadRequest, RecoveryHint::None, false)
    };

    ClassifiedModelError {
        error: ModelError {
            kind,
            http_status: None,
            provider_code,
            retry_after_ms: None,
            message: if message.is_empty() {
                format!("stream error ({error_type})")
            } else {
                format!("stream error ({error_type}): {message}")
            },
        },
        hint,
        retryable,
        retry_after_deadline: None,
        should_retry: None,
    }
}

fn preview_body(body: &bytes::Bytes) -> String {
    let slice = match body.get(..MAX_ERROR_BODY_PREVIEW_BYTES) {
        Some(prefix) => prefix,
        None => body.as_ref(),
    };
    String::from_utf8_lossy(slice).trim().to_owned()
}

fn format_http_message(code: u16, preview: &str) -> String {
    if preview.is_empty() {
        format!("HTTP {code}")
    } else {
        format!("HTTP {code}: {preview}")
    }
}

fn extract_retry_after_ms(
    retry_after_secs: Option<u64>,
    headers: &[(String, String)],
) -> Option<u64> {
    if let Some(secs) = retry_after_secs {
        return Some(secs.saturating_mul(1_000));
    }
    for (name, value) in headers {
        if name.eq_ignore_ascii_case("retry-after-ms")
            && let Ok(ms) = value.trim().parse::<u64>()
        {
            return Some(ms);
        }
    }
    None
}

fn is_billing_or_quota(code: Option<&str>, body_lower: &str) -> bool {
    let code_hit = code.is_some_and(|raw| {
        let lower = raw.to_ascii_lowercase();
        lower.contains("insufficient_quota")
            || lower.contains("quota_exceeded")
            || lower.contains("billing")
            || lower.contains("balance")
            || lower.contains("gousagelimiterror")
            || lower.contains("spending_limit")
            || lower.contains("credit_balance")
    });
    code_hit
        || body_lower.contains("insufficient_quota")
        || body_lower.contains("quota_exceeded")
        || body_lower.contains("billing_hard_limit")
        || body_lower.contains("billing")
        || body_lower.contains("credit balance is too low")
        || body_lower.contains("insufficient balance")
        || body_lower.contains("gousagelimiterror")
        || body_lower.contains("out of credits")
        || body_lower.contains("spending limit")
}

fn is_image_rejection_message(body_lower: &str) -> bool {
    body_lower.contains("invalid_image")
        || body_lower.contains("could not process image")
        || body_lower.contains("image_parse_error")
        || body_lower.contains("unsupported image")
        || body_lower.contains("invalid image")
}

fn is_context_overflow_message(body_lower: &str) -> bool {
    body_lower.contains("context_length_exceeded")
        || body_lower.contains("maximum context length")
        || body_lower.contains("prompt is too long")
        || body_lower.contains("input is too long")
        || body_lower.contains("exceeds the context window")
        || body_lower.contains("context window")
        || body_lower.contains("too many tokens")
        || body_lower.contains("reduce the length of the messages")
        || body_lower.contains("string_above_max_length")
        || body_lower.contains("request_too_large")
        || body_lower.contains("payload_too_large")
        || body_lower.contains("max_prompt_tokens")
}

fn is_content_policy(code: Option<&str>, body_lower: &str) -> bool {
    let code_hit = code.is_some_and(|raw| {
        let lower = raw.to_ascii_lowercase();
        lower.contains("content_policy")
            || lower.contains("safety")
            || lower.contains("moderation")
    });
    code_hit
        || body_lower.contains("content_policy_violation")
        || body_lower.contains("content policy")
        || body_lower.contains("usage policy")
        || body_lower.contains("safety filter")
        || body_lower.contains("safety policy")
}

fn is_malformed_tool_decode(detail: &str) -> bool {
    let lower = detail.to_ascii_lowercase();
    lower.contains("tool_use json")
        || lower.contains("tool arguments")
        || lower.contains("function_call")
        || lower.contains("invalid function call")
        || lower.contains("malformed tool")
        || lower.contains("invalid anthropic tool_use")
}

/// 从拒图错误消息中提取显式提及的 `http://` / `https://` 图片 URL（用于优先精准剥离）。
#[must_use]
pub fn extract_rejected_image_urls(message: &str) -> Vec<MediaUrl> {
    let mut urls = Vec::new();
    for token in message.split_whitespace() {
        let trimmed = token.trim_matches(|c: char| {
            matches!(
                c,
                '"' | '\'' | ',' | ';' | ')' | '(' | '[' | ']' | '{' | '}' | '<' | '>' | '.'
            )
        });
        if (trimmed.starts_with("https://") || trimmed.starts_with("http://"))
            && let Ok(url) = MediaUrl::try_new(Arc::<str>::from(trimmed))
            && !urls.contains(&url)
        {
            urls.push(url);
        }
    }
    urls
}

/// 将 `aelita-sampler` 的传输重试原因映射为 `aelita-events` 观测事件重试原因。
#[must_use]
pub const fn map_sampler_retry_reason(reason: aelita_sampler::RetryReason) -> RetryReason {
    match reason {
        aelita_sampler::RetryReason::RateLimited { retry_after_secs } => {
            RetryReason::RateLimited { retry_after_secs }
        }
        aelita_sampler::RetryReason::ServerError { status } => RetryReason::ServerError { status },
        aelita_sampler::RetryReason::Connect => RetryReason::Connect,
        aelita_sampler::RetryReason::ConnectTimeout => RetryReason::ConnectTimeout,
        aelita_sampler::RetryReason::IdleTimeout => RetryReason::IdleTimeout,
        aelita_sampler::RetryReason::PreBodyStreamError => RetryReason::PreBodyStreamError,
        aelita_sampler::RetryReason::Http1RebuildRequired => RetryReason::Http1RebuildRequired,
    }
}

/// 将语义层 [`ModelError`] 映射为 `Event::ModelRequestRetrying` 的 [`RetryReason`]。
#[must_use]
pub fn model_error_to_retry_reason(err: &ModelError) -> RetryReason {
    match err.kind {
        ModelErrorKind::RateLimited => RetryReason::RateLimited {
            retry_after_secs: err
                .retry_after_ms
                .map(|ms| ms.into_inner().div_ceil(1_000)),
        },
        ModelErrorKind::Overloaded => RetryReason::Overloaded,
        ModelErrorKind::ServerError => match err.http_status {
            Some(status) => RetryReason::ServerError { status },
            None => RetryReason::Other,
        },
        ModelErrorKind::Network => RetryReason::Connect,
        ModelErrorKind::Timeout => RetryReason::IdleTimeout,
        ModelErrorKind::StreamIncomplete => RetryReason::StreamIncomplete,
        ModelErrorKind::ContextOverflow => RetryReason::ContextOverflow,
        ModelErrorKind::ImageRejected => RetryReason::ImageRejected,
        ModelErrorKind::Authentication
        | ModelErrorKind::PermissionDenied
        | ModelErrorKind::BillingOrQuota
        | ModelErrorKind::ModelNotFound
        | ModelErrorKind::ContentPolicy
        | ModelErrorKind::BadRequest
        | ModelErrorKind::ProtocolDecode => RetryReason::Other,
    }
}

/// 确定性 LCG 25% 抖动指数退避：`min(base_ms << attempt.min(16), 60_000) + deterministic_jitter(0..=25%)`。
#[must_use]
pub fn compute_backoff_ms(base_ms: u64, attempt: u32, seed: u64) -> u64 {
    let shift = attempt.min(16);
    let exp = base_ms
        .saturating_mul(1_u64 << shift)
        .min(MAX_RETRY_BACKOFF_MS);
    let mixed = seed
        .wrapping_add(u64::from(attempt))
        .wrapping_mul(6_364_136_223_846_793_005_u64)
        .wrapping_add(1_442_695_040_888_963_407_u64);
    let permille = (mixed >> 32) % 251;
    let jitter = exp.saturating_mul(permille) / 1_000;
    exp.saturating_add(jitter)
}
