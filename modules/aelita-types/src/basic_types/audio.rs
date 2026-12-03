//! 通用音频输入内容块。

use std::sync::Arc;

use serde::{Deserialize, Serialize};

/// Base64 编码音频输入内容块。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Audio {
    pub data: Arc<str>,
    pub format: Arc<str>,
}

impl Audio {
    #[must_use]
    pub fn new(data: impl Into<Arc<str>>, format: impl Into<Arc<str>>) -> Self {
        Self {
            data: data.into(),
            format: format.into(),
        }
    }
}
