//! `aelita-sampler` 强类型原语与默认边界常量（基于 `nutype`）。

use std::fmt::{self, Debug, Formatter};

pub use aelita_types::id::{ChannelCapacity, DurationMs, HttpStatusCode, RequestId};
use bytes::Bytes;
use nutype::nutype;
use url::Url;

pub const BEARER_SUFFIX_LEN: usize = 12;
pub const DEFAULT_MAILBOX_CAPACITY: usize = 64;
pub const DEFAULT_RING_QUEUE_CAPACITY: usize = 64;
pub const DEFAULT_MAX_CONCURRENCY: usize = 8;
pub const DEFAULT_MAX_ATTEMPTS: u32 = 15;
pub const DEFAULT_RATE_LIMIT_MAX_ATTEMPTS: u32 = 2;
pub const RATE_LIMIT_RETRY_DISABLED: u32 = 1;
pub const DEFAULT_DOOM_LOOP_THRESHOLD: u32 = 64;
pub const DEFAULT_DOOM_LOOP_WINDOW_TOKENS: u32 = 1024;
pub const DEFAULT_EXACT_REPETITION_MIN_TOKENS: usize = 64;

#[must_use]
pub(crate) fn is_http_success(s: HttpStatusCode) -> bool {
    (200..300).contains(&s.into_inner())
}
#[must_use]
pub(crate) fn is_http_rate_limited(s: HttpStatusCode) -> bool {
    s.into_inner() == 429
}
#[must_use]
pub(crate) fn is_http_server_error(s: HttpStatusCode) -> bool {
    (500..600).contains(&s.into_inner())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpRequestSpec {
    pub path: String,
    pub headers: Vec<(String, String)>,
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

#[nutype(sanitize(trim), validate(predicate = is_valid_http_url), derive(Debug, Clone, PartialEq, Eq, Hash, Display, AsRef, Serialize, Deserialize))]
pub struct EndpointUrl(String);

impl EndpointUrl {
    #[must_use]
    pub fn as_str(&self) -> &str {
        self.as_ref()
    }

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

#[nutype(validate(predicate = is_valid_credential_suffix), derive(Debug, Clone, PartialEq, Eq, Hash, Display, AsRef, Serialize, Deserialize))]
pub struct CredentialSuffix(String);

impl CredentialSuffix {
    #[must_use]
    pub fn as_str(&self) -> &str {
        self.as_ref()
    }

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
    #[must_use]
    pub fn expose(&self) -> &str {
        self.as_ref()
    }
    #[must_use]
    pub fn suffix(&self) -> Option<CredentialSuffix> {
        CredentialSuffix::from_token(self.expose())
    }
}

macro_rules! define_bounded_num {
    () => {};
    ($name:ident($inner:ident) = $def:tt, where($($val:tt)+); $($rest:tt)*) => {
        #[nutype(default = $def, validate($($val)+), derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Display, Into, Serialize, Deserialize))]
        pub struct $name($inner);
        define_bounded_num!($($rest)*);
    };
    ($name:ident($inner:ident) where($($val:tt)+); $($rest:tt)*) => {
        #[nutype(validate($($val)+), derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Display, Into, Serialize, Deserialize))]
        pub struct $name($inner);
        define_bounded_num!($($rest)*);
    };
}

define_bounded_num! {
    QueueCapacity(usize) = 64, where(greater_or_equal = 1);
    MaxConcurrency(usize) = 8, where(greater_or_equal = 1);
    MaxAttempts(u32) = 15, where(greater_or_equal = 1);
    AttemptNumber(u32) = 1, where(greater_or_equal = 1);
    RateLimitMaxAttempts(u32) = 2, where(greater_or_equal = 1);
    MaxRequestBytes(u64) where(greater_or_equal = 1);
    DoomLoopThreshold(u32) = 64, where(greater_or_equal = 2, less_or_equal = 64);
    DoomLoopWindowTokens(u32) = 1024, where(greater_or_equal = 512, less_or_equal = 4096);
    ExactRepetitionMinTokens(usize) = 64, where(greater_or_equal = 1);
}

impl AttemptNumber {
    #[must_use]
    pub fn first() -> Self {
        Self::default()
    }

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
