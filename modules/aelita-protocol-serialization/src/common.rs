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

/// 供 `#[serde(skip_serializing_if)]` 使用的空切片判定辅助函数。
pub(crate) fn is_empty_slice<T>(slice: &[T]) -> bool {
    slice.is_empty()
}

/// 非空白字符串过滤：ASCII 非空白首字节快路径（2 周期，不触碰字符串尾部冷缓存行）。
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

/// 多段惰性文本拼接视图；`Clone` 仅复制迭代器游标。
pub(crate) struct JoinedText<'a, I> {
    parts: I,
    separator: &'a str,
}

/// 忽略开头空段，首个非空段之后按 `separator` 惰性拼接。
pub(crate) fn join_text<'a, I>(parts: I, separator: &'a str) -> JoinedText<'a, I>
where
    I: Iterator<Item = &'a str> + Clone,
{
    JoinedText { parts, separator }
}

impl<'a, I> JoinedText<'a, I>
where
    I: Iterator<Item = &'a str> + Clone,
{
    pub(crate) fn is_empty(&self) -> bool {
        self.parts.clone().all(str::is_empty)
    }
}

impl<'a, I> Display for JoinedText<'a, I>
where
    I: Iterator<Item = &'a str> + Clone,
{
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        for (index, part) in self
            .parts
            .clone()
            .skip_while(|part| part.is_empty())
            .enumerate()
        {
            if index != 0 {
                formatter.write_str(self.separator)?;
            }
            formatter.write_str(part)?;
        }
        Ok(())
    }
}

impl<'a, I> Serialize for JoinedText<'a, I>
where
    I: Iterator<Item = &'a str> + Clone,
{
    #[inline]
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut iter = self.parts.clone().skip_while(|part| part.is_empty());
        let Some(first) = iter.next() else {
            return serializer.serialize_str("");
        };
        if iter.next().is_none() {
            return serializer.serialize_str(first);
        }
        serializer.collect_str(self)
    }
}

/// Base64 Data URL 直写视图。
pub(crate) struct Base64DataUrlView<'a> {
    pub(crate) mime: &'a str,
    pub(crate) data: &'a str,
}

impl Display for Base64DataUrlView<'_> {
    #[inline]
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        formatter.write_str("data:")?;
        formatter.write_str(self.mime)?;
        formatter.write_str(";base64,")?;
        formatter.write_str(self.data)
    }
}

impl Serialize for Base64DataUrlView<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

/// 嵌套 JSON 字符串双转义视图（直写紧凑 JSON，绕过 `serde_json::Value::fmt` 双层适配器）。
pub(crate) struct JsonArgumentsView<'a>(pub(crate) &'a Value);

impl Display for JsonArgumentsView<'_> {
    #[inline]
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        fmt_json_value(self.0, formatter)
    }
}

impl Serialize for JsonArgumentsView<'_> {
    #[inline]
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

/// `OpenAI` 工具调用 `arguments` 零拷贝视图：优先原样借用合法 `raw_arguments`，否则直写 `input`。
pub(crate) struct ToolArgumentsView<'a>(pub(crate) &'a ToolUse);

impl Serialize for ToolArgumentsView<'_> {
    #[inline]
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        if let Some(raw) = self.0.raw_arguments.as_deref()
            && is_valid_json(raw)
        {
            return serializer.serialize_str(raw);
        }
        serializer.collect_str(&JsonArgumentsView(&self.0.input.0))
    }
}

/// 服务端托管工具在非 Responses 协议下的文本摘要视图。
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
                Some(WebSearchAction::OpenPage { url }) => {
                    write!(f, "[backend web_search] open: {}", url.as_deref().unwrap_or("?"))
                }
                Some(WebSearchAction::FindInPage { pattern, url }) => {
                    write!(f, "[backend web_search] find \"{pattern}\" in {url}")
                }
                Some(WebSearchAction::Unknown) | None => f.write_str("[backend web_search] search"),
            },
            BackendToolKind::XSearch(ct) => {
                write!(f, "[backend x_search] {}({})", ct.name, ct.input)
            }
            BackendToolKind::CodeInterpreter(ci) => match ci.code.as_deref() {
                Some(code) if code.len() > 100 => {
                    write!(f, "[backend code_interpreter] {}...", truncate_bytes(code, 100))
                }
                Some(code) => write!(f, "[backend code_interpreter] {code}"),
                None => f.write_str("[backend code_interpreter]"),
            },
            BackendToolKind::Responses { call } => {
                write!(f, "[backend {}]", call.identity().1)
            }
        }
    }
}

impl Serialize for BackendToolSummaryView<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

/// 压缩条目在目标协议下的解析结果（`Summary` 由 `CompactionSummaryText` 类型层保证非空）。
pub(crate) enum CompactionResolution<'a> {
    NativeResponses(&'a [ResponsesCompactItem]),
    NativeAnthropic(&'a AnthropicCompactionBlock),
    Summary(&'a CompactionSummaryText),
    IncompatibleNative,
    Empty,
}

/// 判定压缩条目在目标协议与端点下走原生回放、文本摘要回退还是报错。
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
        return item
            .summary
            .as_ref()
            .map_or(CompactionResolution::IncompatibleNative, CompactionResolution::Summary);
    }

    item.summary
        .as_ref()
        .map_or(CompactionResolution::Empty, CompactionResolution::Summary)
}

/// 校验原生压缩状态归属协议与端点是否匹配（复用 `CompactionOrigin::matches_endpoint`）。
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

/// 两层零拷贝扁平条目游标：惰性将 `ResponsesOutput` 展开为其协议无关投影 `items`。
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

    /// 前进一项并同时返回前进前的游标快照。
    pub(crate) fn next_with_checkpoint(&mut self) -> Option<(Self, &'a ConversationItem)> {
        let checkpoint = self.clone();
        let item = self.next()?;
        Some((checkpoint, item))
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
