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

use std::collections::HashSet;
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::anthropic::{ImageSource as AnthropicImageSource, MessagesContentBlock};
use crate::basic_types::{ContentBlock, ImageSource, ToolExecOutput};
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

const LINEAR_URL_THRESHOLD: usize = 8;
const MAX_STRIP_RECURSION_DEPTH: usize = 16;

/// 会话上下文中的一等强类型条目。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ConversationItem {
    System(SystemItem),
    User(UserItem),
    Assistant(AssistantItem),
    ToolResult(ToolResultItem),
    BackendToolCall(BackendToolCallItem),
    Reasoning(ReasoningItem),
    ResponsesOutput(ResponsesOutputHistory),
    MessagesPause(MessagesPauseHistory),
    Compaction(CompactionItem),
}

impl ConversationItem {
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

    #[must_use]
    pub fn synthetic_reason(&self) -> Option<SyntheticReason> {
        match self {
            Self::System(item) => Some(item.synthetic_reason),
            Self::User(item) => Some(item.synthetic_reason),
            _ => None,
        }
    }

    #[must_use]
    pub fn is_human_user_turn(&self) -> bool {
        matches!(self, Self::User(i) if i.synthetic_reason.is_human())
    }
    #[must_use]
    pub fn is_primary_system_turn(&self) -> bool {
        matches!(self, Self::System(i) if i.synthetic_reason.is_primary())
    }
    #[must_use]
    pub fn is_compaction(&self) -> bool {
        matches!(self, Self::Compaction(_))
    }

    #[must_use]
    pub fn working_directory_switch_generation(&self) -> Option<u64> {
        match self {
            Self::User(i) if i.synthetic_reason == SyntheticReason::WorkingDirectorySwitch => {
                i.cwd_generation
            }
            _ => None,
        }
    }

    #[must_use]
    pub fn text_content(&self) -> String {
        match self {
            Self::System(i) => i.as_str().to_owned(),
            Self::User(i) => i.text_content(),
            Self::Assistant(i) => i.text_content(),
            Self::ToolResult(i) => i.text_content(),
            Self::BackendToolCall(i) => i.text_summary(),
            Self::Reasoning(i) => i.text_content(),
            Self::ResponsesOutput(i) => i.text_content(),
            Self::MessagesPause(i) => i.text_content(),
            Self::Compaction(i) => i.text_summary().unwrap_or_default().to_owned(),
        }
    }
}

enum UrlMatcher<'a> {
    All,
    Linear(&'a [MediaUrl]),
    Set(HashSet<&'a str>),
}

impl<'a> UrlMatcher<'a> {
    fn for_urls(urls: &'a [MediaUrl]) -> Self {
        if urls.len() <= LINEAR_URL_THRESHOLD {
            Self::Linear(urls)
        } else {
            Self::Set(urls.iter().map(MediaUrl::as_str).collect())
        }
    }

    fn matches_url(&self, url: &str) -> bool {
        match self {
            Self::All => true,
            Self::Linear(targets) => targets.iter().any(|t| t.as_str() == url),
            Self::Set(targets) => targets.contains(url),
        }
    }

    fn matches(&self, source: &ImageSource) -> bool {
        match self {
            Self::All => true,
            _ => matches!(source, ImageSource::Url(u) if self.matches_url(u.as_str())),
        }
    }

    fn matches_anthropic(&self, source: &AnthropicImageSource) -> bool {
        match self {
            Self::All => true,
            _ => {
                matches!(source, AnthropicImageSource::Url { url } if self.matches_url(url.as_str()))
            }
        }
    }
}

struct StripCollector<'a> {
    count: usize,
    urls: Option<&'a mut Vec<MediaUrl>>,
    placeholder: Option<Arc<str>>,
}

impl StripCollector<'_> {
    fn placeholder(&mut self) -> Arc<str> {
        Arc::clone(
            self.placeholder
                .get_or_insert_with(|| Arc::from(IMAGE_STRIP_PLACEHOLDER)),
        )
    }

    fn record_source(&mut self, source: &ImageSource) {
        self.count += 1;
        if let (Some(urls), ImageSource::Url(url)) = (&mut self.urls, source) {
            urls.push(url.clone());
        }
    }

    fn record_anthropic(&mut self, source: &AnthropicImageSource) {
        self.count += 1;
        if let (Some(urls), AnthropicImageSource::Url { url }) = (&mut self.urls, source)
            && let Ok(media_url) = MediaUrl::try_new(Arc::<str>::from(url.as_str()))
        {
            urls.push(media_url);
        }
    }
}

/// 剥离指定 URL 集合匹配的图片；返回剥离数量（原地修改切片，不增删 `ConversationItem`）。
pub fn strip_images_by_url(items: &mut [ConversationItem], urls: &[MediaUrl]) -> usize {
    if urls.is_empty() {
        return 0;
    }
    let matcher = UrlMatcher::for_urls(urls);
    let mut collector = StripCollector {
        count: 0,
        urls: None,
        placeholder: None,
    };
    strip_images_recursive(items, &matcher, &mut collector, 0);
    collector.count
}

