//! 三协议 HTTP 请求的共同边界。只检查影响传输、版本和统一解码的字段。

use std::borrow::Cow;
use std::slice;

use aelita_protocol::anthropic::types::request::{ThreadParam, TokenTaskBudget};
use aelita_protocol::openai::completions::request::ChatPromptCacheOptions;
use aelita_types::protocol::ApiProtocol;
use bytes::Bytes;
use indexmap::{IndexMap, IndexSet};
use reqwest::header::{
    ACCEPT, AUTHORIZATION, CONTENT_LENGTH, CONTENT_TYPE, HeaderMap, HeaderName, HeaderValue,
};
use serde::Deserialize;
use serde::de::IgnoredAny;
use serde_json::value::RawValue;

use crate::client::{ANTHROPIC_VERSION_2026_10_21, DEFAULT_ANTHROPIC_VERSION};
use crate::error::TransportError;
use crate::request::ResponseMode;

/// 独立压缩和生成的请求字段及返回对象不同，不能根据 input 内容猜测端点。
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Operation {
    Generate,
    MessagesCompact,
    ResponsesCompact,
}

/// 传输和解码使用同一次准备得到的正文及操作类型，重试不再解析请求。
pub(crate) struct PreparedBody {
    pub(crate) bytes: Bytes,
    pub(crate) operation: Operation,
}

// 仅借用顶层字段。正文中的工具定义、签名块、媒体和扩展字段保持原有顺序与字节。
type Fields<'a> = IndexMap<&'a str, &'a RawValue>;

fn invalid(detail: impl Into<String>) -> TransportError {
    TransportError::InvalidRequest {
        detail: detail.into(),
    }
}

pub(crate) fn request_json_error(error: serde_json::Error) -> TransportError {
    invalid(format!("invalid request JSON: {error}"))
}

fn field<'a, T: Deserialize<'a>>(
    fields: &Fields<'a>,
    key: &str,
) -> Result<Option<T>, TransportError> {
    match fields.get(key) {
        Some(value) => serde_json::from_str(value.get())
            .map_err(|err| invalid(format!("invalid request field `{key}`: {err}"))),
        None => Ok(None),
    }
}

/// 普通头遵循请求级覆盖端点级的约定。Anthropic 允许重复传入同名 Beta 头。
pub(crate) fn insert_header(
    headers: &mut HeaderMap,
    name: &str,
    value: &str,
) -> Result<(), TransportError> {
    let name = HeaderName::from_bytes(name.as_bytes())?;
    let mut value = HeaderValue::from_str(value)?;
    if name == AUTHORIZATION || name == "x-api-key" || name == "api-key" {
        value.set_sensitive(true);
    }
    if name == "anthropic-beta" {
        headers.append(name, value);
    } else {
        headers.insert(name, value);
    }
    Ok(())
}

pub(crate) fn json_headers(mode: ResponseMode) -> HeaderMap {
    let mut headers = HeaderMap::with_capacity(8);
    let accept = match mode {
        ResponseMode::SseStream => "text/event-stream",
        ResponseMode::UnaryBytes => "application/json",
    };
    headers.insert(ACCEPT, HeaderValue::from_static(accept));
    headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    headers
}

