//! 通用图片内容块与图片来源类型。

use std::sync::Arc;

use serde::{Deserialize, Serialize};

use aelita_protocol::anthropic::types::tools::CacheControlEphemeral;
use crate::id::{FileId, MediaUrl};
use crate::macros::{impl_with_opt, wire_structs};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ImageMediaType {
    #[serde(rename = "image/png")]
    Png,
    #[serde(rename = "image/jpeg")]
    Jpeg,
    #[serde(rename = "image/gif")]
    Gif,
    #[serde(rename = "image/webp")]
    Webp,
}

impl ImageMediaType {
    #[must_use]
    pub const fn as_mime(self) -> &'static str {
        match self {
            Self::Png => "image/png",
            Self::Jpeg => "image/jpeg",
            Self::Gif => "image/gif",
            Self::Webp => "image/webp",
        }
    }
}

wire_structs! {
    pub struct Base64Image { pub data: Arc<str>, pub media_type: ImageMediaType }
    pub struct Image { pub source: ImageSource, pub detail?: ImageDetail, pub cache_control?: CacheControlEphemeral }
}

impl Base64Image {
    #[must_use]
    pub fn new(data: impl Into<Arc<str>>, media_type: ImageMediaType) -> Self {
        Self {
            data: data.into(),
            media_type,
        }
    }

    #[must_use]
    pub fn to_data_uri(&self) -> String {
        format!("data:{};base64,{}", self.media_type.as_mime(), self.data)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", content = "content", rename_all = "snake_case")]
pub enum ImageSource {
    Base64(Base64Image),
    Url(MediaUrl),
    FileId(FileId),
}

impl ImageSource {
    #[must_use]
    pub fn base64(data: impl Into<Arc<str>>, media_type: ImageMediaType) -> Self {
        Self::Base64(Base64Image::new(data, media_type))
    }
    #[must_use]
    pub fn url(url: MediaUrl) -> Self {
        Self::Url(url)
    }
    #[must_use]
    pub fn file_id(file_id: FileId) -> Self {
        Self::FileId(file_id)
    }
    #[must_use]
    pub fn as_url(&self) -> Option<&MediaUrl> {
        match self {
            Self::Url(url) => Some(url),
            Self::Base64(_) | Self::FileId(_) => None,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ImageDetail {
    #[default]
    Auto,
    Low,
    High,
    Original,
}

impl Image {
    #[must_use]
    pub fn new(source: ImageSource, cache_control: Option<CacheControlEphemeral>) -> Self {
        Self {
            source,
            detail: None,
            cache_control,
        }
    }
    impl_with_opt! { with_detail => detail: ImageDetail; }
    #[must_use]
    pub fn from_url(url: MediaUrl, cache_control: Option<CacheControlEphemeral>) -> Self {
        Self::new(ImageSource::Url(url), cache_control)
    }
    #[must_use]
    pub fn base64_jpeg(
        data: impl Into<Arc<str>>,
        cache_control: Option<CacheControlEphemeral>,
    ) -> Self {
        Self::base64(data, ImageMediaType::Jpeg, cache_control)
    }
    #[must_use]
    pub fn base64_png(
        data: impl Into<Arc<str>>,
        cache_control: Option<CacheControlEphemeral>,
    ) -> Self {
        Self::base64(data, ImageMediaType::Png, cache_control)
    }
    #[must_use]
    pub fn base64_webp(
        data: impl Into<Arc<str>>,
        cache_control: Option<CacheControlEphemeral>,
    ) -> Self {
        Self::base64(data, ImageMediaType::Webp, cache_control)
    }
    #[must_use]
    pub fn base64_gif(
        data: impl Into<Arc<str>>,
        cache_control: Option<CacheControlEphemeral>,
    ) -> Self {
        Self::base64(data, ImageMediaType::Gif, cache_control)
    }
    #[must_use]
    pub fn base64(
        data: impl Into<Arc<str>>,
        media_type: ImageMediaType,
        cache_control: Option<CacheControlEphemeral>,
    ) -> Self {
        Self::new(ImageSource::base64(data, media_type), cache_control)
    }
}
