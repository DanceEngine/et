//! 协议高保真历史回放条目（Responses 有序输出与 Anthropic `pause_turn` 容器续传）。

use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::anthropic::MessagesContentBlock;
use crate::id::ContainerId;
use crate::openai::responses::OutputItem;

use super::ConversationItem;

/// OpenAI Responses 原生有序输出及其协议无关投影。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ResponsesOutputHistory {
    /// 按供应商原始发射顺序保存的可回放 Responses 输出条目。
    pub output: Arc<[OutputItem]>,
    /// 协议无关投影，供展示、Token 估算、客户端工具执行及跨协议降级使用。
    pub items: Vec<ConversationItem>,
}

impl ResponsesOutputHistory {
    #[must_use]
    pub fn new(output: impl Into<Arc<[OutputItem]>>, items: Vec<ConversationItem>) -> Self {
        Self {
            output: output.into(),
            items,
        }
    }

    /// 拼接投影条目的全部可见文本。
    #[must_use]
    pub fn text_content(&self) -> String {
        let mut out = String::new();
        for item in &self.items {
            let text = item.text_content();
            if !text.is_empty() {
                if !out.is_empty() {
                    out.push('\n');
                }
                out.push_str(&text);
            }
        }
        out
    }
}

/// Anthropic Messages `pause_turn` 暂停时的有序内容块及待复用容器 ID。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MessagesPauseHistory {
    /// 暂停前模型返回的有序 Anthropic 原生内容块。
    pub content: Arc<[MessagesContentBlock]>,
    /// 续传时需复用的服务端容器标识（若响应返回）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub container_id: Option<ContainerId>,
}

impl MessagesPauseHistory {
    #[must_use]
    pub fn new(
        content: impl Into<Arc<[MessagesContentBlock]>>,
        container_id: Option<ContainerId>,
    ) -> Self {
        Self {
            content: content.into(),
            container_id,
        }
    }

    /// 拼接暂停内容块中的全部纯文本。
    #[must_use]
    pub fn text_content(&self) -> String {
        let mut out = String::new();
        for block in self.content.iter() {
            if let Some(text) = block.plain_text()
                && !text.is_empty()
            {
                if !out.is_empty() {
                    out.push('\n');
                }
                out.push_str(text);
            }
        }
        out
    }
}
