//! 响应体开始前的传输层重试策略、指数退避与抖动计算、`Retry-After` / `HTTP_1_1_REQUIRED` 分类。

use std::error::Error;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::Duration;

use reqwest::header::{HeaderMap, RETRY_AFTER};
use serde::{Deserialize, Serialize};

use crate::error::RetryReason;
use crate::types::{
    AttemptNumber, HttpStatusCode, MaxAttempts, RateLimitMaxAttempts, is_http_rate_limited,
    is_http_server_error,
};

/// 通用指数退避上限（30s）。
pub const MAX_RETRY_BACKOFF: Duration = Duration::from_secs(30);

/// HTTP 429 `Retry-After` 遵循上限（120s）。
pub const MAX_RETRY_AFTER_SECS: u64 = 120;

/// 收到 `HTTP_1_1_REQUIRED` 切换无池 HTTP/1.1 时的快速退避基准（200ms）。
pub const TRANSPORT_REBUILD_BACKOFF: Duration = Duration::from_millis(200);

/// 传输层响应体开始前的重试策略配置。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct RetryPolicy {
    /// 响应体开始前的最大总尝试次数（默认 15；设为 1 表示不重试）。
    pub max_attempts: MaxAttempts,
    /// HTTP 429 限流的最大总尝试次数（默认 2；设为 1 表示关闭内部 429 重试）。
    pub rate_limit_max_attempts: RateLimitMaxAttempts,
    /// 首次传输失败时是否重建并切换至无池 HTTP/1.1 客户端（默认 true）。
    pub rebuild_http1_on_first_transport_retry: bool,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        Self {
            max_attempts: MaxAttempts::default(),
            rate_limit_max_attempts: RateLimitMaxAttempts::default(),
            rebuild_http1_on_first_transport_retry: true,
        }
    }
}

/// 响应体开始前单次尝试失败后的重试决策。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RetryDecision {
    /// 休眠后重试下一次尝试。
    Retry {
        /// 本次退避休眠时长。
        backoff: Duration,
        /// 触发重试的结构化原因。
        reason: RetryReason,
        /// 本次重试前是否切换至无池 HTTP/1.1 客户端。
        switch_http1: bool,
    },
    /// 停止重试，将当前错误作为终态返回。
    Stop,
}

/// 指数退避（2s 起步翻倍）叠加 ±20% 随机抖动，结果严格不高于 [`MAX_RETRY_BACKOFF`]（30s）。
#[must_use]
pub fn retry_backoff_with_jitter(attempt: AttemptNumber) -> Duration {
    let shift = attempt.into_inner().saturating_sub(1).min(4);
    let base = Duration::from_secs(2u64 << shift).min(MAX_RETRY_BACKOFF);
    jitter_backoff(base).min(MAX_RETRY_BACKOFF)
}

/// 对基准时长施加 ±20% 伪随机抖动（无锁原子序号 + 线程哈希）。
#[must_use]
pub fn jitter_backoff(base: Duration) -> Duration {
    static JITTER_SEQ: AtomicU64 = AtomicU64::new(0);

    let base_ms = u64::try_from(base.as_millis()).unwrap_or(u64::MAX);
    let jitter_range = base_ms / 5;
    if jitter_range == 0 {
        return base;
    }
    let mut hasher = DefaultHasher::new();
    JITTER_SEQ.fetch_add(1, Ordering::Relaxed).hash(&mut hasher);
    thread::current().id().hash(&mut hasher);
    let jitter = hasher.finish() % (jitter_range * 2 + 1);
    Duration::from_millis(base_ms - jitter_range + jitter)
}

/// 解析响应头 `Retry-After`（十进制秒数）或 `retry-after-ms`（毫秒向上取整）并限幅至 [`MAX_RETRY_AFTER_SECS`]（120s）。
#[must_use]
pub fn parse_retry_after_secs(headers: &HeaderMap) -> Option<u64> {
    if let Some(raw) = headers.get(RETRY_AFTER) {
        match raw.to_str() {
            Ok(text) => {
                let trimmed = text.trim();
                if let Ok(secs) = trimmed.parse::<u64>() {
                    return Some(secs.min(MAX_RETRY_AFTER_SECS));
                }
                tracing::debug!(value = trimmed, "ignoring non-integer Retry-After header");
            }
            Err(err) => {
                tracing::debug!(%err, "ignoring non-ASCII Retry-After header");
            }
        }
    }
    if let Some(raw_ms) = headers.get("retry-after-ms") {
        match raw_ms.to_str() {
            Ok(text) => {
                let trimmed = text.trim();
                if let Ok(ms) = trimmed.parse::<u64>() {
                    return Some(ms.div_ceil(1000).min(MAX_RETRY_AFTER_SECS));
                }
                tracing::debug!(
                    value = trimmed,
                    "ignoring non-integer retry-after-ms header"
                );
            }
            Err(err) => {
                tracing::debug!(%err, "ignoring non-ASCII retry-after-ms header");
            }
        }
    }
    None
}

