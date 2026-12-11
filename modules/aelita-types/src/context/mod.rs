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

use aelita_protocol::anthropic::types::content::{
    ContentBlock as AnthropicContentBlock, ImageSource as AnthropicImageSource,
};
use serde::{Deserialize, Serialize};

use crate::basic_types::{ContentBlock, ImageSource, ToolExecOutput};
use crate::id::{MediaUrl, ToolCallId};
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
            Self::Linear(_) | Self::Set(_) => match source {
                ImageSource::Url(url) => self.matches_url(url.as_str()),
                ImageSource::Base64(_) | ImageSource::FileId(_) => {
                    // 按 URL 剥离时不匹配内联 Base64 与文件 ID 图片。
                    false
                }
            },
        }
    }

    fn matches_anthropic(&self, source: &AnthropicImageSource) -> bool {
        match self {
            Self::All => true,
            Self::Linear(_) | Self::Set(_) => match source {
                AnthropicImageSource::Url { url } => self.matches_url(url.as_str()),
                AnthropicImageSource::Base64 { .. }
                | AnthropicImageSource::File { .. }
                | AnthropicImageSource::Unknown => {
                    // 按 URL 剥离时不匹配 Base64、文件 ID 与未知图片来源。
                    false
                }
            },
        }
    }
}

/// 单趟图片剥离结果（数量与去重后的 URL 列表同趟产出，避免调用方二次全量遍历）。
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct StripImagesOutcome {
    pub count: usize,
    pub urls: Vec<MediaUrl>,
}

struct StripCollector<'a> {
    count: usize,
    urls: &'a mut Vec<MediaUrl>,
    seen_urls: HashSet<MediaUrl>,
    placeholder: Option<Arc<str>>,
}

impl StripCollector<'_> {
    fn placeholder(&mut self) -> Arc<str> {
        Arc::clone(
            self.placeholder
                .get_or_insert_with(|| Arc::from(IMAGE_STRIP_PLACEHOLDER)),
        )
    }

    fn push_unique_url(&mut self, url: MediaUrl) {
        if self.urls.len() <= LINEAR_URL_THRESHOLD {
            if self.urls.iter().any(|existing| existing == &url) {
                return;
            }
            if self.urls.len() == LINEAR_URL_THRESHOLD {
                self.seen_urls.extend(self.urls.iter().cloned());
                self.seen_urls.insert(url.clone());
            }
            self.urls.push(url);
        } else if self.seen_urls.insert(url.clone()) {
            self.urls.push(url);
        }
    }

    fn record_source(&mut self, source: &ImageSource) {
        self.count += 1;
        match source {
            ImageSource::Url(url) => self.push_unique_url(url.clone()),
            ImageSource::Base64(_) | ImageSource::FileId(_) => {
                // 非 URL 图片仅计入剥离总数。
            }
        }
    }

    fn record_anthropic(&mut self, source: &AnthropicImageSource) {
        self.count += 1;
        match source {
            AnthropicImageSource::Url { url } => {
                if !url.trim().is_empty() {
                    match MediaUrl::try_new(Arc::<str>::from(url.as_str())) {
                        Ok(media_url) => self.push_unique_url(media_url),
                        Err(_) => {
                            // 非法 URL 无法构造 MediaUrl，仅计入剥离总数。
                        }
                    }
                }
            }
            AnthropicImageSource::Base64 { .. }
            | AnthropicImageSource::File { .. }
            | AnthropicImageSource::Unknown => {
                // 非 URL 图片仅计入剥离总数。
            }
        }
    }
}

/// 剥离指定 URL 集合匹配的图片；同趟返回剥离数量与去重后的命中 URL 列表。
pub fn strip_images_by_url(items: &mut [ConversationItem], urls: &[MediaUrl]) -> StripImagesOutcome {
    if urls.is_empty() {
        return StripImagesOutcome::default();
    }
    let matcher = UrlMatcher::for_urls(urls);
    let mut stripped_urls = Vec::new();
    let mut collector = StripCollector {
        count: 0,
        urls: &mut stripped_urls,
        seen_urls: HashSet::new(),
        placeholder: None,
    };
    strip_images_recursive(items, &matcher, &mut collector, 0);
    StripImagesOutcome {
        count: collector.count,
        urls: stripped_urls,
    }
}

