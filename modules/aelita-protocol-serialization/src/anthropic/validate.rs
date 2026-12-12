//! Anthropic Messages (`2026-10-21`) 请求与历史回放块边界校验。

use aelita_json::{SchemaDialect, validate_anthropic_input_schema, validate_map_strict_schema};
use aelita_protocol::anthropic::types::content::{
    AdvisorToolResultContent, BashCodeExecutionToolResultContent, CodeExecutionToolResultContent,
    CompactionBlock, ContentBlock as MessagesContentBlock, DocumentSource, McpToolResultContent,
    TextEditorCodeExecutionToolResultContent, ToolSearchToolResultContent,
    WebFetchToolResultContent,
};
use aelita_protocol::anthropic::types::input::{
    ContentBlockSourceContent, ContentBlockSourceItem, DocumentBlockBody, DocumentSourceParam,
    ImageSourceParam, InputContentBlock, McpToolResultContentParam, MessageContent, MessageParam,
    RequestCitation, SearchResultBlockBody, SystemContentBlock, SystemMessageContent,
    SystemPromptParam, ToolResultContent, ToolResultContentBlock, ToolSearchToolResultContentParam,
    WebFetchToolResultContentParam,
};
use aelita_protocol::anthropic::types::request::{
    AnthropicRequestOptions, ContainerParam, CreateMessageRequest, DiagnosticsParam,
    FallbackCreditTokenParam, FallbackSpec, FallbacksParam, JsonOutputFormat,
    MIN_THINKING_BUDGET_TOKENS, McpServerUrlDefinition, OutputConfig, ThinkingConfig, ThreadParam,
    TokenTaskBudget,
};
use aelita_protocol::anthropic::types::tools::{
    BuiltInTool, Tool, ToolAdditionTarget, ToolChangeBlock, ToolChoice, ToolRemovalTarget,
    WebFetchUrlSourceRule, WebFetchUrlSources,
};
use serde::ser::Error as SerializeError;
use serde_json::Value;

fn require_non_empty<E: SerializeError>(value: &str, field: &str) -> Result<(), E> {
    if value.is_empty() {
        return Err(E::custom(format!("Anthropic {field} must not be empty")));
    }
    Ok(())
}

fn reject_user_citations<E: SerializeError>(
    citations: Option<&[RequestCitation]>,
    field: &str,
) -> Result<(), E> {
    match citations {
        Some(list) if !list.is_empty() => Err(E::custom(format!(
            "Anthropic 2026-10-21 forbids non-empty {field} inside user messages"
        ))),
        Some(_) | None => Ok(()),
    }
}

pub(super) const fn is_continuation(thread: Option<&ThreadParam>) -> bool {
    match thread {
        Some(ThreadParam::Continue { .. }) => true,
        Some(ThreadParam::Create) | None => false,
    }
}

pub(super) fn validate_thread<E: SerializeError>(
    thread: &ThreadParam,
    has_system: bool,
    has_tools: bool,
) -> Result<(), E> {
    match thread {
        ThreadParam::Create => Ok(()),
        ThreadParam::Continue {
            previous_message_id,
        } => {
            require_non_empty(previous_message_id, "thread.previous_message_id")?;
            if has_system {
                return Err(E::custom(
                    "Anthropic thread.continue forbids carrying top-level system prompt",
                ));
            }
            if has_tools {
                return Err(E::custom(
                    "Anthropic thread.continue forbids carrying top-level tools",
                ));
            }
            Ok(())
        }
    }
}

pub(super) fn validate_create_request<E: SerializeError>(
    req: &CreateMessageRequest,
    mode: super::CompactionMode,
    choice: Option<&ToolChoice>,
) -> Result<(), E> {
    require_non_empty(&req.model, "model")?;
    let has_config_format = req
        .output_config
        .as_ref()
        .is_some_and(|cfg| !mode.summarize && cfg.format.is_some());
    let legacy_format = req.output_format.as_ref().filter(|_| !mode.summarize);
    if has_config_format && legacy_format.is_some() {
        return Err(E::custom(
            "Anthropic output_config.format cannot be combined with deprecated output_format",
        ));
    }
    let has_output_format = has_config_format || legacy_format.is_some();
    // 零预算只预热缓存。手动 thinking 的预算限制由下方 validate_thinking 统一检查。
    if req.max_tokens == 0 {
        if req.stream == Some(true) || has_output_format {
            return Err(E::custom(
                "Messages cache prewarm cannot stream or request structured output",
            ));
        }
        match choice {
            Some(ToolChoice::Any { .. } | ToolChoice::Tool { .. }) => {
                return Err(E::custom("Messages cache prewarm cannot force a tool call"));
            }
            Some(ToolChoice::Auto { .. } | ToolChoice::None) | None => {
                // 未要求生成工具调用。
            }
        }
    }
    let continuing = is_continuation(req.thread.as_ref());
    validate_messages(&req.messages, has_output_format, req.thread.as_ref(), mode)?;
    match req.thread.as_ref() {
        Some(thread) => validate_thread(thread, req.system.is_some(), req.tools.is_some())?,
        None => {
            // 未启用服务端 thread 续传。
        }
    }
    match req.system.as_ref() {
        Some(system) => validate_system_prompt(system)?,
        None => {
            // 未设置顶层 system prompt。
        }
    }
    match req.stop_sequences.as_ref().filter(|_| !mode.summarize) {
        Some(stops) => {
            for stop in stops {
                require_non_empty(stop, "stop_sequences entry")?;
            }
        }
        None => {
            // 未设置停止序列。
        }
    }
    match req.tools.as_ref() {
        Some(tools) => {
            for tool in tools {
                validate_tool(tool)?;
            }
        }
        None => {
            // 未声明工具列表。
        }
    }
    let dynamic_tools = continuing || has_inline_tools(&req.messages);
    let has_tools = dynamic_tools || req.tools.as_ref().is_some_and(|tools| !tools.is_empty());
    validate_thinking_options(
        req.thinking,
        req.max_tokens,
        req.fallbacks.as_ref(),
        req.betas.as_deref(),
        has_tools,
    )?;
    match choice {
        Some(ToolChoice::Tool { name, .. })
            if !dynamic_tools
                && req.tools.as_deref().is_none_or(|tools| {
                    !tools.iter().any(|tool| tool_provides_name(tool, name))
                }) =>
        {
            return Err(E::custom("Anthropic tool_choice names an unavailable tool"));
        }
        Some(choice) => validate_tool_choice(choice, has_tools, req.thinking)?,
        None => {
            // 未显式配置 tool_choice。
        }
    }
    match req.output_config.as_ref() {
        Some(output_config) => validate_output_config(output_config, mode)?,
        None => {
            // 未配置 output_config。
        }
    }
    match legacy_format {
        Some(output_format) => validate_json_output_format(output_format)?,
        None => {
            // 未配置旧版 output_format。
        }
    }
    validate_diagnostics(req.diagnostics.as_ref())?;
    validate_fallback_credit_token(req.fallback_credit_token.as_ref())?;
    validate_mcp_servers(req.mcp_servers.as_deref())?;
    validate_container(req.container.as_ref())
}

