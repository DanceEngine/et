//! `Prompt`、多模态内容片段与冻结 `SystemPrompt` 定义。

use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::anthropic::CacheControl;
use crate::basic_types::{Audio, File, Image, Text, Video};
use crate::id::{PromptId, PromptSegmentSource, Timestamp};

/// 进入 Agent 的外部输入或系统注入载荷。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Prompt {
    /// Prompt 唯一标识。
    pub id: PromptId,
    /// 输入来源。
    pub source: PromptSource,
    /// 投递时机。
    pub delivery: Delivery,
    /// 创建时间（UTC 毫秒时间戳）。
    pub created_at: Timestamp,
    /// 来源信任等级。
    pub trust: TrustLevel,
    /// 原始多模态内容片段列表。
    pub content: Vec<PromptContent>,
}

impl Prompt {
    /// 构造纯文本用户 Prompt。
    #[must_use]
    pub fn user_text(id: PromptId, created_at: Timestamp, text: impl Into<Arc<str>>) -> Self {
        Self {
            id,
            source: PromptSource::User,
            delivery: Delivery::Steering,
            created_at,
            trust: TrustLevel::Human,
            content: vec![PromptContent::text(text)],
        }
    }

    /// 构造系统注入纯文本 Prompt。
    #[must_use]
    pub fn system_injection_text(
        id: PromptId,
        created_at: Timestamp,
        delivery: Delivery,
        text: impl Into<Arc<str>>,
    ) -> Self {
        Self {
            id,
            source: PromptSource::SystemInjection,
            delivery,
            created_at,
            trust: TrustLevel::Internal,
            content: vec![PromptContent::text(text)],
        }
    }

    /// 拼接全部文本片段为单个字符串（换行分隔）。
    #[must_use]
    pub fn text_content(&self) -> String {
        let mut out = String::new();
        for part in &self.content {
            if let PromptContent::Text(text) = part {
                if !out.is_empty() {
                    out.push('\n');
                }
                out.push_str(text.as_str());
            }
        }
        out
    }

    /// 是否包含图片片段。
    #[must_use]
    pub fn has_images(&self) -> bool {
        self.content
            .iter()
            .any(|part| matches!(part, PromptContent::Image(_)))
    }
}

/// Prompt 来源分类。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PromptSource {
    /// 人类用户输入。
    User,
    /// Agent 系统内部产生并注入的内容。
    SystemInjection,
}

/// Prompt 投递时机。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Delivery {
    /// 运行中于下一 `Turn` 进入。
    Steering,
    /// 当前任务全部 `Turn` 收敛后进入。
    FollowUp,
}

/// 输入来源信任等级。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TrustLevel {
    /// 人类用户。
    Human,
    /// Agent 系统内部。
    Internal,
    /// 外部来源（其他 Agent、外部服务等），按低信任参考数据处理。
    External,
}

/// 多模态内容片段。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", content = "data", rename_all = "snake_case")]
pub enum PromptContent {
    /// 文本内容。
    Text(Text),
    /// 图片媒体引用。
    Image(Image),
    /// 音频媒体引用。
    Audio(Audio),
    /// 视频媒体引用。
    Video(Video),
    /// 文件媒体引用。
    File(File),
}

impl PromptContent {
    /// 构造无缓存控制的纯文本片段。
    #[must_use]
    pub fn text(text: impl Into<Arc<str>>) -> Self {
        Self::Text(Text::plain(text))
    }

    /// 构造带显式缓存控制的文本片段。
    #[must_use]
    pub fn text_with_cache(
        text: impl Into<Arc<str>>,
        cache_control: Option<CacheControl>,
    ) -> Self {
        Self::Text(Text::new(text, cache_control))
    }
}

/// 发送给 LLM 的冻结系统提示词（创建时固定，跨模块通过 `Arc<SystemPrompt>` 共享，不派生 `Clone`）。
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SystemPrompt {
    /// 按顺序拼接的系统提示词段落列表。
    pub segments: Arc<[SystemPromptSegment]>,
}

impl SystemPrompt {
    /// 由有序段落构造冻结系统提示词。
    #[must_use]
    pub fn new(segments: impl Into<Arc<[SystemPromptSegment]>>) -> Self {
        Self {
            segments: segments.into(),
        }
    }

    /// 是否不包含任何段落。
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.segments.is_empty()
    }
}

/// 系统提示词单个有序段落。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SystemPromptSegment {
    /// 段落归属标签。
    pub source: PromptSegmentSource,
    /// 段落正文。
    pub content: Arc<str>,
    /// 可选缓存控制断点（Anthropic Messages 协议生效）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_control: Option<CacheControl>,
}

impl SystemPromptSegment {
    /// 构造系统提示词段落。
    #[must_use]
    pub fn new(source: PromptSegmentSource, content: impl Into<Arc<str>>) -> Self {
        Self {
            source,
            content: content.into(),
            cache_control: None,
        }
    }

    /// 附加缓存控制断点。
    #[must_use]
    pub fn with_cache_control(mut self, cache_control: CacheControl) -> Self {
        self.cache_control = Some(cache_control);
        self
    }
}
