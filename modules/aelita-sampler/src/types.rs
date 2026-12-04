//! `aelita-sampler` 强类型原语与默认边界常量（基于 `nutype`）。

use std::fmt::{self, Debug, Formatter};

pub use aelita_types::id::{ChannelCapacity, RequestId};
use bytes::Bytes;
use nutype::nutype;
use url::Url;

/// 401/错误归因允许暴露的凭据尾部最大字符数。
pub const BEARER_SUFFIX_LEN: usize = 12;

/// Actor 外部邮箱默认容量。
pub const DEFAULT_MAILBOX_CAPACITY: usize = 64;

/// Actor 内部环形缓冲队列默认固定容量。
pub const DEFAULT_RING_QUEUE_CAPACITY: usize = 64;

/// Actor 默认最大同时在途请求并发数。
pub const DEFAULT_MAX_CONCURRENCY: usize = 8;

/// 响应体开始前的默认最大总尝试次数。
pub const DEFAULT_MAX_ATTEMPTS: u32 = 15;

/// HTTP 429 限流默认最大总尝试次数。
pub const DEFAULT_RATE_LIMIT_MAX_ATTEMPTS: u32 = 2;

/// 设为 1 表示关闭采样器内部 429 重试，首次 429 直接返回给调用方。
pub const RATE_LIMIT_RETRY_DISABLED: u32 = 1;

/// 默认高置信 `tail_repetition` 阈值上限。
pub const DEFAULT_DOOM_LOOP_THRESHOLD: u32 = 64;

/// 默认服务端尾部重复检测窗口大小（token 数）。
pub const DEFAULT_DOOM_LOOP_WINDOW_TOKENS: u32 = 1024;

/// 默认精确重复检测最小序列长度（token 数）。
pub const DEFAULT_EXACT_REPETITION_MIN_TOKENS: usize = 64;

/// 毫秒级耗时新类型。
#[nutype(
    default = 0,
    derive(
        Debug,
        Clone,
        Copy,
        Default,
        PartialEq,
        Eq,
        PartialOrd,
        Ord,
        Hash,
        Display,
        From,
        Into,
        Serialize,
        Deserialize
    )
)]
pub struct DurationMs(u64);

/// 合法 HTTP 状态码（`100..=599`）。
#[nutype(
    validate(greater_or_equal = 100, less_or_equal = 599),
    derive(
        Debug,
        Clone,
        Copy,
        PartialEq,
        Eq,
        PartialOrd,
        Ord,
        Hash,
        Display,
        Into,
        Serialize,
        Deserialize
    )
)]
pub struct HttpStatusCode(u16);

impl HttpStatusCode {
    /// 是否为 `2xx` 成功响应。
    #[must_use]
    pub fn is_success(self) -> bool {
        (200..300).contains(&self.into_inner())
    }

    /// 是否为 `429 Too Many Requests`。
    #[must_use]
    pub fn is_rate_limited(self) -> bool {
        self.into_inner() == 429
    }

    /// 是否为 `5xx` 服务端错误。
    #[must_use]
    pub fn is_server_error(self) -> bool {
        (500..600).contains(&self.into_inner())
    }
}

/// 已序列化的出站 HTTP 请求描述（路径、非认证请求头、原始字节请求体）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpRequestSpec {
    /// 相对端点路径（如 `"/v1/messages"`、`"/v1/responses"`、`"/v1/chat/completions"`）。
    pub path: String,
    /// 非认证请求头键值对。
    pub headers: Vec<(String, String)>,
    /// 已序列化的请求体原始字节。
    pub body: Bytes,
}

fn is_valid_http_url(raw: &str) -> bool {
    match Url::parse(raw) {
        Ok(url) => matches!(url.scheme(), "http" | "https") && url.has_host(),
        Err(err) => {
            tracing::trace!(%err, "invalid endpoint url rejected during validation");
            false
        }
    }
}

fn is_valid_credential_suffix(raw: &str) -> bool {
    !raw.is_empty() && raw.chars().count() <= BEARER_SUFFIX_LEN
}

