//! `OpenAI` Chat Completions 助手轮次统一迭代与零拷贝序列化视图。

use std::fmt::{self, Display, Formatter};

use aelita_types::anthropic::MessagesContentBlock;
use aelita_types::basic_types::{ContentBlock, ToolUse};
use aelita_types::context::{AssistantItem, BackendToolCallItem, ConversationItem};
use aelita_types::openai::completions::AudioReference;
use serde::{Serialize, Serializer, ser::SerializeSeq};
use serde_json::Value;

use crate::common::{
    BackendToolSummaryView, FlatItemIter, JsonArgumentsView, ToolArgumentsView, join_text,
    non_blank,
};

#[derive(Clone, Copy)]
enum TextSpan<'a> {
    None,
    Single(&'a str),
    Multi,
}

impl<'a> TextSpan<'a> {
    #[inline]
    fn push_str(&mut self, text: &'a str) {
        *self = match *self {
            Self::None => Self::Single(text),
            Self::Single(_) | Self::Multi => Self::Multi,
        };
    }

    #[inline]
    const fn is_some(self) -> bool {
        !matches!(self, Self::None)
    }
}

#[derive(Clone, Copy)]
pub(super) struct TurnSummary<'a> {
    text: TextSpan<'a>,
    refusal: TextSpan<'a>,
    has_tool_calls: bool,
    audio: Option<&'a AudioReference>,
}

impl<'a> TurnSummary<'a> {
    /// 单趟扫描助手轮次，汇总可发送状态并捕获单段文本/拒答快路径。
    pub(super) fn scan(start: &FlatItemIter<'a>, len: usize) -> Self {
        let mut summary = Self {
            text: TextSpan::None,
            refusal: TextSpan::None,
            has_tool_calls: false,
            audio: None,
        };
        for block in AssistantBlockIter::new(start.clone(), len) {
            match block {
                AssistantBlock::Text(text) => summary.text.push_str(text),
                AssistantBlock::Backend(_) => summary.text = TextSpan::Multi,
                AssistantBlock::Refusal(text) => summary.refusal.push_str(text),
                AssistantBlock::ToolCall(_) => summary.has_tool_calls = true,
                AssistantBlock::Audio(audio) => {
                    summary.audio.get_or_insert(audio);
                }
            }
        }
        summary
    }