/// 在凭据获取、压缩和重试前确定最终正文。已符合协议的请求直接移交原缓冲区。
pub(crate) fn prepare_body(
    protocol: ApiProtocol,
    operation: Operation,
    mode: ResponseMode,
    headers: &mut HeaderMap,
    body: Bytes,
) -> Result<PreparedBody, TransportError> {
    let mut fields: Fields<'_> = serde_json::from_slice(&body).map_err(request_json_error)?;
    let streaming = mode == ResponseMode::SseStream;
    if operation == Operation::ResponsesCompact
        && (streaming || protocol != ApiProtocol::OpenAiResponses)
    {
        return Err(invalid(
            "POST /responses/compact requires a non-streaming Responses request",
        ));
    }
    let stream = field::<bool>(&fields, "stream")?;
    if stream.is_some_and(|flag| flag != streaming) {
        return Err(invalid(format!(
            "{protocol:?} requires stream={streaming} for {mode:?}"
        )));
    }
    // 正文可能被补字段或压缩，实际 Content-Length 交给 HTTP 客户端计算。
    headers.remove(CONTENT_LENGTH);
    let original_len = fields.len();
    let operation = match protocol {
        ApiProtocol::AnthropicMessages => prepare_messages(&mut fields, headers, streaming)?,
        ApiProtocol::OpenAiChatCompletions => {
            // 统一消息只承载一个候选。新模型连显式 n=1 也会拒绝。
            match field::<u64>(&fields, "n")? {
                None | Some(1) => {
                    fields.shift_remove("n");
                }
                Some(n) => {
                    return Err(invalid(format!(
                        "Chat Completions requires a single choice, got n={n}"
                    )));
                }
            }
            if field::<IgnoredAny>(&fields, "max_tokens")?.is_some()
                && field::<IgnoredAny>(&fields, "max_completion_tokens")?.is_some()
            {
                return Err(invalid(
                    "Chat Completions cannot combine max_tokens and max_completion_tokens",
                ));
            }
            // Chat 的缓存选项仅支持 mode 和 30m，不接受 Responses 的预热或诊断参数。
            field::<ChatPromptCacheOptions>(&fields, "prompt_cache_options")?;
            Operation::Generate
        }
        ApiProtocol::OpenAiResponses => {
            if operation == Operation::ResponsesCompact {
                fields.shift_remove("stream");
            }
            check_responses(&fields, streaming)?;
            operation
        }
    };
    // 与协议序列化库的 HTTP 视图一致，复用非流式请求时省去仅适用于 SSE 的选项。
    if !streaming && protocol != ApiProtocol::AnthropicMessages {
        fields.shift_remove("stream_options");
    }
    let add_stream = streaming && stream.is_none();
    if !add_stream && fields.len() == original_len {
        return Ok(PreparedBody {
            bytes: body,
            operation,
        });
    }
    if add_stream {
        fields.insert("stream", RawValue::TRUE);
    }
    let bytes = serde_json::to_vec(&fields)
        .map_err(request_json_error)?
        .into();
    Ok(PreparedBody { bytes, operation })
}

// 原生请求及 Actor 字节输入可能没有经过协议视图。只看条目类型，保留原始多模态内容。
#[derive(Deserialize)]
struct ResponseInputKind<'a> {
    #[serde(rename = "type", borrow)]
    kind: Option<Cow<'a, str>>,
}

fn check_responses(fields: &Fields<'_>, streaming: bool) -> Result<(), TransportError> {
    if field::<IgnoredAny>(fields, "conversation")?.is_some()
        && field::<IgnoredAny>(fields, "previous_response_id")?.is_some()
    {
        return Err(invalid(
            "Responses cannot combine conversation and previous_response_id",
        ));
    }
    if field::<&str>(fields, "type")?.is_some_and(|kind| kind.starts_with("response.")) {
        return Err(invalid(
            "Responses HTTP requests cannot contain WebSocket frames",
        ));
    }
    if streaming
        && field::<Fields>(fields, "stream_options")?
            .is_some_and(|opts| opts.contains_key("include_usage"))
    {
        return Err(invalid(
            "stream_options.include_usage belongs to Chat Completions",
        ));
    }
    let window = match field::<Fields>(fields, "background_options")? {
        Some(options) => field::<&str>(&options, "completion_window")?,
        None => None,
    };
    if (window == Some("2h") || window == Some("8h"))
        && (streaming
            || field::<bool>(fields, "background")? != Some(true)
            || field::<&str>(fields, "service_tier")?
                .is_some_and(|tier| tier != "auto" && tier != "default"))
    {
        return Err(invalid(
            "Responses 2h/8h requires background=true, standard processing and a non-streaming request",
        ));
    }
    let Some(input) = fields.get("input").filter(|v| v.get().starts_with('[')) else {
        return Ok(());
    };
    // 普通历史无需重新反序列化。含 Unicode 转义的原生 JSON 可能对类型名编码，仍按 JSON 语义检查。
    if !input.get().contains("compaction_trigger") && !input.get().contains(r"\u") {
        return Ok(());
    }
    let items: Vec<ResponseInputKind> =
        serde_json::from_str(input.get()).map_err(request_json_error)?;
    if items
        .iter()
        .rev()
        .skip(1)
        .any(|item| item.kind.as_deref() == Some("compaction_trigger"))
    {
        return Err(invalid(
            "Responses compaction_trigger must be the final input item",
        ));
    }
    Ok(())
}

#[derive(Deserialize)]
struct OutputControls {
    effort: Option<IgnoredAny>,
    task_budget: Option<TokenTaskBudget>,
    format: Option<IgnoredAny>,
}

#[derive(Deserialize)]
struct TaggedOption<'a> {
    #[serde(rename = "type")]
    kind: &'a str,
}

