//! 系统提示词上下文条目。

use std::sync::Arc;

use aelita_protocol::anthropic::types::tools::CacheControlEphemeral;
use crate::macros::{impl_with_opt, wire_struct};

use super::origin::SyntheticReason;

wire_struct! {
    pub struct SystemItem {
        pub content: Arc<str>,
        #[serde(default = "SyntheticReason::primary", skip_serializing_if = "SyntheticReason::is_primary")]
        pub synthetic_reason: SyntheticReason,
        pub cache_control?: CacheControlEphemeral,
    }
}

impl SystemItem {
    #[must_use]
    pub fn primary(content: impl Into<Arc<str>>) -> Self {
        Self::synthetic(content, SyntheticReason::Primary)
    }
    #[must_use]
    pub fn synthetic(content: impl Into<Arc<str>>, synthetic_reason: SyntheticReason) -> Self {
        Self {
            content: content.into(),
            synthetic_reason,
            cache_control: None,
        }
    }
    impl_with_opt! { with_cache_control => cache_control: CacheControlEphemeral; }
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.content
    }
}
