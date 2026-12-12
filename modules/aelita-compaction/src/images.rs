//! 请求失败后的图片处理。按 URL 定位失败时才退到全量去图。

use std::borrow::Cow;

use aelita_sampler::{ApiErrorCode, CanonicalErrorKind, TransportError};
use aelita_types::context::{Context, StripImagesOutcome};
use aelita_types::id::MediaUrl;

use crate::CompactionState;

/// 由调用方确认失败原因。普通 token 超窗和限流不应触发去图。
#[derive(Debug, Clone, Copy)]
pub enum ImageRemoval<'a> {
    /// 服务端拒绝了图片，消息中可能包含一个或多个原始 URL。
    Rejected(&'a str),
    /// 请求体超过字节上限。
    PayloadTooLarge,
}

/// 原地处理即将重试的上下文。返回实际移除的数量与去重 URL，供调用方记录事件。
/// 未移除图片时不改变采样锚点、缓存、版本或熔断状态。
#[must_use]
pub fn strip_images_for_retry(
    context: &mut Context,
    state: &mut CompactionState,
    reason: ImageRemoval<'_>,
) -> StripImagesOutcome {
    let removed = reason.strip(context);
    if removed.count > 0 {
        state.context_version = state.context_version.saturating_add(1);
        state.invalidate_estimates();
    }
    removed
}

impl ImageRemoval<'_> {
    /// 摘要重试只改本次请求的副本，不改会话账本。
    fn strip(self, context: &mut Context) -> StripImagesOutcome {
        if !context.has_images() {
            return StripImagesOutcome::default();
        }
        let Self::Rejected(message) = self else {
            return context.strip_images();
        };
        let urls = rejected_urls(message);
        let targeted = context.strip_images_by_url(&urls);
        if targeted.count > 0 {
            targeted
        } else {
            context.strip_images()
        }
    }
}

/// 错误正文既可能是普通文本，也可能包含 JSON 转义后的 URL。
fn rejected_urls(message: &str) -> Vec<MediaUrl> {
    let decoded;
    let mut rest = if message.contains(r"\/") {
        decoded = message.replace(r"\/", "/");
        decoded.as_str()
    } else {
        message
    };
    let mut urls = Vec::<MediaUrl>::new();
    while urls.len() < 64 {
        let Some(start) = rest
            .as_bytes()
            .windows(4)
            .position(|word| word.eq_ignore_ascii_case(b"http"))
        else {
            break;
        };
        let url = rest.split_at(start).1;
        let scheme = if url
            .get(..8)
            .is_some_and(|head| head.eq_ignore_ascii_case("https://"))
        {
            8
        } else if url
            .get(..7)
            .is_some_and(|head| head.eq_ignore_ascii_case("http://"))
        {
            7
        } else {
            rest = url.split_at(4).1;
            continue;
        };
        let end = url
            .char_indices()
            .find(|&(idx, ch)| {
                ch.is_whitespace()
                    || ['"', '\'', '\\', '<', '>', '[', ']', '{', '}', '(', ')'].contains(&ch)
                    || ([',', ';'].contains(&ch)
                        && url
                            .get(idx + 1..idx + 5)
                            .is_some_and(|p| p.eq_ignore_ascii_case("http")))
            })
            .map_or(url.len(), |(idx, _)| idx);
        let (candidate, suffix) = url.split_at(end);
        rest = suffix;
        let candidate = candidate.trim_end_matches([',', ';', '.', ':']);
        if candidate.len() <= scheme || urls.iter().any(|url| url.as_str() == candidate) {
            continue;
        }
        match MediaUrl::try_new(candidate.into()) {
            Ok(url) => urls.push(url),
            Err(_) => tracing::debug!("忽略无效的图片地址"),
        }
    }
    urls
}

/// 摘要请求只在服务端拒图或字节数超限时去图，沿用会话重试的定位和回退规则。
pub(crate) fn strip_failed_images(input: &mut Context, error: &TransportError) -> bool {
    if !input.has_images()
        || [
            CanonicalErrorKind::RateLimit,
            CanonicalErrorKind::QuotaOrBalance,
        ]
        .contains(&error.canonical_kind())
    {
        return false;
    }
    let (code, message) = match error {
        TransportError::RequestTooLarge { .. } => {
            return ImageRemoval::PayloadTooLarge.strip(input).count > 0;
        }
        TransportError::HttpStatus {
            status,
            error_code,
            body,
            ..
        } => {
            if status.into_inner() == 413 {
                return ImageRemoval::PayloadTooLarge.strip(input).count > 0;
            }
            if ![400, 422].contains(&status.into_inner()) {
                return false;
            }
            (error_code.as_deref(), String::from_utf8_lossy(body))
        }
        TransportError::StreamError { code, message, .. } => {
            (code.as_ref(), Cow::Borrowed(message.as_str()))
        }
        TransportError::Credential(_)
        | TransportError::Proxy(_)
        | TransportError::InvalidRequest { .. }
        | TransportError::Connect { .. }
        | TransportError::ConnectTimeout { .. }
        | TransportError::IdleTimeout { .. }
        | TransportError::StreamBroken { .. }
        | TransportError::BufferOverflow { .. }
        | TransportError::IncompleteStream { .. }
        | TransportError::ProtocolDecode { .. }
        | TransportError::InvalidToolArguments(_)
        | TransportError::MaxTokensTruncation
        | TransportError::DoomLoopAborted { .. }
        | TransportError::QueueFull { .. }
        | TransportError::EvictedFromQueue
        | TransportError::Cancelled
        | TransportError::ActorClosed => return false,
    };
    if code.is_some_and(ApiErrorCode::is_byte_size_overflow) {
        return ImageRemoval::PayloadTooLarge.strip(input).count > 0;
    }
    let rejected = code == Some(&ApiErrorCode::InvalidImage)
        || (code.is_none() && {
            let lower = message.to_ascii_lowercase();
            [
                "invalid image",
                "invalid_image",
                "failed to download image",
                "error while downloading image",
            ]
            .iter()
            .any(|keyword| lower.contains(keyword))
        });
    rejected && ImageRemoval::Rejected(&message).strip(input).count > 0
}
