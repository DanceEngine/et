//! `Prompt`、多模态内容片段与冻结 `SystemPrompt` 定义。

use std::sync::Arc;

use serde::{Deserialize, Serialize};

use aelita_protocol::anthropic::types::tools::CacheControlEphemeral;
use crate::basic_types::{Audio, File, Image, Text, Video};
use crate::id::{PromptId, PromptSegmentSource, Timestamp};
use crate::macros::{impl_with_opt, join_non_empty, wire_structs};

wire_structs! {
    /// 进入 Agent 的外部输入或系统注入载荷。
    pub struct Prompt {
        pub id: PromptId, pub source: PromptSource, pub delivery: Delivery,
        pub created_at: Timestamp, pub trust: TrustLevel, pub content: Vec<PromptContent>,
    }

    /// 系统提示词单个有序段落。
    pub struct SystemPromptSegment {
        pub source: PromptSegmentSource, pub content: Arc<str>, pub cache_control?: CacheControlEphemeral,
    }
}

impl Prompt {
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

    #[must_use]
    pub fn system_injection(
        id: PromptId,
        created_at: Timestamp,
        delivery: Delivery,
        content: Vec<PromptContent>,
    ) -> Self {
        Self {
            id,
            source: PromptSource::SystemInjection,
            delivery,
            created_at,
            trust: TrustLevel::Internal,
            content,
        }
    }

    #[must_use]
    pub fn system_injection_text(
        id: PromptId,
        created_at: Timestamp,
        delivery: Delivery,
        text: impl Into<Arc<str>>,
    ) -> Self {
        Self::system_injection(id, created_at, delivery, vec![PromptContent::text(text)])
    }

    #[must_use]
    pub fn text_content(&self) -> String {
        join_non_empty(self.content.iter().filter_map(|p| match p {
            PromptContent::Text(t) => Some(t.as_str()),
            _ => None,
        }))
    }

    #[must_use]
    pub fn has_images(&self) -> bool {
        self.content
            .iter()
            .any(|p| matches!(p, PromptContent::Image(_)))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PromptSource {
    User,
    SystemInjection,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Delivery {
    Steering,
    FollowUp,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TrustLevel {
    Human,
    Internal,
    External,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", content = "data", rename_all = "snake_case")]
pub enum PromptContent {
    Text(Text),
    Image(Image),
    Audio(Audio),
    Video(Video),
    File(File),
}

impl PromptContent {
    #[must_use]
    pub fn text(text: impl Into<Arc<str>>) -> Self {
        Self::Text(Text::plain(text))
    }

    #[must_use]
    pub fn text_with_cache(
        text: impl Into<Arc<str>>,
        cache_control: Option<CacheControlEphemeral>,
    ) -> Self {
        Self::Text(Text::new(text, cache_control))
    }
}

/// 发送给 LLM 的冻结系统提示词（跨模块通过 `Arc<SystemPrompt>` 共享，不派生 `Clone`）。
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SystemPrompt {
    pub segments: Arc<[SystemPromptSegment]>,
}

impl SystemPrompt {
    #[must_use]
    pub fn new(segments: impl Into<Arc<[SystemPromptSegment]>>) -> Self {
        Self {
            segments: segments.into(),
        }
    }
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.segments.is_empty()
    }
}

impl SystemPromptSegment {
    #[must_use]
    pub fn new(source: PromptSegmentSource, content: impl Into<Arc<str>>) -> Self {
        Self {
            source,
            content: content.into(),
            cache_control: None,
        }
    }
    impl_with_opt! { with_cache_control => cache_control: CacheControlEphemeral; }
}
