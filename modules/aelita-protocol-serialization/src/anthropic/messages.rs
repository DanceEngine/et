//! Anthropic Messages 同角色合并分组与三趟零拷贝消息序列化。

use aelita_types::anthropic::{CacheControl, MessagesContentBlock};
use aelita_types::basic_types::{ContentBlock, Image, ToolExecOutput};
use aelita_types::context::{AssistantItem, ConversationItem, ReasoningItem};
use aelita_types::id::EndpointUrl;
use aelita_types::prompt::PromptContent;
use aelita_types::protocol::ApiProtocol;
use serde::{Serialize, Serializer, ser::SerializeSeq};

use crate::common::{
    BackendToolSummaryView, CompactionResolution, FlatItemIter, non_blank, resolve_compaction,
};

use super::blocks::{
    BackendToolTextBlockView, ContentBlockView, DocumentParts, DocumentSourceView, ImageSourceView,
    TextWire, classify_thinking,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AnthropicRole {
    User,
    Assistant,
}

impl AnthropicRole {
    const fn as_str(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Assistant => "assistant",
        }
    }
}

#[derive(Clone, Copy)]
struct RunMeta {
    has_tool_results: bool,
    has_user_or_summary: bool,
    has_error_images: bool,
}

impl RunMeta {
    const EMPTY: Self = Self {
        has_tool_results: false,
        has_user_or_summary: false,
        has_error_images: false,
    };

    fn record_user_item(&mut self, item: &ConversationItem) {
        match item {
            ConversationItem::ToolResult(tr) => {
                self.has_tool_results = true;
                if tr.is_error
                    && !self.has_error_images
                    && tr
                        .content
                        .iter()
                        .any(|o| matches!(o, ToolExecOutput::Image(_)))
                {
                    self.has_error_images = true;
                }
            }
            ConversationItem::User(_) | ConversationItem::Compaction(_) => {
                self.has_user_or_summary = true;
            }
            _ => {}
        }
    }
}

pub(super) fn item_produces_anthropic_message(
    item: &ConversationItem,
    endpoint_url: Option<&EndpointUrl>,
) -> bool {
    match item {
        ConversationItem::System(_) | ConversationItem::ResponsesOutput(_) => false,
        ConversationItem::User(user) => user.prompt.content.iter().any(prompt_content_is_sendable),
        ConversationItem::ToolResult(_) | ConversationItem::BackendToolCall(_) => true,
        ConversationItem::Reasoning(reasoning) => reasoning_is_sendable(reasoning),
        ConversationItem::Assistant(assistant) => assistant_is_sendable(assistant, endpoint_url),
        ConversationItem::MessagesPause(pause) => {
            pause.content.iter().any(messages_block_is_sendable)
        }
        ConversationItem::Compaction(compaction) => matches!(
            resolve_compaction(compaction, ApiProtocol::AnthropicMessages, endpoint_url),
            CompactionResolution::NativeAnthropic(_) | CompactionResolution::Summary(_)
        ),
    }
}

pub(super) struct AnthropicMessagesView<'a> {
    pub(super) items: &'a [ConversationItem],
    pub(super) endpoint_url: Option<&'a EndpointUrl>,
}

impl Serialize for AnthropicMessagesView<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut seq = serializer.serialize_seq(None)?;
        let mut iter = FlatItemIter::new(self.items);

        while let Some((role, run_start, run_len, meta)) =
            next_role_run(&mut iter, self.endpoint_url)
        {
            seq.serialize_element(&AnthropicMessageGroupView {
                role: role.as_str(),
                content: AnthropicGroupContentSeq {
                    role,
                    start: run_start,
                    len: run_len,
                    meta,
                    endpoint_url: self.endpoint_url,
                },
            })?;
        }
        seq.end()
    }
}

fn next_role_run<'a>(
    iter: &mut FlatItemIter<'a>,
    endpoint_url: Option<&'a EndpointUrl>,
) -> Option<(AnthropicRole, FlatItemIter<'a>, usize, RunMeta)> {
    loop {
        let (checkpoint, item) = iter.next_with_checkpoint()?;
        let Some(role) = item_anthropic_role(item, iter.clone(), endpoint_url) else {
            continue;
        };
        let mut meta = RunMeta::EMPTY;
        if role == AnthropicRole::User {
            meta.record_user_item(item);
        }
        let mut count = 1usize;
        while let Some((next_cp, next_item)) = iter.next_with_checkpoint() {
            match item_anthropic_role(next_item, iter.clone(), endpoint_url) {
                Some(next_role) if next_role != role => {
                    *iter = next_cp;
                    break;
                }
                Some(AnthropicRole::User) => {
                    meta.record_user_item(next_item);
                    count += 1;
                }
                Some(AnthropicRole::Assistant) | None => count += 1,
            }
        }
        return Some((role, checkpoint, count, meta));
    }
}

