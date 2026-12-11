//! 通用文本内容块。

use std::sync::Arc;

use aelita_protocol::anthropic::types::tools::CacheControlEphemeral;
use crate::macros::wire_struct;

wire_struct! { pub struct Text { pub text: Arc<str>, pub cache_control?: CacheControlEphemeral } }

impl Text {
    #[must_use]
    pub fn new(text: impl Into<Arc<str>>, cache_control: Option<CacheControlEphemeral>) -> Self {
        Self {
            text: text.into(),
            cache_control,
        }
    }
    #[must_use]
    pub fn plain(text: impl Into<Arc<str>>) -> Self {
        Self::new(text, None)
    }
    #[must_use]
    pub fn with_ephemeral_cache(text: impl Into<Arc<str>>) -> Self {
        Self::new(text, Some(CacheControlEphemeral::ephemeral()))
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
