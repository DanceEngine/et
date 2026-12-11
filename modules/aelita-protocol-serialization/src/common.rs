//! 跨协议共享的零拷贝文本拼接、Data URL、参数双转义、摘要格式化与压缩校验原语。

use std::fmt::{self, Display, Formatter};

use aelita_types::anthropic::CompactionBlock as AnthropicCompactionBlock;
use aelita_types::basic_types::ToolUse;
use aelita_types::context::{
    BackendToolCallItem, BackendToolKind, CompactionItem, CompactionPayload, ConversationItem,
    NativeCompaction,
};
use aelita_types::id::{CompactionSummaryText, EndpointUrl};
use aelita_types::openai::responses::{CompactItem as ResponsesCompactItem, WebSearchAction};
use aelita_types::protocol::ApiProtocol;
use aelita_types::truncate_bytes;
use serde::{Serialize, Serializer};
use serde_json::Value;

use crate::fast_json::{fmt_json_value, is_valid_json};

pub(crate) fn is_empty_slice<T>(slice: &[T]) -> bool {
    slice.is_empty()
}

#[inline]
pub(crate) fn non_blank(text: &str) -> Option<&str> {
    let first = *text.as_bytes().first()?;
    if first > b' ' && first < 0x80 {
        return Some(text);
    }
    non_blank_slow(text)
}

#[cold]
fn non_blank_slow(text: &str) -> Option<&str> {
    for &b in text.as_bytes() {
        if matches!(b, b' ' | b'\t' | b'\n' | b'\r') {
            continue;
        }
        return if b < 0x80 {
            Some(text)
        } else {
            (!text.trim_start().is_empty()).then_some(text)
        };
    }
    None
}

pub(crate) struct JoinedText<'a, I> {
    parts: I,
    separator: &'a str,
}

pub(crate) fn join_text<'a, I: Iterator<Item = &'a str> + Clone>(
    parts: I,
    separator: &'a str,
) -> JoinedText<'a, I> {
    JoinedText { parts, separator }
}

impl<'a, I: Iterator<Item = &'a str> + Clone> JoinedText<'a, I> {
    pub(crate) fn is_empty(&self) -> bool {
        self.parts.clone().all(str::is_empty)
    }
}

impl<'a, I: Iterator<Item = &'a str> + Clone> Display for JoinedText<'a, I> {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        for (i, part) in self.parts.clone().filter(|p| !p.is_empty()).enumerate() {
            if i != 0 {
                f.write_str(self.separator)?;
            }
            f.write_str(part)?;
        }
        Ok(())
    }
}

impl<'a, I: Iterator<Item = &'a str> + Clone> Serialize for JoinedText<'a, I> {
    #[inline]
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut iter = self.parts.clone().filter(|p| !p.is_empty());
        let Some(first) = iter.next() else {
            return serializer.serialize_str("");
        };
        if iter.next().is_none() {
            return serializer.serialize_str(first);
        }
        serializer.collect_str(self)
    }
}

macro_rules! impl_display_serialize {
    ($($ty:ty),+ $(,)?) => { $(impl Serialize for $ty { #[inline] fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> { s.collect_str(self) } })+ };
}

pub(crate) struct Base64DataUrlView<'a> {
    pub(crate) mime: &'a str,
    pub(crate) data: &'a str,
}

impl Display for Base64DataUrlView<'_> {
    #[inline]
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        write!(f, "data:{};base64,{}", self.mime, self.data)
    }
}

pub(crate) struct JsonArgumentsView<'a>(pub(crate) &'a Value);

impl Display for JsonArgumentsView<'_> {
    #[inline]
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        fmt_json_value(self.0, f)
    }
}

pub(crate) struct ToolArgumentsView<'a>(pub(crate) &'a ToolUse);

impl Serialize for ToolArgumentsView<'_> {
    #[inline]
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        if let Some(raw) = self.0.raw_arguments.as_deref()
            && is_valid_json(raw)
        {
            return serializer.serialize_str(raw);
        }
        serializer.collect_str(&JsonArgumentsView(self.0.input.as_value()))
    }
}

pub(crate) struct BackendToolSummaryView<'a>(pub(crate) &'a BackendToolCallItem);