fn item_anthropic_role(
    item: &ConversationItem,
    following: FlatItemIter<'_>,
    endpoint_url: Option<&EndpointUrl>,
) -> Option<AnthropicRole> {
    match item {
        ConversationItem::System(_) | ConversationItem::ResponsesOutput(_) => None,
        ConversationItem::User(user) => user
            .prompt
            .content
            .iter()
            .any(prompt_content_is_sendable)
            .then_some(AnthropicRole::User),
        ConversationItem::ToolResult(_) => Some(AnthropicRole::User),
        ConversationItem::Reasoning(reasoning) => {
            if preceding_reasoning_covered_by_messages_content(following) {
                return None;
            }
            reasoning_is_sendable(reasoning).then_some(AnthropicRole::Assistant)
        }
        ConversationItem::Assistant(assistant) => {
            assistant_is_sendable(assistant, endpoint_url).then_some(AnthropicRole::Assistant)
        }
        ConversationItem::MessagesPause(pause) => pause
            .content
            .iter()
            .any(messages_block_is_sendable)
            .then_some(AnthropicRole::Assistant),
        ConversationItem::BackendToolCall(_) => Some(AnthropicRole::Assistant),
        ConversationItem::Compaction(compaction) => {
            match resolve_compaction(compaction, ApiProtocol::AnthropicMessages, endpoint_url) {
                CompactionResolution::NativeAnthropic(_) => Some(AnthropicRole::Assistant),
                CompactionResolution::Summary(_) => Some(AnthropicRole::User),
                CompactionResolution::NativeResponses(_)
                | CompactionResolution::IncompatibleNative
                | CompactionResolution::Empty => None,
            }
        }
    }
}

fn preceding_reasoning_covered_by_messages_content(following: FlatItemIter<'_>) -> bool {
    for next in following {
        match next {
            ConversationItem::Reasoning(_) => {}
            ConversationItem::Assistant(assistant) => {
                return assistant.messages_content.as_ref().is_some_and(|blocks| {
                    blocks.iter().any(|b| {
                        matches!(
                            b,
                            MessagesContentBlock::Thinking(_)
                                | MessagesContentBlock::RedactedThinking(_)
                        )
                    })
                });
            }
            _ => return false,
        }
    }
    false
}

fn prompt_content_is_sendable(part: &PromptContent) -> bool {
    match part {
        PromptContent::Text(t) => non_blank(&t.text).is_some(),
        PromptContent::Image(_) => true,
        PromptContent::File(file) => DocumentSourceView::from_file(file).is_some(),
        PromptContent::Audio(_) | PromptContent::Video(_) => false,
    }
}

fn reasoning_is_sendable(reasoning: &ReasoningItem) -> bool {
    match reasoning {
        ReasoningItem::Anthropic(block) => {
            classify_thinking(&block.thinking, block.signature.as_deref()).is_some()
        }
        ReasoningItem::AnthropicRedacted(rt) => non_blank(&rt.data).is_some(),
        ReasoningItem::Responses(_) | ReasoningItem::Text { .. } => false,
    }
}

fn messages_block_is_sendable(block: &MessagesContentBlock) -> bool {
    match block {
        MessagesContentBlock::Text(tb) => non_blank(&tb.text).is_some(),
        MessagesContentBlock::Thinking(tb) => {
            classify_thinking(&tb.thinking, tb.signature.as_deref()).is_some()
        }
        MessagesContentBlock::RedactedThinking(rt) => non_blank(&rt.data).is_some(),
        MessagesContentBlock::Image(_) | MessagesContentBlock::Unknown => false,
        _ => true,
    }
}

fn assistant_is_sendable(assistant: &AssistantItem, endpoint_url: Option<&EndpointUrl>) -> bool {
    assistant
        .messages_content
        .as_ref()
        .is_some_and(|blocks| blocks.iter().any(messages_block_is_sendable))
        || assistant
            .content
            .iter()
            .any(|block| ContentBlockView::new(block, false, endpoint_url).is_some())
}

#[derive(Serialize)]
struct AnthropicMessageGroupView<'a> {
    role: &'static str,
    content: AnthropicGroupContentSeq<'a>,
}

struct AnthropicGroupContentSeq<'a> {
    role: AnthropicRole,
    start: FlatItemIter<'a>,
    len: usize,
    meta: RunMeta,
    endpoint_url: Option<&'a EndpointUrl>,
}

