//! Anthropic Messages (`2026-10-21`) 请求与历史回放块边界校验。

use aelita_protocol::anthropic::types::content::{
    AdvisorToolResultContent, BashCodeExecutionToolResultContent, CodeExecutionToolResultContent,
    ServerToolName, TextEditorCodeExecutionToolResultContent,
};
use aelita_protocol::anthropic::types::input::{
    ContentBlockSourceContent, ContentBlockSourceItem, DocumentBlockBody, DocumentSourceParam,
    ImageSourceParam, InputContentBlock, MessageContent, MessageParam, SystemContentBlock,
    SystemMessageContent, SystemPromptParam, ToolResultContent, ToolResultContentBlock,
    ToolSearchToolResultContentParam, WebFetchToolResultContentParam,
};
use aelita_protocol::anthropic::types::request::{
    AnthropicRequestOptions, ContainerParam, CreateMessageRequest, FallbackSpec, FallbacksParam,
    JsonOutputFormat, MIN_MAX_TOKENS, MIN_THINKING_BUDGET_TOKENS, OutputConfig, ThinkingConfig,
    TokenTaskBudget,
};
use aelita_protocol::anthropic::types::tools::{
    BuiltInTool, InputSchema, Tool, ToolAdditionTarget, ToolChangeBlock, ToolChoice,
    ToolRemovalTarget, WebFetchTool, WebFetchUrlSourceRule, WebFetchUrlSources,
};
use aelita_types::anthropic::{
    AdvisorToolResultContent as ReplayAdvisorContent,
    BashCodeExecutionToolResultContent as ReplayBashContent, CacheControl,
    Citation as ReplayCitation, CodeExecutionToolResultContent as ReplayCodeExecContent,
    CompactionBlock as ReplayCompactionBlock, DocumentSource as ReplayDocumentSource,
    McpToolResultContent as ReplayMcpResultContent, MessagesContentBlock,
    TextEditorCodeExecutionToolResultContent as ReplayTextEditorContent,
    ToolCaller as ReplayToolCaller, ToolSearchToolResultContent as ReplayToolSearchContent,
    WebFetchToolResultContent as ReplayWebFetchContent,
    WebSearchToolResultContent as ReplayWebSearchContent,
};
use serde::ser::Error as SerializeError;
use serde_json::Value;

use crate::json_schema::{SchemaDialect, validate_value_strict_schema};

fn require_non_empty<E: SerializeError>(value: &str, field: &str) -> Result<(), E> {
    if value.is_empty() {
        return Err(E::custom(format!("Anthropic {field} must not be empty")));
    }
    Ok(())
}

pub(super) fn validate_create_request<E: SerializeError>(
    req: &CreateMessageRequest,
) -> Result<(), E> {
    require_non_empty(&req.model, "model")?;
    if req.max_tokens < MIN_MAX_TOKENS {
        return Err(E::custom(format!(
            "Anthropic max_tokens must be >= {MIN_MAX_TOKENS}"
        )));
    }
    let has_output_format = req
        .output_config
        .as_ref()
        .is_some_and(|cfg| cfg.format.is_some())
        || req.output_format.is_some();
    validate_messages(&req.messages, has_output_format, true)?;
    if let Some(system) = req.system.as_ref() {
        validate_system_prompt(system)?;
    }
    if let Some(stops) = req.stop_sequences.as_ref() {
        for stop in stops {
            require_non_empty(stop, "stop_sequences entry")?;
        }
    }
    if let Some(tools) = req.tools.as_ref() {
        for tool in tools {
            validate_tool(tool)?;
        }
    }
    if let Some(thinking) = req.thinking {
        validate_thinking(thinking, req.max_tokens)?;
    }
    let has_tools = req.tools.as_ref().is_some_and(|tools| !tools.is_empty());
    if let Some(choice) = req.tool_choice.as_ref() {
        validate_tool_choice(choice, has_tools, req.thinking)?;
    }
    if let Some(output_config) = req.output_config.as_ref() {
        validate_output_config(output_config)?;
    }
    if let Some(output_format) = req.output_format.as_ref() {
        validate_json_output_format(output_format)?;
    }
    if let Some(fallbacks) = req.fallbacks.as_ref() {
        validate_fallbacks(fallbacks, req.max_tokens)?;
    }
    if let Some(servers) = req.mcp_servers.as_ref() {
        for server in servers {
            require_non_empty(&server.name, "mcp_servers[].name")?;
            require_non_empty(&server.url, "mcp_servers[].url")?;
        }
    }
    if let Some(ContainerParam::Id(id)) = req.container.as_ref() {
        require_non_empty(id, "container")?;
    }
    Ok(())
}

