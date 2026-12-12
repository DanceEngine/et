//! `OpenAI` Chat Completions 助手轮次统一迭代与零拷贝序列化视图。

use std::collections::BTreeMap;
use std::fmt::{self, Display, Formatter};

use aelita_protocol::anthropic::types::content::ContentBlock as MessagesContentBlock;
use aelita_protocol::openai::completions::input::AssistantAudioRef;
use aelita_types::basic_types::{ContentBlock, ToolUse};
use aelita_types::context::{AssistantItem, BackendToolCallItem, ConversationItem};
use serde::{Serialize, Serializer, ser::SerializeSeq};
use serde_json::Value;

use crate::common::{
    BackendToolSummaryView, FlatItemIter, JsonMapArgumentsView, ToolArgumentsView, join_text,
    non_blank,
};
use crate::openai_common::OpenAiTextPart;

#[derive(Clone, Copy)]
pub(super) struct TurnSummary<'a> {
    has_text: bool,
    has_text_breakpoint: bool,
    has_refusal: bool,
    pub(super) has_tool_calls: bool,
    audio: Option<&'a AssistantAudioRef>,
}

impl<'a> TurnSummary<'a> {
    pub(super) fn scan(start: &FlatItemIter<'a>, len: usize) -> Self {
        let mut s = Self {
            has_text: false,
            has_text_breakpoint: false,
            has_refusal: false,
            has_tool_calls: false,
            audio: None,
        };
        for block in AssistantBlockIter::new(start.clone(), len) {
            match block {
                AssistantBlock::Text(part) => {
                    s.has_text = true;
                    s.has_text_breakpoint |= part.prompt_cache_breakpoint.is_some();
                }
                AssistantBlock::Backend(_) => s.has_text = true,
                AssistantBlock::Refusal(_) => s.has_refusal = true,
                AssistantBlock::ToolCall(_) => s.has_tool_calls = true,
                AssistantBlock::Audio(a) if !a.id.is_empty() => {
                    s.audio.get_or_insert(a);
                }
                AssistantBlock::Audio(_) => {
                    // 空引用无法重放音频，仍保留同轮的文本与工具调用。
                }
            }
        }
        s
    }

    // 与助手消息共用块迭代器，避免把未选中的跨协议后备内容算成实际调用。
    pub(super) fn tool_ids(start: FlatItemIter<'a>) -> impl Iterator<Item = &'a str> + Clone {
        AssistantBlockIter::new(start, 1).filter_map(|block| match block {
            AssistantBlock::ToolCall(TurnToolCall::Generic(tool)) => Some(tool.id.as_str()),
            AssistantBlock::ToolCall(TurnToolCall::AnthropicNative(tool)) => Some(tool.id),
            AssistantBlock::Text(_)
            | AssistantBlock::Refusal(_)
            | AssistantBlock::Audio(_)
            | AssistantBlock::Backend(_) => None,
        })
    }

    pub(super) const fn is_sendable(&self) -> bool {
        self.has_text || self.has_tool_calls || self.has_refusal || self.audio.is_some()
    }
}

pub(super) struct AssistantTurnView<'a> {
    pub(super) start: FlatItemIter<'a>,
    pub(super) len: usize,
    pub(super) summary: TurnSummary<'a>,
}

#[derive(Serialize)]
#[serde(untagged)]
enum AssistantContentField<'a> {
    Text(TurnTextView<'a>),
    Empty(&'static str),
    Null(Option<&'static str>),
}

#[derive(Serialize)]
struct AssistantTurnPayload<'a, R: Serialize> {
    role: &'static str,
    content: AssistantContentField<'a>,
    #[serde(skip_serializing_if = "Option::is_none")]
    refusal: Option<R>,
    #[serde(skip_serializing_if = "Option::is_none")]
    audio: Option<AudioRefIdView<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_calls: Option<OpenAIToolCallsSeqView<'a>>,
}

impl Serialize for AssistantTurnView<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let s = self.summary;
        let content = if s.has_text {
            AssistantContentField::Text(TurnTextView {
                start: self.start.clone(),
                len: self.len,
                as_parts: s.has_text_breakpoint,
            })
        } else if s.has_tool_calls || s.audio.is_some() {
            AssistantContentField::Empty("")
        } else {
            AssistantContentField::Null(None)
        };
        let refusal = s.has_refusal.then(|| {
            join_text(
                AssistantBlockIter::new(self.start.clone(), self.len).filter_map(|b| match b {
                    AssistantBlock::Refusal(t) => Some(t),
                    AssistantBlock::Text(_)
                    | AssistantBlock::Backend(_)
                    | AssistantBlock::ToolCall(_)
                    | AssistantBlock::Audio(_) => None,
                }),
                "\n",
            )
        });
        AssistantTurnPayload {
            role: "assistant",
            content,
            refusal,
            audio: s.audio.map(|a| AudioRefIdView { id: a.id.as_str() }),
            tool_calls: s
                .has_tool_calls
                .then(|| OpenAIToolCallsSeqView(self.start.clone(), self.len)),
        }
        .serialize(serializer)
    }
}