#[derive(Deserialize)]
struct HistoryMessage<'a> {
    role: &'a str,
    clear_at: Option<IgnoredAny>,
    #[serde(borrow)]
    content: Option<&'a RawValue>,
}

#[derive(Deserialize)]
struct HistoryBlock<'a> {
    #[serde(rename = "type")]
    kind: &'a str,
    signature: Option<IgnoredAny>,
    #[serde(borrow)]
    content: Option<&'a RawValue>,
    #[serde(borrow)]
    citations: Option<&'a RawValue>,
    #[serde(borrow)]
    tool: Option<ToolChange<'a>>,
}

#[derive(Deserialize)]
struct ToolChange<'a> {
    #[serde(borrow)]
    definition: Option<ToolDeclaration<'a>>,
}

#[derive(Deserialize)]
struct ToolDeclaration<'a> {
    #[serde(rename = "type", borrow)]
    kind: Option<&'a str>,
    tools: Option<IgnoredAny>,
}

// 普通工具没有 type 字段。只有固定清单或在对话中新增的 MCP 工具集需要新版连接器。
fn inspect_tools(fields: &Fields<'_>, features: &mut IndexSet<&str>) -> Result<(), TransportError> {
    let Some(tools) = field::<Vec<ToolDeclaration>>(fields, "tools")? else {
        return Ok(());
    };
    if tools
        .iter()
        .any(|tool| tool.kind == Some("mcp_toolset") && tool.tools.is_some())
    {
        require_mcp_listing(features)?;
    }
    Ok(())
}

fn inspect_history(
    fields: &Fields<'_>,
    current: bool,
    threaded: bool,
    summarize: bool,
    features: &mut IndexSet<&str>,
) -> Result<bool, TransportError> {
    let messages = field::<Vec<HistoryMessage>>(fields, "messages")?;
    if summarize
        && !messages.as_deref().is_some_and(|history| {
            history
                .iter()
                .any(|message| message.role == "user" || message.role == "assistant")
        })
    {
        return Err(invalid(
            "Messages compaction requires user or assistant history",
        ));
    }
    let Some(messages) = messages else {
        return Ok(false);
    };
    let mut signed = false;
    let count = messages.len();
    for (message_index, message) in messages.into_iter().enumerate() {
        if message.role == "system" && message.clear_at.is_some() {
            features.insert("mid-conversation-system-clear-at-2026-08-21");
        }
        let Some(content) = message.content.filter(|v| v.get().starts_with('[')) else {
            continue;
        };
        let blocks: Vec<HistoryBlock> =
            serde_json::from_str(content.get()).map_err(request_json_error)?;
        // 最后的工具调用仍在等结果，不能在调用与回传之间替换历史。
        if summarize
            && message_index + 1 == count
            && message.role == "assistant"
            && blocks.last().is_some_and(|block| block.kind == "tool_use")
        {
            return Err(invalid(
                "Messages compaction requires the pending tool result",
            ));
        }
        for (block_index, block) in blocks.into_iter().enumerate() {
            match (message.role, block.kind) {
                ("assistant", "document") if current => {
                    return Err(invalid(
                        "Messages 2026-10-21 forbids top-level assistant documents",
                    ));
                }
                ("user", "text" | "search_result") if current => validate_user_citations(&block)?,
                ("user", "tool_result") if current => {
                    let Some(content) = block.content.filter(|v| v.get().starts_with('[')) else {
                        continue;
                    };
                    let children: Vec<HistoryBlock> =
                        serde_json::from_str(content.get()).map_err(request_json_error)?;
                    for child in children {
                        validate_user_citations(&child)?;
                    }
                }
                ("assistant" | "user", "compaction") => {
                    if signed {
                        return Err(invalid(
                            "Messages signed compaction must be the only compaction block",
                        ));
                    }
                    if block.signature.is_none() {
                        continue;
                    }
                    if threaded || message_index != 0 || block_index != 0 {
                        return Err(invalid(
                            "Messages signed compaction must lead a non-threaded history",
                        ));
                    }
                    signed = true;
                    features.insert("compact-2026-09-04");
                }
                ("assistant", "mcp_tool_listing") => require_mcp_listing(features)?,
                ("system", "tool_addition" | "tool_removal") => {
                    let definition = block.tool.and_then(|tool| tool.definition);
                    let legacy = features
                        .iter()
                        .any(|v| v.starts_with("mid-conversation-tool-changes-"));
                    if legacy && definition.is_some() {
                        return Err(invalid(
                            "inline tool definitions require inline-tools-2026-09-15",
                        ));
                    }
                    if !legacy {
                        features.insert("inline-tools-2026-09-15");
                    }
                    if definition.is_some_and(|tool| tool.kind == Some("mcp_toolset")) {
                        require_mcp_listing(features)?;
                    }
                }
                _ => { /* 其他块按原样回放。 */ }
            }
        }
    }
    Ok(signed)
}