/// 合法 HTTP/HTTPS 端点基础 URL（自动修剪空白并校验 scheme 与 host）。
#[nutype(
    sanitize(trim),
    validate(predicate = is_valid_http_url),
    derive(
        Debug,
        Clone,
        PartialEq,
        Eq,
        Hash,
        Display,
        AsRef,
        Serialize,
        Deserialize
    )
)]
pub struct EndpointUrl(String);

impl EndpointUrl {
    /// 返回底层 URL 字符串切片。
    #[must_use]
    pub fn as_str(&self) -> &str {
        self.as_ref()
    }

    /// 提取可拨号的 ASCII origin（如 `https://api.example.com:443`）。
    #[must_use]
    pub fn origin(&self) -> Option<String> {
        match Url::parse(self.as_str()) {
            Ok(url) if matches!(url.scheme(), "http" | "https") && url.has_host() => {
                Some(url.origin().ascii_serialization())
            }
            Ok(_) => None,
            Err(err) => {
                tracing::debug!(%err, "failed to parse validated endpoint url origin");
                None
            }
        }
    }
}

/// 凭据尾部安全摘要（非空且至多 12 个字符，仅用于 401 归因与日志脱敏）。
#[nutype(
    validate(predicate = is_valid_credential_suffix),
    derive(
        Debug,
        Clone,
        PartialEq,
        Eq,
        Hash,
        Display,
        AsRef,
        Serialize,
        Deserialize
    )
)]
pub struct CredentialSuffix(String);

impl CredentialSuffix {
    /// 返回底层尾部摘要切片。
    #[must_use]
    pub fn as_str(&self) -> &str {
        self.as_ref()
    }

    /// 按 UTF-8 字符边界截取令牌末尾 [`BEARER_SUFFIX_LEN`] 个字符；
    /// 令牌长度不超过 [`BEARER_SUFFIX_LEN`] 时返回 `None` 以防泄露完整短凭据。
    #[must_use]
    pub fn from_token(token: &str) -> Option<Self> {
        let trimmed = token.trim();
        if trimmed.chars().count() <= BEARER_SUFFIX_LEN {
            return None;
        }
        let (idx, _) = trimmed.char_indices().rev().nth(BEARER_SUFFIX_LEN - 1)?;
        let tail = trimmed.get(idx..)?;
        match Self::try_new(tail.to_owned()) {
            Ok(suffix) => Some(suffix),
            Err(err) => {
                tracing::warn!(%err, "failed to build credential suffix from trimmed tail");
                None
            }
        }
    }
}

/// 脱敏认证凭据令牌（自动修剪并校验非空；`Debug` 固定脱敏输出，不实现 `Display`）。
#[nutype(
    sanitize(trim),
    validate(not_empty),
    derive(Clone, PartialEq, Eq, AsRef, Serialize, Deserialize)
)]
pub struct SecretToken(String);

impl Debug for SecretToken {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.write_str("SecretToken(***)")
    }
}

impl SecretToken {
    /// 仅在组装出站认证头时显式读取明文令牌。
    #[must_use]
    pub fn expose(&self) -> &str {
        self.as_ref()
    }

    /// 提取用于安全归因的尾部摘要。
    #[must_use]
    pub fn suffix(&self) -> Option<CredentialSuffix> {
        CredentialSuffix::from_token(self.expose())
    }
}

/// Actor 内部环形缓冲队列固定容量（`>= 1`，默认 64）。
#[nutype(
    default = 64,
    validate(greater_or_equal = 1),
    derive(
        Debug,
        Clone,
        Copy,
        Default,
        PartialEq,
        Eq,
        PartialOrd,
        Ord,
        Hash,
        Display,
        Into,
        Serialize,
        Deserialize
    )
)]
pub struct QueueCapacity(usize);

