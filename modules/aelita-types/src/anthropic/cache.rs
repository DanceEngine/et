//! Anthropic Messages prompt caching 控制块。

use serde::{Deserialize, Serialize};

use crate::macros::define_open_string_enum;

define_open_string_enum! {
    /// 缓存作用域。
    pub enum CacheScope {
        Global => "global",
    }
}

/// Anthropic prompt caching 临时缓存控制断点。
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct CacheControl {
    #[serde(rename = "type")]
    pub kind: CacheType,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ttl: Option<CacheTtl>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<CacheScope>,
}

impl CacheControl {
    #[must_use]
    pub fn ephemeral() -> Self {
        Self {
            kind: CacheType::Ephemeral,
            ttl: None,
            scope: None,
        }
    }

    #[must_use]
    pub fn ephemeral_with_ttl(ttl: CacheTtl) -> Self {
        Self {
            kind: CacheType::Ephemeral,
            ttl: Some(ttl),
            scope: None,
        }
    }

    #[must_use]
    pub fn with_scope(mut self, scope: CacheScope) -> Self {
        self.scope = Some(scope);
        self
    }
}

/// 缓存类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CacheType {
    Ephemeral,
}

/// 缓存 TTL 选项。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum CacheTtl {
    #[serde(rename = "5m")]
    FiveMinutes,
    #[serde(rename = "1h")]
    OneHour,
}
