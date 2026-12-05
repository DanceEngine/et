//! Anthropic Messages prompt caching 控制块。

use serde::{Deserialize, Serialize};

use crate::macros::{define_open_string_enum, impl_with_opt, wire_struct};

define_open_string_enum! { pub enum CacheScope { Global => "global" } }

wire_struct! {
    /// Anthropic prompt caching 临时缓存控制断点。
    #[derive(Hash)]
    pub struct CacheControl {
        #[serde(rename = "type")] pub kind: CacheType,
        pub ttl?: CacheTtl,
        pub scope?: CacheScope,
    }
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
    impl_with_opt! { with_scope => scope: CacheScope; }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CacheType {
    Ephemeral,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum CacheTtl {
    #[serde(rename = "5m")]
    FiveMinutes,
    #[serde(rename = "1h")]
    OneHour,
}