pub(super) fn validate_request_options<E: SerializeError>(
    opts: &AnthropicRequestOptions,
    has_output_format: bool,
    mode: super::CompactionMode,
) -> Result<(), E> {
    match opts.system.as_ref() {
        Some(system) => validate_system_prompt(system)?,
        None => {
            // 未覆写顶层 system prompt。
        }
    }
    match opts.messages.as_ref() {
        Some(messages) => {
            validate_messages(messages, has_output_format, opts.thread.as_ref(), mode)?
        }
        None => {
            // 未覆写消息列表。
        }
    }
    match opts.output_config.as_ref() {
        Some(output_config) => validate_output_config(output_config, mode)?,
        None => {
            // 未在 options 中配置 output_config。
        }
    }
    match opts.output_format.as_ref().filter(|_| !mode.summarize) {
        Some(output_format) => validate_json_output_format(output_format)?,
        None => {
            // 未在 options 中配置旧版 output_format。
        }
    }
    validate_diagnostics(opts.diagnostics.as_ref())?;
    validate_fallback_credit_token(opts.fallback_credit_token.as_ref())?;
    validate_mcp_servers(opts.mcp_servers.as_deref())?;
    validate_container(opts.container.as_ref())
}

fn validate_diagnostics<E: SerializeError>(diag: Option<&DiagnosticsParam>) -> Result<(), E> {
    match diag.and_then(|d| d.previous_message_id.as_deref()) {
        Some(id) => require_non_empty(id, "diagnostics.previous_message_id"),
        None => Ok(()),
    }
}

fn validate_fallback_credit_token<E: SerializeError>(
    token: Option<&FallbackCreditTokenParam>,
) -> Result<(), E> {
    match token {
        Some(FallbackCreditTokenParam::Token(tok)) => {
            require_non_empty(tok, "fallback_credit_token")
        }
        Some(FallbackCreditTokenParam::Config(cfg)) => {
            require_non_empty(&cfg.token, "fallback_credit_token.token")
        }
        None => Ok(()),
    }
}

fn validate_mcp_servers<E: SerializeError>(
    servers: Option<&[McpServerUrlDefinition]>,
) -> Result<(), E> {
    match servers {
        Some(list) => {
            for server in list {
                require_non_empty(&server.name, "mcp_servers[].name")?;
                require_non_empty(&server.url, "mcp_servers[].url")?;
            }
            Ok(())
        }
        None => Ok(()),
    }
}

fn validate_container<E: SerializeError>(container: Option<&ContainerParam>) -> Result<(), E> {
    match container {
        Some(ContainerParam::Id(id)) => require_non_empty(id, "container"),
        Some(ContainerParam::Config(cfg)) => {
            match cfg.id.as_deref() {
                Some(id) => require_non_empty(id, "container.id")?,
                None => {
                    // 未指定容器 ID。
                }
            }
            match cfg.skills.as_deref() {
                Some(skills) => {
                    for skill in skills {
                        require_non_empty(&skill.skill_id, "container.skills[].skill_id")?;
                    }
                }
                None => {
                    // 未挂载容器技能。
                }
            }
            Ok(())
        }
        None => Ok(()),
    }
}

fn validate_system_prompt<E: SerializeError>(system: &SystemPromptParam) -> Result<(), E> {
    match system {
        SystemPromptParam::Text(_) => Ok(()),
        SystemPromptParam::Blocks(blocks) => {
            if blocks.is_empty() {
                return Err(E::custom("Anthropic system block array must not be empty"));
            }
            for block in blocks {
                require_non_empty(&block.text, "system[].text")?;
            }
            Ok(())
        }
    }
}

const fn is_server_tool_result_block(block: &InputContentBlock) -> bool {
    match block {
        InputContentBlock::WebSearchToolResult(_)
        | InputContentBlock::WebFetchToolResult(_)
        | InputContentBlock::CodeExecutionToolResult(_)
        | InputContentBlock::BashCodeExecutionToolResult(_)
        | InputContentBlock::TextEditorCodeExecutionToolResult(_)
        | InputContentBlock::ToolSearchToolResult(_)
        | InputContentBlock::AdvisorToolResult(_)
        | InputContentBlock::McpToolResult(_) => true,
        InputContentBlock::Text(_)
        | InputContentBlock::Image(_)
        | InputContentBlock::Document(_)
        | InputContentBlock::SearchResult(_)
        | InputContentBlock::Thinking(_)
        | InputContentBlock::RedactedThinking(_)
        | InputContentBlock::ToolUse(_)
        | InputContentBlock::ToolResult(_)
        | InputContentBlock::ServerToolUse(_)
        | InputContentBlock::ContainerUpload(_)
        | InputContentBlock::McpToolUse(_)
        | InputContentBlock::McpToolListing(_)
        | InputContentBlock::Compaction(_)
        | InputContentBlock::Fallback(_)
        | InputContentBlock::ToolAddition(_)
        | InputContentBlock::ToolRemoval(_) => false,
    }
}

fn can_precede_mid_system_message(prev: Option<&MessageParam>) -> bool {
    match prev {
        Some(MessageParam::User { .. } | MessageParam::System { .. }) => true,
        Some(MessageParam::Assistant { content }) => match content {
            MessageContent::Blocks(blocks) => {
                blocks.last().is_some_and(is_server_tool_result_block)
            }
            MessageContent::Text(_) => false,
        },
        None => false,
    }
}

fn trailing_assistant_prefill_text(content: &MessageContent) -> Option<&str> {
    match content {
        MessageContent::Text(text) => Some(text.as_str()),
        MessageContent::Blocks(blocks) => match blocks.last() {
            Some(InputContentBlock::Text(tb)) => Some(tb.text.as_str()),
            Some(
                InputContentBlock::Image(_)
                | InputContentBlock::Document(_)
                | InputContentBlock::SearchResult(_)
                | InputContentBlock::Thinking(_)
                | InputContentBlock::RedactedThinking(_)
                | InputContentBlock::ToolUse(_)
                | InputContentBlock::ToolResult(_)
                | InputContentBlock::ServerToolUse(_)
                | InputContentBlock::WebSearchToolResult(_)
                | InputContentBlock::WebFetchToolResult(_)
                | InputContentBlock::CodeExecutionToolResult(_)
                | InputContentBlock::BashCodeExecutionToolResult(_)
                | InputContentBlock::TextEditorCodeExecutionToolResult(_)
                | InputContentBlock::ToolSearchToolResult(_)
                | InputContentBlock::ContainerUpload(_)
                | InputContentBlock::AdvisorToolResult(_)
                | InputContentBlock::McpToolUse(_)
                | InputContentBlock::McpToolResult(_)
                | InputContentBlock::McpToolListing(_)
                | InputContentBlock::Compaction(_)
                | InputContentBlock::Fallback(_)
                | InputContentBlock::ToolAddition(_)
                | InputContentBlock::ToolRemoval(_),
            )
            | None => None,
        },
    }
}

