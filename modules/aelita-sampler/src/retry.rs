//! 响应体开始前的传输层重试策略、指数退避与抖动、`Retry-After` / `HTTP_1_1_REQUIRED` 分类。

use std::error::Error;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::Duration;

use h2::{Error as H2Error, Reason as H2Reason};
use reqwest::header::{HeaderMap, RETRY_AFTER};
use serde::{Deserialize, Serialize};

use crate::error::RetryReason;
use crate::types::{
    AttemptNumber, HttpStatusCode, MaxAttempts, RateLimitMaxAttempts, is_http_rate_limited,
    is_http_server_error,
};

pub const MAX_RETRY_BACKOFF: Duration = Duration::from_secs(30);
pub const MAX_RETRY_AFTER_SECS: u64 = 120;
pub const TRANSPORT_REBUILD_BACKOFF: Duration = Duration::from_millis(200);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct RetryPolicy {
    pub max_attempts: MaxAttempts,
    pub rate_limit_max_attempts: RateLimitMaxAttempts,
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

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RetryDecision {
    Retry {
        backoff: Duration,
        reason: RetryReason,
        switch_http1: bool,
    },
    Stop,
}

#[must_use]
pub fn retry_backoff_with_jitter(attempt: AttemptNumber) -> Duration {
    let shift = attempt.into_inner().saturating_sub(1).min(4);
    let base = Duration::from_secs(2u64 << shift).min(MAX_RETRY_BACKOFF);
    jitter_backoff(base).min(MAX_RETRY_BACKOFF)
}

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

fn header_str<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    match headers.get(name)?.to_str() {
        Ok(text) => Some(text.trim()),
        Err(err) => {
            tracing::debug!(header = name, %err, "ignoring non-ASCII retry header");
            None
        }
    }
}

fn parse_u64_header(headers: &HeaderMap, name: &str) -> Option<u64> {
    let text = header_str(headers, name)?;
    match text.parse::<u64>() {
        Ok(val) => Some(val),
        Err(err) => {
            tracing::debug!(header = name, value = text, %err, "ignoring non-integer retry header");
            None
        }
    }
}

#[must_use]
pub fn parse_retry_after_secs(headers: &HeaderMap) -> Option<u64> {
    parse_u64_header(headers, RETRY_AFTER.as_str())
        .map(|s| s.min(MAX_RETRY_AFTER_SECS))
        .or_else(|| {
            parse_u64_header(headers, "retry-after-ms")
                .map(|ms| ms.div_ceil(1000).min(MAX_RETRY_AFTER_SECS))
        })
}

#[must_use]
pub fn parse_should_retry_header(headers: &HeaderMap) -> Option<bool> {
    let text = header_str(headers, "x-should-retry")?;
    if text.eq_ignore_ascii_case("true") {
        Some(true)
    } else if text.eq_ignore_ascii_case("false") {
        Some(false)
    } else {
        None
    }
}

#[must_use]
pub fn requires_http1(error: &reqwest::Error) -> bool {
    let mut source = error.source();
    while let Some(cause) = source {
        if let Some(h2_err) = cause.downcast_ref::<H2Error>() {
            return h2_err.reason() == Some(H2Reason::HTTP_1_1_REQUIRED);
        }
        source = cause.source();
    }
    false
}

#[must_use]
pub fn classify_http_status_retry(
    status: HttpStatusCode,
    should_retry: Option<bool>,
    retry_after_secs: Option<u64>,
    attempt: AttemptNumber,
    policy: RetryPolicy,
) -> RetryDecision {
    if should_retry == Some(false) || attempt.into_inner() >= policy.max_attempts.into_inner() {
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
        if code == 501 || (code == 529 && attempt.into_inner() >= 3) {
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
    RetryDecision::Retry {
        backoff: retry_backoff_with_jitter(attempt),
        reason,
        switch_http1: !already_http1 && policy.rebuild_http1_on_first_transport_retry,
    }
}

#[must_use]
pub fn classify_header_timeout_retry(
    attempt: AttemptNumber,
    policy: RetryPolicy,
    already_http1: bool,
) -> RetryDecision {
    if attempt.into_inner() >= policy.max_attempts.into_inner() {
        return RetryDecision::Stop;
    }
    RetryDecision::Retry {
        backoff: retry_backoff_with_jitter(attempt),
        reason: RetryReason::IdleTimeout,
        switch_http1: !already_http1 && policy.rebuild_http1_on_first_transport_retry,
    }
}