#[derive(Serialize)]
struct AudioRefIdView<'a> {
    id: &'a str,
}

#[derive(Clone, Copy)]
struct AnthropicNativeToolCall<'a> {
    id: &'a str,
    name: &'a str,
    input: &'a BTreeMap<String, Value>,
}

#[derive(Clone, Copy)]
enum TurnToolCall<'a> {
    Generic(&'a ToolUse),
    AnthropicNative(AnthropicNativeToolCall<'a>),
}

#[derive(Clone, Copy)]
enum AssistantBlock<'a> {
    Text(OpenAiTextPart<'a>),
    Backend(&'a BackendToolCallItem),
    Refusal(&'a str),
    ToolCall(TurnToolCall<'a>),
    Audio(&'a AssistantAudioRef),
}

#[derive(Clone, Copy)]
enum BlockSource<'a> {
    Empty,
    Generic(&'a [ContentBlock], usize),
    Native(&'a [MessagesContentBlock], usize),
}

#[derive(Clone)]
struct AssistantBlockIter<'a> {
    items: FlatItemIter<'a>,
    remaining_items: usize,
    source: BlockSource<'a>,
}

impl<'a> AssistantBlockIter<'a> {
    const fn new(items: FlatItemIter<'a>, remaining_items: usize) -> Self {
        Self {
            items,
            remaining_items,
            source: BlockSource::Empty,
        }
    }
}

fn assistant_has_chat_generic_block(a: &AssistantItem) -> bool {
    a.content.iter().any(|b| match b {
        ContentBlock::Text(t) => non_blank(&t.text).is_some(),
        ContentBlock::Refusal(r) => !r.refusal.is_empty(),
        ContentBlock::ToolUse(_) => true,
        ContentBlock::Image(_)
        | ContentBlock::Audio(_)
        | ContentBlock::Video(_)
        | ContentBlock::File(_)
        | ContentBlock::Thinking(_)
        | ContentBlock::RedactedThinking(_)
        | ContentBlock::ToolResult(_)
        | ContentBlock::Compaction(_) => false,
    })
}

impl<'a> Iterator for AssistantBlockIter<'a> {
    type Item = AssistantBlock<'a>;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            match self.source {
                BlockSource::Generic(slice, ref mut idx) => {
                    while let Some(block) = slice.get(*idx) {
                        *idx += 1;
                        match block {
                            ContentBlock::Text(t) => match non_blank(&t.text) {
                                Some(text) => {
                                    return Some(AssistantBlock::Text(OpenAiTextPart::chat(
                                        text,
                                        t.cache_control.is_some(),
                                    )));
                                }
                                None => {
                                    // 忽略空白文本块。
                                }
                            },
                            ContentBlock::Refusal(r) if !r.refusal.is_empty() => {
                                return Some(AssistantBlock::Refusal(r.refusal.as_str()));
                            }
                            ContentBlock::ToolUse(tu) => {
                                return Some(AssistantBlock::ToolCall(TurnToolCall::Generic(tu)));
                            }
                            ContentBlock::Refusal(_)
                            | ContentBlock::Image(_)
                            | ContentBlock::Audio(_)
                            | ContentBlock::Video(_)
                            | ContentBlock::File(_)
                            | ContentBlock::Thinking(_)
                            | ContentBlock::RedactedThinking(_)
                            | ContentBlock::ToolResult(_)
                            | ContentBlock::Compaction(_) => {
                                // Chat Completions 助手消息仅携带文本、拒绝与工具调用。
                            }
                        }
                    }
                    self.source = BlockSource::Empty;
                }
                BlockSource::Native(slice, ref mut idx) => {
                    while let Some(block) = slice.get(*idx) {
                        *idx += 1;
                        match block {
                            MessagesContentBlock::Text(tb) => match non_blank(&tb.text) {
                                Some(text) => {
                                    return Some(AssistantBlock::Text(OpenAiTextPart::chat(
                                        text,
                                        tb.cache_control.is_some(),
                                    )));
                                }
                                None => {
                                    // 忽略空白文本块。
                                }
                            },
                            MessagesContentBlock::ToolUse(tu) => {
                                return Some(AssistantBlock::ToolCall(
                                    TurnToolCall::AnthropicNative(AnthropicNativeToolCall {
                                        id: &tu.id,
                                        name: &tu.name,
                                        input: &tu.input,
                                    }),
                                ));
                            }
                            MessagesContentBlock::Image(_)
                            | MessagesContentBlock::Thinking(_)
                            | MessagesContentBlock::RedactedThinking(_)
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
                            | MessagesContentBlock::Unknown => {
                                // Anthropic 专属原生块在投影到 Chat Completions 时按协议忽略。
                            }
                        }
                    }
                    self.source = BlockSource::Empty;
                }
                BlockSource::Empty => {
                    // 当前条目块切片已遍历完，拉取下一条会话项。
                }
            }
            if self.remaining_items == 0 {
                return None;
            }
            let item = self.items.next()?;
            self.remaining_items -= 1;
            match item {
                ConversationItem::Assistant(a) => {
                    self.source = if assistant_has_chat_generic_block(a) {
                        BlockSource::Generic(&a.content, 0)
                    } else {
                        match a.messages_content.as_deref() {
                            Some(native) => BlockSource::Native(native, 0),
                            None => BlockSource::Generic(&a.content, 0),
                        }
                    };
                    match a.audio.as_ref() {
                        Some(audio) => return Some(AssistantBlock::Audio(audio)),
                        None => {
                            // 无音频引用时继续读取块切片。
                        }
                    }
                }
                ConversationItem::MessagesPause(p) => {
                    self.source = BlockSource::Native(&p.content, 0);
                }
                ConversationItem::BackendToolCall(btc) => {
                    return Some(AssistantBlock::Backend(btc));
                }
                ConversationItem::System(_)
                | ConversationItem::User(_)
                | ConversationItem::ToolResult(_)
                | ConversationItem::Reasoning(_)
                | ConversationItem::Compaction(_)
                | ConversationItem::ResponsesOutput(_) => {
                    // 非助手输出条目不在助手轮次内展开。
                }
            }
        }
    }
}

enum TextPiece<'a> {
    Str(&'a str),
    Backend(&'a BackendToolCallItem),
}

impl Display for TextPiece<'_> {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        match *self {
            Self::Str(t) => f.write_str(t),
            Self::Backend(b) => Display::fmt(&BackendToolSummaryView(b), f),
        }
    }
}