impl Display for BackendToolSummaryView<'_> {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        match &self.0.kind {
            BackendToolKind::WebSearch(ws) => match ws.action.as_ref() {
                Some(WebSearchAction::Search { query, queries, .. }) => {
                    let q = query
                        .as_deref()
                        .or_else(|| queries.first().map(String::as_str))
                        .unwrap_or("");
                    write!(f, "[backend web_search] search: {q}")
                }
                Some(WebSearchAction::OpenPage { url }) => write!(
                    f,
                    "[backend web_search] open: {}",
                    url.as_deref().unwrap_or("?")
                ),
                Some(WebSearchAction::FindInPage { pattern, url }) => {
                    write!(f, "[backend web_search] find \"{pattern}\" in {url}")
                }
                Some(WebSearchAction::Unknown) | None => f.write_str("[backend web_search] search"),
            },
            BackendToolKind::XSearch(ct) => {
                write!(f, "[backend x_search] {}({})", ct.name, ct.input)
            }
            BackendToolKind::CodeInterpreter(ci) => match ci.code.as_deref() {
                Some(code) if code.len() > 100 => write!(
                    f,
                    "[backend code_interpreter] {}...",
                    truncate_bytes(code, 100)
                ),
                Some(code) => write!(f, "[backend code_interpreter] {code}"),
                None => f.write_str("[backend code_interpreter]"),
            },
            BackendToolKind::Responses { call } => write!(f, "[backend {}]", call.identity().1),
        }
    }
}

impl_display_serialize!(
    Base64DataUrlView<'_>,
    JsonArgumentsView<'_>,
    BackendToolSummaryView<'_>
);

pub(crate) enum CompactionResolution<'a> {
    NativeResponses(&'a [ResponsesCompactItem]),
    NativeAnthropic(&'a AnthropicCompactionBlock),
    Summary(&'a CompactionSummaryText),
    IncompatibleNative,
    Empty,
}

pub(crate) fn resolve_compaction<'a>(
    item: &'a CompactionItem,
    protocol: ApiProtocol,
    endpoint_url: Option<&EndpointUrl>,
) -> CompactionResolution<'a> {
    if let Some(native) = item.native.as_deref() {
        if native_compaction_matches_endpoint(native, protocol, endpoint_url) {
            return match &native.payload {
                CompactionPayload::Responses { output } => {
                    CompactionResolution::NativeResponses(output)
                }
                CompactionPayload::Anthropic(block) => CompactionResolution::NativeAnthropic(block),
            };
        }
        return item.summary.as_ref().map_or(
            CompactionResolution::IncompatibleNative,
            CompactionResolution::Summary,
        );
    }
    item.summary
        .as_ref()
        .map_or(CompactionResolution::Empty, CompactionResolution::Summary)
}

pub(crate) fn native_compaction_matches_endpoint(
    native: &NativeCompaction,
    protocol: ApiProtocol,
    endpoint_url: Option<&EndpointUrl>,
) -> bool {
    let origin_ok = match endpoint_url {
        Some(url) => native.origin.matches_endpoint(protocol, url),
        None => native.origin.protocol == protocol,
    };
    origin_ok
        && matches!(
            (protocol, &native.payload),
            (
                ApiProtocol::OpenAiResponses,
                CompactionPayload::Responses { .. }
            ) | (
                ApiProtocol::AnthropicMessages,
                CompactionPayload::Anthropic(_)
            )
        )
}

#[derive(Clone)]
pub(crate) struct FlatItemIter<'a> {
    root: &'a [ConversationItem],
    root_idx: usize,
    nested: &'a [ConversationItem],
    nested_idx: usize,
}

impl<'a> FlatItemIter<'a> {
    pub(crate) const fn new(root: &'a [ConversationItem]) -> Self {
        Self {
            root,
            root_idx: 0,
            nested: &[],
            nested_idx: 0,
        }
    }
    pub(crate) fn next_with_checkpoint(&mut self) -> Option<(Self, &'a ConversationItem)> {
        let cp = self.clone();
        Some((cp, self.next()?))
    }
}

impl<'a> Iterator for FlatItemIter<'a> {
    type Item = &'a ConversationItem;
    fn next(&mut self) -> Option<Self::Item> {
        loop {
            if let Some(item) = self.nested.get(self.nested_idx) {
                self.nested_idx += 1;
                return Some(item);
            }
            let item = self.root.get(self.root_idx)?;
            self.root_idx += 1;
            if let ConversationItem::ResponsesOutput(history) = item {
                self.nested = &history.items;
                self.nested_idx = 0;
                continue;
            }
            return Some(item);
        }
    }
}