fn validate_messages<E: SerializeError>(
    messages: &[MessageParam],
    has_output_format: bool,
    thread: Option<&ThreadParam>,
    mode: super::CompactionMode,
) -> Result<(), E> {
    // thread.continue 可用空增量恢复上一轮 pause_turn。
    if messages.is_empty() && !is_continuation(thread) {
        return Err(E::custom(
            "Anthropic Messages requires at least one message",
        ));
    }
    for (idx, message) in messages.iter().enumerate() {
        // 签名绑定摘要前缀。不能挪动它或静默删除前面的真实消息。
        for (position, block) in super::message_blocks(message).iter().enumerate() {
            let InputContentBlock::Compaction(summary) = block else {
                continue;
            };
            super::check_summary_position(
                summary.signature.is_some(),
                idx == 0 && position == 0,
                mode.signed_history,
            )?;
        }
        match message {
            MessageParam::User { content } => validate_user_content(content, thread)?,
            MessageParam::Assistant { content } => validate_assistant_content(content, thread)?,
            MessageParam::System {
                content,
                clear_at,
                output_config,
            } => {
                if idx == 0 {
                    return Err(E::custom(
                        "Anthropic system role message cannot be the first entry in messages",
                    ));
                }
                if !can_precede_mid_system_message(messages.get(idx - 1)) {
                    return Err(E::custom(
                        "Anthropic mid-conversation system role message must follow a user message or an assistant message ending with a server tool result",
                    ));
                }
                if content.is_none() && clear_at.is_none() && output_config.is_none() {
                    return Err(E::custom(
                        "Anthropic system role message must specify content, clear_at, or output_config",
                    ));
                }
                let effort_only = output_config.is_some_and(|cfg| cfg.effort.is_some());
                match content.as_ref() {
                    Some(SystemMessageContent::Blocks(blocks))
                        if blocks.is_empty() && effort_only =>
                    {
                        // 仅变更输出强度的中段系统消息允许 `content: []`。
                    }
                    Some(sys_content) => validate_system_message_content(sys_content)?,
                    None => {
                        // 仅携带 `clear_at` 或 `output_config` 的中段系统消息合法。
                    }
                }
            }
        }
    }
    match messages.last() {
        Some(MessageParam::Assistant {
            content: MessageContent::Blocks(blocks),
        }) if mode.summarize
            && let Some(InputContentBlock::ToolUse(_)) = blocks.last() =>
        {
            return Err(E::custom(
                "Messages compaction requires the pending tool result",
            ));
        }
        Some(MessageParam::Assistant { content }) => match trailing_assistant_prefill_text(content)
        {
            Some(prefill) => {
                if prefill.chars().last().is_some_and(char::is_whitespace) {
                    return Err(E::custom(
                        "Anthropic assistant prefill must not end with whitespace",
                    ));
                }
                if has_output_format {
                    return Err(E::custom(
                        "Anthropic assistant prefill cannot be combined with output_config.format",
                    ));
                }
            }
            None => {
                // 非文本预填（如 `pause_turn` 续传结尾的服务端工具块）不受预填限制。
            }
        },
        Some(MessageParam::User { .. } | MessageParam::System { .. }) | None => {
            // 末尾非 assistant 消息，无预填约束。
        }
    }
    Ok(())
}

fn validate_system_message_content<E: SerializeError>(
    content: &SystemMessageContent,
) -> Result<(), E> {
    match content {
        SystemMessageContent::Text(text) => require_non_empty(text, "system message content"),
        SystemMessageContent::Blocks(blocks) => {
            if blocks.is_empty() {
                return Err(E::custom(
                    "Anthropic system message content blocks must not be empty",
                ));
            }
            for block in blocks {
                match block {
                    SystemContentBlock::Text(tb) => require_non_empty(&tb.text, "text.text")?,
                    SystemContentBlock::ToolAddition(add) => validate_tool_addition(&add.tool)?,
                    SystemContentBlock::ToolRemoval(rem) => validate_tool_removal(&rem.tool)?,
                }
            }
            Ok(())
        }
    }
}

fn validate_user_content<E: SerializeError>(
    content: &MessageContent,
    thread: Option<&ThreadParam>,
) -> Result<(), E> {
    match content {
        MessageContent::Text(text) => require_non_empty(text, "user message content"),
        MessageContent::Blocks(blocks) => {
            if blocks.is_empty() {
                return Err(E::custom(
                    "Anthropic user message content blocks must not be empty",
                ));
            }
            // 原生消息保留调用方的块顺序，客户端工具结果必须连续放在正文之前。
            let mut has_body = false;
            for block in blocks {
                match block {
                    InputContentBlock::ToolResult(_) if has_body => {
                        return Err(E::custom(
                            "Anthropic user tool_result blocks must precede other content",
                        ));
                    }
                    InputContentBlock::ToolResult(_) => {
                        // 仍在本轮并行工具结果的前缀中。
                    }
                    InputContentBlock::Thinking(_)
                    | InputContentBlock::RedactedThinking(_)
                    | InputContentBlock::ToolUse(_)
                    | InputContentBlock::ServerToolUse(_)
                    | InputContentBlock::McpToolUse(_)
                    | InputContentBlock::McpToolListing(_) => {
                        return Err(E::custom(
                            "Anthropic user message contains an assistant block",
                        ));
                    }
                    InputContentBlock::WebSearchToolResult(_)
                    | InputContentBlock::WebFetchToolResult(_)
                    | InputContentBlock::CodeExecutionToolResult(_)
                    | InputContentBlock::BashCodeExecutionToolResult(_)
                    | InputContentBlock::TextEditorCodeExecutionToolResult(_)
                    | InputContentBlock::ToolSearchToolResult(_)
                    | InputContentBlock::AdvisorToolResult(_)
                    | InputContentBlock::McpToolResult(_) => {
                        return Err(E::custom(
                            "Anthropic server tool results belong to the assistant",
                        ));
                    }
                    InputContentBlock::Text(_)
                    | InputContentBlock::Image(_)
                    | InputContentBlock::Document(_)
                    | InputContentBlock::SearchResult(_)
                    | InputContentBlock::ContainerUpload(_)
                    | InputContentBlock::Compaction(_)
                    | InputContentBlock::Fallback(_)
                    | InputContentBlock::ToolAddition(_)
                    | InputContentBlock::ToolRemoval(_) => has_body = true,
                }
                validate_input_block(block, true, thread)?;
            }
            Ok(())
        }
    }
}

