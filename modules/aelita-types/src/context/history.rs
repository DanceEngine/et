//! 协议高保真历史回放条目（Responses 有序输出与 Anthropic `pause_turn` 容器续传）。

use std::sync::Arc;

use crate::anthropic::MessagesContentBlock;
use crate::id::ContainerId;
use crate::macros::{join_non_empty, join_non_empty_owned, wire_structs};
use crate::openai::responses::OutputItem;

use super::ConversationItem;

wire_structs! {
    no_eq pub struct ResponsesOutputHistory { pub output: Arc<[OutputItem]>, pub items: Vec<ConversationItem> }
    pub struct MessagesPauseHistory { pub content: Arc<[MessagesContentBlock]>, pub container_id?: ContainerId }
}

impl ResponsesOutputHistory {
    #[must_use]
    pub fn new(output: impl Into<Arc<[OutputItem]>>, items: Vec<ConversationItem>) -> Self {
        Self {
            output: output.into(),
            items,
        }
    }
    #[must_use]
    pub fn text_content(&self) -> String {
        join_non_empty_owned(self.items.iter().map(ConversationItem::text_content))
    }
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
    #[must_use]
    pub fn text_content(&self) -> String {
        join_non_empty(
            self.content
                .iter()
                .filter_map(MessagesContentBlock::plain_text),
        )
    }
}
