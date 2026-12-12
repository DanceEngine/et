//! Anthropic Messages 同角色合并分组与三趟零拷贝消息序列化。

use aelita_json::Value;
use aelita_protocol::anthropic::types::content::{
    Citation, CitationCharLocation, CitationContentBlockLocation, CitationPageLocation,
    CitationSearchResultLocation, CitationWebSearchResultLocation,
    ContentBlock as MessagesContentBlock, McpToolResultContent, McpToolResultTextBlock, ToolCaller,
};
use aelita_protocol::anthropic::types::tools::CacheControlEphemeral;
use aelita_types::basic_types::ToolExecOutput;
use aelita_types::context::{AssistantItem, ConversationItem, ReasoningItem};
use aelita_types::id::EndpointUrl;
use aelita_types::prompt::PromptContent;
use aelita_types::protocol::ApiProtocol;
use serde::{
    Serialize, Serializer,
    ser::{SerializeMap, SerializeSeq},
};
use std::collections::BTreeMap;

use crate::common::{
    BackendToolSummaryView, CompactionResolution, FlatItemIter, non_blank, resolve_compaction,
};

use super::blocks::{
    BackendToolTextBlockView, ContentBlockView, DocumentBlockView, DocumentSourceView,
    ImageBlockView, ImageSourceView, RedactedThinkingBlockView, TextBlockView, TextWire,
    assistant_text_block, classify_thinking,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum AnthropicRole {
    User,
    Assistant,
}

#[derive(Clone, Copy)]
pub(super) struct RunMeta {
    pub(super) has_tool_results: bool,
    has_user_or_summary: bool,
    pub(super) has_error_media: bool,
}

fn tool_output_is_hoistable_media(output: &ToolExecOutput) -> bool {
    match output {
        ToolExecOutput::Image(_) => true,
        ToolExecOutput::File(f) => DocumentSourceView::from_file(f).is_some(),
        ToolExecOutput::Text(_) => false,
    }
}

impl RunMeta {
    const EMPTY: Self = Self {
        has_tool_results: false,
        has_user_or_summary: false,
        has_error_media: false,
    };

    fn record_user_item(&mut self, item: &ConversationItem) {
        match item {
            ConversationItem::ToolResult(tr) => {
                self.has_tool_results = true;
                if tr.is_error
                    && !self.has_error_media
                    && tr.content.iter().any(tool_output_is_hoistable_media)
                {
                    self.has_error_media = true;
                }
            }
            ConversationItem::User(_) | ConversationItem::Compaction(_) => {
                self.has_user_or_summary = true;
            }
            ConversationItem::System(_)
            | ConversationItem::Assistant(_)
            | ConversationItem::Reasoning(_)
            | ConversationItem::ResponsesOutput(_)
            | ConversationItem::MessagesPause(_)
            | ConversationItem::BackendToolCall(_) => {
                // 非用户侧条目不参与 user 组元信息累计。
            }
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

pub(super) fn next_role_run<'a>(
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
    match item {
        ConversationItem::Reasoning(reasoning) => {
            let covered = *reasoning_covered.get_or_insert_with(|| {
                preceding_reasoning_covered_by_messages_content(following.clone())
            });
            (!covered && reasoning_is_sendable(reasoning)).then_some(AnthropicRole::Assistant)
        }
        other => {
            *reasoning_covered = None;
            match other {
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
                        CompactionResolution::NativeResponses(_)
                        | CompactionResolution::IncompatibleNative
                        | CompactionResolution::Empty => None,
                    }
                }
                ConversationItem::System(_)
                | ConversationItem::ResponsesOutput(_)
                | ConversationItem::Reasoning(_) => None,
            }
        }
    }
}

fn is_sendable_thinking_block(block: &MessagesContentBlock) -> bool {
    match block {
        MessagesContentBlock::Thinking(_) | MessagesContentBlock::RedactedThinking(_) => {
            messages_block_is_sendable(block)
        }
        MessagesContentBlock::Text(_)
        | MessagesContentBlock::Image(_)
        | MessagesContentBlock::ToolUse(_)
        | MessagesContentBlock::ServerToolUse(_)
        | MessagesContentBlock::WebSearchToolResult(_)
        | MessagesContentBlock::WebFetchToolResult(_)
        | MessagesContentBlock::CodeExecutionToolResult(_)
        | MessagesContentBlock::BashCodeExecutionToolResult(_)
        | MessagesContentBlock::TextEditorCodeExecutionToolResult(_)
        | MessagesContentBlock::ToolSearchToolResult(_)
        | MessagesContentBlock::ContainerUpload(_)
        | MessagesContentBlock::AdvisorToolResult(_)
        | MessagesContentBlock::McpToolUse(_)
        | MessagesContentBlock::McpToolResult(_)
        | MessagesContentBlock::McpToolListing(_)
        | MessagesContentBlock::Compaction(_)
        | MessagesContentBlock::Fallback(_)
        | MessagesContentBlock::Unknown => false,
    }
}

fn preceding_reasoning_covered_by_messages_content(following: FlatItemIter<'_>) -> bool {
    for next in following {
        match next {
            ConversationItem::Reasoning(_) => {
                // 连续 reasoning 条目继续向前查找紧随的助手消息。
            }
            ConversationItem::Assistant(a) => {
                return a
                    .messages_content
                    .as_ref()
                    .is_some_and(|blocks| blocks.iter().any(is_sendable_thinking_block));
            }
            ConversationItem::System(_)
            | ConversationItem::User(_)
            | ConversationItem::ToolResult(_)
            | ConversationItem::Compaction(_)
            | ConversationItem::ResponsesOutput(_)
            | ConversationItem::MessagesPause(_)
            | ConversationItem::BackendToolCall(_) => return false,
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
        MessagesContentBlock::ToolUse(_)
        | MessagesContentBlock::ServerToolUse(_)
        | MessagesContentBlock::WebSearchToolResult(_)
        | MessagesContentBlock::WebFetchToolResult(_)
        | MessagesContentBlock::CodeExecutionToolResult(_)
        | MessagesContentBlock::BashCodeExecutionToolResult(_)
        | MessagesContentBlock::TextEditorCodeExecutionToolResult(_)
        | MessagesContentBlock::ToolSearchToolResult(_)
        | MessagesContentBlock::ContainerUpload(_)
        | MessagesContentBlock::AdvisorToolResult(_)
        | MessagesContentBlock::McpToolUse(_)
        | MessagesContentBlock::McpToolResult(_)
        | MessagesContentBlock::McpToolListing(_)
        | MessagesContentBlock::Compaction(_)
        | MessagesContentBlock::Fallback(_) => true,
    }
}

fn assistant_is_sendable(a: &AssistantItem, endpoint_url: Option<&EndpointUrl>) -> bool {
    a.messages_content
        .as_ref()
        .is_some_and(|b| b.iter().any(messages_block_is_sendable))
        || a.content.iter().any(|b| {
            assistant_text_block(b).is_some()
                || ContentBlockView::from_non_text(b, endpoint_url).is_some()
        })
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
    pending: &mut Option<(&'a str, Option<&'a CacheControlEphemeral>)>,
    append_seam: bool,
) -> Result<(), S::Error> {
    match *pending {
        Some((text, cache_control)) => {
            *pending = None;
            seq.serialize_element(&ContentBlockView::Text(TextBlockView {
                text: TextWire { text, append_seam },
                cache_control,
            }))
        }
        None => Ok(()),
    }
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
            match item {
                ConversationItem::ToolResult(tr) => {
                    seq.serialize_element(&ContentBlockView::tool_result(tr))?;
                }
                ConversationItem::System(_)
                | ConversationItem::User(_)
                | ConversationItem::Assistant(_)
                | ConversationItem::Reasoning(_)
                | ConversationItem::Compaction(_)
                | ConversationItem::ResponsesOutput(_)
                | ConversationItem::MessagesPause(_)
                | ConversationItem::BackendToolCall(_) => {
                    // 第一趟仅输出 `tool_result` 块以满足 Anthropic 前置顺序要求。
                }
            }
        }
    }
    if meta.has_user_or_summary {
        let mut pending: Option<(&str, Option<&CacheControlEphemeral>)> = None;
        for item in start.clone().take(len) {
            match item {
                ConversationItem::User(u) => {
                    for part in &u.prompt.content {
                        match part {
                            PromptContent::Text(t) => match non_blank(&t.text) {
                                Some(text) => {
                                    flush_pending_text(seq, &mut pending, true)?;
                                    pending = Some((text, t.cache_control.as_ref()));
                                }
                                None => {
                                    // 忽略空白文本块。
                                }
                            },
                            PromptContent::Image(img) => {
                                flush_pending_text(seq, &mut pending, false)?;
                                seq.serialize_element(&ContentBlockView::Image(ImageBlockView {
                                    source: ImageSourceView::new(&img.source),
                                    cache_control: img.cache_control.as_ref(),
                                }))?;
                            }
                            PromptContent::File(f) => match DocumentSourceView::from_file(f) {
                                Some(source) => {
                                    flush_pending_text(seq, &mut pending, false)?;
                                    seq.serialize_element(&ContentBlockView::Document(
                                        DocumentBlockView {
                                            source,
                                            title: f.filename.as_deref(),
                                        },
                                    ))?;
                                }
                                None => {
                                    // 忽略无法映射为 Anthropic 文档来源的附件。
                                }
                            },
                            PromptContent::Audio(_) | PromptContent::Video(_) => {
                                // Anthropic Messages 不支持音频与视频输入块。
                            }
                        }
                    }
                }
                ConversationItem::Compaction(c) => {
                    match resolve_compaction(c, ApiProtocol::AnthropicMessages, endpoint_url) {
                        CompactionResolution::Summary(s) => {
                            flush_pending_text(seq, &mut pending, true)?;
                            pending = Some((s.as_str(), None));
                        }
                        CompactionResolution::NativeResponses(_)
                        | CompactionResolution::NativeAnthropic(_)
                        | CompactionResolution::IncompatibleNative
                        | CompactionResolution::Empty => {
                            // 非摘要压缩条目不在用户组第二趟输出。
                        }
                    }
                }
                ConversationItem::System(_)
                | ConversationItem::Assistant(_)
                | ConversationItem::ToolResult(_)
                | ConversationItem::Reasoning(_)
                | ConversationItem::ResponsesOutput(_)
                | ConversationItem::MessagesPause(_)
                | ConversationItem::BackendToolCall(_) => {
                    // 第二趟仅输出用户输入与可移植压缩摘要。
                }
            }
        }
        flush_pending_text(seq, &mut pending, false)?;
    }
    if meta.has_error_media {
        for item in start.clone().take(len) {
            match item {
                ConversationItem::ToolResult(tr) if tr.is_error => {
                    for out in &tr.content {
                        match out {
                            ToolExecOutput::Image(img) => {
                                seq.serialize_element(&ContentBlockView::Image(ImageBlockView {
                                    source: ImageSourceView::new(&img.source),
                                    cache_control: img.cache_control.as_ref(),
                                }))?;
                            }
                            ToolExecOutput::File(f) => match DocumentSourceView::from_file(f) {
                                Some(source) => {
                                    seq.serialize_element(&ContentBlockView::Document(
                                        DocumentBlockView {
                                            source,
                                            title: f.filename.as_deref(),
                                        },
                                    ))?;
                                }
                                None => {
                                    // 忽略无法映射为 Anthropic 文档来源的附件。
                                }
                            },
                            ToolExecOutput::Text(_) => {
                                // 文本已在第一趟 `tool_result` 中序列化。
                            }
                        }
                    }
                }
                ConversationItem::ToolResult(_)
                | ConversationItem::System(_)
                | ConversationItem::User(_)
                | ConversationItem::Assistant(_)
                | ConversationItem::Reasoning(_)
                | ConversationItem::Compaction(_)
                | ConversationItem::ResponsesOutput(_)
                | ConversationItem::MessagesPause(_)
                | ConversationItem::BackendToolCall(_) => {
                    // 第三趟仅提升失败 `tool_result` 内的图片与文档附件。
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
    let mut pending_text: Option<(&str, Option<&CacheControlEphemeral>)> = None;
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
                            match classify_thinking(&b.thinking, b.signature.as_deref()) {
                                Some(v) => {
                                    flush_pending_text(seq, &mut pending_text, false)?;
                                    seq.serialize_element(&v)?;
                                }
                                None => {
                                    // 未签名的思考内容不能作为助手正文回放。
                                }
                            }
                        }
                        ReasoningItem::AnthropicRedacted(rt) => match non_blank(&rt.data) {
                            Some(data) => {
                                flush_pending_text(seq, &mut pending_text, false)?;
                                seq.serialize_element(&ContentBlockView::RedactedThinking(
                                    RedactedThinkingBlockView { data },
                                ))?;
                            }
                            None => {
                                // 忽略空白 redacted_thinking 块。
                            }
                        },
                        ReasoningItem::Responses(_) | ReasoningItem::Text { .. } => {
                            // 跨协议无签名 reasoning 不直接透传到 Anthropic。
                        }
                    }
                }
            }
            ConversationItem::Assistant(a) => {
                reasoning_covered = None;
                let sendable_native = a
                    .messages_content
                    .as_deref()
                    .filter(|blocks| blocks.iter().any(messages_block_is_sendable));
                match sendable_native {
                    Some(blocks) => {
                        flush_pending_text(seq, &mut pending_text, false)?;
                        serialize_native_messages_blocks(seq, blocks)?;
                    }
                    None => {
                        for block in &a.content {
                            match assistant_text_block(block) {
                                Some((text, cache_control)) => {
                                    flush_pending_text(seq, &mut pending_text, true)?;
                                    pending_text = Some((text, cache_control));
                                }
                                None => {
                                    match ContentBlockView::from_non_text(block, endpoint_url) {
                                        Some(view) => {
                                            flush_pending_text(seq, &mut pending_text, false)?;
                                            seq.serialize_element(&view)?;
                                        }
                                        None => {
                                            // 跳过不可发送块时保留 `pending_text`，避免相邻文本丢失 `\n` 接缝。
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
            ConversationItem::MessagesPause(p) => {
                reasoning_covered = None;
                flush_pending_text(seq, &mut pending_text, false)?;
                serialize_native_messages_blocks(seq, &p.content)?;
            }
            ConversationItem::BackendToolCall(btc) => {
                reasoning_covered = None;
                flush_pending_text(seq, &mut pending_text, false)?;
                seq.serialize_element(&BackendToolTextBlockView {
                    kind: "text",
                    text: BackendToolSummaryView(btc),
                })?;
            }
            ConversationItem::Compaction(c) => {
                reasoning_covered = None;
                match resolve_compaction(c, ApiProtocol::AnthropicMessages, endpoint_url) {
                    CompactionResolution::NativeAnthropic(block) => {
                        flush_pending_text(seq, &mut pending_text, false)?;
                        seq.serialize_element(&ContentBlockView::Compaction(block))?;
                    }
                    CompactionResolution::NativeResponses(_)
                    | CompactionResolution::Summary(_)
                    | CompactionResolution::IncompatibleNative
                    | CompactionResolution::Empty => {
                        // 非 Anthropic 原生压缩块不在助手组输出。
                    }
                }
            }
            ConversationItem::System(_)
            | ConversationItem::User(_)
            | ConversationItem::ToolResult(_)
            | ConversationItem::ResponsesOutput(_) => {
                reasoning_covered = None;
            }
        }
    }
    flush_pending_text(seq, &mut pending_text, false)
}

// 响应引用可带 file_id，且无标题时可能缺键。请求只允许位置数据，标题键必须保留 null。
struct ReplayCitations<'a>(&'a [Citation]);

fn replay_citations(citations: Option<&[Citation]>) -> Option<ReplayCitations<'_>> {
    let slice = citations?;
    let has_known = slice.iter().any(|citation| match citation {
        Citation::Unknown => false,
        Citation::CharLocation(_)
        | Citation::PageLocation(_)
        | Citation::ContentBlockLocation(_)
        | Citation::WebSearchResultLocation(_)
        | Citation::SearchResultLocation(_) => true,
    });
    has_known.then_some(ReplayCitations(slice))
}

impl Serialize for ReplayCitations<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut seq = serializer.serialize_seq(None)?;
        for citation in self.0 {
            let view = match citation {
                Citation::Unknown => continue,
                Citation::CharLocation(c) => ReplayCitation::Char(c),
                Citation::PageLocation(c) => ReplayCitation::Page(c),
                Citation::ContentBlockLocation(c) => ReplayCitation::ContentBlock(c),
                Citation::WebSearchResultLocation(c) => ReplayCitation::WebSearchResult(c),
                Citation::SearchResultLocation(c) => ReplayCitation::SearchResult(c),
            };
            seq.serialize_element(&view)?;
        }
        seq.end()
    }
}

enum ReplayCitation<'a> {
    Char(&'a CitationCharLocation),
    Page(&'a CitationPageLocation),
    ContentBlock(&'a CitationContentBlockLocation),
    WebSearchResult(&'a CitationWebSearchResultLocation),
    SearchResult(&'a CitationSearchResultLocation),
}

impl Serialize for ReplayCitation<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(None)?;
        match self {
            Self::Char(c) => {
                map.serialize_entry("type", "char_location")?;
                map.serialize_entry("cited_text", &c.cited_text)?;
                map.serialize_entry("document_index", &c.document_index)?;
                map.serialize_entry("document_title", &c.document_title)?;
                map.serialize_entry("start_char_index", &c.start_char_index)?;
                map.serialize_entry("end_char_index", &c.end_char_index)?;
            }
            Self::Page(c) => {
                map.serialize_entry("type", "page_location")?;
                map.serialize_entry("cited_text", &c.cited_text)?;
                map.serialize_entry("document_index", &c.document_index)?;
                map.serialize_entry("document_title", &c.document_title)?;
                map.serialize_entry("start_page_number", &c.start_page_number)?;
                map.serialize_entry("end_page_number", &c.end_page_number)?;
            }
            Self::ContentBlock(c) => {
                map.serialize_entry("type", "content_block_location")?;
                map.serialize_entry("cited_text", &c.cited_text)?;
                map.serialize_entry("document_index", &c.document_index)?;
                map.serialize_entry("document_title", &c.document_title)?;
                map.serialize_entry("start_block_index", &c.start_block_index)?;
                map.serialize_entry("end_block_index", &c.end_block_index)?;
            }
            Self::WebSearchResult(c) => {
                map.serialize_entry("type", "web_search_result_location")?;
                map.serialize_entry("cited_text", &c.cited_text)?;
                map.serialize_entry("encrypted_index", &c.encrypted_index)?;
                map.serialize_entry("title", &c.title)?;
                map.serialize_entry("url", &c.url)?;
            }
            Self::SearchResult(c) => {
                map.serialize_entry("type", "search_result_location")?;
                map.serialize_entry("cited_text", &c.cited_text)?;
                map.serialize_entry("search_result_index", &c.search_result_index)?;
                map.serialize_entry("title", &c.title)?;
                map.serialize_entry("source", &c.source)?;
                map.serialize_entry("start_block_index", &c.start_block_index)?;
                map.serialize_entry("end_block_index", &c.end_block_index)?;
            }
        }
        map.end()
    }
}

#[derive(Serialize)]
struct ReplayText<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    text: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    citations: Option<ReplayCitations<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    cache_control: Option<&'a CacheControlEphemeral>,
}

struct ReplayMcpTextBlocks<'a>(&'a [McpToolResultTextBlock]);

impl Serialize for ReplayMcpTextBlocks<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_seq(self.0.iter().map(|block| ReplayText {
            kind: "text",
            text: &block.text,
            citations: replay_citations(block.citations.as_deref()),
            cache_control: None,
        }))
    }
}