pub(super) fn validate_request_options<E: SerializeError>(
    opts: &AnthropicRequestOptions,
    max_tokens: u32,
    has_output_format: bool,
) -> Result<(), E> {
    if let Some(system) = opts.system.as_ref() {
        validate_system_prompt(system)?;
    }
    if let Some(messages) = opts.messages.as_ref() {
        validate_messages(messages, has_output_format, true)?;
    }
    if let Some(thinking) = opts.thinking {
        validate_thinking(thinking, max_tokens)?;
    }
    if let Some(output_config) = opts.output_config.as_ref() {
        validate_output_config(output_config)?;
    }
    if let Some(output_format) = opts.output_format.as_ref() {
        validate_json_output_format(output_format)?;
    }
    if let Some(fallbacks) = opts.fallbacks.as_ref() {
        validate_fallbacks(fallbacks, max_tokens)?;
    }
    if let Some(servers) = opts.mcp_servers.as_ref() {
        for server in servers {
            require_non_empty(&server.name, "mcp_servers[].name")?;
            require_non_empty(&server.url, "mcp_servers[].url")?;
        }
    }
    if let Some(ContainerParam::Id(id)) = opts.container.as_ref() {
        require_non_empty(id, "container")?;
    }
    Ok(())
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

fn validate_messages<E: SerializeError>(
    messages: &[MessageParam],
    has_output_format: bool,
    check_prefill_output_format: bool,
) -> Result<(), E> {
    if messages.is_empty() {
        return Err(E::custom("Anthropic Messages requires at least one message"));
    }
    for (idx, message) in messages.iter().enumerate() {
        match message {
            MessageParam::User { content } => validate_user_content(content)?,
            MessageParam::Assistant { content } => validate_assistant_content(content)?,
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
                if !matches!(messages.get(idx - 1), Some(MessageParam::User { .. })) {
                    return Err(E::custom(
                        "Anthropic mid-conversation system role message must immediately follow a user message",
                    ));
                }
                if content.is_none() && clear_at.is_none() && output_config.is_none() {
                    return Err(E::custom(
                        "Anthropic system role message must specify content, clear_at, or output_config",
                    ));
                }
                if let Some(sys_content) = content.as_ref() {
                    validate_system_message_content(sys_content)?;
                }
            }
        }
    }
    if let Some(MessageParam::Assistant { content }) = messages.last() {
        let ends_with_ws = match content {
            MessageContent::Text(text) => text.chars().last().is_some_and(char::is_whitespace),
            MessageContent::Blocks(blocks) => matches!(
                blocks.last(),
                Some(InputContentBlock::Text(tb))
                    if tb.text.chars().last().is_some_and(char::is_whitespace)
            ),
        };
        if ends_with_ws {
            return Err(E::custom(
                "Anthropic assistant prefill must not end with whitespace",
            ));
        }
        if check_prefill_output_format && has_output_format {
            return Err(E::custom(
                "Anthropic assistant prefill cannot be combined with output_config.format",
            ));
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

fn validate_user_content<E: SerializeError>(content: &MessageContent) -> Result<(), E> {
    match content {
        MessageContent::Text(text) => require_non_empty(text, "user message content"),
        MessageContent::Blocks(blocks) => {
            if blocks.is_empty() {
                return Err(E::custom(
                    "Anthropic user message content blocks must not be empty",
                ));
            }
            for block in blocks {
                if matches!(
                    block,
                    InputContentBlock::Thinking(_) | InputContentBlock::RedactedThinking(_)
                ) {
                    return Err(E::custom(
                        "Anthropic user message cannot contain thinking or redacted_thinking blocks",
                    ));
                }
                validate_input_block(block)?;
            }
            Ok(())
        }
    }
}

fn validate_assistant_content<E: SerializeError>(content: &MessageContent) -> Result<(), E> {
    match content {
        MessageContent::Text(text) => require_non_empty(text, "assistant message content"),
        MessageContent::Blocks(blocks) => {
            if blocks.is_empty() {
                return Err(E::custom(
                    "Anthropic assistant message content blocks must not be empty",
                ));
            }
            for block in blocks {
                if matches!(
                    block,
                    InputContentBlock::Image(_)
                        | InputContentBlock::Document(_)
                        | InputContentBlock::ToolResult(_)
                ) {
                    return Err(E::custom(
                        "Anthropic assistant message cannot contain image, document, or tool_result blocks",
                    ));
                }
                validate_input_block(block)?;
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

fn validate_document_source<E: SerializeError>(source: &DocumentSourceParam) -> Result<(), E> {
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
                        }
                        ContentBlockSourceItem::Image(img) => validate_image_source(&img.source)?,
                    }
                }
                Ok(())
            }
        },
    }
}

fn validate_document_body<E: SerializeError>(doc: &DocumentBlockBody) -> Result<(), E> {
    validate_document_source(&doc.source)
}

fn validate_input_block<E: SerializeError>(block: &InputContentBlock) -> Result<(), E> {
    match block {
        InputContentBlock::Text(tb) => require_non_empty(&tb.text, "text.text"),
        InputContentBlock::Image(img) => validate_image_source(&img.source),
        InputContentBlock::Document(doc) => validate_document_body(doc),
        InputContentBlock::SearchResult(sr) => {
            require_non_empty(&sr.source, "search_result.source")?;
            require_non_empty(&sr.title, "search_result.title")
        }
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
            if let Some(ToolResultContent::Blocks(items)) = tr.content.as_ref() {
                for item in items {
                    match item {
                        ToolResultContentBlock::Text(tb) => {
                            require_non_empty(&tb.text, "tool_result.content[].text")?;
                        }
                        ToolResultContentBlock::Image(img) => validate_image_source(&img.source)?,
                        ToolResultContentBlock::Document(doc) => validate_document_body(doc)?,
                        ToolResultContentBlock::SearchResult(sr) => {
                            require_non_empty(&sr.source, "search_result.source")?;
                            require_non_empty(&sr.title, "search_result.title")?;
                        }
                        ToolResultContentBlock::ToolReference(r) => {
                            require_non_empty(&r.tool_name, "tool_reference.tool_name")?;
                        }
                        ToolResultContentBlock::BrowserState(_) => {}
                    }
                }
            }
            Ok(())
        }
        InputContentBlock::ServerToolUse(stu) => {
            require_non_empty(&stu.id, "server_tool_use.id")?;
            if let ServerToolName::Unknown(name) = &stu.name {
                return Err(E::custom(format!(
                    "Anthropic server_tool_use has unsupported server tool name \"{name}\""
                )));
            }
            Ok(())
        }
        InputContentBlock::WebSearchToolResult(ws) => {
            require_non_empty(&ws.tool_use_id, "web_search_tool_result.tool_use_id")
        }
        InputContentBlock::WebFetchToolResult(wf) => {
            require_non_empty(&wf.tool_use_id, "web_fetch_tool_result.tool_use_id")?;
            if let WebFetchToolResultContentParam::Result(res) = &wf.content {
                require_non_empty(&res.url, "web_fetch_result.url")?;
                validate_document_source(&res.content.source)?;
            }
            Ok(())
        }
        InputContentBlock::CodeExecutionToolResult(ce) => {
            require_non_empty(&ce.tool_use_id, "code_execution_tool_result.tool_use_id")?;
            if matches!(ce.content, CodeExecutionToolResultContent::Unknown) {
                return Err(E::custom(
                    "Anthropic code_execution_tool_result content variant is unknown",
                ));
            }
            Ok(())
        }
        InputContentBlock::BashCodeExecutionToolResult(b) => {
            require_non_empty(
                &b.tool_use_id,
                "bash_code_execution_tool_result.tool_use_id",
            )?;
            if matches!(b.content, BashCodeExecutionToolResultContent::Unknown) {
                return Err(E::custom(
                    "Anthropic bash_code_execution_tool_result content variant is unknown",
                ));
            }
            Ok(())
        }
        InputContentBlock::TextEditorCodeExecutionToolResult(te) => {
            require_non_empty(
                &te.tool_use_id,
                "text_editor_code_execution_tool_result.tool_use_id",
            )?;
            if matches!(te.content, TextEditorCodeExecutionToolResultContent::Unknown) {
                return Err(E::custom(
                    "Anthropic text_editor_code_execution_tool_result content variant is unknown",
                ));
            }
            Ok(())
        }
        InputContentBlock::ToolSearchToolResult(ts) => {
            require_non_empty(&ts.tool_use_id, "tool_search_tool_result.tool_use_id")?;
            if let ToolSearchToolResultContentParam::Result(res) = &ts.content {
                for item in &res.tool_references {
                    require_non_empty(&item.tool_name, "tool_reference.tool_name")?;
                }
            }
            Ok(())
        }
        InputContentBlock::ContainerUpload(cu) => {
            require_non_empty(&cu.file_id, "container_upload.file_id")
        }
        InputContentBlock::AdvisorToolResult(adv) => {
            require_non_empty(&adv.tool_use_id, "advisor_tool_result.tool_use_id")?;
            if matches!(adv.content, AdvisorToolResultContent::Unknown) {
                return Err(E::custom(
                    "Anthropic advisor_tool_result content variant is unknown",
                ));
            }
            Ok(())
        }
        InputContentBlock::McpToolUse(m) => {
            require_non_empty(&m.id, "mcp_tool_use.id")?;
            require_non_empty(&m.name, "mcp_tool_use.name")?;
            require_non_empty(&m.server_name, "mcp_tool_use.server_name")
        }
        InputContentBlock::McpToolResult(mr) => {
            require_non_empty(&mr.tool_use_id, "mcp_tool_result.tool_use_id")
        }
        InputContentBlock::McpToolListing(ml) => {
            require_non_empty(&ml.mcp_server_name, "mcp_tool_listing.mcp_server_name")
        }
        InputContentBlock::Compaction(c) => {
            if let Some(changes) = c.tool_changes.as_ref() {
                for change in changes {
                    validate_tool_change(change)?;
                }
            }
            Ok(())
        }
        InputContentBlock::Fallback(fb) => {
            require_non_empty(&fb.from.model, "fallback.from.model")?;
            require_non_empty(&fb.to.model, "fallback.to.model")
        }
        InputContentBlock::ToolAddition(add) => validate_tool_addition(&add.tool),
        InputContentBlock::ToolRemoval(rem) => validate_tool_removal(&rem.tool),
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
    if let Some(rule) = sources.client_tool_results.as_ref() {
        validate_url_source_rule(rule)?;
    }
    if let Some(rule) = sources.server_tool_results.as_ref() {
        validate_url_source_rule(rule)?;
    }
    Ok(())
}

fn validate_web_fetch_common<E: SerializeError>(tool: &WebFetchTool) -> Result<(), E> {
    validate_domains(
        tool.allowed_domains.as_deref(),
        tool.blocked_domains.as_deref(),
        "web_fetch",
    )?;
    validate_positive_u32(tool.max_uses, "web_fetch.max_uses")?;
    validate_positive_u64(tool.max_content_tokens, "web_fetch.max_content_tokens")?;
    validate_url_sources(tool.url_sources.as_ref())
}

fn validate_strict_input_schema<E: SerializeError>(schema: &InputSchema) -> Result<(), E> {
    let value = serde_json::to_value(schema)
        .map_err(|err| E::custom(format!("invalid Anthropic tool input_schema: {err}")))?;
    validate_value_strict_schema(&value, SchemaDialect::AnthropicStrict)
}

pub(super) fn validate_tool<E: SerializeError>(tool: &Tool) -> Result<(), E> {
    match tool {
        Tool::Custom(custom) => {
            require_non_empty(&custom.name, "tool.name")?;
            if custom.strict == Some(true) {
                validate_strict_input_schema(&custom.input_schema)?;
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
                if let Some(tools) = set.tools.as_ref() {
                    for entry in tools {
                        require_non_empty(&entry.name, "mcp_toolset.tools[].name")?;
                    }
                }
                Ok(())
            }
            BuiltInTool::TextEditor20250728(ed) => {
                validate_positive_u64(ed.max_characters, "text_editor.max_characters")
            }
            BuiltInTool::WebFetch20250910(wf) | BuiltInTool::WebFetch20260209(wf) => {
                validate_web_fetch_common(wf)
            }
            BuiltInTool::WebFetch20260309(wf) => {
                validate_domains(
                    wf.allowed_domains.as_deref(),
                    wf.blocked_domains.as_deref(),
                    "web_fetch",
                )?;
                validate_positive_u32(wf.max_uses, "web_fetch.max_uses")?;
                validate_positive_u64(wf.max_content_tokens, "web_fetch.max_content_tokens")?;
                validate_url_sources(wf.url_sources.as_ref())
            }
            BuiltInTool::WebFetch20260318(wf) => {
                validate_domains(
                    wf.allowed_domains.as_deref(),
                    wf.blocked_domains.as_deref(),
                    "web_fetch",
                )?;
                validate_positive_u32(wf.max_uses, "web_fetch.max_uses")?;
                validate_positive_u64(wf.max_content_tokens, "web_fetch.max_content_tokens")?;
                validate_url_sources(wf.url_sources.as_ref())
            }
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
            _ => Ok(()),
        },
    }
}

pub(super) fn validate_thinking<E: SerializeError>(
    thinking: ThinkingConfig,
    max_tokens: u32,
) -> Result<(), E> {
    if let ThinkingConfig::Enabled { budget_tokens, .. } = thinking {
        if budget_tokens < MIN_THINKING_BUDGET_TOKENS {
            return Err(E::custom(format!(
                "Anthropic thinking budget {budget_tokens} must be >= {MIN_THINKING_BUDGET_TOKENS}"
            )));
        }
        if budget_tokens >= max_tokens {
            return Err(E::custom(format!(
                "Anthropic thinking budget {budget_tokens} must be < max_tokens {max_tokens}"
            )));
        }
    }
    Ok(())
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
    if forced && matches!(thinking, Some(ThinkingConfig::Enabled { .. })) {
        return Err(E::custom(
            "Anthropic forced tool_choice is incompatible with manual budget thinking",
        ));
    }
    Ok(())
}

fn validate_task_budget<E: SerializeError>(budget: TokenTaskBudget) -> Result<(), E> {
    if budget.total == 0 {
        return Err(E::custom("Anthropic output_config.task_budget.total must be >= 1"));
    }
    if let Some(remaining) = budget.remaining
        && remaining > budget.total
    {
        return Err(E::custom(
            "Anthropic output_config.task_budget.remaining cannot exceed total",
        ));
    }
    Ok(())
}

fn validate_output_config<E: SerializeError>(cfg: &OutputConfig) -> Result<(), E> {
    if let Some(format) = cfg.format.as_ref() {
        validate_json_output_format(format)?;
    }
    if let Some(budget) = cfg.task_budget {
        validate_task_budget(budget)?;
    }
    Ok(())
}

fn validate_json_output_format<E: SerializeError>(fmt: &JsonOutputFormat) -> Result<(), E> {
    let value = serde_json::to_value(&fmt.schema)
        .map_err(|err| E::custom(format!("invalid Anthropic output schema: {err}")))?;
    validate_value_strict_schema(&value, SchemaDialect::AnthropicStrict)
}

fn validate_fallback_spec<E: SerializeError>(
    spec: &FallbackSpec,
    base_max_tokens: u32,
) -> Result<(), E> {
    require_non_empty(&spec.model, "fallbacks[].model")?;
    let effective_max = spec.max_tokens.unwrap_or(base_max_tokens);
    if effective_max < MIN_MAX_TOKENS {
        return Err(E::custom(format!(
            "Anthropic fallbacks[].max_tokens must be >= {MIN_MAX_TOKENS}"
        )));
    }
    if let Some(thinking) = spec.thinking {
        validate_thinking(thinking, effective_max)?;
    }
    if let Some(output_config) = spec.output_config.as_ref() {
        validate_output_config(output_config)?;
    }
    Ok(())
}

fn validate_fallbacks<E: SerializeError>(
    fallbacks: &FallbacksParam,
    base_max_tokens: u32,
) -> Result<(), E> {
    if let FallbacksParam::List(list) = fallbacks {
        for spec in list {
            validate_fallback_spec(spec, base_max_tokens)?;
        }
    }
    Ok(())
}

#[inline]
pub(super) fn validate_cache_control<E: SerializeError>(
    cc: Option<&CacheControl>,
) -> Result<(), E> {
    if let Some(ctrl) = cc
        && ctrl.scope.is_some()
    {
        return Err(E::custom(
            "Anthropic cache_control does not support the scope field in 2026-10-21 schema",
        ));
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

fn validate_replay_caller<E: SerializeError>(caller: Option<&ReplayToolCaller>) -> Result<(), E> {
    if matches!(caller, Some(ReplayToolCaller::Unknown)) {
        return Err(E::custom(
            "Anthropic replayed content block has unknown tool caller type",
        ));
    }
    Ok(())
}

fn validate_replay_citations<E: SerializeError>(
    citations: Option<&[ReplayCitation]>,
) -> Result<(), E> {
    if let Some(list) = citations
        && list.iter().any(|c| matches!(c, ReplayCitation::Unknown))
    {
        return Err(E::custom(
            "Anthropic replayed text block contains unknown citation type",
        ));
    }
    Ok(())
}

fn require_tag<E: SerializeError>(
    actual: Option<&str>,
    expected: &'static str,
    field: &str,
) -> Result<(), E> {
    if actual != Some(expected) {
        return Err(E::custom(format!(
            "Anthropic replayed {field} requires type \"{expected}\""
        )));
    }
    Ok(())
}

pub(super) fn validate_native_compaction_block<E: SerializeError>(
    block: &ReplayCompactionBlock,
) -> Result<(), E> {
    let Some(changes) = block.tool_changes.as_ref() else {
        return Ok(());
    };
    for raw in changes {
        let parsed: ToolChangeBlock = serde_json::from_value(raw.clone()).map_err(|err| {
            E::custom(format!(
                "Anthropic replayed compaction.tool_changes entry is invalid: {err}"
            ))
        })?;
        validate_tool_change(&parsed)?;
    }
    Ok(())
}

pub(super) fn validate_native_messages_block<E: SerializeError>(
    block: &MessagesContentBlock,
) -> Result<(), E> {
    match block {
        MessagesContentBlock::Text(tb) => {
            validate_cache_control(tb.cache_control.as_ref())?;
            validate_replay_citations(tb.citations.as_deref())
        }
        MessagesContentBlock::ToolUse(tu) => {
            validate_cache_control(tu.cache_control.as_ref())?;
            validate_replay_caller(tu.caller.as_ref())?;
            validate_json_object(&tu.input, "tool_use.input")
        }
        MessagesContentBlock::ServerToolUse(stu) => {
            validate_cache_control(stu.cache_control.as_ref())?;
            validate_replay_caller(stu.caller.as_ref())?;
            if !matches!(
                stu.name.as_str(),
                "advisor"
                    | "bash_code_execution"
                    | "code_execution"
                    | "text_editor_code_execution"
                    | "tool_search_tool_bm25"
                    | "tool_search_tool_regex"
                    | "web_fetch"
                    | "web_search"
            ) {
                return Err(E::custom(format!(
                    "Anthropic replayed server_tool_use has unsupported name \"{}\"",
                    stu.name
                )));
            }
            validate_json_object(&stu.input, "server_tool_use.input")
        }
        MessagesContentBlock::WebSearchToolResult(ws) => {
            validate_cache_control(ws.cache_control.as_ref())?;
            validate_replay_caller(ws.caller.as_ref())?;
            match &ws.content {
                ReplayWebSearchContent::Error(err) => require_tag(
                    err.ty.as_deref(),
                    "web_search_tool_result_error",
                    "web_search_tool_result.content",
                ),
                ReplayWebSearchContent::Results(results) => {
                    for item in results {
                        require_tag(
                            item.ty.as_deref(),
                            "web_search_result",
                            "web_search_tool_result.content[]",
                        )?;
                    }
                    Ok(())
                }
            }
        }
        MessagesContentBlock::WebFetchToolResult(wf) => {
            validate_cache_control(wf.cache_control.as_ref())?;
            validate_replay_caller(wf.caller.as_ref())?;
            match &wf.content {
                ReplayWebFetchContent::Error(_) => Ok(()),
                ReplayWebFetchContent::Result(res) => {
                    require_tag(
                        res.content.ty.as_deref(),
                        "document",
                        "web_fetch_result.content",
                    )?;
                    match &res.content.source {
                        ReplayDocumentSource::Base64 { media_type, .. }
                            if media_type == "application/pdf" =>
                        {
                            Ok(())
                        }
                        ReplayDocumentSource::Text { media_type, .. }
                            if media_type == "text/plain" =>
                        {
                            Ok(())
                        }
                        _ => Err(E::custom(
                            "Anthropic replayed web_fetch_result document source has unsupported type or media_type",
                        )),
                    }
                }
                ReplayWebFetchContent::Unknown => Err(E::custom(
                    "Anthropic replayed web_fetch_tool_result has unknown content variant",
                )),
            }
        }
        MessagesContentBlock::CodeExecutionToolResult(ce) => {
            validate_cache_control(ce.cache_control.as_ref())?;
            match &ce.content {
                ReplayCodeExecContent::Error(_) => Ok(()),
                ReplayCodeExecContent::Result(r) => {
                    for item in &r.content {
                        require_tag(
                            item.ty.as_deref(),
                            "code_execution_output",
                            "code_execution_result.content[]",
                        )?;
                    }
                    Ok(())
                }
                ReplayCodeExecContent::EncryptedResult(r) => {
                    for item in &r.content {
                        require_tag(
                            item.ty.as_deref(),
                            "code_execution_output",
                            "encrypted_code_execution_result.content[]",
                        )?;
                    }
                    Ok(())
                }
                ReplayCodeExecContent::Unknown => Err(E::custom(
                    "Anthropic replayed code_execution_tool_result has unknown content variant",
                )),
            }
        }
        MessagesContentBlock::BashCodeExecutionToolResult(b) => {
            validate_cache_control(b.cache_control.as_ref())?;
            match &b.content {
                ReplayBashContent::Error(_) => Ok(()),
                ReplayBashContent::Result(r) => {
                    for item in &r.content {
                        require_tag(
                            item.ty.as_deref(),
                            "bash_code_execution_output",
                            "bash_code_execution_result.content[]",
                        )?;
                    }
                    Ok(())
                }
                ReplayBashContent::Unknown => Err(E::custom(
                    "Anthropic replayed bash_code_execution_tool_result has unknown content variant",
                )),
            }
        }
        MessagesContentBlock::TextEditorCodeExecutionToolResult(te) => {
            validate_cache_control(te.cache_control.as_ref())?;
            if matches!(te.content, ReplayTextEditorContent::Unknown) {
                return Err(E::custom(
                    "Anthropic replayed text_editor_code_execution_tool_result has unknown content variant",
                ));
            }
            Ok(())
        }
        MessagesContentBlock::ToolSearchToolResult(ts) => {
            validate_cache_control(ts.cache_control.as_ref())?;
            match &ts.content {
                ReplayToolSearchContent::Error(_) => Ok(()),
                ReplayToolSearchContent::Result(r) => {
                    for item in &r.tool_references {
                        require_tag(
                            item.ty.as_deref(),
                            "tool_reference",
                            "tool_search_tool_search_result.tool_references[]",
                        )?;
                    }
                    Ok(())
                }
                ReplayToolSearchContent::Unknown => Err(E::custom(
                    "Anthropic replayed tool_search_tool_result has unknown content variant",
                )),
            }
        }
        MessagesContentBlock::ContainerUpload(cu) => {
            validate_cache_control(cu.cache_control.as_ref())
        }
        MessagesContentBlock::AdvisorToolResult(adv) => {
            validate_cache_control(adv.cache_control.as_ref())?;
            if matches!(adv.content, ReplayAdvisorContent::Unknown) {
                return Err(E::custom(
                    "Anthropic replayed advisor_tool_result has unknown content variant",
                ));
            }
            Ok(())
        }
        MessagesContentBlock::McpToolUse(m) => {
            validate_cache_control(m.cache_control.as_ref())?;
            validate_json_object(&m.input, "mcp_tool_use.input")
        }
        MessagesContentBlock::McpToolResult(mr) => {
            validate_cache_control(mr.cache_control.as_ref())?;
            if let ReplayMcpResultContent::Blocks(blocks) = &mr.content {
                for item in blocks {
                    require_tag(item.ty.as_deref(), "text", "mcp_tool_result.content[]")?;
                    validate_replay_citations(item.citations.as_deref())?;
                }
            }
            Ok(())
        }
        MessagesContentBlock::McpToolListing(ml) => {
            for tool in &ml.tools {
                validate_json_object(&tool.input_schema, "mcp_tool_listing.tools[].input_schema")?;
            }
            Ok(())
        }
        MessagesContentBlock::Compaction(c) => validate_native_compaction_block(c),
        MessagesContentBlock::Fallback(fb) => {
            if fb.trigger.ty != "refusal" {
                return Err(E::custom(
                    "Anthropic replayed fallback.trigger requires type \"refusal\"",
                ));
            }
            Ok(())
        }
        MessagesContentBlock::Thinking(_)
        | MessagesContentBlock::RedactedThinking(_)
        | MessagesContentBlock::Image(_)
        | MessagesContentBlock::Unknown => Ok(()),
    }
}
