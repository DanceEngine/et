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
pub(super) struct TurnSummary<'a> {
    has_text: bool,
    has_refusal: bool,
    has_tool_calls: bool,
    audio: Option<&'a AudioReference>,
}

impl<'a> TurnSummary<'a> {
    pub(super) fn scan(start: &FlatItemIter<'a>, len: usize) -> Self {
        let mut s = Self {
            has_text: false,
            has_refusal: false,
            has_tool_calls: false,
            audio: None,
        };
        for block in AssistantBlockIter::new(start.clone(), len) {
            match block {
                AssistantBlock::Text(_) | AssistantBlock::Backend(_) => s.has_text = true,
                AssistantBlock::Refusal(_) => s.has_refusal = true,
                AssistantBlock::ToolCall(_) => s.has_tool_calls = true,
                AssistantBlock::Audio(a) => {
                    s.audio.get_or_insert(a);
                }
            }
        }
        s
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
            AssistantContentField::Text(TurnTextView(self.start.clone(), self.len))
        } else if s.has_tool_calls || s.audio.is_some() {
            AssistantContentField::Empty("")
        } else {
            AssistantContentField::Null(None)
        };
        let refusal = s.has_refusal.then(|| {
            join_text(
                AssistantBlockIter::new(self.start.clone(), self.len).filter_map(|b| match b {
                    AssistantBlock::Refusal(t) => Some(t),
                    _ => None,
                }),
                "\n",
            )
        });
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

fn assistant_has_chat_generic_block(a: &AssistantItem) -> bool {
    a.content.iter().any(|b| match b {
        ContentBlock::Text(t) => non_blank(&t.text).is_some(),
        ContentBlock::Refusal(r) => !r.refusal.is_empty(),
        ContentBlock::ToolUse(_) => true,
        _ => false,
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
                ConversationItem::Assistant(a) => {
                    self.source = if !assistant_has_chat_generic_block(a)
                        && let Some(native) = a.messages_content.as_deref()
                    {
                        BlockSource::Native(native, 0)
                    } else {
                        BlockSource::Generic(&a.content, 0)
                    };
                    if let Some(audio) = a.audio.as_ref() {
                        return Some(AssistantBlock::Audio(audio));
                    }
                }
                ConversationItem::MessagesPause(p) => {
                    self.source = BlockSource::Native(&p.content, 0)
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
            Self::Str(t) => f.write_str(t),
            Self::Backend(b) => Display::fmt(&BackendToolSummaryView(b), f),
        }
    }
}

struct TurnTextView<'a>(FlatItemIter<'a>, usize);

impl<'a> TurnTextView<'a> {
    fn pieces(&self) -> impl Iterator<Item = TextPiece<'a>> {
        AssistantBlockIter::new(self.0.clone(), self.1).filter_map(|b| match b {
            AssistantBlock::Text(t) => Some(TextPiece::Str(t)),
            AssistantBlock::Backend(btc) => Some(TextPiece::Backend(btc)),
            _ => None,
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
        let mut pieces = self.pieces();
        if let Some(TextPiece::Str(first)) = pieces.next()
            && pieces.next().is_none()
        {
            return serializer.serialize_str(first);
        }
        serializer.collect_str(self)
    }
}

struct OpenAIToolCallsSeqView<'a>(FlatItemIter<'a>, usize);

impl Serialize for OpenAIToolCallsSeqView<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut seq = serializer.serialize_seq(None)?;
        for block in AssistantBlockIter::new(self.0.clone(), self.1) {
            if let AssistantBlock::ToolCall(call) = block {
                match call {
                    TurnToolCall::Generic(tu) => seq.serialize_element(&OpenAIToolCallView {
                        id: tu.id.as_str(),
                        kind: "function",
                        function: ToolFnView {
                            name: tu.name.as_str(),
                            arguments: ToolArgumentsView(tu),
                        },
                    })?,
                    TurnToolCall::AnthropicNative { id, name, input } => {
                        seq.serialize_element(&OpenAIToolCallView {
                            id,
                            kind: "function",
                            function: ToolFnView {
                                name,
                                arguments: JsonArgumentsView(input),
                            },
                        })?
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