// 只有请求协议可识别的 caller 才能回传，保留工具调用、结果及其配对 ID。
fn replay_caller(caller: Option<&ToolCaller>) -> Option<&ToolCaller> {
    match caller {
        Some(
            ToolCaller::Direct
            | ToolCaller::CodeExecution20250825 { .. }
            | ToolCaller::CodeExecution20260120 { .. },
        ) => caller,
        Some(ToolCaller::CodeExecution20260521 { .. } | ToolCaller::Unknown) | None => None,
    }
}

#[derive(Serialize)]
struct ReplayCall<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    id: &'a str,
    name: &'a str,
    // 工具声明决定 input 的动态键和值类型，按原始 JSON 对象借用。
    input: &'a BTreeMap<String, Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    caller: Option<&'a ToolCaller>,
    #[serde(skip_serializing_if = "Option::is_none")]
    toolset_name: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    cache_control: Option<&'a CacheControlEphemeral>,
}

#[derive(Serialize)]
struct ReplayResult<'a, T> {
    #[serde(rename = "type")]
    kind: &'static str,
    tool_use_id: &'a str,
    content: T,
    #[serde(skip_serializing_if = "Option::is_none")]
    is_error: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    caller: Option<&'a ToolCaller>,
    #[serde(skip_serializing_if = "Option::is_none")]
    cache_control: Option<&'a CacheControlEphemeral>,
}

