//! Anthropic Messages 同角色合并分组与三趟零拷贝消息序列化。

use aelita_types::anthropic::{CacheControl, MessagesContentBlock};
use aelita_types::basic_types::{ContentBlock, ToolExecOutput};
use aelita_types::context::{AssistantItem, ConversationItem, ReasoningItem};
use aelita_types::id::EndpointUrl;
use aelita_types::prompt::PromptContent;
use aelita_types::protocol::ApiProtocol;
use serde::{Serialize, Serializer, ser::SerializeSeq};

use crate::common::{
    BackendToolSummaryView, CompactionResolution, FlatItemIter, non_blank, resolve_compaction,
};

use super::blocks::{
    BackendToolTextBlockView, ContentBlockView, DocumentSourceView, ImageSourceView, TextWire,
    classify_thinking,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum AnthropicRole {
    User,
    Assistant,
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
                self.has_user_or_summary = true
            }
            _ => {}
        }
    }
}

pub(super) struct AnthropicMessagesView<'a> {
    pub(super) items: &'a [ConversationItem],
    pub(super) endpoint_url: Option<&'a EndpointUrl>,
}

impl Serialize for AnthropicMessagesView<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut seq = serializer.serialize_seq(None)?;
        let (mut iter, mut reasoning_covered) = (FlatItemIter::new(self.items), None);
        while let Some((role, start, len, meta)) =
            next_role_run(&mut iter, self.endpoint_url, &mut reasoning_covered)
        {
            seq.serialize_element(&AnthropicMessageGroupView {
                role: match role {
                    AnthropicRole::User => "user",
                    AnthropicRole::Assistant => "assistant",
                },
                content: AnthropicGroupContentSeq {
                    role,
                    start,
                    len,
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
    reasoning_covered: &mut Option<bool>,
) -> Option<(AnthropicRole, FlatItemIter<'a>, usize, RunMeta)> {
    loop {
        let (checkpoint, item) = iter.next_with_checkpoint()?;
        let Some(role) = item_anthropic_role(item, iter, endpoint_url, reasoning_covered) else {
            continue;
        };
        let (mut meta, mut count) = (RunMeta::EMPTY, 1usize);
        if role == AnthropicRole::User {
            meta.record_user_item(item);
        }
        while let Some((next_cp, next_item)) = iter.next_with_checkpoint() {
            match item_anthropic_role(next_item, iter, endpoint_url, reasoning_covered) {
                Some(nr) if nr != role => {
                    *iter = next_cp;
                    *reasoning_covered = None;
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

pub(super) fn item_anthropic_role(
    item: &ConversationItem,
    following: &FlatItemIter<'_>,
    endpoint_url: Option<&EndpointUrl>,
    reasoning_covered: &mut Option<bool>,
) -> Option<AnthropicRole> {
    if let ConversationItem::Reasoning(reasoning) = item {
        let covered = *reasoning_covered.get_or_insert_with(|| {
            preceding_reasoning_covered_by_messages_content(following.clone())
        });
        return (!covered && reasoning_is_sendable(reasoning)).then_some(AnthropicRole::Assistant);
    }
    *reasoning_covered = None;
    match item {
        ConversationItem::User(u) => u
            .prompt
            .content
            .iter()
            .any(prompt_content_is_sendable)
            .then_some(AnthropicRole::User),
        ConversationItem::ToolResult(_) => Some(AnthropicRole::User),
        ConversationItem::Assistant(a) => {
            assistant_is_sendable(a, endpoint_url).then_some(AnthropicRole::Assistant)
        }
        ConversationItem::MessagesPause(p) => p
            .content
            .iter()
            .any(messages_block_is_sendable)
            .then_some(AnthropicRole::Assistant),
        ConversationItem::BackendToolCall(_) => Some(AnthropicRole::Assistant),
        ConversationItem::Compaction(c) => {
            match resolve_compaction(c, ApiProtocol::AnthropicMessages, endpoint_url) {
                CompactionResolution::NativeAnthropic(_) => Some(AnthropicRole::Assistant),
                CompactionResolution::Summary(_) => Some(AnthropicRole::User),
                _ => None,
            }
        }
        _ => None,
    }
}

fn preceding_reasoning_covered_by_messages_content(following: FlatItemIter<'_>) -> bool {
    for next in following {
        match next {
            ConversationItem::Reasoning(_) => {}
            ConversationItem::Assistant(a) => {
                return a.messages_content.as_ref().is_some_and(|blocks| {
                    blocks.iter().any(|b| {
                        matches!(
                            b,
                            MessagesContentBlock::Thinking(_)
                                | MessagesContentBlock::RedactedThinking(_)
                        ) && messages_block_is_sendable(b)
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
        PromptContent::File(f) => DocumentSourceView::from_file(f).is_some(),
        PromptContent::Audio(_) | PromptContent::Video(_) => false,
    }
}

fn reasoning_is_sendable(r: &ReasoningItem) -> bool {
    match r {
        ReasoningItem::Anthropic(b) => {
            classify_thinking(&b.thinking, b.signature.as_deref()).is_some()
        }
        ReasoningItem::AnthropicRedacted(rt) => non_blank(&rt.data).is_some(),
        ReasoningItem::Responses(_) | ReasoningItem::Text { .. } => false,
    }
}

pub(super) fn messages_block_is_sendable(block: &MessagesContentBlock) -> bool {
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

fn assistant_is_sendable(a: &AssistantItem, endpoint_url: Option<&EndpointUrl>) -> bool {
    a.messages_content
        .as_ref()
        .is_some_and(|b| b.iter().any(messages_block_is_sendable))
        || a.content
            .iter()
            .any(|b| ContentBlockView::new(b, false, endpoint_url).is_some())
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
            AnthropicRole::User => serialize_user_group(
                &mut seq,
                &self.start,
                self.len,
                self.meta,
                self.endpoint_url,
            )?,
            AnthropicRole::Assistant => serialize_assistant_group(
                &mut seq,
                self.start.clone(),
                self.len,
                self.endpoint_url,
            )?,
        }
        seq.end()
    }
}

fn flush_pending_text<'a, S: SerializeSeq>(
    seq: &mut S,
    pending: &mut Option<(&'a str, Option<&'a CacheControl>)>,
    append_seam: bool,
) -> Result<(), S::Error> {
    if let Some((text, cache_control)) = *pending {
        *pending = None;
        seq.serialize_element(&ContentBlockView::Text {
            text: TextWire { text, append_seam },
            cache_control,
        })?;
    }
    Ok(())
}

fn serialize_user_group<S: SerializeSeq>(
    seq: &mut S,
    start: &FlatItemIter<'_>,
    len: usize,
    meta: RunMeta,
    endpoint_url: Option<&EndpointUrl>,
) -> Result<(), S::Error> {
    if meta.has_tool_results {
        for item in start.clone().take(len) {
            if let ConversationItem::ToolResult(tr) = item {
                seq.serialize_element(&ContentBlockView::tool_result(tr))?;
            }
        }
    }
    if meta.has_user_or_summary {
        let mut pending: Option<(&str, Option<&CacheControl>)> = None;
        for item in start.clone().take(len) {
            match item {
                ConversationItem::User(u) => {
                    for part in &u.prompt.content {
                        match part {
                            PromptContent::Text(t) => {
                                if let Some(text) = non_blank(&t.text) {
                                    flush_pending_text(seq, &mut pending, true)?;
                                    pending = Some((text, t.cache_control.as_ref()));
                                }
                            }
                            PromptContent::Image(img) => {
                                flush_pending_text(seq, &mut pending, false)?;
                                seq.serialize_element(&ContentBlockView::Image {
                                    source: ImageSourceView::new(&img.source),
                                    cache_control: img.cache_control.as_ref(),
                                })?;
                            }
                            PromptContent::File(f) => {
                                if let Some(source) = DocumentSourceView::from_file(f) {
                                    flush_pending_text(seq, &mut pending, false)?;
                                    seq.serialize_element(&ContentBlockView::Document {
                                        source,
                                        title: f.filename.as_deref(),
                                    })?;
                                }
                            }
                            PromptContent::Audio(_) | PromptContent::Video(_) => {}
                        }
                    }
                }
                ConversationItem::Compaction(c) => {
                    if let CompactionResolution::Summary(s) =
                        resolve_compaction(c, ApiProtocol::AnthropicMessages, endpoint_url)
                    {
                        flush_pending_text(seq, &mut pending, true)?;
                        pending = Some((s.as_str(), None));
                    }
                }
                _ => {}
            }
        }
        flush_pending_text(seq, &mut pending, false)?;
    }
    if meta.has_error_images {
        for item in start.clone().take(len) {
            if let ConversationItem::ToolResult(tr) = item
                && tr.is_error
            {
                for out in &tr.content {
                    if let ToolExecOutput::Image(img) = out {
                        seq.serialize_element(&ContentBlockView::Image {
                            source: ImageSourceView::new(&img.source),
                            cache_control: img.cache_control.as_ref(),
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
    let mut reasoning_covered: Option<bool> = None;
    for _ in 0..len {
        let Some(item) = cursor.next() else { break };
        match item {
            ConversationItem::Reasoning(r) => {
                let covered = *reasoning_covered.get_or_insert_with(|| {
                    preceding_reasoning_covered_by_messages_content(cursor.clone())
                });
                if !covered {
                    match r {
                        ReasoningItem::Anthropic(b) => {
                            if let Some(v) = classify_thinking(&b.thinking, b.signature.as_deref())
                            {
                                seq.serialize_element(&v)?;
                            }
                        }
                        ReasoningItem::AnthropicRedacted(rt) => {
                            if let Some(data) = non_blank(&rt.data) {
                                seq.serialize_element(&ContentBlockView::RedactedThinking {
                                    data,
                                })?;
                            }
                        }
                        ReasoningItem::Responses(_) | ReasoningItem::Text { .. } => {}
                    }
                }
            }
            ConversationItem::Assistant(a) => {
                reasoning_covered = None;
                if let Some(blocks) = a.messages_content.as_ref()
                    && blocks.iter().any(messages_block_is_sendable)
                {
                    serialize_native_messages_blocks(seq, blocks)?;
                } else {
                    for (i, block) in a.content.iter().enumerate() {
                        let next_is_text = matches!(a.content.get(i + 1), Some(ContentBlock::Text(t)) if non_blank(&t.text).is_some());
                        if let Some(view) = ContentBlockView::new(block, next_is_text, endpoint_url)
                        {
                            seq.serialize_element(&view)?;
                        }
                    }
                }
            }
            ConversationItem::MessagesPause(p) => {
                reasoning_covered = None;
                serialize_native_messages_blocks(seq, &p.content)?;
            }
            ConversationItem::BackendToolCall(btc) => {
                reasoning_covered = None;
                seq.serialize_element(&BackendToolTextBlockView {
                    kind: "text",
                    text: BackendToolSummaryView(btc),
                })?;
            }
            ConversationItem::Compaction(c) => {
                reasoning_covered = None;
                if let CompactionResolution::NativeAnthropic(block) =
                    resolve_compaction(c, ApiProtocol::AnthropicMessages, endpoint_url)
                {
                    seq.serialize_element(&ContentBlockView::Compaction(block))?;
                }
            }
            _ => reasoning_covered = None,
        }
    }
    Ok(())
}

fn serialize_native_messages_blocks<S: SerializeSeq>(
    seq: &mut S,
    blocks: &[MessagesContentBlock],
) -> Result<(), S::Error> {
    for block in blocks {
        match block {
            MessagesContentBlock::Text(tb) if non_blank(&tb.text).is_some() => {
                seq.serialize_element(block)?
            }
            MessagesContentBlock::Thinking(tb) => {
                if let Some(v) = classify_thinking(&tb.thinking, tb.signature.as_deref()) {
                    seq.serialize_element(&v)?;
                }
            }
            MessagesContentBlock::RedactedThinking(rt) if non_blank(&rt.data).is_some() => {
                seq.serialize_element(block)?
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