/// 剥离切片中的全部图片（含 URL、Base64 与 FileId）；返回其中携带的 URL 列表。
pub fn strip_all_images(items: &mut [ConversationItem]) -> Vec<MediaUrl> {
    let mut stripped_urls = Vec::new();
    let mut collector = StripCollector {
        count: 0,
        urls: Some(&mut stripped_urls),
        placeholder: None,
    };
    strip_images_recursive(items, &UrlMatcher::All, &mut collector, 0);
    stripped_urls
}

fn strip_messages_blocks(
    blocks: &mut Arc<[MessagesContentBlock]>,
    matcher: &UrlMatcher<'_>,
    collector: &mut StripCollector<'_>,
) {
    if !blocks.iter().any(
        |b| matches!(b, MessagesContentBlock::Image(img) if matcher.matches_anthropic(&img.source)),
    ) {
        return;
    }
    let mut kept = Vec::with_capacity(blocks.len());
    for block in blocks.iter() {
        if let MessagesContentBlock::Image(img) = block
            && matcher.matches_anthropic(&img.source)
        {
            collector.record_anthropic(&img.source);
            continue;
        }
        kept.push(block.clone());
    }
    *blocks = Arc::from(kept);
}

fn strip_images_recursive(
    items: &mut [ConversationItem],
    matcher: &UrlMatcher<'_>,
    collector: &mut StripCollector<'_>,
    depth: usize,
) {
    for item in items {
        match item {
            ConversationItem::User(user) => {
                for part in &mut user.prompt.content {
                    if let PromptContent::Image(img) = part
                        && matcher.matches(&img.source)
                    {
                        collector.record_source(&img.source);
                        *part = PromptContent::text(collector.placeholder());
                    }
                }
            }
            ConversationItem::ToolResult(res) => {
                let before_count = collector.count;
                res.content.retain(|part| match part {
                    ToolExecOutput::Image(img) if matcher.matches(&img.source) => {
                        collector.record_source(&img.source);
                        false
                    }
                    _ => true,
                });
                if collector.count > before_count && res.content.is_empty() {
                    res.content
                        .push(ToolExecOutput::text(collector.placeholder(), None));
                }
            }
            ConversationItem::Assistant(asst) => {
                asst.content.retain(|b| match b {
                    ContentBlock::Image(img) if matcher.matches(&img.source) => {
                        collector.record_source(&img.source);
                        false
                    }
                    _ => true,
                });
                if let Some(blocks) = asst.messages_content.as_mut() {
                    strip_messages_blocks(blocks, matcher, collector);
                }
            }
            ConversationItem::MessagesPause(pause) => {
                strip_messages_blocks(&mut pause.content, matcher, collector)
            }
            ConversationItem::ResponsesOutput(hist) if depth < MAX_STRIP_RECURSION_DEPTH => {
                strip_images_recursive(&mut hist.items, matcher, collector, depth + 1);
            }
            _ => {}
        }
    }
}

/// 会话工作上下文窗口（严禁派生 `Clone`，需要分支副本时显式调用 [`Context::fork`]）。
#[derive(Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Context {
    conversations: Vec<ConversationItem>,
}

impl Context {
    #[must_use]
    pub fn new() -> Self {
        Self {
            conversations: Vec::new(),
        }
    }
    #[must_use]
    pub fn with_capacity(capacity: usize) -> Self {
        Self {
            conversations: Vec::with_capacity(capacity),
        }
    }
    #[must_use]
    pub fn from_conversations(conversations: Vec<ConversationItem>) -> Self {
        Self { conversations }
    }
    #[must_use]
    pub fn into_conversations(self) -> Vec<ConversationItem> {
        self.conversations
    }
    #[must_use]
    pub fn conversations(&self) -> &[ConversationItem] {
        &self.conversations
    }
    #[must_use]
    pub fn conversations_mut(&mut self) -> &mut [ConversationItem] {
        &mut self.conversations
    }
    #[must_use]
    pub fn len(&self) -> usize {
        self.conversations.len()
    }
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.conversations.is_empty()
    }
    pub fn push(&mut self, item: ConversationItem) {
        self.conversations.push(item);
    }
    pub fn extend(&mut self, items: impl IntoIterator<Item = ConversationItem>) {
        self.conversations.extend(items);
    }
    pub fn pop(&mut self) -> Option<ConversationItem> {
        self.conversations.pop()
    }
    #[must_use]
    pub fn last(&self) -> Option<&ConversationItem> {
        self.conversations.last()
    }
    #[must_use]
    pub fn last_mut(&mut self) -> Option<&mut ConversationItem> {
        self.conversations.last_mut()
    }
    pub fn truncate(&mut self, len: usize) {
        self.conversations.truncate(len);
    }
    pub fn clear(&mut self) {
        self.conversations.clear();
    }
    #[must_use]
    pub fn fork(&self) -> Self {
        Self {
            conversations: self.conversations.clone(),
        }
    }
    pub fn strip_images(&mut self) -> Vec<MediaUrl> {
        strip_all_images(&mut self.conversations)
    }
    pub fn strip_images_by_url(&mut self, urls: &[MediaUrl]) -> usize {
        strip_images_by_url(&mut self.conversations, urls)
    }
}
