//! 通用文件输入内容块。

use std::sync::Arc;

use crate::id::{FileId, MediaUrl};
use crate::macros::{impl_with_opt, wire_struct};

wire_struct! {
    #[derive(Default)]
    pub struct File {
        pub file_id?: FileId, pub filename?: Arc<str>, pub file_data?: Arc<str>,
        pub file_url?: MediaUrl, pub detail?: Arc<str>,
    }
}

impl File {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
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

    impl_with_opt! {
        with_file_id => file_id: FileId;
        with_file_url => file_url: MediaUrl;
        with_detail => detail: into Arc<str>;
    }
}