fn validate_assistant_content<E: SerializeError>(
    content: &MessageContent,
    thread: Option<&ThreadParam>,
) -> Result<(), E> {
    match content {
        MessageContent::Text(text) => require_non_empty(text, "assistant message content"),
        MessageContent::Blocks(blocks) => {
            if blocks.is_empty() {
                return Err(E::custom(
                    "Anthropic assistant message content blocks must not be empty",
                ));
            }
            for block in blocks {
                match block {
                    InputContentBlock::Image(_)
                    | InputContentBlock::Document(_)
                    | InputContentBlock::ToolResult(_) => {
                        return Err(E::custom(
                            "Anthropic assistant message cannot contain image, document, or tool_result blocks",
                        ));
                    }
                    other => validate_input_block(other, false, thread)?,
                }
            }
            Ok(())
        }
    }
}

fn validate_image_source<E: SerializeError>(source: &ImageSourceParam) -> Result<(), E> {
    match source {
        ImageSourceParam::Base64 { data, .. } => require_non_empty(data, "image.source.data"),
        ImageSourceParam::Url { url } => require_non_empty(url, "image.source.url"),
        ImageSourceParam::File { file_id } => require_non_empty(file_id, "image.source.file_id"),
    }
}

fn validate_document_source<E: SerializeError>(
    source: &DocumentSourceParam,
    forbid_citations: bool,
) -> Result<(), E> {
    match source {
        DocumentSourceParam::Base64 { data, .. } | DocumentSourceParam::Text { data, .. } => {
            require_non_empty(data, "document.source.data")
        }
        DocumentSourceParam::Url { url } => require_non_empty(url, "document.source.url"),
        DocumentSourceParam::File { file_id } => {
            require_non_empty(file_id, "document.source.file_id")
        }
        DocumentSourceParam::Content { content } => match content {
            ContentBlockSourceContent::Text(text) => {
                require_non_empty(text, "document.source.content")
            }
            ContentBlockSourceContent::Blocks(items) => {
                if items.is_empty() {
                    return Err(E::custom(
                        "Anthropic document content source array must not be empty",
                    ));
                }
                for item in items {
                    match item {
                        ContentBlockSourceItem::Text(tb) => {
                            require_non_empty(&tb.text, "document.source.content[].text")?;
                            if forbid_citations {
                                reject_user_citations(
                                    tb.citations.as_deref(),
                                    "document.source.content[].citations",
                                )?;
                            }
                        }
                        ContentBlockSourceItem::Image(img) => validate_image_source(&img.source)?,
                    }
                }
                Ok(())
            }
        },
    }
}

fn validate_document_body<E: SerializeError>(
    doc: &DocumentBlockBody,
    forbid_citations: bool,
) -> Result<(), E> {
    validate_document_source(&doc.source, forbid_citations)
}

fn validate_search_result<E: SerializeError>(
    sr: &SearchResultBlockBody,
    forbid_citations: bool,
) -> Result<(), E> {
    require_non_empty(&sr.source, "search_result.source")?;
    require_non_empty(&sr.title, "search_result.title")?;
    for text_block in &sr.content {
        require_non_empty(&text_block.text, "search_result.content[].text")?;
        if forbid_citations {
            reject_user_citations(
                text_block.citations.as_deref(),
                "search_result.content[].citations",
            )?;
        }
    }
    Ok(())
}

