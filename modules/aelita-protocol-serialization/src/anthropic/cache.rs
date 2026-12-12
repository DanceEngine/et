//! 按 Messages 实际的前缀顺序检查缓存断点，不修改调用方的 TTL 或重排内容。

use aelita_protocol::anthropic::types::content::ContentBlock as History;
use aelita_protocol::anthropic::types::input::{
    ContentBlockSourceContent, ContentBlockSourceItem, DocumentSourceParam,
    InputContentBlock as Input, McpToolResultContentParam, MessageContent, MessageParam,
    SearchResultBlockBody, SystemContentBlock, SystemMessageContent, SystemPromptParam,
    ToolResultContent, ToolResultContentBlock, WebFetchToolResultContentParam,
};
use aelita_protocol::anthropic::types::tools::{
    BuiltInTool as Builtin, CacheControlEphemeral as Control, CacheTtl, Tool,
};
use aelita_types::basic_types::{ContentBlock, ToolExecOutput};
use aelita_types::context::ConversationItem;
use aelita_types::id::EndpointUrl;
use aelita_types::prompt::PromptContent;
use aelita_types::protocol::ApiProtocol;
use serde::ser::Error;

use super::blocks::{ContentBlockView, DocumentSourceView, assistant_text_block};
use super::messages::{AnthropicRole, messages_block_is_sendable, next_role_run};
use super::{AnthropicMessagesBody, AnthropicSystemBody};
use crate::common::{CompactionResolution, FlatItemIter, non_blank, resolve_compaction};
use crate::config::{HostedTool, ToolsConfig};

