//! 通用文本内容块。

use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::anthropic::CacheControl;

/// 文本内容块（共享 `Arc<str>` 避免重复堆分配，支持可选 Anthropic 缓存控制）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Text {
    pub text: Arc<str>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_control: Option<CacheControl>,
}

impl Text {
    #[must_use]
    pub fn new(text: impl Into<Arc<str>>, cache_control: Option<CacheControl>) -> Self {
        Self {
            text: text.into(),
            cache_control,
        }
    }

    #[must_use]
    pub fn plain(text: impl Into<Arc<str>>) -> Self {
        Self {
            text: text.into(),
            cache_control: None,
        }
    }

    #[must_use]
    pub fn with_ephemeral_cache(text: impl Into<Arc<str>>) -> Self {
        Self {
            text: text.into(),
            cache_control: Some(CacheControl::ephemeral()),
        }
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.text
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.text.is_empty()
    }
}