fn validate_input_block<E: SerializeError>(
    block: &InputContentBlock,
    forbid_citations: bool,
    thread: Option<&ThreadParam>,
) -> Result<(), E> {
    match block {
        InputContentBlock::Text(tb) => {
            require_non_empty(&tb.text, "text.text")?;
            if forbid_citations {
                reject_user_citations(tb.citations.as_deref(), "text.citations")?;
            }
            Ok(())
        }
        InputContentBlock::Image(img) => validate_image_source(&img.source),
        InputContentBlock::Document(doc) => validate_document_body(doc, forbid_citations),
        InputContentBlock::SearchResult(sr) => validate_search_result(sr, forbid_citations),
        InputContentBlock::Thinking(tb) => require_non_empty(&tb.signature, "thinking.signature"),
        InputContentBlock::RedactedThinking(rt) => {
            require_non_empty(&rt.data, "redacted_thinking.data")
        }
        InputContentBlock::ToolUse(tu) => {
            require_non_empty(&tu.id, "tool_use.id")?;
            require_non_empty(&tu.name, "tool_use.name")
        }
        InputContentBlock::ToolResult(tr) => {
            require_non_empty(&tr.tool_use_id, "tool_result.tool_use_id")?;
            match tr.content.as_ref() {
                Some(ToolResultContent::Blocks(items)) => {
                    for item in items {
                        match item {
                            ToolResultContentBlock::Text(tb) => {
                                require_non_empty(&tb.text, "tool_result.content[].text")?;
                                if forbid_citations {
                                    reject_user_citations(
                                        tb.citations.as_deref(),
                                        "tool_result.content[].citations",
                                    )?;
                                }
                            }
                            ToolResultContentBlock::Image(img) => {
                                validate_image_source(&img.source)?;
                            }
                            ToolResultContentBlock::Document(doc) => {
                                validate_document_body(doc, forbid_citations)?;
                            }
                            ToolResultContentBlock::SearchResult(sr) => {
                                validate_search_result(sr, forbid_citations)?;
                            }
                            ToolResultContentBlock::ToolReference(r) => {
                                require_non_empty(&r.tool_name, "tool_reference.tool_name")?;
                            }
                            ToolResultContentBlock::BrowserState(_) => {
                                // `BrowserState` 字段均由类型结构约束。
                            }
                        }
                    }
                }
                Some(ToolResultContent::Text(_)) | None => {
                    // 纯文本或未提供内容的工具结果无需遍历块。
                }
            }
            Ok(())
        }
        InputContentBlock::ServerToolUse(stu) => {
            require_non_empty(&stu.id, "server_tool_use.id")?;
            // `ServerToolName` 为开放字符串枚举，保留非空未知名称以向前兼容新增服务端工具。
            require_non_empty(stu.name.as_str(), "server_tool_use.name")
        }
        InputContentBlock::WebSearchToolResult(ws) => {
            require_non_empty(&ws.tool_use_id, "web_search_tool_result.tool_use_id")
        }
        InputContentBlock::WebFetchToolResult(wf) => {
            require_non_empty(&wf.tool_use_id, "web_fetch_tool_result.tool_use_id")?;
            match &wf.content {
                WebFetchToolResultContentParam::Result(res) => {
                    require_non_empty(&res.url, "web_fetch_result.url")?;
                    validate_document_source(&res.content.source, forbid_citations)
                }
                WebFetchToolResultContentParam::Error(_) => Ok(()),
            }
        }
        InputContentBlock::CodeExecutionToolResult(ce) => {
            require_non_empty(&ce.tool_use_id, "code_execution_tool_result.tool_use_id")?;
            match ce.content {
                CodeExecutionToolResultContent::Unknown => Err(E::custom(
                    "Anthropic code_execution_tool_result content variant is unknown",
                )),
                CodeExecutionToolResultContent::Error(_)
                | CodeExecutionToolResultContent::Result(_)
                | CodeExecutionToolResultContent::EncryptedResult(_) => Ok(()),
            }
        }
        InputContentBlock::BashCodeExecutionToolResult(b) => {
            require_non_empty(
                &b.tool_use_id,
                "bash_code_execution_tool_result.tool_use_id",
            )?;
            match b.content {
                BashCodeExecutionToolResultContent::Unknown => Err(E::custom(
                    "Anthropic bash_code_execution_tool_result content variant is unknown",
                )),
                BashCodeExecutionToolResultContent::Error(_)
                | BashCodeExecutionToolResultContent::Result(_) => Ok(()),
            }
        }
        InputContentBlock::TextEditorCodeExecutionToolResult(te) => {
            require_non_empty(
                &te.tool_use_id,
                "text_editor_code_execution_tool_result.tool_use_id",
            )?;
            match te.content {
                TextEditorCodeExecutionToolResultContent::Unknown => Err(E::custom(
                    "Anthropic text_editor_code_execution_tool_result content variant is unknown",
                )),
                TextEditorCodeExecutionToolResultContent::Error(_)
                | TextEditorCodeExecutionToolResultContent::ViewResult(_)
                | TextEditorCodeExecutionToolResultContent::CreateResult(_)
                | TextEditorCodeExecutionToolResultContent::StrReplaceResult(_) => Ok(()),
            }
        }
        InputContentBlock::ToolSearchToolResult(ts) => {
            require_non_empty(&ts.tool_use_id, "tool_search_tool_result.tool_use_id")?;
            match &ts.content {
                ToolSearchToolResultContentParam::Result(res) => {
                    for item in &res.tool_references {
                        require_non_empty(&item.tool_name, "tool_reference.tool_name")?;
                    }
                    Ok(())
                }
                ToolSearchToolResultContentParam::Error(_) => Ok(()),
            }
        }
        InputContentBlock::ContainerUpload(cu) => {
            require_non_empty(&cu.file_id, "container_upload.file_id")
        }
        InputContentBlock::AdvisorToolResult(adv) => {
            require_non_empty(&adv.tool_use_id, "advisor_tool_result.tool_use_id")?;
            match adv.content {
                AdvisorToolResultContent::Unknown => Err(E::custom(
                    "Anthropic advisor_tool_result content variant is unknown",
                )),
                AdvisorToolResultContent::Error(_)
                | AdvisorToolResultContent::Result(_)
                | AdvisorToolResultContent::RedactedResult(_) => Ok(()),
            }
        }
        InputContentBlock::McpToolUse(m) => {
            require_non_empty(&m.id, "mcp_tool_use.id")?;
            require_non_empty(&m.name, "mcp_tool_use.name")?;
            require_non_empty(&m.server_name, "mcp_tool_use.server_name")
        }
        InputContentBlock::McpToolResult(mr) => {
            require_non_empty(&mr.tool_use_id, "mcp_tool_result.tool_use_id")?;
            match mr.content.as_ref() {
                Some(McpToolResultContentParam::Blocks(blocks)) => {
                    for tb in blocks {
                        require_non_empty(&tb.text, "mcp_tool_result.content[].text")?;
                        if forbid_citations {
                            reject_user_citations(
                                tb.citations.as_deref(),
                                "mcp_tool_result.content[].citations",
                            )?;
                        }
                    }
                    Ok(())
                }
                Some(McpToolResultContentParam::Text(_)) | None => Ok(()),
            }
        }
        InputContentBlock::McpToolListing(ml) => {
            require_non_empty(&ml.mcp_server_name, "mcp_tool_listing.mcp_server_name")
        }
        InputContentBlock::Compaction(c) => {
            validate_compaction(c.signature.as_deref(), c.tool_changes.as_deref(), thread)
        }
        InputContentBlock::Fallback(fb) => {
            require_non_empty(&fb.from.model, "fallback.from.model")?;
            require_non_empty(&fb.to.model, "fallback.to.model")
        }
        InputContentBlock::ToolAddition(_) | InputContentBlock::ToolRemoval(_) => {
            Err(E::custom("Anthropic tool changes require a system message"))
        }
    }
}

fn validate_tool_addition<E: SerializeError>(target: &ToolAdditionTarget) -> Result<(), E> {
    match target {
        ToolAdditionTarget::ToolReference { name } => require_non_empty(name, "tool.name"),
        ToolAdditionTarget::McpToolReference { name, server_name } => {
            require_non_empty(name, "tool.name")?;
            require_non_empty(server_name, "tool.server_name")
        }
        ToolAdditionTarget::McpToolsetReference { server_name } => {
            require_non_empty(server_name, "tool.server_name")
        }
        ToolAdditionTarget::ToolDefinition { definition } => validate_tool(definition),
    }
}

fn validate_tool_removal<E: SerializeError>(target: &ToolRemovalTarget) -> Result<(), E> {
    match target {
        ToolRemovalTarget::ToolReference { name } => require_non_empty(name, "tool.name"),
        ToolRemovalTarget::McpToolReference { name, server_name } => {
            require_non_empty(name, "tool.name")?;
            require_non_empty(server_name, "tool.server_name")
        }
        ToolRemovalTarget::McpToolsetReference { server_name } => {
            require_non_empty(server_name, "tool.server_name")
        }
    }
}

fn validate_tool_change<E: SerializeError>(change: &ToolChangeBlock) -> Result<(), E> {
    match change {
        ToolChangeBlock::ToolAddition(add) => validate_tool_addition(&add.tool),
        ToolChangeBlock::ToolRemoval(rem) => validate_tool_removal(&rem.tool),
    }
}

fn validate_domains<E: SerializeError>(
    allowed: Option<&[String]>,
    blocked: Option<&[String]>,
    tool_name: &str,
) -> Result<(), E> {
    if allowed.is_some_and(|list| !list.is_empty()) && blocked.is_some_and(|list| !list.is_empty())
    {
        return Err(E::custom(format!(
            "Anthropic {tool_name} tool cannot specify both allowed_domains and blocked_domains"
        )));
    }
    Ok(())
}

fn validate_positive_u32<E: SerializeError>(value: Option<u32>, field: &str) -> Result<(), E> {
    if value == Some(0) {
        return Err(E::custom(format!("Anthropic {field} must be >= 1")));
    }
    Ok(())
}

fn validate_positive_u64<E: SerializeError>(value: Option<u64>, field: &str) -> Result<(), E> {
    if value == Some(0) {
        return Err(E::custom(format!("Anthropic {field} must be >= 1")));
    }
    Ok(())
}