/// 解析响应头 `x-should-retry`（`true` / `false`，大小写不敏感）。
#[must_use]
pub fn parse_should_retry_header(headers: &HeaderMap) -> Option<bool> {
    let raw = headers.get("x-should-retry")?;
    let text = match raw.to_str() {
        Ok(text) => text.trim(),
        Err(err) => {
            tracing::debug!(%err, "ignoring non-ASCII x-should-retry header");
            return None;
        }
    };
    if text.eq_ignore_ascii_case("true") {
        Some(true)
    } else if text.eq_ignore_ascii_case("false") {
        Some(false)
    } else {
        None
    }
}

/// 检测 `reqwest::Error` 错误链中是否包含 HTTP/2 `HTTP_1_1_REQUIRED` 帧错误。
#[must_use]
pub fn requires_http1(error: &reqwest::Error) -> bool {
    let mut source = error.source();
    while let Some(cause) = source {
        if let Some(h2_err) = cause.downcast_ref::<h2::Error>() {
            return h2_err.reason() == Some(h2::Reason::HTTP_1_1_REQUIRED);
        }
        source = cause.source();
    }
    false
}

/// 对非 2xx HTTP 状态响应作出响应体前重试决策。
#[must_use]
pub fn classify_http_status_retry(
    status: HttpStatusCode,
    should_retry: Option<bool>,
    retry_after_secs: Option<u64>,
    attempt: AttemptNumber,
    policy: RetryPolicy,
) -> RetryDecision {
    if should_retry == Some(false) {
        return RetryDecision::Stop;
    }
    if attempt.into_inner() >= policy.max_attempts.into_inner() {
        return RetryDecision::Stop;
    }

    if is_http_rate_limited(status) {
        if attempt.into_inner() >= policy.rate_limit_max_attempts.into_inner() {
            return RetryDecision::Stop;
        }
        let backoff = match retry_after_secs {
            Some(0) => Duration::ZERO,
            Some(secs) => Duration::from_secs(secs.min(MAX_RETRY_AFTER_SECS)),
            None => retry_backoff_with_jitter(attempt),
        };
        return RetryDecision::Retry {
            backoff,
            reason: RetryReason::RateLimited { retry_after_secs },
            switch_http1: false,
        };
    }

    if is_http_server_error(status) {
        let code = status.into_inner();
        // HTTP 501 Not Implemented 为确定性不支持，禁止重试。
        if code == 501 {
            return RetryDecision::Stop;
        }
        // HTTP 529 Overloaded 在传输层仅做有限重试（上限 3 次），尽早移交上层切模型降级。
        if code == 529 && attempt.into_inner() >= 3 {
            return RetryDecision::Stop;
        }
        let backoff = match retry_after_secs {
            Some(0) => Duration::ZERO,
            Some(secs) => jitter_backoff(Duration::from_secs(secs).min(MAX_RETRY_BACKOFF))
                .min(MAX_RETRY_BACKOFF),
            None => retry_backoff_with_jitter(attempt),
        };
        return RetryDecision::Retry {
            backoff,
            reason: RetryReason::ServerError { status },
            switch_http1: false,
        };
    }

    RetryDecision::Stop
}

/// 对收到响应头之前的底层传输错误作出重试决策。
#[must_use]
pub fn classify_transport_retry(
    error: &reqwest::Error,
    attempt: AttemptNumber,
    policy: RetryPolicy,
    already_http1: bool,
) -> RetryDecision {
    if attempt.into_inner() >= policy.max_attempts.into_inner() {
        return RetryDecision::Stop;
    }

    if requires_http1(error) {
        return RetryDecision::Retry {
            backoff: jitter_backoff(TRANSPORT_REBUILD_BACKOFF),
            reason: RetryReason::Http1RebuildRequired,
            switch_http1: !already_http1,
        };
    }

    let reason = if error.is_timeout() {
        RetryReason::ConnectTimeout
    } else if error.is_connect() {
        RetryReason::Connect
    } else {
        RetryReason::PreBodyStreamError
    };

    let switch_http1 = !already_http1 && policy.rebuild_http1_on_first_transport_retry;

    RetryDecision::Retry {
        backoff: retry_backoff_with_jitter(attempt),
        reason,
        switch_http1,
    }
}

/// 对响应头等待空闲超时作出重试决策。
#[must_use]
pub fn classify_header_timeout_retry(
    attempt: AttemptNumber,
    policy: RetryPolicy,
    already_http1: bool,
) -> RetryDecision {
    if attempt.into_inner() >= policy.max_attempts.into_inner() {
        return RetryDecision::Stop;
    }
    let switch_http1 = !already_http1 && policy.rebuild_http1_on_first_transport_retry;
    RetryDecision::Retry {
        backoff: retry_backoff_with_jitter(attempt),
        reason: RetryReason::IdleTimeout,
        switch_http1,
    }
}