fn serialize_native_messages_blocks<S: SerializeSeq>(
    seq: &mut S,
    blocks: &[MessagesContentBlock],
) -> Result<(), S::Error> {
    for block in blocks {
        match block {
            MessagesContentBlock::Text(tb) if non_blank(&tb.text).is_some() => {
                seq.serialize_element(&ReplayText {
                    kind: "text",
                    text: &tb.text,
                    citations: replay_citations(tb.citations.as_deref()),
                    cache_control: tb.cache_control.as_ref(),
                })?;
            }
            MessagesContentBlock::Thinking(tb) => {
                match classify_thinking(&tb.thinking, tb.signature.as_deref()) {
                    Some(v) => seq.serialize_element(&v)?,
                    None => {
                        // 未签名的思考内容不能作为助手正文回放。
                    }
                }
            }
            MessagesContentBlock::RedactedThinking(rt) if non_blank(&rt.data).is_some() => {
                seq.serialize_element(block)?;
            }
            MessagesContentBlock::Text(_)
            | MessagesContentBlock::RedactedThinking(_)
            | MessagesContentBlock::Image(_)
            | MessagesContentBlock::Unknown => {
                // 空白文本、助手侧图片与已丢失标签的 Unknown 块按协议跳过。
            }
            MessagesContentBlock::ToolUse(call) => seq.serialize_element(&ReplayCall {
                kind: "tool_use",
                id: &call.id,
                name: &call.name,
                input: &call.input,
                caller: replay_caller(call.caller.as_ref()),
                toolset_name: call.toolset_name.as_deref(),
                cache_control: call.cache_control.as_ref(),
            })?,
            MessagesContentBlock::ServerToolUse(call) => seq.serialize_element(&ReplayCall {
                kind: "server_tool_use",
                id: &call.id,
                name: call.name.as_str(),
                input: &call.input,
                caller: replay_caller(call.caller.as_ref()),
                toolset_name: None,
                cache_control: call.cache_control.as_ref(),
            })?,
            MessagesContentBlock::WebSearchToolResult(result) => {
                seq.serialize_element(&ReplayResult {
                    kind: "web_search_tool_result",
                    tool_use_id: &result.tool_use_id,
                    content: &result.content,
                    is_error: None,
                    caller: replay_caller(result.caller.as_ref()),
                    cache_control: result.cache_control.as_ref(),
                })?
            }
            MessagesContentBlock::WebFetchToolResult(result) => {
                seq.serialize_element(&ReplayResult {
                    kind: "web_fetch_tool_result",
                    tool_use_id: &result.tool_use_id,
                    content: &result.content,
                    is_error: None,
                    caller: replay_caller(result.caller.as_ref()),
                    cache_control: result.cache_control.as_ref(),
                })?
            }
            MessagesContentBlock::McpToolResult(result) => match &result.content {
                McpToolResultContent::Text(_) => seq.serialize_element(block)?,
                McpToolResultContent::Blocks(blocks) => seq.serialize_element(&ReplayResult {
                    kind: "mcp_tool_result",
                    tool_use_id: &result.tool_use_id,
                    content: ReplayMcpTextBlocks(blocks),
                    is_error: Some(result.is_error),
                    caller: None,
                    cache_control: result.cache_control.as_ref(),
                })?,
            },
            MessagesContentBlock::CodeExecutionToolResult(_)
            | MessagesContentBlock::BashCodeExecutionToolResult(_)
            | MessagesContentBlock::TextEditorCodeExecutionToolResult(_)
            | MessagesContentBlock::ToolSearchToolResult(_)
            | MessagesContentBlock::ContainerUpload(_)
            | MessagesContentBlock::AdvisorToolResult(_)
            | MessagesContentBlock::McpToolUse(_)
            | MessagesContentBlock::McpToolListing(_)
            | MessagesContentBlock::Compaction(_)
            | MessagesContentBlock::Fallback(_) => {
                seq.serialize_element(block)?;
            }
        }
    }
    Ok(())
}