fn validate_url_source_rule<E: SerializeError>(rule: &WebFetchUrlSourceRule) -> Result<(), E> {
    match rule {
        WebFetchUrlSourceRule::All | WebFetchUrlSourceRule::None => Ok(()),
        WebFetchUrlSourceRule::Only { tools } | WebFetchUrlSourceRule::Except { tools } => {
            for tool in tools {
                require_non_empty(&tool.name, "url_sources.tools[].name")?;
            }
            Ok(())
        }
    }
}

fn validate_url_sources<E: SerializeError>(sources: Option<&WebFetchUrlSources>) -> Result<(), E> {
    let Some(sources) = sources else {
        return Ok(());
    };
    match sources.client_tool_results.as_ref() {
        Some(rule) => validate_url_source_rule(rule)?,
        None => {
            // 未配置客户端工具结果 URL 规则。
        }
    }
    match sources.server_tool_results.as_ref() {
        Some(rule) => validate_url_source_rule(rule),
        None => Ok(()),
    }
}

fn validate_web_fetch_fields<E: SerializeError>(
    allowed_domains: Option<&[String]>,
    blocked_domains: Option<&[String]>,
    max_uses: Option<u32>,
    max_content_tokens: Option<u64>,
    url_sources: Option<&WebFetchUrlSources>,
) -> Result<(), E> {
    validate_domains(allowed_domains, blocked_domains, "web_fetch")?;
    validate_positive_u32(max_uses, "web_fetch.max_uses")?;
    validate_positive_u64(max_content_tokens, "web_fetch.max_content_tokens")?;
    validate_url_sources(url_sources)
}

pub(super) fn validate_tool<E: SerializeError>(tool: &Tool) -> Result<(), E> {
    match tool {
        Tool::Custom(custom) => {
            require_non_empty(&custom.name, "tool.name")?;
            if custom.strict == Some(true) {
                validate_anthropic_input_schema(&custom.input_schema).map_err(E::custom)?;
            }
            Ok(())
        }
        Tool::BuiltIn(builtin) => match builtin {
            BuiltInTool::Advisor20260301(adv) => {
                require_non_empty(&adv.model, "advisor.model")?;
                validate_positive_u32(adv.max_tokens, "advisor.max_tokens")?;
                validate_positive_u32(adv.max_uses, "advisor.max_uses")
            }
            BuiltInTool::Computer20241022(comp) | BuiltInTool::Computer20250124(comp) => {
                validate_positive_u32(Some(comp.display_width_px), "computer.display_width_px")?;
                validate_positive_u32(Some(comp.display_height_px), "computer.display_height_px")
            }
            BuiltInTool::Computer20251124(comp) => {
                validate_positive_u32(Some(comp.display_width_px), "computer.display_width_px")?;
                validate_positive_u32(Some(comp.display_height_px), "computer.display_height_px")
            }
            BuiltInTool::McpToolset(set) => {
                require_non_empty(&set.mcp_server_name, "mcp_toolset.mcp_server_name")?;
                match set.tools.as_ref() {
                    Some(tools) => {
                        for entry in tools {
                            require_non_empty(&entry.name, "mcp_toolset.tools[].name")?;
                        }
                    }
                    None => {
                        // 未指定子工具覆写列表。
                    }
                }
                Ok(())
            }
            BuiltInTool::TextEditor20250728(ed) => {
                validate_positive_u64(ed.max_characters, "text_editor.max_characters")
            }
            BuiltInTool::WebFetch20250910(wf) | BuiltInTool::WebFetch20260209(wf) => {
                validate_web_fetch_fields(
                    wf.allowed_domains.as_deref(),
                    wf.blocked_domains.as_deref(),
                    wf.max_uses,
                    wf.max_content_tokens,
                    wf.url_sources.as_ref(),
                )
            }
            BuiltInTool::WebFetch20260309(wf) => validate_web_fetch_fields(
                wf.allowed_domains.as_deref(),
                wf.blocked_domains.as_deref(),
                wf.max_uses,
                wf.max_content_tokens,
                wf.url_sources.as_ref(),
            ),
            BuiltInTool::WebFetch20260318(wf) => validate_web_fetch_fields(
                wf.allowed_domains.as_deref(),
                wf.blocked_domains.as_deref(),
                wf.max_uses,
                wf.max_content_tokens,
                wf.url_sources.as_ref(),
            ),
            BuiltInTool::WebSearch20250305(ws) | BuiltInTool::WebSearch20260209(ws) => {
                validate_domains(
                    ws.allowed_domains.as_deref(),
                    ws.blocked_domains.as_deref(),
                    "web_search",
                )?;
                validate_positive_u32(ws.max_uses, "web_search.max_uses")
            }
            BuiltInTool::WebSearch20260318(ws) => {
                validate_domains(
                    ws.allowed_domains.as_deref(),
                    ws.blocked_domains.as_deref(),
                    "web_search",
                )?;
                validate_positive_u32(ws.max_uses, "web_search.max_uses")
            }
            BuiltInTool::Bash20241022(_)
            | BuiltInTool::Bash20250124(_)
            | BuiltInTool::BrowserToolset20260801(_)
            | BuiltInTool::CodeExecution20250522(_)
            | BuiltInTool::CodeExecution20250825(_)
            | BuiltInTool::CodeExecution20260120(_)
            | BuiltInTool::CodeExecution20260521(_)
            | BuiltInTool::ComputerToolset20260801(_)
            | BuiltInTool::Memory20250818(_)
            | BuiltInTool::TextEditor20241022(_)
            | BuiltInTool::TextEditor20250124(_)
            | BuiltInTool::TextEditor20250429(_)
            | BuiltInTool::ToolSearchToolBm25(_)
            | BuiltInTool::ToolSearchToolBm2520251119(_)
            | BuiltInTool::ToolSearchToolRegex(_)
            | BuiltInTool::ToolSearchToolRegex20251119(_) => Ok(()),
        },
    }
}

fn validate_thinking<E: SerializeError>(
    thinking: ThinkingConfig,
    max_tokens: u32,
    interleaved: bool,
) -> Result<(), E> {
    match thinking {
        ThinkingConfig::Enabled { budget_tokens, .. } => {
            if budget_tokens < MIN_THINKING_BUDGET_TOKENS {
                return Err(E::custom(format!(
                    "Anthropic thinking budget {budget_tokens} must be >= {MIN_THINKING_BUDGET_TOKENS}"
                )));
            }
            if budget_tokens >= max_tokens && (!interleaved || max_tokens == 0) {
                return Err(E::custom(format!(
                    "Anthropic thinking budget {budget_tokens} must be < max_tokens {max_tokens}"
                )));
            }
            Ok(())
        }
        ThinkingConfig::Adaptive { .. }
        | ThinkingConfig::BetweenTools
        | ThinkingConfig::Disabled => Ok(()),
    }
}