/// Actor 允许的最大同时在途请求并发数（`>= 1`，默认 8；设为 1 退化为严格串行 FIFO）。
#[nutype(
    default = 8,
    validate(greater_or_equal = 1),
    derive(
        Debug,
        Clone,
        Copy,
        Default,
        PartialEq,
        Eq,
        PartialOrd,
        Ord,
        Hash,
        Display,
        Into,
        Serialize,
        Deserialize
    )
)]
pub struct MaxConcurrency(usize);

/// 响应体开始前的最大总尝试次数（`>= 1`，默认 15）。
#[nutype(
    default = 15,
    validate(greater_or_equal = 1),
    derive(
        Debug,
        Clone,
        Copy,
        Default,
        PartialEq,
        Eq,
        PartialOrd,
        Ord,
        Hash,
        Display,
        Into,
        Serialize,
        Deserialize
    )
)]
pub struct MaxAttempts(u32);

/// 1-based 单次请求尝试序号（`>= 1`）。
#[nutype(
    default = 1,
    validate(greater_or_equal = 1),
    derive(
        Debug,
        Clone,
        Copy,
        Default,
        PartialEq,
        Eq,
        PartialOrd,
        Ord,
        Hash,
        Display,
        Into,
        Serialize,
        Deserialize
    )
)]
pub struct AttemptNumber(u32);

impl AttemptNumber {
    /// 返回首次尝试序号 `1`。
    #[must_use]
    pub fn first() -> Self {
        Self::default()
    }

    /// 返回下一次尝试序号；整数溢出时返回 `None`。
    #[must_use]
    pub fn checked_next(self) -> Option<Self> {
        let next = self.into_inner().checked_add(1)?;
        match Self::try_new(next) {
            Ok(attempt) => Some(attempt),
            Err(err) => {
                tracing::warn!(%err, next, "unexpected attempt number validation failure");
                None
            }
        }
    }
}

/// HTTP 429 限流总尝试次数上限（`>= 1`，默认 2；设为 1 表示关闭内部 429 重试）。
#[nutype(
    default = 2,
    validate(greater_or_equal = 1),
    derive(
        Debug,
        Clone,
        Copy,
        Default,
        PartialEq,
        Eq,
        PartialOrd,
        Ord,
        Hash,
        Display,
        Into,
        Serialize,
        Deserialize
    )
)]
pub struct RateLimitMaxAttempts(u32);

/// 压缩前原始请求体最大字节上限（`>= 1`）。
#[nutype(
    validate(greater_or_equal = 1),
    derive(
        Debug,
        Clone,
        Copy,
        PartialEq,
        Eq,
        PartialOrd,
        Ord,
        Hash,
        Display,
        Into,
        Serialize,
        Deserialize
    )
)]
pub struct MaxRequestBytes(u64);

/// 高置信 `tail_repetition` 阈值上限（`2..=64`，默认 64）。
#[nutype(
    default = 64,
    validate(greater_or_equal = 2, less_or_equal = 64),
    derive(
        Debug,
        Clone,
        Copy,
        Default,
        PartialEq,
        Eq,
        PartialOrd,
        Ord,
        Hash,
        Display,
        Into,
        Serialize,
        Deserialize
    )
)]
pub struct DoomLoopThreshold(u32);

/// 服务端尾部重复检测窗口大小（`512..=4096` token，默认 1024）。
#[nutype(
    default = 1024,
    validate(greater_or_equal = 512, less_or_equal = 4096),
    derive(
        Debug,
        Clone,
        Copy,
        Default,
        PartialEq,
        Eq,
        PartialOrd,
        Ord,
        Hash,
        Display,
        Into,
        Serialize,
        Deserialize
    )
)]
pub struct DoomLoopWindowTokens(u32);

/// 精确重复检测最小序列长度（`>= 1` token，默认 64）。
#[nutype(
    default = 64,
    validate(greater_or_equal = 1),
    derive(
        Debug,
        Clone,
        Copy,
        Default,
        PartialEq,
        Eq,
        PartialOrd,
        Ord,
        Hash,
        Display,
        Into,
        Serialize,
        Deserialize
    )
)]
pub struct ExactRepetitionMinTokens(usize);