impl Serialize for AnthropicGroupContentSeq<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut seq = serializer.serialize_seq(None)?;
        match self.role {
            AnthropicRole::User => {
                serialize_user_group(
                    &mut seq,
                    &self.start,
                    self.len,
                    self.meta,
                    self.endpoint_url,
                )?;
            }
            AnthropicRole::Assistant => {
                serialize_assistant_group(
                    &mut seq,
                    self.start.clone(),
                    self.len,
                    self.endpoint_url,
                )?;
            }
        }
        seq.end()
    }
}

fn serialize_user_group<S: SerializeSeq>(
    seq: &mut S,
    start: &FlatItemIter<'_>,
    len: usize,
    meta: RunMeta,
    endpoint_url: Option<&EndpointUrl>,
) -> Result<(), S::Error> {
    // 第一趟：全部 ToolResult 排在普通 user 内容之前（无工具结果时直接跳过）。
    if meta.has_tool_results {
        for item in start.clone().take(len) {
            if let ConversationItem::ToolResult(tr) = item {
                seq.serialize_element(&ContentBlockView::tool_result(tr))?;
            }
        }
    }
    // 第二趟：普通 user 内容与压缩回退摘要（纯 ToolResult 组时直接跳过）。
    if meta.has_user_or_summary {
        let mut user_blocks = UserPass2Iter::new(start.clone(), len, endpoint_url).peekable();
        while let Some(block) = user_blocks.next() {
            let next_is_text = matches!(user_blocks.peek(), Some(UserPass2Block::Text { .. }));
            match block {
                UserPass2Block::Text {
                    text,
                    cache_control,
                } => {
                    seq.serialize_element(&ContentBlockView::Text {
                        text: TextWire {
                            text,
                            append_seam: next_is_text,
                        },
                        cache_control,
                    })?;
                }
                UserPass2Block::Image(image) => {
                    seq.serialize_element(&ContentBlockView::Image {
                        source: ImageSourceView::new(&image.source),
                        cache_control: image.cache_control.as_ref(),
                    })?;
                }
                UserPass2Block::Document(doc) => {
                    seq.serialize_element(&ContentBlockView::Document {
                        source: doc.source,
                        title: doc.title,
                    })?;
                }
            }
        }
    }
    // 第三趟：失败 ToolResult 内的图片提取到同条 user 消息末尾（无失败图片时直接跳过）。
    if meta.has_error_images {
        for item in start.clone().take(len) {
            if let ConversationItem::ToolResult(tr) = item
                && tr.is_error
            {
                for output in &tr.content {
                    if let ToolExecOutput::Image(image) = output {
                        seq.serialize_element(&ContentBlockView::Image {
                            source: ImageSourceView::new(&image.source),
                            cache_control: image.cache_control.as_ref(),
                        })?;
                    }
                }
            }
        }
    }
    Ok(())
}

fn serialize_assistant_group<S: SerializeSeq>(
    seq: &mut S,
    mut cursor: FlatItemIter<'_>,
    len: usize,
    endpoint_url: Option<&EndpointUrl>,
) -> Result<(), S::Error> {
    let mut reasoning_covered_cache: Option<bool> = None;
    for _ in 0..len {
        let Some(item) = cursor.next() else {
            break;
        };
        match item {
            ConversationItem::Reasoning(reasoning) => {
                let covered = *reasoning_covered_cache
                    .get_or_insert_with(|| preceding_reasoning_covered_by_messages_content(cursor.clone()));
                if !covered {
                    serialize_reasoning_item(seq, reasoning)?;
                }
            }
            ConversationItem::Assistant(assistant) => {
                reasoning_covered_cache = None;
                if let Some(blocks) = assistant.messages_content.as_ref()
                    && blocks.iter().any(messages_block_is_sendable)
                {
                    serialize_native_messages_blocks(seq, blocks)?;
                } else {
                    serialize_assistant_content_blocks(seq, &assistant.content, endpoint_url)?;
                }
            }
            ConversationItem::MessagesPause(pause) => {
                reasoning_covered_cache = None;
                serialize_native_messages_blocks(seq, &pause.content)?;
            }
            ConversationItem::BackendToolCall(btc) => {
                reasoning_covered_cache = None;
                seq.serialize_element(&BackendToolTextBlockView::new(BackendToolSummaryView(btc)))?;
            }
            ConversationItem::Compaction(compaction) => {
                reasoning_covered_cache = None;
                if let CompactionResolution::NativeAnthropic(block) =
                    resolve_compaction(compaction, ApiProtocol::AnthropicMessages, endpoint_url)
                {
                    seq.serialize_element(&ContentBlockView::Compaction(block))?;
                }
            }
            _ => {
                reasoning_covered_cache = None;
            }
        }
    }
    Ok(())
}

