//! 系统提示词上下文条目。

use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::anthropic::CacheControl;

use super::origin::SyntheticReason;

/// 系统消息条目。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SystemItem {
    /// 提示词正文。
    pub content: Arc<str>,
    /// 来源分类（默认 [`SyntheticReason::Primary`]）。
    #[serde(
        default = "SyntheticReason::primary",
        skip_serializing_if = "SyntheticReason::is_primary"
    )]
    pub synthetic_reason: SyntheticReason,
    /// 可选缓存控制断点（Anthropic Messages 协议使用）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_control: Option<CacheControl>,
}

impl SystemItem {
    /// 构造主系统提示词条目。
    #[must_use]
    pub fn primary(content: impl Into<Arc<str>>) -> Self {
        Self {
            content: content.into(),
            synthetic_reason: SyntheticReason::Primary,
            cache_control: None,
        }
    }

    /// 构造带指定合成原因的系统消息条目。
    #[must_use]
    pub fn synthetic(content: impl Into<Arc<str>>, synthetic_reason: SyntheticReason) -> Self {
        Self {
            content: content.into(),
            synthetic_reason,
            cache_control: None,
        }
    }

    /// 附加缓存控制断点。
    #[must_use]
    pub fn with_cache_control(mut self, cache_control: CacheControl) -> Self {
        self.cache_control = Some(cache_control);
        self
    }

    /// 返回系统提示正文切片。
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.content
    }
}
