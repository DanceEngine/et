//! 通用视频输入内容块。

use crate::id::MediaUrl;
use crate::macros::wire_struct;

wire_struct! { pub struct Video { pub url: MediaUrl } }

impl Video {
    #[must_use]
    pub fn new(url: MediaUrl) -> Self {
        Self { url }
    }
}