struct TurnTextView<'a> {
    start: FlatItemIter<'a>,
    len: usize,
    as_parts: bool,
}

impl<'a> TurnTextView<'a> {
    fn pieces(&self) -> impl Iterator<Item = TextPiece<'a>> {
        AssistantBlockIter::new(self.start.clone(), self.len).filter_map(|b| match b {
            AssistantBlock::Text(t) => Some(TextPiece::Str(t.text)),
            AssistantBlock::Backend(btc) => Some(TextPiece::Backend(btc)),
            AssistantBlock::Refusal(_) | AssistantBlock::ToolCall(_) | AssistantBlock::Audio(_) => {
                None
            }
        })
    }
}

impl Display for TurnTextView<'_> {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        for (i, piece) in self.pieces().enumerate() {
            if i != 0 {
                f.write_str("\n")?;
            }
            Display::fmt(&piece, f)?;
        }
        Ok(())
    }
}

impl Serialize for TurnTextView<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        // 有断点的助手消息保留原文分块，拒绝与工具调用仍由各自的字段发出。
        if self.as_parts {
            return serializer.collect_seq(
                AssistantBlockIter::new(self.start.clone(), self.len).filter_map(|block| {
                    let AssistantBlock::Text(text) = block else {
                        return None;
                    };
                    Some(text)
                }),
            );
        }
        let mut pieces = self.pieces();
        match (pieces.next(), pieces.next()) {
            (Some(TextPiece::Str(first)), None) => serializer.serialize_str(first),
            _ => serializer.collect_str(self),
        }
    }
}

struct OpenAIToolCallsSeqView<'a>(FlatItemIter<'a>, usize);

impl Serialize for OpenAIToolCallsSeqView<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut seq = serializer.serialize_seq(None)?;
        for block in AssistantBlockIter::new(self.0.clone(), self.1) {
            match block {
                AssistantBlock::ToolCall(TurnToolCall::Generic(tu)) => {
                    seq.serialize_element(&OpenAIToolCallView {
                        id: tu.id.as_str(),
                        kind: "function",
                        function: ToolFnView {
                            name: tu.name.as_str(),
                            arguments: ToolArgumentsView(tu),
                        },
                    })?;
                }
                AssistantBlock::ToolCall(TurnToolCall::AnthropicNative(native)) => {
                    seq.serialize_element(&OpenAIToolCallView {
                        id: native.id,
                        kind: "function",
                        function: ToolFnView {
                            name: native.name,
                            arguments: JsonMapArgumentsView(native.input),
                        },
                    })?;
                }
                AssistantBlock::Text(_)
                | AssistantBlock::Backend(_)
                | AssistantBlock::Refusal(_)
                | AssistantBlock::Audio(_) => {
                    // 仅序列化工具调用块。
                }
            }
        }
        seq.end()
    }
}

#[derive(Serialize)]
struct OpenAIToolCallView<'a, A: Serialize> {
    id: &'a str,
    #[serde(rename = "type")]
    kind: &'static str,
    function: ToolFnView<'a, A>,
}

#[derive(Serialize)]
struct ToolFnView<'a, A: Serialize> {
    name: &'a str,
    arguments: A,
}