// 中途增加的工具及服务端工具集没有完整的本地名称表。
pub(super) fn has_inline_tools(messages: &[MessageParam]) -> bool {
    messages.iter().any(|message| {
        let MessageParam::System {
            content: Some(SystemMessageContent::Blocks(blocks)),
            ..
        } = message
        else {
            return false;
        };
        blocks.iter().any(|block| match block {
            SystemContentBlock::ToolAddition(_) => true,
            SystemContentBlock::Text(_) | SystemContentBlock::ToolRemoval(_) => false,
        })
    })
}

pub(super) fn tool_provides_name(tool: &Tool, name: &str) -> bool {
    let builtin = match tool {
        Tool::Custom(custom) => return custom.name == name,
        Tool::BuiltIn(builtin) => builtin,
    };
    // 内置工具的版本号属于 type，tool_choice 使用不带版本号的 name。
    let provided = match builtin {
        BuiltInTool::Advisor20260301(_) => "advisor",
        BuiltInTool::Bash20241022(_) | BuiltInTool::Bash20250124(_) => "bash",
        BuiltInTool::CodeExecution20250522(_)
        | BuiltInTool::CodeExecution20250825(_)
        | BuiltInTool::CodeExecution20260120(_)
        | BuiltInTool::CodeExecution20260521(_) => "code_execution",
        BuiltInTool::Computer20241022(_)
        | BuiltInTool::Computer20250124(_)
        | BuiltInTool::Computer20251124(_) => "computer",
        BuiltInTool::Memory20250818(_) => "memory",
        BuiltInTool::TextEditor20241022(_) | BuiltInTool::TextEditor20250124(_) => {
            "str_replace_editor"
        }
        BuiltInTool::TextEditor20250429(_) | BuiltInTool::TextEditor20250728(_) => {
            "str_replace_based_edit_tool"
        }
        BuiltInTool::ToolSearchToolBm25(_) | BuiltInTool::ToolSearchToolBm2520251119(_) => {
            "tool_search_tool_bm25"
        }
        BuiltInTool::ToolSearchToolRegex(_) | BuiltInTool::ToolSearchToolRegex20251119(_) => {
            "tool_search_tool_regex"
        }
        BuiltInTool::WebFetch20250910(_)
        | BuiltInTool::WebFetch20260209(_)
        | BuiltInTool::WebFetch20260309(_)
        | BuiltInTool::WebFetch20260318(_) => "web_fetch",
        BuiltInTool::WebSearch20250305(_)
        | BuiltInTool::WebSearch20260209(_)
        | BuiltInTool::WebSearch20260318(_) => "web_search",
        BuiltInTool::BrowserToolset20260801(_)
        | BuiltInTool::ComputerToolset20260801(_)
        | BuiltInTool::McpToolset(_) => return true,
    };
    name == provided
}

pub(super) fn validate_tool_choice<E: SerializeError>(
    choice: &ToolChoice,
    has_tools: bool,
    thinking: Option<ThinkingConfig>,
) -> Result<(), E> {
    let forced = match choice {
        ToolChoice::Auto { .. } | ToolChoice::None => false,
        ToolChoice::Any { .. } => true,
        ToolChoice::Tool { name, .. } => {
            require_non_empty(name, "tool_choice.name")?;
            true
        }
    };
    if forced && !has_tools {
        return Err(E::custom(
            "Anthropic forced tool_choice requires at least one tool definition",
        ));
    }
    if forced && super::is_manual_thinking(thinking) {
        return Err(E::custom(
            "Anthropic forced tool_choice is incompatible with manual budget thinking",
        ));
    }
    Ok(())
}

fn validate_task_budget<E: SerializeError>(budget: TokenTaskBudget) -> Result<(), E> {
    if budget.total == 0 {
        return Err(E::custom(
            "Anthropic output_config.task_budget.total must be >= 1",
        ));
    }
    match budget.remaining {
        Some(remaining) if remaining > budget.total => Err(E::custom(
            "Anthropic output_config.task_budget.remaining cannot exceed total",
        )),
        Some(_) | None => Ok(()),
    }
}

fn validate_output_config<E: SerializeError>(
    cfg: &OutputConfig,
    mode: super::CompactionMode,
) -> Result<(), E> {
    match cfg.format.as_ref().filter(|_| !mode.summarize) {
        Some(format) => validate_json_output_format(format)?,
        None => {
            // 未配置结构化输出格式。
        }
    }
    match mode.task_budget(cfg) {
        Some(budget) => validate_task_budget(budget),
        None => Ok(()),
    }
}

fn validate_json_output_format<E: SerializeError>(fmt: &JsonOutputFormat) -> Result<(), E> {
    validate_map_strict_schema(&fmt.schema, SchemaDialect::AnthropicStrict).map_err(E::custom)
}

fn validate_fallback_spec<E: SerializeError>(
    spec: &FallbackSpec,
    base_max_tokens: u32,
    interleaved: bool,
) -> Result<(), E> {
    require_non_empty(&spec.model, "fallbacks[].model")?;
    let effective_max = match spec.max_tokens {
        Some(limit) => limit,
        None => base_max_tokens,
    };
    match spec.thinking {
        Some(thinking) => validate_thinking(thinking, effective_max, interleaved)?,
        None => {
            // 回退项未覆写 thinking 配置。
        }
    }
    match spec.output_config.as_ref() {
        Some(output_config) => {
            validate_output_config(output_config, super::CompactionMode::new(false, false))
        }
        None => Ok(()),
    }
}

// 交错思考的手动预算覆盖多次工具往返。只有工具请求显式启用该 beta 才放宽单次上限。
pub(super) fn validate_thinking_options<E: SerializeError>(
    thinking: Option<ThinkingConfig>,
    base_max_tokens: u32,
    fallbacks: Option<&FallbacksParam>,
    betas: Option<&[String]>,
    has_tools: bool,
) -> Result<(), E> {
    let interleaved = has_tools
        && betas.is_some_and(|values| {
            values
                .iter()
                .any(|beta| beta == "interleaved-thinking-2025-05-14")
        });
    for config in thinking.iter() {
        validate_thinking(*config, base_max_tokens, interleaved)?;
    }
    let Some(FallbacksParam::List(list)) = fallbacks else {
        return Ok(());
    };
    for spec in list {
        validate_fallback_spec(spec, base_max_tokens, interleaved)?;
    }
    Ok(())
}

#[inline]
pub(super) fn validate_json_object<E: SerializeError>(value: &Value, field: &str) -> Result<(), E> {
    if !value.is_object() {
        return Err(E::custom(format!(
            "Anthropic {field} must be a JSON object"
        )));
    }
    Ok(())
}

// 签名属于按需压缩历史，在线程内丢弃它会改变上文。阈值压缩块没有签名。
fn validate_compaction<E: SerializeError>(
    signature: Option<&str>,
    changes: Option<&[ToolChangeBlock]>,
    thread: Option<&ThreadParam>,
) -> Result<(), E> {
    if thread.is_some() && signature.is_some() {
        return Err(E::custom(
            "Anthropic thread cannot replay compaction with a signature",
        ));
    }
    for change in changes.into_iter().flatten() {
        validate_tool_change(change)?;
    }
    Ok(())
}