/// 剥离切片中的全部图片（含 URL、Base64 与 FileId）；同趟返回剥离数量与去重后的 URL 列表。
pub fn strip_all_images(items: &mut [ConversationItem]) -> StripImagesOutcome {
    let mut stripped_urls = Vec::new();
    let mut collector = StripCollector {
        count: 0,
        urls: &mut stripped_urls,
        seen_urls: HashSet::new(),
        placeholder: None,
    };
    strip_images_recursive(items, &UrlMatcher::All, &mut collector, 0);
    StripImagesOutcome {
        count: collector.count,
        urls: stripped_urls,
    }
}

fn is_matching_anthropic_image(block: &AnthropicContentBlock, matcher: &UrlMatcher<'_>) -> bool {
    match block {
        AnthropicContentBlock::Image(img) => matcher.matches_anthropic(&img.source),
        AnthropicContentBlock::Text(_)
        | AnthropicContentBlock::Thinking(_)
        | AnthropicContentBlock::RedactedThinking(_)
        | AnthropicContentBlock::ToolUse(_)
        | AnthropicContentBlock::ServerToolUse(_)
        | AnthropicContentBlock::WebSearchToolResult(_)
        | AnthropicContentBlock::WebFetchToolResult(_)
        | AnthropicContentBlock::CodeExecutionToolResult(_)
        | AnthropicContentBlock::BashCodeExecutionToolResult(_)
        | AnthropicContentBlock::TextEditorCodeExecutionToolResult(_)
        | AnthropicContentBlock::ToolSearchToolResult(_)
        | AnthropicContentBlock::ContainerUpload(_)
        | AnthropicContentBlock::AdvisorToolResult(_)
        | AnthropicContentBlock::McpToolUse(_)
        | AnthropicContentBlock::McpToolResult(_)
        | AnthropicContentBlock::McpToolListing(_)
        | AnthropicContentBlock::Compaction(_)
        | AnthropicContentBlock::Fallback(_)
        | AnthropicContentBlock::Unknown => {
            // 非图片内容块不参与图片剥离与计数。
            false
        }
    }
}

fn strip_messages_blocks(
    blocks: &mut Arc<[AnthropicContentBlock]>,
    matcher: &UrlMatcher<'_>,
    collector: &mut StripCollector<'_>,
) {
    if !blocks
        .iter()
        .any(|block| is_matching_anthropic_image(block, matcher))
    {
        return;
    }
    let mut kept = Vec::with_capacity(blocks.len());
    for block in blocks.iter() {
        match block {
            AnthropicContentBlock::Image(img) if matcher.matches_anthropic(&img.source) => {
                collector.record_anthropic(&img.source);
            }
            AnthropicContentBlock::Image(_)
            | AnthropicContentBlock::Text(_)
            | AnthropicContentBlock::Thinking(_)
            | AnthropicContentBlock::RedactedThinking(_)
            | AnthropicContentBlock::ToolUse(_)
            | AnthropicContentBlock::ServerToolUse(_)
            | AnthropicContentBlock::WebSearchToolResult(_)
            | AnthropicContentBlock::WebFetchToolResult(_)
            | AnthropicContentBlock::CodeExecutionToolResult(_)
            | AnthropicContentBlock::BashCodeExecutionToolResult(_)
            | AnthropicContentBlock::TextEditorCodeExecutionToolResult(_)
            | AnthropicContentBlock::ToolSearchToolResult(_)
            | AnthropicContentBlock::ContainerUpload(_)
            | AnthropicContentBlock::AdvisorToolResult(_)
            | AnthropicContentBlock::McpToolUse(_)
            | AnthropicContentBlock::McpToolResult(_)
            | AnthropicContentBlock::McpToolListing(_)
            | AnthropicContentBlock::Compaction(_)
            | AnthropicContentBlock::Fallback(_)
            | AnthropicContentBlock::Unknown => kept.push(block.clone()),
        }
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
                asst.content.retain(|block| match block {
                    ContentBlock::Image(img) if matcher.matches(&img.source) => {
                        collector.record_source(&img.source);
                        false
                    }
                    ContentBlock::Image(_)
                    | ContentBlock::Text(_)
                    | ContentBlock::Audio(_)
                    | ContentBlock::Video(_)
                    | ContentBlock::File(_)
                    | ContentBlock::Thinking(_)
                    | ContentBlock::RedactedThinking(_)
                    | ContentBlock::ToolUse(_)
                    | ContentBlock::ToolResult(_)
                    | ContentBlock::Refusal(_)
                    | ContentBlock::Compaction(_) => {
                        // 非目标图片或非图片内容块保持原样。
                        true
                    }
                });
                match asst.messages_content.as_mut() {
                    Some(blocks) => strip_messages_blocks(blocks, matcher, collector),
                    None => {
                        // 无 Anthropic 原生内容块时无需额外剥离。
                    }
                }
            }
            ConversationItem::MessagesPause(pause) => {
                strip_messages_blocks(&mut pause.content, matcher, collector);
            }
            ConversationItem::ResponsesOutput(hist) if depth < MAX_STRIP_RECURSION_DEPTH => {
                strip_images_recursive(&mut hist.items, matcher, collector, depth + 1);
            }
            _ => {}
        }
    }
}