    pub(super) const fn is_sendable(&self) -> bool {
        self.text.is_some()
            || self.has_tool_calls
            || self.refusal.is_some()
            || self.audio.is_some()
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
    Single(&'a str),
    Multi(TurnTextView<'a>),
    Empty(&'static str),
    Null(Option<&'static str>),
}

#[derive(Serialize)]
#[serde(untagged)]
enum AssistantRefusalField<'a> {
    Single(&'a str),
    Multi(TurnRefusalView<'a>),
}

#[derive(Serialize)]
struct AssistantTurnPayload<'a> {
    role: &'static str,
    content: AssistantContentField<'a>,
    #[serde(skip_serializing_if = "Option::is_none")]
    refusal: Option<AssistantRefusalField<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    audio: Option<AudioRefIdView<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_calls: Option<OpenAIToolCallsSeqView<'a>>,
}

impl Serialize for AssistantTurnView<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let s = self.summary;
        let content = match s.text {
            TextSpan::Single(text) => AssistantContentField::Single(text),
            TextSpan::Multi => AssistantContentField::Multi(TurnTextView(self.start.clone(), self.len)),
            TextSpan::None if s.has_tool_calls || s.audio.is_some() => {
                AssistantContentField::Empty("")
            }
            TextSpan::None => AssistantContentField::Null(None),
        };
        let refusal = match s.refusal {
            TextSpan::None => None,
            TextSpan::Single(text) => Some(AssistantRefusalField::Single(text)),
            TextSpan::Multi => Some(AssistantRefusalField::Multi(TurnRefusalView(
                self.start.clone(),
                self.len,
            ))),
        };

        AssistantTurnPayload {
            role: "assistant",
            content,
            refusal,
            audio: s.audio.map(|a| AudioRefIdView { id: a.id.as_ref() }),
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

struct TurnRefusalView<'a>(FlatItemIter<'a>, usize);

impl Serialize for TurnRefusalView<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        join_text(
            AssistantBlockIter::new(self.0.clone(), self.1).filter_map(|block| match block {
                AssistantBlock::Refusal(text) => Some(text),
                _ => None,
            }),
            "\n",
        )
        .serialize(serializer)
    }
}

// ── 统一单状态机助手块迭代器 ──────────────────────────────────────────────

#[derive(Clone, Copy)]
enum TurnToolCall<'a> {
    Generic(&'a ToolUse),
    AnthropicNative {
        id: &'a str,
        name: &'a str,
        input: &'a Value,
    },
}

#[derive(Clone, Copy)]
enum AssistantBlock<'a> {
    Text(&'a str),
    Backend(&'a BackendToolCallItem),
    Refusal(&'a str),
    ToolCall(TurnToolCall<'a>),
    Audio(&'a AudioReference),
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

fn assistant_uses_native_fallback(assistant: &AssistantItem) -> bool {
    assistant.content.is_empty() && assistant.messages_content.is_some()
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
                            ContentBlock::Text(t) => {
                                if let Some(text) = non_blank(&t.text) {
                                    return Some(AssistantBlock::Text(text));
                                }
                            }
                            ContentBlock::Refusal(r) if !r.refusal.is_empty() => {
                                return Some(AssistantBlock::Refusal(r.as_str()));
                            }
                            ContentBlock::ToolUse(tu) => {
                                return Some(AssistantBlock::ToolCall(TurnToolCall::Generic(tu)));
                            }
                            _ => {}
                        }
                    }
                    self.source = BlockSource::Empty;
                }
                BlockSource::Native(slice, ref mut idx) => {
                    while let Some(block) = slice.get(*idx) {
                        *idx += 1;
                        match block {
                            MessagesContentBlock::Text(tb) => {
                                if let Some(text) = non_blank(&tb.text) {
                                    return Some(AssistantBlock::Text(text));
                                }
                            }
                            MessagesContentBlock::ToolUse(tu) => {
                                return Some(AssistantBlock::ToolCall(
                                    TurnToolCall::AnthropicNative {
                                        id: &tu.id,
                                        name: &tu.name,
                                        input: &tu.input,
                                    },
                                ));
                            }
                            _ => {}
                        }
                    }
                    self.source = BlockSource::Empty;
                }
                BlockSource::Empty => {}
            }

            if self.remaining_items == 0 {
                return None;
            }
            let item = self.items.next()?;
            self.remaining_items -= 1;
            match item {
                ConversationItem::Assistant(assistant) => {
                    self.source = if assistant_uses_native_fallback(assistant) {
                        assistant
                            .messages_content
                            .as_deref()
                            .map_or(BlockSource::Empty, |native| BlockSource::Native(native, 0))
                    } else {
                        BlockSource::Generic(&assistant.content, 0)
                    };
                    if let Some(audio) = assistant.audio.as_ref() {
                        return Some(AssistantBlock::Audio(audio));
                    }
                }
                ConversationItem::MessagesPause(pause) => {
                    self.source = BlockSource::Native(&pause.content, 0);
                }
                ConversationItem::BackendToolCall(btc) => {
                    return Some(AssistantBlock::Backend(btc));
                }
                _ => {}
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
            Self::Str(text) => f.write_str(text),
            Self::Backend(btc) => Display::fmt(&BackendToolSummaryView(btc), f),
        }
    }
}

struct TurnTextView<'a>(FlatItemIter<'a>, usize);

impl Display for TurnTextView<'_> {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        let pieces = AssistantBlockIter::new(self.0.clone(), self.1).filter_map(|block| match block {
            AssistantBlock::Text(text) => Some(TextPiece::Str(text)),
            AssistantBlock::Backend(btc) => Some(TextPiece::Backend(btc)),
            _ => None,
        });
        for (idx, piece) in pieces.enumerate() {
            if idx != 0 {
                f.write_str("\n")?;
            }
            Display::fmt(&piece, f)?;
        }
        Ok(())
    }
}

impl Serialize for TurnTextView<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

// ── ToolCalls 序列化视图 ──────────────────────────────────────────────────

struct OpenAIToolCallsSeqView<'a>(FlatItemIter<'a>, usize);

impl Serialize for OpenAIToolCallsSeqView<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut seq = serializer.serialize_seq(None)?;
        for block in AssistantBlockIter::new(self.0.clone(), self.1) {
            if let AssistantBlock::ToolCall(call) = block {
                match call {
                    TurnToolCall::Generic(tu) => {
                        seq.serialize_element(&OpenAIToolCallView {
                            id: tu.id.as_str(),
                            kind: "function",
                            function: ToolFnView {
                                name: tu.name.as_str(),
                                arguments: ToolArgumentsView(tu),
                            },
                        })?;
                    }
                    TurnToolCall::AnthropicNative { id, name, input } => {
                        seq.serialize_element(&OpenAIToolCallView {
                            id,
                            kind: "function",
                            function: ToolFnView {
                                name,
                                arguments: JsonArgumentsView(input),
                            },
                        })?;
                    }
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