pub(super) fn validate_native_compaction_block<E: SerializeError>(
    block: &CompactionBlock,
    thread: Option<&ThreadParam>,
) -> Result<(), E> {
    validate_compaction(
        block.signature.as_deref(),
        block.tool_changes.as_deref(),
        thread,
    )
}

pub(super) fn validate_native_messages_block<E: SerializeError>(
    block: &MessagesContentBlock,
    thread: Option<&ThreadParam>,
) -> Result<(), E> {
    match block {
        MessagesContentBlock::Text(_) => Ok(()),
        MessagesContentBlock::ToolUse(tu) => {
            require_non_empty(&tu.id, "replayed tool_use.id")?;
            require_non_empty(&tu.name, "replayed tool_use.name")
        }
        MessagesContentBlock::ServerToolUse(stu) => {
            require_non_empty(&stu.id, "replayed server_tool_use.id")?;
            require_non_empty(stu.name.as_str(), "replayed server_tool_use.name")
        }
        MessagesContentBlock::WebSearchToolResult(ws) => require_non_empty(
            &ws.tool_use_id,
            "replayed web_search_tool_result.tool_use_id",
        ),
        MessagesContentBlock::WebFetchToolResult(wf) => {
            require_non_empty(
                &wf.tool_use_id,
                "replayed web_fetch_tool_result.tool_use_id",
            )?;
            match &wf.content {
                WebFetchToolResultContent::Error(_) => Ok(()),
                WebFetchToolResultContent::Result(res) => {
                    require_non_empty(&res.url, "replayed web_fetch_result.url")?;
                    match &res.content.source {
                        DocumentSource::Base64 { data, .. } | DocumentSource::Text { data, .. } => {
                            require_non_empty(data, "replayed web_fetch_result.content.source.data")
                        }
                        DocumentSource::Unknown => Err(E::custom(
                            "Anthropic replayed web_fetch_result document source has unsupported type",
                        )),
                    }
                }
                WebFetchToolResultContent::Unknown => Err(E::custom(
                    "Anthropic replayed web_fetch_tool_result has unknown content variant",
                )),
            }
        }
        MessagesContentBlock::CodeExecutionToolResult(ce) => {
            require_non_empty(
                &ce.tool_use_id,
                "replayed code_execution_tool_result.tool_use_id",
            )?;
            match &ce.content {
                CodeExecutionToolResultContent::Error(_)
                | CodeExecutionToolResultContent::Result(_)
                | CodeExecutionToolResultContent::EncryptedResult(_) => Ok(()),
                CodeExecutionToolResultContent::Unknown => Err(E::custom(
                    "Anthropic replayed code_execution_tool_result has unknown content variant",
                )),
            }
        }
        MessagesContentBlock::BashCodeExecutionToolResult(b) => {
            require_non_empty(
                &b.tool_use_id,
                "replayed bash_code_execution_tool_result.tool_use_id",
            )?;
            match &b.content {
                BashCodeExecutionToolResultContent::Error(_)
                | BashCodeExecutionToolResultContent::Result(_) => Ok(()),
                BashCodeExecutionToolResultContent::Unknown => Err(E::custom(
                    "Anthropic replayed bash_code_execution_tool_result has unknown content variant",
                )),
            }
        }
        MessagesContentBlock::TextEditorCodeExecutionToolResult(te) => {
            require_non_empty(
                &te.tool_use_id,
                "replayed text_editor_code_execution_tool_result.tool_use_id",
            )?;
            match &te.content {
                TextEditorCodeExecutionToolResultContent::Error(_)
                | TextEditorCodeExecutionToolResultContent::ViewResult(_)
                | TextEditorCodeExecutionToolResultContent::CreateResult(_)
                | TextEditorCodeExecutionToolResultContent::StrReplaceResult(_) => Ok(()),
                TextEditorCodeExecutionToolResultContent::Unknown => Err(E::custom(
                    "Anthropic replayed text_editor_code_execution_tool_result has unknown content variant",
                )),
            }
        }
        MessagesContentBlock::ToolSearchToolResult(ts) => {
            require_non_empty(
                &ts.tool_use_id,
                "replayed tool_search_tool_result.tool_use_id",
            )?;
            match &ts.content {
                ToolSearchToolResultContent::Error(_) => Ok(()),
                ToolSearchToolResultContent::Result(res) => {
                    for item in &res.tool_references {
                        require_non_empty(
                            &item.tool_name,
                            "replayed tool_search_tool_result.tool_name",
                        )?;
                    }
                    Ok(())
                }
                ToolSearchToolResultContent::Unknown => Err(E::custom(
                    "Anthropic replayed tool_search_tool_result has unknown content variant",
                )),
            }
        }
        MessagesContentBlock::ContainerUpload(cu) => {
            require_non_empty(&cu.file_id, "replayed container_upload.file_id")
        }
        MessagesContentBlock::AdvisorToolResult(adv) => {
            require_non_empty(&adv.tool_use_id, "replayed advisor_tool_result.tool_use_id")?;
            match &adv.content {
                AdvisorToolResultContent::Error(_)
                | AdvisorToolResultContent::Result(_)
                | AdvisorToolResultContent::RedactedResult(_) => Ok(()),
                AdvisorToolResultContent::Unknown => Err(E::custom(
                    "Anthropic replayed advisor_tool_result has unknown content variant",
                )),
            }
        }
        MessagesContentBlock::McpToolUse(m) => {
            require_non_empty(&m.id, "replayed mcp_tool_use.id")?;
            require_non_empty(&m.name, "replayed mcp_tool_use.name")?;
            require_non_empty(&m.server_name, "replayed mcp_tool_use.server_name")
        }
        MessagesContentBlock::McpToolResult(mr) => {
            require_non_empty(&mr.tool_use_id, "replayed mcp_tool_result.tool_use_id")?;
            match &mr.content {
                McpToolResultContent::Text(_) => Ok(()),
                McpToolResultContent::Blocks(blocks) => {
                    for item in blocks {
                        require_non_empty(&item.text, "replayed mcp_tool_result.content[].text")?;
                    }
                    Ok(())
                }
            }
        }
        MessagesContentBlock::McpToolListing(ml) => require_non_empty(
            &ml.mcp_server_name,
            "replayed mcp_tool_listing.mcp_server_name",
        ),
        MessagesContentBlock::Compaction(c) => validate_native_compaction_block(c, thread),
        MessagesContentBlock::Fallback(fb) => {
            require_non_empty(&fb.from.model, "replayed fallback.from.model")?;
            require_non_empty(&fb.to.model, "replayed fallback.to.model")
        }
        MessagesContentBlock::Thinking(_)
        | MessagesContentBlock::RedactedThinking(_)
        | MessagesContentBlock::Image(_)
        | MessagesContentBlock::Unknown => Ok(()),
    }
}
