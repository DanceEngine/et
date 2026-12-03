//! 核心会话上下文模型：融合扁平同级序列（KV-Cache 前缀稳定）与多协议高保真状态。

mod assistant;
mod backend_tool;
mod compaction;
mod history;
mod origin;
mod reasoning;
mod system;
mod tool_result;
mod user;

use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::basic_types::{ImageSource, ToolExecOutput};
use crate::id::MediaUrl;
use crate::prompt::PromptContent;

pub use assistant::AssistantItem;
pub use backend_tool::{BackendToolCallItem, BackendToolKind};
pub use compaction::{CompactionItem, CompactionOrigin, CompactionPayload, NativeCompaction};
pub use history::{MessagesPauseHistory, ResponsesOutputHistory};
pub use origin::{ConversationRole, InputSource, PriorTurnInterrupt, SyntheticReason};
pub use reasoning::ReasoningItem;
pub use system::SystemItem;
pub use tool_result::ToolResultItem;
pub use user::UserItem;

/// 服务端拒收图片后原地替换用户图片片段的占位文本。
pub const IMAGE_STRIP_PLACEHOLDER: &str = "[image removed — the server could not process it; its contents are unavailable. Ask the user to re-attach the image if it is still needed.]";

/// 会话上下文中的一等强类型条目。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ConversationItem {
    /// 系统提示词。
    System(SystemItem),
    /// 用户消息与运行时合成注入。
    User(UserItem),
    /// 一次模型回复。
    Assistant(AssistantItem),
    /// 本地工具调用结果。
    ToolResult(ToolResultItem),
    /// 服务端托管执行的工具调用（原样保留用于多轮续传与展示）。
    BackendToolCall(BackendToolCallItem),
    /// 助手推理兄弟项，与 `Assistant` 同级按发射顺序存放以保持前缀 KV-Cache 稳定。
    Reasoning(ReasoningItem),
    /// OpenAI Responses 有序原生输出及其协议无关投影。
    ResponsesOutput(ResponsesOutputHistory),
    /// Anthropic Messages `pause_turn` 暂停时的内容块与容器标识。
    MessagesPause(MessagesPauseHistory),
    /// 压缩摘要或原生协议压缩状态，替换被压缩的前段历史。
    Compaction(CompactionItem),
}

impl ConversationItem {
    /// 返回跨协议统一角色。
    #[must_use]
    pub fn role(&self) -> ConversationRole {
        match self {
            Self::System(_) | Self::Compaction(_) => ConversationRole::System,
            Self::User(_) => ConversationRole::User,
            Self::Assistant(_)
            | Self::BackendToolCall(_)
            | Self::Reasoning(_)
            | Self::ResponsesOutput(_)
            | Self::MessagesPause(_) => ConversationRole::Assistant,
            Self::ToolResult(_) => ConversationRole::Tool,
        }
    }

    /// 返回来源标记（仅 `User` 与 `System` 携带）。
    #[must_use]
    pub fn synthetic_reason(&self) -> Option<SyntheticReason> {
        match self {
            Self::System(item) => Some(item.synthetic_reason),
            Self::User(item) => Some(item.synthetic_reason),
            Self::Assistant(_)
            | Self::ToolResult(_)
            | Self::BackendToolCall(_)
            | Self::Reasoning(_)
            | Self::ResponsesOutput(_)
            | Self::MessagesPause(_)
            | Self::Compaction(_) => None,
        }
    }

    /// 是否为真实用户输入轮次。
    #[must_use]
    pub fn is_human_user_turn(&self) -> bool {
        matches!(self, Self::User(item) if item.synthetic_reason.is_human())
    }

    /// 是否为主系统提示词。
    #[must_use]
    pub fn is_primary_system_turn(&self) -> bool {
        matches!(self, Self::System(item) if item.synthetic_reason.is_primary())
    }

    /// 是否为压缩条目。
    #[must_use]
    pub fn is_compaction(&self) -> bool {
        matches!(self, Self::Compaction(_))
    }

    /// 若为工作目录切换提醒，返回其代次标记。
    #[must_use]
    pub fn working_directory_switch_generation(&self) -> Option<u64> {
        match self {
            Self::User(item) if item.synthetic_reason == SyntheticReason::WorkingDirectorySwitch => {
                item.cwd_generation
            }
            _ => None,
        }
    }

    /// 提取面向展示、搜索与 Token 估算的纯文本表示。
    #[must_use]
    pub fn text_content(&self) -> String {
        match self {
            Self::System(item) => item.as_str().to_owned(),
            Self::User(item) => item.text_content(),
            Self::Assistant(item) => item.text_content(),
            Self::ToolResult(item) => item.text_content(),
            Self::BackendToolCall(item) => item.text_summary(),
            Self::Reasoning(item) => item.text_content(),
            Self::ResponsesOutput(item) => item.text_content(),
            Self::MessagesPause(item) => item.text_content(),
            Self::Compaction(item) => item.text_summary().unwrap_or_default().to_owned(),
        }
    }
}

/// 剥离指定 URL 集合匹配的图片；返回剥离数量。
/// 原地修改切片，不增删 `ConversationItem`。
pub fn strip_images_by_url(items: &mut [ConversationItem], urls: &[MediaUrl]) -> usize {
    strip_images_where(items, |source| match source {
        ImageSource::Url(url) => urls.iter().any(|target| target == url),
        ImageSource::Base64(_) | ImageSource::FileId(_) => false,
    })
    .len()
}

