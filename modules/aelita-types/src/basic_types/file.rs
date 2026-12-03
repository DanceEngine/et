//! 通用文件输入内容块。

use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::id::{FileId, MediaUrl};

/// 文件输入内容块（支持 `file_id` / Base64 `file_data` / `file_url`）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct File {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_id: Option<FileId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filename: Option<Arc<str>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_data: Option<Arc<str>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_url: Option<MediaUrl>,
    /// 渲染精度提示：`auto` / `low` / `high`。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<Arc<str>>,
}

impl File {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub fn with_file_id(mut self, file_id: FileId) -> Self {
        self.file_id = Some(file_id);
        self
    }

    #[must_use]
    pub fn with_file_data(
        mut self,
        data: impl Into<Arc<str>>,
        filename: impl Into<Arc<str>>,
    ) -> Self {
        self.file_data = Some(data.into());
        self.filename = Some(filename.into());
        self
    }

    #[must_use]
    pub fn with_file_url(mut self, url: MediaUrl) -> Self {
        self.file_url = Some(url);
        self
    }

    #[must_use]
    pub fn with_detail(mut self, detail: impl Into<Arc<str>>) -> Self {
        self.detail = Some(detail.into());
        self
    }
}