#[must_use]
fn count_tool_result_images(res: &ToolResultItem) -> usize {
    res.content
        .iter()
        .filter(|part| matches!(part, ToolExecOutput::Image(_)))
        .count()
}

#[must_use]
fn count_item_images(item: &ConversationItem, depth: usize) -> usize {
    match item {
        ConversationItem::User(user) => user
            .prompt
            .content
            .iter()
            .filter(|part| matches!(part, PromptContent::Image(_)))
            .count(),
        ConversationItem::ToolResult(res) => count_tool_result_images(res),
        ConversationItem::Assistant(asst) => {
            let content_count = asst
                .content
                .iter()
                .filter(|block| match block {
                    ContentBlock::Image(_) => true,
                    ContentBlock::Text(_)
                    | ContentBlock::Audio(_)
                    | ContentBlock::Video(_)
                    | ContentBlock::File(_)
                    | ContentBlock::Thinking(_)
                    | ContentBlock::RedactedThinking(_)
                    | ContentBlock::ToolUse(_)
                    | ContentBlock::ToolResult(_)
                    | ContentBlock::Refusal(_)
                    | ContentBlock::Compaction(_) => {
                        // 非图片内容块不计入图片数。
                        false
                    }
                })
                .count();
            let native_count = match asst.messages_content.as_deref() {
                Some(blocks) => blocks
                    .iter()
                    .filter(|block| is_matching_anthropic_image(block, &UrlMatcher::All))
                    .count(),
                None => {
                    // 无 Anthropic 原生内容块。
                    0
                }
            };
            content_count.saturating_add(native_count)
        }
        ConversationItem::MessagesPause(pause) => pause
            .content
            .iter()
            .filter(|block| is_matching_anthropic_image(block, &UrlMatcher::All))
            .count(),
        ConversationItem::ResponsesOutput(hist) if depth < MAX_STRIP_RECURSION_DEPTH => hist
            .items
            .iter()
            .fold(0_usize, |acc, child| {
                acc.saturating_add(count_item_images(child, depth + 1))
            }),
        _ => 0,
    }
}

#[must_use]
fn is_native_only_compaction(item: &ConversationItem) -> bool {
    matches!(
        item,
        ConversationItem::Compaction(c) if c.summary.is_none() && c.native.is_some()
    )
}

#[must_use]
fn pending_history_transition(item: &ConversationItem) -> Option<bool> {
    match item {
        ConversationItem::User(u) if u.synthetic_reason.is_context_ambient() => None,
        ConversationItem::User(_)
        | ConversationItem::ToolResult(_)
        | ConversationItem::MessagesPause(_) => Some(true),
        _ => Some(false),
    }
}

#[derive(Debug, Default, Clone)]
struct ContextIndex {
    append_epoch: u64,
    stale: bool,
    image_count: usize,
    cwd_generation: Option<u64>,
    last_compaction_index: Option<usize>,
    has_pending_history: bool,
    native_only_compaction_indices: Vec<usize>,
}

impl ContextIndex {
    fn from_slice(items: &[ConversationItem], append_epoch: u64) -> Self {
        let mut idx = Self {
            append_epoch,
            ..Self::default()
        };
        for (pos, item) in items.iter().enumerate() {
            idx.record_push(pos, item);
        }
        idx
    }

