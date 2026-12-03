//! OpenAI Chat Completions 上下文回传类型。

use std::sync::Arc;

use serde::{Deserialize, Serialize};

/// 助手安全拒绝内容块。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RefusalContent {
    pub refusal: Arc<str>,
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

/// Chat Completions 多轮音频助手消息回传引用。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AudioReference {
    /// 服务端音频对象 ID，下一轮以 `assistant.audio.id` 回传。
    pub id: Arc<str>,
    /// 过期时间（Unix 秒时间戳）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<u64>,
    /// 音频转写文本（用于展示与降级回退）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transcript: Option<Arc<str>>,
}