// search_result 和 document 的 citations.enabled 是合法开关，只限制用户文本上的非空引用数组。
fn validate_user_citations(block: &HistoryBlock<'_>) -> Result<(), TransportError> {
    let children: Vec<HistoryBlock>;
    let texts = match (block.kind, block.content) {
        ("text", _) => slice::from_ref(block),
        ("search_result", Some(content)) => {
            children = serde_json::from_str(content.get()).map_err(request_json_error)?;
            children.as_slice()
        }
        _ => return Ok(()),
    };
    for text in texts {
        let ("text", Some(citations)) = (text.kind, text.citations) else {
            continue;
        };
        let values: Vec<IgnoredAny> =
            serde_json::from_str(citations.get()).map_err(request_json_error)?;
        if !values.is_empty() {
            return Err(invalid(
                "Messages 2026-10-21 forbids citations on user text",
            ));
        }
    }
    Ok(())
}

fn require_mcp_listing(features: &mut IndexSet<&str>) -> Result<(), TransportError> {
    const LISTING: &str = "mcp-client-2026-09-15";
    if features
        .iter()
        .any(|v| v.starts_with("mcp-client-") && *v != LISTING)
    {
        return Err(invalid(
            "pinned and inline MCP tools require mcp-client-2026-09-15",
        ));
    }
    features.insert(LISTING);
    Ok(())
}

// 阈值压缩、按需压缩和清除历史是三个独立能力，不能共用同一个 Beta 头。
fn inspect_edits(
    fields: &Fields<'_>,
    threaded: bool,
    signed_history: bool,
    features: &mut IndexSet<&str>,
) -> Result<(), TransportError> {
    let Some(config) = field::<Fields>(fields, "context_management")? else {
        return Ok(());
    };
    let Some(edits) = field::<Vec<Fields>>(&config, "edits")? else {
        return Ok(());
    };
    for edit in edits {
        match field::<&str>(&edit, "type")? {
            Some("compact_20260112") => {
                if signed_history {
                    return Err(invalid(
                        "Messages threshold compaction cannot replay signed compaction",
                    ));
                }
                if threaded
                    && (field::<bool>(&edit, "pause_after_compaction")? != Some(true)
                        || field::<IgnoredAny>(&edit, "instructions")?.is_some()
                        || features.contains("task-budgets-2026-03-13"))
                {
                    return Err(invalid(
                        "Messages thread requires pause_after_compaction=true without instructions or task budgets",
                    ));
                }
                features.insert("compact-2026-01-12");
            }
            Some("clear_thinking_20251015" | "clear_tool_uses_20250919") => {
                features.insert("context-management-2025-06-27");
            }
            Some(_) | None => { /* 供应商扩展自行指定对应请求头。 */ }
        }
    }
    Ok(())
}

