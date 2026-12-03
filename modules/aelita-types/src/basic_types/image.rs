//! 通用图片内容块与图片来源类型。

use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::anthropic::CacheControl;
use crate::id::{FileId, MediaUrl};

/// 支持的图片 MIME 类型。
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

/// Base64 编码的内联图片载荷。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Base64Image {
    pub data: Arc<str>,
    pub media_type: ImageMediaType,
}

impl Base64Image {
    #[must_use]
    pub fn new(data: impl Into<Arc<str>>, media_type: ImageMediaType) -> Self {
        Self {
            data: data.into(),
            media_type,
        }
    }

    /// 组装为标准 `data:<mime>;base64,<data>` URI（用于 OpenAI 协议序列化）。
    #[must_use]
    pub fn to_data_uri(&self) -> String {
        format!("data:{};base64,{}", self.media_type.as_mime(), self.data)
    }
}

/// 图片来源：内联 Base64、URL 或服务端已上传文件 ID。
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

    /// 返回 URL 字符串（若来源为 `Url`）。
    #[must_use]
    pub fn as_url(&self) -> Option<&MediaUrl> {
        match self {
            Self::Url(url) => Some(url),
            Self::Base64(_) | Self::FileId(_) => None,
        }
    }
}

/// 图片视觉渲染精度提示。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ImageDetail {
    #[default]
    Auto,
    Low,
    High,
    Original,
}

/// 通用图片内容块（跨 Anthropic 与 OpenAI 协议）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Image {
    pub source: ImageSource,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<ImageDetail>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_control: Option<CacheControl>,
}

impl Image {
    #[must_use]
    pub fn new(source: ImageSource, cache_control: Option<CacheControl>) -> Self {
        Self {
            source,
            detail: None,
            cache_control,
        }
    }

    #[must_use]
    pub fn with_detail(mut self, detail: ImageDetail) -> Self {
        self.detail = Some(detail);
        self
    }

    #[must_use]
    pub fn from_url(url: MediaUrl, cache_control: Option<CacheControl>) -> Self {
        Self::new(ImageSource::Url(url), cache_control)
    }

    #[must_use]
    pub fn base64_jpeg(data: impl Into<Arc<str>>, cache_control: Option<CacheControl>) -> Self {
        Self::base64(data, ImageMediaType::Jpeg, cache_control)
    }

    #[must_use]
    pub fn base64_png(data: impl Into<Arc<str>>, cache_control: Option<CacheControl>) -> Self {
        Self::base64(data, ImageMediaType::Png, cache_control)
    }

    #[must_use]
    pub fn base64_webp(data: impl Into<Arc<str>>, cache_control: Option<CacheControl>) -> Self {
        Self::base64(data, ImageMediaType::Webp, cache_control)
    }

    #[must_use]
    pub fn base64_gif(data: impl Into<Arc<str>>, cache_control: Option<CacheControl>) -> Self {
        Self::base64(data, ImageMediaType::Gif, cache_control)
    }

    #[must_use]
    pub fn base64(
        data: impl Into<Arc<str>>,
        media_type: ImageMediaType,
        cache_control: Option<CacheControl>,
    ) -> Self {
        Self::new(ImageSource::base64(data, media_type), cache_control)
    }
}
