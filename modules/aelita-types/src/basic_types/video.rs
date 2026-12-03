//! 通用视频输入内容块。

use serde::{Deserialize, Serialize};

use crate::id::MediaUrl;

/// 视频输入内容块（完整 URL 或 data URL）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Video {
    pub url: MediaUrl,
}

impl Video {
    #[must_use]
    pub fn new(url: MediaUrl) -> Self {
        Self { url }
    }
}