/// 剥离切片中的全部图片（含 URL、Base64 与 FileId）；返回其中携带的 URL 列表。
pub fn strip_all_images(items: &mut [ConversationItem]) -> Vec<MediaUrl> {
    strip_images_where(items, |_| true)
}

fn strip_images_where(
    items: &mut [ConversationItem],
    mut should_strip: impl FnMut(&ImageSource) -> bool,
) -> Vec<MediaUrl> {
    let mut stripped_urls = Vec::new();
    strip_images_recursive(items, &mut should_strip, &mut stripped_urls);
    stripped_urls
}

fn strip_images_recursive(
    items: &mut [ConversationItem],
    should_strip: &mut impl FnMut(&ImageSource) -> bool,
    stripped_urls: &mut Vec<MediaUrl>,
) {
    for item in items {
        match item {
            ConversationItem::User(user) => {
                for part in &mut user.prompt.content {
                    if let PromptContent::Image(image) = part
                        && should_strip(&image.source)
                    {
                        if let ImageSource::Url(url) = &image.source {
                            stripped_urls.push(url.clone());
                        }
                        *part = PromptContent::text(Arc::<str>::from(IMAGE_STRIP_PLACEHOLDER));
                    }
                }
            }
            ConversationItem::ToolResult(result) => {
                result.content.retain(|part| match part {
                    ToolExecOutput::Image(image) if should_strip(&image.source) => {
                        if let ImageSource::Url(url) = &image.source {
                            stripped_urls.push(url.clone());
                        }
                        false
                    }
                    ToolExecOutput::Text(_)
                    | ToolExecOutput::Image(_)
                    | ToolExecOutput::File(_) => true,
                });
            }
            ConversationItem::ResponsesOutput(history) => {
                strip_images_recursive(&mut history.items, should_strip, stripped_urls);
            }
            ConversationItem::System(_)
            | ConversationItem::Assistant(_)
            | ConversationItem::BackendToolCall(_)
            | ConversationItem::Reasoning(_)
            | ConversationItem::MessagesPause(_)
            | ConversationItem::Compaction(_) => {}
        }
    }
}

/// 会话工作上下文窗口。
///
/// 严禁派生 `Clone`，需要分支副本时显式调用 [`Context::fork`]。
#[derive(Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Context {
    conversations: Vec<ConversationItem>,
}

impl Context {
    /// 创建空工作窗口。
    #[must_use]
    pub fn new() -> Self {
        Self {
            conversations: Vec::new(),
        }
    }

    /// 创建指定初始容量的空工作窗口。
    #[must_use]
    pub fn with_capacity(capacity: usize) -> Self {
        Self {
            conversations: Vec::with_capacity(capacity),
        }
    }

    /// 由已有条目列表构造工作窗口（冷恢复或重建场景）。
    #[must_use]
    pub fn from_conversations(conversations: Vec<ConversationItem>) -> Self {
        Self { conversations }
    }

    /// 拆出底层条目列表。
    #[must_use]
    pub fn into_conversations(self) -> Vec<ConversationItem> {
        self.conversations
    }

    /// 返回只读条目切片。
    #[must_use]
    pub fn conversations(&self) -> &[ConversationItem] {
        &self.conversations
    }

    /// 返回可变条目切片（供原地占位替换等精确修改场景使用）。
    #[must_use]
    pub fn conversations_mut(&mut self) -> &mut [ConversationItem] {
        &mut self.conversations
    }

    /// 返回当前条目数量。
    #[must_use]
    pub fn len(&self) -> usize {
        self.conversations.len()
    }

    /// 当前工作窗口是否为空。
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.conversations.is_empty()
    }

    /// 向尾部追加单个条目。
    pub fn push(&mut self, item: ConversationItem) {
        self.conversations.push(item);
    }

    /// 向尾部批量追加条目。
    pub fn extend(&mut self, items: impl IntoIterator<Item = ConversationItem>) {
        self.conversations.extend(items);
    }

    /// 弹出尾部条目。
    pub fn pop(&mut self) -> Option<ConversationItem> {
        self.conversations.pop()
    }

    /// 返回尾部条目只读引用。
    #[must_use]
    pub fn last(&self) -> Option<&ConversationItem> {
        self.conversations.last()
    }

    /// 返回尾部条目可变引用。
    #[must_use]
    pub fn last_mut(&mut self) -> Option<&mut ConversationItem> {
        self.conversations.last_mut()
    }

    /// 截断至前 `len` 条。
    pub fn truncate(&mut self, len: usize) {
        self.conversations.truncate(len);
    }

    /// 清空全部条目。
    pub fn clear(&mut self) {
        self.conversations.clear();
    }

    /// 显式分叉出独立上下文副本。
    #[must_use]
    pub fn fork(&self) -> Self {
        Self {
            conversations: self.conversations.clone(),
        }
    }

    /// 原地剥离全部图片，返回其中曾携带的 URL 列表。
    pub fn strip_images(&mut self) -> Vec<MediaUrl> {
        strip_all_images(&mut self.conversations)
    }

    /// 原地剥离指定 URL 匹配的图片，返回剥离数量。
    pub fn strip_images_by_url(&mut self, urls: &[MediaUrl]) -> usize {
        strip_images_by_url(&mut self.conversations, urls)
    }
}