pub(super) enum CacheTools<'a> {
    Native(&'a [Tool]),
    Projected(ToolsConfig<'a>),
}

struct Breakpoints {
    count: usize,
    seen_short: bool,
    last_block: Option<CacheTtl>,
}

// 未指定 ttl 的 ephemeral 与显式 5m 等价。不可缓存的块不参与末块判断。
fn ttl(control: Control) -> CacheTtl {
    control.ttl.unwrap_or(CacheTtl::FiveMinutes)
}

fn record<E: Error>(scan: &mut Breakpoints, control: Option<Control>) -> Result<(), E> {
    scan.last_block = control.map(ttl);
    let Some(duration) = scan.last_block else {
        return Ok(());
    };
    if duration == CacheTtl::OneHour && scan.seen_short {
        return Err(E::custom("Messages cache_control 1h must precede 5m"));
    }
    scan.seen_short |= duration == CacheTtl::FiveMinutes;
    scan.count += 1;
    if scan.count > 4 {
        return Err(E::custom(
            "Messages allows at most four cache_control breakpoints",
        ));
    }
    Ok(())
}

pub(super) fn validate<E: Error>(
    tools: Option<CacheTools<'_>>,
    system: Option<&AnthropicSystemBody<'_>>,
    messages: &AnthropicMessagesBody<'_>,
    automatic: Option<Control>,
) -> Result<(), E> {
    let mut scan = Breakpoints {
        count: 0,
        seen_short: false,
        last_block: None,
    };
    match tools {
        Some(CacheTools::Native(list)) => {
            for tool in list {
                record(&mut scan, tool_control(tool))?;
            }
        }
        Some(CacheTools::Projected(config)) => {
            for control in config.custom().into_iter().flat_map(|source| {
                (0..source.tool_len()).map(|index| source.tool_at(index).cache_control.copied())
            }) {
                record(&mut scan, control)?;
            }
            for tool in config.hosted() {
                let control = match tool {
                    HostedTool::Anthropic(t) => tool_control(t),
                    HostedTool::WebSearch | HostedTool::CodeExecution => None,
                    HostedTool::OpenAiResponses(_) => continue,
                };
                record(&mut scan, control)?;
            }
        }
        None => { /* 续传时服务端已有的工具不在本次请求内。 */ }
    }
    match system {
        Some(AnthropicSystemBody::Override(SystemPromptParam::Text(_))) => record(&mut scan, None)?,
        Some(AnthropicSystemBody::Override(SystemPromptParam::Blocks(blocks))) => {
            for block in blocks {
                record(&mut scan, block.cache_control)?;
            }
        }
        Some(AnthropicSystemBody::Projected(view)) => {
            for segment in view.system.into_iter().flat_map(|sp| sp.segments.iter()) {
                if non_blank(&segment.content).is_some() {
                    record(&mut scan, segment.cache_control)?;
                }
            }
            for item in FlatItemIter::new(view.items) {
                let ConversationItem::System(sys) = item else {
                    continue;
                };
                if non_blank(&sys.content).is_some() {
                    record(&mut scan, sys.cache_control)?;
                }
            }
        }
        None => { /* 无顶层指令。 */ }
    }
    match messages {
        AnthropicMessagesBody::Override(list) => native_messages(&mut scan, list)?,
        AnthropicMessagesBody::Projected(view) => {
            let mut items = FlatItemIter::new(view.items);
            let mut covered = None;
            while let Some((role, start, len, meta)) =
                next_role_run(&mut items, view.endpoint_url, &mut covered)
            {
                // 同一用户轮次依次发送工具回执、用户正文、失败回执的附件。
                let run = start.take(len);
                if role == AnthropicRole::User && meta.has_tool_results {
                    for item in run.clone() {
                        let ConversationItem::ToolResult(tr) = item else {
                            continue;
                        };
                        // 先计入回执内容，再计入整个 tool_result 的断点。失败附件在正文之后计入。
                        for part in &tr.content {
                            let control = match part {
                                ToolExecOutput::Text(t) if non_blank(&t.text).is_some() => {
                                    t.cache_control
                                }
                                ToolExecOutput::Image(img) if !tr.is_error => img.cache_control,
                                ToolExecOutput::Text(_)
                                | ToolExecOutput::Image(_)
                                | ToolExecOutput::File(_) => continue,
                            };
                            record(&mut scan, control)?;
                        }
                        record(&mut scan, tr.cache_control)?;
                    }
                }
                for item in run.clone() {
                    projected_item(&mut scan, item, view.endpoint_url)?;
                }
                if meta.has_error_media {
                    for item in run {
                        let ConversationItem::ToolResult(tr) = item else {
                            continue;
                        };
                        if tr.is_error {
                            for part in &tr.content {
                                match part {
                                    ToolExecOutput::Image(img) => {
                                        record(&mut scan, img.cache_control)?
                                    }
                                    ToolExecOutput::File(file)
                                        if DocumentSourceView::from_file(file).is_some() =>
                                    {
                                        record(&mut scan, None)?
                                    }
                                    ToolExecOutput::Text(_) | ToolExecOutput::File(_) => continue,
                                }
                            }
                        }
                    }
                }
            }
        }
    }
    let Some(top) = automatic else { return Ok(()) };
    if scan.count == 4 {
        return Err(E::custom(
            "Messages automatic cache_control requires a free breakpoint",
        ));
    }
    match scan.last_block {
        Some(last) if last != ttl(top) => Err(E::custom(
            "Messages automatic cache_control conflicts with last block ttl",
        )),
        Some(_) => Ok(()), // 相同 TTL 的末块已覆盖自动断点。
        None => record(&mut scan, Some(top)),
    }
}

fn tool_control(tool: &Tool) -> Option<Control> {
    let tool = match tool {
        Tool::Custom(t) => return t.cache_control,
        Tool::BuiltIn(t) => t,
    };
    match tool {
        Builtin::Advisor20260301(t) => t.cache_control,
        Builtin::Bash20241022(t) | Builtin::Bash20250124(t) => t.cache_control,
        Builtin::BrowserToolset20260801(t) => t.cache_control,
        Builtin::CodeExecution20250522(t)
        | Builtin::CodeExecution20250825(t)
        | Builtin::CodeExecution20260120(t)
        | Builtin::CodeExecution20260521(t) => t.cache_control,
        Builtin::Computer20241022(t) | Builtin::Computer20250124(t) => t.cache_control,
        Builtin::Computer20251124(t) => t.cache_control,
        Builtin::ComputerToolset20260801(t) => t.cache_control,
        Builtin::McpToolset(t) => t.cache_control,
        Builtin::Memory20250818(t) => t.cache_control,
        Builtin::TextEditor20241022(t) | Builtin::TextEditor20250124(t) => t.cache_control,
        Builtin::TextEditor20250429(t) => t.cache_control,
        Builtin::TextEditor20250728(t) => t.cache_control,
        Builtin::ToolSearchToolBm25(t) | Builtin::ToolSearchToolBm2520251119(t) => t.cache_control,
        Builtin::ToolSearchToolRegex(t) | Builtin::ToolSearchToolRegex20251119(t) => {
            t.cache_control
        }
        Builtin::WebFetch20250910(t) | Builtin::WebFetch20260209(t) => t.cache_control,
        Builtin::WebFetch20260309(t) => t.cache_control,
        Builtin::WebFetch20260318(t) => t.cache_control,
        Builtin::WebSearch20250305(t) | Builtin::WebSearch20260209(t) => t.cache_control,
        Builtin::WebSearch20260318(t) => t.cache_control,
    }
}

// 嵌套内容也会直接写入请求，所有显式断点共用同一上限。
fn document<E: Error>(scan: &mut Breakpoints, source: &DocumentSourceParam) -> Result<(), E> {
    let DocumentSourceParam::Content {
        content: ContentBlockSourceContent::Blocks(blocks),
    } = source
    else {
        return Ok(());
    };
    for block in blocks {
        let control = match block {
            ContentBlockSourceItem::Text(t) => t.cache_control,
            ContentBlockSourceItem::Image(img) => img.cache_control,
        };
        record(scan, control)?;
    }
    Ok(())
}

fn search_result<E: Error>(
    scan: &mut Breakpoints,
    result: &SearchResultBlockBody,
) -> Result<(), E> {
    for text in &result.content {
        record(scan, text.cache_control)?;
    }
    Ok(())
}

fn tool_result<E: Error>(
    scan: &mut Breakpoints,
    content: Option<&ToolResultContent>,
) -> Result<(), E> {
    let Some(ToolResultContent::Blocks(blocks)) = content else {
        return Ok(());
    };
    for block in blocks {
        let control = match block {
            ToolResultContentBlock::Text(b) => b.cache_control,
            ToolResultContentBlock::Image(b) => b.cache_control,
            ToolResultContentBlock::Document(b) => {
                document(scan, &b.source)?;
                b.cache_control
            }
            ToolResultContentBlock::SearchResult(b) => {
                search_result(scan, b)?;
                b.cache_control
            }
            ToolResultContentBlock::ToolReference(b) => b.cache_control,
            ToolResultContentBlock::BrowserState(b) => b.cache_control,
        };
        record(scan, control)?;
    }
    Ok(())
}

fn native_messages<E: Error>(scan: &mut Breakpoints, messages: &[MessageParam]) -> Result<(), E> {
    for message in messages {
        match message {
            MessageParam::System { content, .. } => match content {
                Some(SystemMessageContent::Text(_)) => record(scan, None)?,
                Some(SystemMessageContent::Blocks(blocks)) => {
                    for block in blocks {
                        record(
                            scan,
                            match block {
                                SystemContentBlock::Text(b) => b.cache_control,
                                SystemContentBlock::ToolAddition(b) => b.cache_control,
                                SystemContentBlock::ToolRemoval(b) => b.cache_control,
                            },
                        )?;
                    }
                }
                None => continue,
            },
            MessageParam::User { content } | MessageParam::Assistant { content } => match content {
                MessageContent::Text(_) => record(scan, None)?,
                MessageContent::Blocks(blocks) => {
                    for block in blocks {
                        let control = match block {
                            Input::Text(b) => b.cache_control,
                            Input::Image(b) => b.cache_control,
                            Input::Document(b) => {
                                document(scan, &b.source)?;
                                b.cache_control
                            }
                            Input::SearchResult(b) => {
                                search_result(scan, b)?;
                                b.cache_control
                            }
                            Input::ToolUse(b) => b.cache_control,
                            Input::ToolResult(b) => {
                                tool_result(scan, b.content.as_ref())?;
                                b.cache_control
                            }
                            Input::ServerToolUse(b) => b.cache_control,
                            Input::WebSearchToolResult(b) => b.cache_control,
                            Input::WebFetchToolResult(b) => {
                                match &b.content {
                                    WebFetchToolResultContentParam::Result(result) => {
                                        document(scan, &result.content.source)?;
                                        record(scan, result.content.cache_control)?;
                                    }
                                    WebFetchToolResultContentParam::Error(_) => { /* 错误结果无文档。 */
                                    }
                                }
                                b.cache_control
                            }
                            Input::CodeExecutionToolResult(b) => b.cache_control,
                            Input::BashCodeExecutionToolResult(b) => b.cache_control,
                            Input::TextEditorCodeExecutionToolResult(b) => b.cache_control,
                            Input::ToolSearchToolResult(b) => b.cache_control,
                            Input::ContainerUpload(b) => b.cache_control,
                            Input::AdvisorToolResult(b) => b.cache_control,
                            Input::McpToolUse(b) => b.cache_control,
                            Input::McpToolResult(b) => {
                                for text in b.content.iter().flat_map(|content| match content {
                                    McpToolResultContentParam::Blocks(texts) => texts.as_slice(),
                                    McpToolResultContentParam::Text(_) => &[],
                                }) {
                                    record(scan, text.cache_control)?;
                                }
                                b.cache_control
                            }
                            Input::Compaction(b) => b.cache_control,
                            Input::ToolAddition(b) => b.cache_control,
                            Input::ToolRemoval(b) => b.cache_control,
                            Input::Thinking(_)
                            | Input::RedactedThinking(_)
                            | Input::McpToolListing(_)
                            | Input::Fallback(_) => continue,
                        };
                        record(scan, control)?;
                    }
                }
            },
        }
    }
    Ok(())
}

fn projected_item<E: Error>(
    scan: &mut Breakpoints,
    item: &ConversationItem,
    endpoint_url: Option<&EndpointUrl>,
) -> Result<(), E> {
    match item {
        ConversationItem::User(user) => {
            for part in &user.prompt.content {
                match part {
                    PromptContent::Text(t) if non_blank(&t.text).is_some() => {
                        record(scan, t.cache_control)?
                    }
                    PromptContent::Image(img) => record(scan, img.cache_control)?,
                    PromptContent::File(file) if DocumentSourceView::from_file(file).is_some() => {
                        record(scan, None)?
                    }
                    PromptContent::Text(_)
                    | PromptContent::File(_)
                    | PromptContent::Video(_)
                    | PromptContent::Audio(_) => continue,
                }
            }
        }
        ConversationItem::Assistant(a) => {
            let native = a
                .messages_content
                .as_deref()
                .filter(|list| list.iter().any(messages_block_is_sendable));
            match native {
                Some(blocks) => replay(scan, blocks)?,
                None => {
                    for block in &a.content {
                        match block {
                            ContentBlock::ToolUse(t) => record(scan, t.cache_control)?,
                            ContentBlock::Compaction(_)
                                if ContentBlockView::from_non_text(block, endpoint_url)
                                    .is_some() =>
                            {
                                record(scan, None)?
                            }
                            ContentBlock::Text(_) | ContentBlock::Refusal(_) => {
                                let Some((_, control)) = assistant_text_block(block) else {
                                    continue;
                                };
                                record(scan, control.copied())?;
                            }
                            ContentBlock::Compaction(_)
                            | ContentBlock::Thinking(_)
                            | ContentBlock::RedactedThinking(_)
                            | ContentBlock::Image(_)
                            | ContentBlock::Audio(_)
                            | ContentBlock::Video(_)
                            | ContentBlock::File(_)
                            | ContentBlock::ToolResult(_) => continue,
                        }
                    }
                }
            }
        }
        ConversationItem::MessagesPause(pause) => replay(scan, &pause.content)?,
        ConversationItem::BackendToolCall(_) => record(scan, None)?,
        ConversationItem::Compaction(c) => {
            match resolve_compaction(c, ApiProtocol::AnthropicMessages, endpoint_url) {
                CompactionResolution::NativeAnthropic(_) | CompactionResolution::Summary(_) => {
                    record(scan, None)?
                }
                CompactionResolution::Empty
                | CompactionResolution::IncompatibleNative
                | CompactionResolution::NativeResponses(_) => {
                    // 忽略未写出的压缩项，保留前一个有效块的断点。
                }
            }
        }
        ConversationItem::System(_)
        | ConversationItem::ToolResult(_)
        | ConversationItem::Reasoning(_)
        | ConversationItem::ResponsesOutput(_) => { /* 无额外可缓存块。 */ }
    }
    Ok(())
}

fn replay<E: Error>(scan: &mut Breakpoints, blocks: &[History]) -> Result<(), E> {
    for block in blocks
        .iter()
        .filter(|block| messages_block_is_sendable(block))
    {
        let control = match block {
            History::Text(b) => b.cache_control,
            History::ToolUse(b) => b.cache_control,
            History::ServerToolUse(b) => b.cache_control,
            History::WebSearchToolResult(b) => b.cache_control,
            History::WebFetchToolResult(b) => b.cache_control,
            History::CodeExecutionToolResult(b) => b.cache_control,
            History::BashCodeExecutionToolResult(b) => b.cache_control,
            History::TextEditorCodeExecutionToolResult(b) => b.cache_control,
            History::ToolSearchToolResult(b) => b.cache_control,
            History::ContainerUpload(b) => b.cache_control,
            History::AdvisorToolResult(b) => b.cache_control,
            History::McpToolUse(b) => b.cache_control,
            History::McpToolResult(b) => b.cache_control,
            History::Compaction(_) => None,
            History::Thinking(_)
            | History::RedactedThinking(_)
            | History::Image(_)
            | History::McpToolListing(_)
            | History::Fallback(_)
            | History::Unknown => continue,
        };
        record(scan, control)?;
    }
    Ok(())
}