    fn record_push(&mut self, pos: usize, item: &ConversationItem) {
        if self.stale {
            return;
        }
        self.image_count = self.image_count.saturating_add(count_item_images(item, 0));
        if let Some(generation) = item.working_directory_switch_generation() {
            self.cwd_generation = Some(generation);
        }
        if item.is_compaction() {
            self.last_compaction_index = Some(pos);
            if is_native_only_compaction(item) {
                self.native_only_compaction_indices.push(pos);
            }
        }
        if let Some(pending) = pending_history_transition(item) {
            self.has_pending_history = pending;
        }
    }

    fn mark_stale(&mut self) {
        self.append_epoch = self.append_epoch.saturating_add(1);
        self.stale = true;
    }

    fn clear(&mut self) {
        self.append_epoch = self.append_epoch.saturating_add(1);
        self.stale = false;
        self.image_count = 0;
        self.cwd_generation = None;
        self.last_compaction_index = None;
        self.has_pending_history = false;
        self.native_only_compaction_indices.clear();
    }
}

#[derive(Deserialize)]
struct ContextWire {
    conversations: Vec<ConversationItem>,
}

impl From<ContextWire> for Context {
    fn from(wire: ContextWire) -> Self {
        Self::from_conversations(wire.conversations)
    }
}

/// 会话工作上下文窗口（严禁派生 `Clone`，需要分支副本时显式调用 [`Context::fork`]）。
#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(from = "ContextWire")]
pub struct Context {
    conversations: Vec<ConversationItem>,
    #[serde(skip)]
    index: ContextIndex,
}

impl PartialEq for Context {
    fn eq(&self, other: &Self) -> bool {
        self.conversations == other.conversations
    }
}