fn prepare_messages(
    fields: &mut Fields<'_>,
    headers: &mut HeaderMap,
    streaming: bool,
) -> Result<Operation, TransportError> {
    let version = headers
        .get("anthropic-version")
        .ok_or_else(|| invalid("missing anthropic-version"))?
        .to_str()
        .map_err(|err| invalid(format!("invalid anthropic-version: {err}")))?;
    if version.trim().is_empty() {
        return Err(invalid("empty anthropic-version"));
    }
    let current = version == ANTHROPIC_VERSION_2026_10_21;
    if current {
        for key in ["temperature", "top_p", "top_k"] {
            if fields.contains_key(key) {
                return Err(invalid(format!(
                    "anthropic-version {version} forbids {key}"
                )));
            }
        }
    }
    let output = field::<OutputControls>(fields, "output_config")?;
    let manual_thinking =
        field::<TaggedOption>(fields, "thinking")?.is_some_and(|v| v.kind == "enabled");
    let forced_tool = field::<TaggedOption>(fields, "tool_choice")?
        .is_some_and(|v| v.kind == "any" || v.kind == "tool");
    if manual_thinking && forced_tool {
        return Err(invalid(
            "Messages manual thinking requires tool_choice auto or none",
        ));
    }
    let structured = output.as_ref().is_some_and(|o| o.format.is_some())
        || field::<IgnoredAny>(fields, "output_format")?.is_some();
    if field::<u32>(fields, "max_tokens")? == Some(0)
        && (streaming || manual_thinking || forced_tool || structured)
    {
        return Err(invalid(
            "Messages max_tokens=0 forbids streaming, manual thinking, forced tools and structured output",
        ));
    }

    // 原生 CreateMessageRequest 带 SDK 头字段，HTTP 视图已省略它们。
    let betas = field::<Vec<&str>>(fields, "betas")?;
    let mut features = IndexSet::new();
    for header in headers.get_all("anthropic-beta") {
        let value = header
            .to_str()
            .map_err(|err| invalid(format!("invalid anthropic-beta: {err}")))?;
        features.extend(value.split(',').map(str::trim).filter(|v| !v.is_empty()));
    }
    for value in betas.iter().flatten() {
        features.extend(value.split(',').map(str::trim).filter(|v| !v.is_empty()));
    }
    if current {
        features.shift_remove("prompt-caching-2024-07-31");
        features.shift_remove("extended-cache-ttl-2025-04-11");
    }
    let compact =
        field::<TaggedOption>(fields, "compaction")?.is_some_and(|v| v.kind == "summarize");
    if compact
        && (structured
            || forced_tool
            || field::<IgnoredAny>(fields, "stop_sequences")?.is_some()
            || field::<IgnoredAny>(fields, "context_management")?.is_some())
    {
        return Err(invalid(
            "Messages compaction forbids context_management, stop_sequences, forced tools and structured output",
        ));
    }
    let thread = field::<ThreadParam>(fields, "thread")?;
    if thread.is_some() && compact {
        return Err(invalid(
            "Messages thread cannot request on-demand compaction",
        ));
    }
    match &thread {
        Some(ThreadParam::Continue {
            previous_message_id,
        }) => {
            if fields.contains_key("system") || fields.contains_key("tools") {
                return Err(invalid(
                    "Messages thread.continue forbids system and tools, including null",
                ));
            }
            if previous_message_id.trim().is_empty() {
                return Err(invalid(
                    "Messages thread.continue requires previous_message_id",
                ));
            }
            features.insert("message-threads-2026-08-12");
        }
        Some(ThreadParam::Create) => {
            features.insert("message-threads-2026-08-12");
        }
        None => { /* 无状态请求无需线程头。 */ }
    }
    if output.as_ref().is_some_and(|o| o.task_budget.is_some()) {
        features.insert("task-budgets-2026-03-13");
    }
    if version == DEFAULT_ANTHROPIC_VERSION && output.as_ref().is_some_and(|o| o.effort.is_some()) {
        features.insert("effort-2025-11-24");
    }
    if compact {
        features.insert("compact-2026-09-04");
    }
    if field::<IgnoredAny>(fields, "diagnostics")?.is_some() {
        features.insert("cache-diagnosis-2026-04-07");
    }
    inspect_tools(fields, &mut features)?;
    let signed = inspect_history(fields, current, thread.is_some(), compact, &mut features)?;
    if (compact || signed)
        && output
            .as_ref()
            .and_then(|o| o.task_budget)
            .is_some_and(|budget| budget.remaining.is_some())
    {
        return Err(invalid(
            "Messages compaction and signed replay forbid task_budget.remaining",
        ));
    }
    inspect_edits(fields, thread.is_some(), signed, &mut features)?;
    if field::<IgnoredAny>(fields, "mcp_servers")?.is_some()
        && !features.iter().any(|v| v.starts_with("mcp-client-"))
    {
        features.insert("mcp-client-2025-11-20");
    }
    if features.is_empty() {
        headers.remove("anthropic-beta");
    } else {
        let value = features.into_iter().collect::<Vec<_>>().join(",");
        headers.insert("anthropic-beta", HeaderValue::from_str(&value)?);
    }
    fields.shift_remove("betas");
    for (key, name) in [
        ("workspace_id", "anthropic-workspace-id"),
        ("user_profile_id", "anthropic-user-profile-id"),
    ] {
        match field::<String>(fields, key)? {
            Some(value) => {
                if value.trim().is_empty() {
                    return Err(invalid(format!("empty {key}")));
                }
                if headers
                    .get(name)
                    .is_some_and(|existing| existing != value.as_str())
                {
                    return Err(invalid(format!("conflicting {name} and {key}")));
                }
                headers.insert(name, HeaderValue::from_str(&value)?);
            }
            None => { /* 保留显式请求头。 */ }
        }
        fields.shift_remove(key);
    }
    Ok(if compact {
        Operation::MessagesCompact
    } else {
        Operation::Generate
    })
}
