//! OpenAI Chat Completions 上下文回传类型。

use std::sync::Arc;

use crate::macros::wire_structs;

wire_structs! {
    pub struct RefusalContent { pub refusal: Arc<str> }
    pub struct AudioReference { pub id: Arc<str>, pub expires_at?: u64, pub transcript?: Arc<str> }
}

impl RefusalContent {
    #[must_use]
    pub fn new(refusal: impl Into<Arc<str>>) -> Self {
        Self {
            refusal: refusal.into(),
        }
    }
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.refusal
    }
}