fn serialize_reasoning_item<S: SerializeSeq>(
    seq: &mut S,
    reasoning: &ReasoningItem,
) -> Result<(), S::Error> {
    match reasoning {
        ReasoningItem::Anthropic(block) => {
            if let Some(view) = classify_thinking(&block.thinking, block.signature.as_deref()) {
                seq.serialize_element(&view)?;
            }
            Ok(())
        }
        ReasoningItem::AnthropicRedacted(rt) => {
            if let Some(data) = non_blank(&rt.data) {
                seq.serialize_element(&ContentBlockView::RedactedThinking { data })?;
            }
            Ok(())
        }
        ReasoningItem::Responses(_) | ReasoningItem::Text { .. } => Ok(()),
    }
}

fn serialize_native_messages_blocks<S: SerializeSeq>(
    seq: &mut S,
    blocks: &[MessagesContentBlock],
) -> Result<(), S::Error> {
    for block in blocks {
        match block {
            MessagesContentBlock::Text(tb) if non_blank(&tb.text).is_some() => {
                seq.serialize_element(block)?;
            }
            MessagesContentBlock::Thinking(tb) => {
                if let Some(view) = classify_thinking(&tb.thinking, tb.signature.as_deref()) {
                    seq.serialize_element(&view)?;
                }
            }
            MessagesContentBlock::RedactedThinking(rt) if non_blank(&rt.data).is_some() => {
                seq.serialize_element(block)?;
            }
            MessagesContentBlock::Text(_)
            | MessagesContentBlock::RedactedThinking(_)
            | MessagesContentBlock::Image(_)
            | MessagesContentBlock::Unknown => {}
            _ => seq.serialize_element(block)?,
        }
    }
    Ok(())
}

fn serialize_assistant_content_blocks<S: SerializeSeq>(
    seq: &mut S,
    slice: &[ContentBlock],
    endpoint_url: Option<&EndpointUrl>,
) -> Result<(), S::Error> {
    for i in 0..slice.len() {
        let next_is_text = matches!(
            slice.get(i + 1),
            Some(ContentBlock::Text(t)) if non_blank(&t.text).is_some()
        );
        if let Some(view) = ContentBlockView::new(&slice[i], next_is_text, endpoint_url) {
            seq.serialize_element(&view)?;
        }
    }
    Ok(())
}

enum UserPass2Block<'a> {
    Text {
        text: &'a str,
        cache_control: Option<&'a CacheControl>,
    },
    Image(&'a Image),
    Document(DocumentParts<'a>),
}

struct UserPass2Iter<'a> {
    items: FlatItemIter<'a>,
    remaining_items: usize,
    current_parts: &'a [PromptContent],
    part_idx: usize,
    endpoint_url: Option<&'a EndpointUrl>,
}

impl<'a> UserPass2Iter<'a> {
    fn new(
        items: FlatItemIter<'a>,
        remaining_items: usize,
        endpoint_url: Option<&'a EndpointUrl>,
    ) -> Self {
        Self {
            items,
            remaining_items,
            current_parts: &[],
            part_idx: 0,
            endpoint_url,
        }
    }
}

impl<'a> Iterator for UserPass2Iter<'a> {
    type Item = UserPass2Block<'a>;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            if let Some(part) = self.current_parts.get(self.part_idx) {
                self.part_idx += 1;
                match part {
                    PromptContent::Text(t) => {
                        if let Some(text) = non_blank(&t.text) {
                            return Some(UserPass2Block::Text {
                                text,
                                cache_control: t.cache_control.as_ref(),
                            });
                        }
                    }
                    PromptContent::Image(image) => return Some(UserPass2Block::Image(image)),
                    PromptContent::File(file) => {
                        if let Some(doc) = DocumentParts::from_file(file) {
                            return Some(UserPass2Block::Document(doc));
                        }
                    }
                    PromptContent::Audio(_) | PromptContent::Video(_) => {}
                }
                continue;
            }

            if self.remaining_items == 0 {
                return None;
            }
            let item = self.items.next()?;
            self.remaining_items -= 1;
            match item {
                ConversationItem::User(user) => {
                    self.current_parts = &user.prompt.content;
                    self.part_idx = 0;
                }
                ConversationItem::Compaction(compaction) => {
                    if let CompactionResolution::Summary(summary) = resolve_compaction(
                        compaction,
                        ApiProtocol::AnthropicMessages,
                        self.endpoint_url,
                    ) {
                        return Some(UserPass2Block::Text {
                            text: summary.as_str(),
                            cache_control: None,
                        });
                    }
                }
                _ => {}
            }
        }
    }
}