impl Context {
    #[must_use]
    pub fn new() -> Self {
        Self {
            conversations: Vec::new(),
            index: ContextIndex::default(),
        }
    }
    #[must_use]
    pub fn with_capacity(capacity: usize) -> Self {
        Self {
            conversations: Vec::with_capacity(capacity),
            index: ContextIndex::default(),
        }
    }
    #[must_use]
    pub fn from_conversations(conversations: Vec<ConversationItem>) -> Self {
        let index = ContextIndex::from_slice(&conversations, 0);
        Self {
            conversations,
            index,
        }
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
        self.index.mark_stale();
        &mut self.conversations
    }
    pub fn rebuild_index(&mut self) {
        self.index = ContextIndex::from_slice(&self.conversations, self.index.append_epoch);
    }
    #[must_use]
    pub fn append_epoch(&self) -> u64 {
        self.index.append_epoch
    }
    #[must_use]
    pub fn image_count(&self) -> usize {
        if self.index.stale {
            self.conversations.iter().fold(0_usize, |acc, item| {
                acc.saturating_add(count_item_images(item, 0))
            })
        } else {
            self.index.image_count
        }
    }
    #[must_use]
    pub fn has_images(&self) -> bool {
        self.image_count() > 0
    }
    #[must_use]
    pub fn cwd_generation(&self) -> Option<u64> {
        if self.index.stale {
            self.conversations
                .iter()
                .rev()
                .find_map(ConversationItem::working_directory_switch_generation)
        } else {
            self.index.cwd_generation
        }
    }
    #[must_use]
    pub fn last_compaction_index(&self) -> Option<usize> {
        if self.index.stale {
            self.conversations
                .iter()
                .rposition(ConversationItem::is_compaction)
        } else {
            self.index.last_compaction_index
        }
    }
    #[must_use]
    pub fn has_pending_history(&self) -> bool {
        if self.index.stale {
            self.conversations
                .iter()
                .rev()
                .find_map(pending_history_transition)
                .unwrap_or(false)
        } else {
            self.index.has_pending_history
        }
    }
    /// 查找首个无摘要的原生压缩条目（`index` 新鲜时仅访问原生压缩索引，无全量扫描）。
    #[must_use]
    pub fn find_native_only_compaction<T>(
        &self,
        mut f: impl FnMut(&CompactionItem) -> Option<T>,
    ) -> Option<T> {
        if self.index.stale {
            return self.conversations.iter().find_map(|item| match item {
                ConversationItem::Compaction(c) if c.summary.is_none() && c.native.is_some() => {
                    f(c)
                }
                _ => None,
            });
        }
        for &pos in &self.index.native_only_compaction_indices {
            if let Some(ConversationItem::Compaction(c)) = self.conversations.get(pos)
                && let Some(found) = f(c)
            {
                return Some(found);
            }
        }
        None
    }
    /// 替换最近一条匹配 `target_id` 的 `ToolResult`（原地增量更新图片计数，不令索引失效）。
    pub fn replace_tool_result(
        &mut self,
        target_id: &ToolCallId,
        replacement: ToolResultItem,
    ) -> bool {
        let Some(slot) = self
            .conversations
            .iter_mut()
            .rev()
            .find_map(|item| match item {
                ConversationItem::ToolResult(tr) if &tr.tool_call_id == target_id => Some(tr),
                _ => None,
            })
        else {
            return false;
        };
        if !self.index.stale {
            let old_imgs = count_tool_result_images(slot);
            let new_imgs = count_tool_result_images(&replacement);
            self.index.image_count = self
                .index
                .image_count
                .saturating_sub(old_imgs)
                .saturating_add(new_imgs);
        }
        self.index.append_epoch = self.index.append_epoch.saturating_add(1);
        *slot = replacement;
        true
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
        let pos = self.conversations.len();
        self.index.record_push(pos, &item);
        self.conversations.push(item);
    }
    pub fn extend(&mut self, items: impl IntoIterator<Item = ConversationItem>) {
        let iter = items.into_iter();
        let (lower, _) = iter.size_hint();
        self.conversations.reserve(lower);
        for item in iter {
            self.push(item);
        }
    }
    pub fn pop(&mut self) -> Option<ConversationItem> {
        let removed = self.conversations.pop()?;
        let next_epoch = self.index.append_epoch.saturating_add(1);
        if self.index.stale {
            self.index.append_epoch = next_epoch;
            return Some(removed);
        }
        self.index.append_epoch = next_epoch;
        self.index.image_count = self
            .index
            .image_count
            .saturating_sub(count_item_images(&removed, 0));
        let new_len = self.conversations.len();
        if removed.working_directory_switch_generation().is_some() {
            self.index.cwd_generation = self
                .conversations
                .iter()
                .rev()
                .find_map(ConversationItem::working_directory_switch_generation);
        }
        if self.index.last_compaction_index == Some(new_len) {
            self.index.last_compaction_index = self
                .conversations
                .iter()
                .rposition(ConversationItem::is_compaction);
        }
        if self.index.native_only_compaction_indices.last() == Some(&new_len) {
            self.index.native_only_compaction_indices.pop();
        }
        if pending_history_transition(&removed).is_some() {
            self.index.has_pending_history = self
                .conversations
                .iter()
                .rev()
                .find_map(pending_history_transition)
                .unwrap_or(false);
        }
        Some(removed)
    }
    #[must_use]
    pub fn last(&self) -> Option<&ConversationItem> {
        self.conversations.last()
    }
    #[must_use]
    pub fn last_mut(&mut self) -> Option<&mut ConversationItem> {
        self.index.mark_stale();
        self.conversations.last_mut()
    }
    pub fn truncate(&mut self, len: usize) {
        if len >= self.conversations.len() {
            return;
        }
        self.conversations.truncate(len);
        let next_epoch = self.index.append_epoch.saturating_add(1);
        if len == 0 {
            self.index.clear();
        } else {
            self.index = ContextIndex::from_slice(&self.conversations, next_epoch);
        }
    }
    pub fn clear(&mut self) {
        self.conversations.clear();
        self.index.clear();
    }
    #[must_use]
    pub fn fork(&self) -> Self {
        Self {
            conversations: self.conversations.clone(),
            index: self.index.clone(),
        }
    }
    pub fn strip_images(&mut self) -> StripImagesOutcome {
        if !self.index.stale && self.index.image_count == 0 {
            return StripImagesOutcome::default();
        }
        let outcome = strip_all_images(&mut self.conversations);
        if outcome.count > 0 {
            self.index.append_epoch = self.index.append_epoch.saturating_add(1);
            if !self.index.stale {
                self.index.image_count = self.index.image_count.saturating_sub(outcome.count);
            }
        }
        outcome
    }
    pub fn strip_images_by_url(&mut self, urls: &[MediaUrl]) -> StripImagesOutcome {
        if urls.is_empty() || (!self.index.stale && self.index.image_count == 0) {
            return StripImagesOutcome::default();
        }
        let outcome = strip_images_by_url(&mut self.conversations, urls);
        if outcome.count > 0 {
            self.index.append_epoch = self.index.append_epoch.saturating_add(1);
            if !self.index.stale {
                self.index.image_count = self.index.image_count.saturating_sub(outcome.count);
            }
        }
        outcome
    }
}
