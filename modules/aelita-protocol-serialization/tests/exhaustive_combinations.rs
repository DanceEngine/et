#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::str_to_string,
    clippy::string_slice,
    clippy::too_many_lines
)]

//! Exhaustive all-field coverage, pairwise combination matrix, FastJsonSerializer vs serde_json
//! byte parity, Pass-2 regression assertions, and env-gated real-payload exporter for live probes.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::Arc;
use std::{env, fs};

use aelita_protocol::anthropic::types::content::{
    Citation, ContentBlock as MessagesContentBlock, TextBlock, ThinkingBlock,
};
use aelita_protocol::anthropic::types::tools::CacheTtl;
use aelita_protocol::openai::completions::input::RefusalContentPart;
use aelita_protocol::openai::responses::items::{
    Annotation, ApplyPatchOperation, ApplyPatchToolCall, CodeInterpreterOutput,
    CodeInterpreterToolCall, CustomToolCall, FunctionCallItem, ItemCaller, ItemStatus,
    McpCallError, McpToolCall, McpToolCallError, OutputContent, OutputItem, OutputMessageItem,
    ReasoningItem as ResponsesReasoningItem, ReasoningTextContent, ShellAction, ShellEnvironment,
    ShellOutcome, ShellOutputChunk, ShellToolCall, ShellToolCallOutput, SummaryTextContent,
    WebSearchAction, WebSearchCallStatus, WebSearchResult, WebSearchToolCall,
};
use aelita_protocol_serialization::{
    AnthropicMessageRequestView, AnthropicRequestOptions, ApiProtocol, BudgetReasoning,
    CacheControlEphemeral, ChatCompletionRequestOptions, ContainerId, Context,
    CreateChatCompletionRequest, CreateMessageRequest, CreateResponseRequest, EffortReasoning,
    HostedTool, InferenceConfig, JsonSchemaFormat, MaxOutputTokens, ModelId,
    OpenAiChatCompletionsRequestView, OpenAiResponsesRequestView, OutputFormat, ReasoningConfig,
    ReasoningEffort, ReasoningLevel, ReasoningSummary, RequestMode, ResponsesRequestOptions,
    SchemaName, SerializationRequest, ServiceTier, StopSequences, SystemPrompt, Temperature,
    TextVerbosity, ThinkingBudget, ToolCallerKind, ToolChoice, ToolDefinition, ToolName,
    ToolSchemaRef, ToolsConfig, TopP, WebSocketFrame, WebSocketMetadata,
    serialize_anthropic_messages_request, serialize_openai_chat_completions_request,
    serialize_openai_responses_request, serialize_request, serialize_request_to_writer,
};
use aelita_types::basic_types::{
    ContentBlock, File, Image, ImageDetail, Text, ToolExecOutput, ToolInput, ToolUse,
};
use aelita_types::context::{
    AssistantItem, ConversationItem, ReasoningItem, ResponsesOutputHistory, ToolResultItem,
    UserItem,
};
use aelita_types::id::{FileId, PromptId, PromptSegmentSource, ResponseId, Timestamp, ToolCallId};
use aelita_types::prompt::{
    Delivery, Prompt, PromptContent, PromptSource, SystemPromptSegment, TrustLevel,
};
use jsonschema::Validator;
use serde::Serialize;
use serde_json::{Value, json};

const SCHEMA_OPENAI_CHAT: &str =
    include_str!("official_schemas/openai_chat_completions.schema.json");
const SCHEMA_OPENAI_RESPONSES: &str = include_str!("official_schemas/openai_responses.schema.json");
const SCHEMA_OPENAI_RESPONSES_COMPACT: &str =
    include_str!("official_schemas/openai_responses_compact.schema.json");
const SCHEMA_OPENAI_RESPONSES_WS: &str =
    include_str!("official_schemas/openai_responses_ws_create.schema.json");
const SCHEMA_ANTHROPIC_GA: &str = include_str!("official_schemas/anthropic_messages.schema.json");
const SCHEMA_ANTHROPIC_BETA: &str =
    include_str!("official_schemas/anthropic_beta_messages.schema.json");

const REAL_PNG_1X1_BASE64: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==";

const REAL_PDF_HELLO_DATA_URL: &str = include_str!("official_spec_conformance/hello_pdf.data");

// 直接从 SDK 各请求定义取得字段集合，升级快照后新增字段不会被手写列表漏掉。
fn request_keys(raw: &str, definitions: &[&str]) -> BTreeSet<String> {
    let schema: Value = serde_json::from_str(raw).unwrap();
    let mut keys = BTreeSet::new();
    for definition in definitions {
        let fields = schema["$defs"][definition]["properties"].as_object().unwrap();
        keys.extend(fields.keys().cloned());
    }
    keys
}

fn compile_schema(raw: &str) -> Validator {
    let schema: Value = serde_json::from_str(raw).unwrap();
    jsonschema::validator_for(&schema).unwrap()
}

fn assert_parity_and_parse<T: Serialize>(fast_bytes: &[u8], view: &T, label: &str) -> Value {
    let serde_bytes = serde_json::to_vec(view)
        .unwrap_or_else(|err| panic!("{label}: serde_json serialize failed: {err}"));
    assert_eq!(
        fast_bytes,
        serde_bytes.as_slice(),
        "{label}: FastJsonSerializer diverged from serde_json\nFAST:  {}\nSERDE: {}",
        String::from_utf8_lossy(fast_bytes),
        String::from_utf8_lossy(&serde_bytes),
    );
    serde_json::from_slice(fast_bytes)
        .unwrap_or_else(|err| panic!("{label}: invalid JSON emitted: {err}"))
}

fn assert_schema(validator: &Validator, value: &Value, label: &str) {
    let errors: Vec<String> = validator
        .iter_errors(value)
        .take(5)
        .map(|err| format!("{}: {err}", err.instance_path))
        .collect();
    assert!(
        errors.is_empty(),
        "{label}: official JSON Schema validation failed:\n{}\nPAYLOAD:\n{}",
        errors.join("\n"),
        serde_json::to_string_pretty(value).unwrap(),
    );
}

// 用同一份完整正文走原生创建入口，检查两条路径的校验与字段投影是否一致。
fn assert_native_projection(
    protocol: ApiProtocol,
    mode: RequestMode<'_>,
    bytes: &[u8],
    val: &Value,
    label: &str,
) {
    let native = match (protocol, mode) {
        (ApiProtocol::OpenAiChatCompletions, _) => {
            let request = serde_json::from_slice(bytes).unwrap();
            serialize_openai_chat_completions_request(&request)
        }
        (ApiProtocol::AnthropicMessages, _) => {
            let request = serde_json::from_slice(bytes).unwrap();
            serialize_anthropic_messages_request(&request)
        }
        (ApiProtocol::OpenAiResponses, RequestMode::Standard | RequestMode::CompactTrigger) => {
            let request = serde_json::from_slice(bytes).unwrap();
            serialize_openai_responses_request(&request)
        }
        (ApiProtocol::OpenAiResponses, RequestMode::Compact | RequestMode::WebSocket(_)) => {
            // 压缩端点与 WebSocket 帧有独立的请求类型，按各自的字段集合检查。
            return;
        }
    }
    .unwrap_or_else(|err| panic!("{label}: 原生请求被拒绝，{err}"));
    assert_eq!(serde_json::from_slice::<Value>(&native).unwrap(), *val, "{label}");
}

fn serialize_checked(
    protocol: ApiProtocol,
    req: &SerializationRequest<'_>,
    validator: Option<&Validator>,
    seen_keys: &mut BTreeSet<String>,
    label: &str,
) -> Value {
    let bytes = serialize_request(protocol, req)
        .unwrap_or_else(|err| panic!("{label}: serialize_request failed: {err}"));
    let val = assert_parity_and_parse(&bytes, &req.view(protocol), label);
    assert_native_projection(protocol, req.mode, &bytes, &val, label);
    if let Some(obj) = val.as_object() {
        for key in obj.keys() {
            seen_keys.insert(key.clone());
        }
    }
    if let Some(v) = validator {
        let mut copy = val.clone();
        if matches!(protocol, ApiProtocol::OpenAiResponses)
            && let Some(obj) = copy.as_object_mut()
        {
            obj.remove("storage_routing");
            if let Some(items) = obj.get_mut("input").and_then(Value::as_array_mut) {
                for item in items {
                    if item.get("type").and_then(Value::as_str) == Some("web_search_call")
                        && let Some(ws_obj) = item.as_object_mut()
                    {
                        ws_obj.remove("results");
                    }
                }
            }
        }
        assert_schema(v, &copy, label);
    }
    val
}

// 从反序列化前的调用方输入取期望值，捕获可选项丢失、显式 false 被改写和嵌套结构变化。
fn assert_wire_fields(body: &Value, expected: &Value, label: &str) {
    for (name, value) in expected.as_object().unwrap() {
        assert_eq!(body.get(name), Some(value), "{label}.{name}");
    }
}

fn model_id(raw: &str) -> ModelId {
    ModelId::try_new(Arc::<str>::from(raw)).unwrap()
}

fn max_tok(n: u32) -> MaxOutputTokens {
    MaxOutputTokens::try_new(n).unwrap()
}

fn tool_name(raw: &str) -> ToolName {
    ToolName::try_new(Arc::<str>::from(raw)).unwrap()
}

fn call_id(raw: &str) -> ToolCallId {
    ToolCallId::try_new(Arc::<str>::from(raw)).unwrap()
}

fn make_system(text: &str, with_cache: bool) -> SystemPrompt {
    let seg = SystemPromptSegment::new(
        PromptSegmentSource::try_new(Arc::<str>::from("system")).unwrap(),
        text,
    );
    let seg = if with_cache {
        seg.with_cache_control(CacheControlEphemeral::ephemeral_with_ttl(CacheTtl::FiveMinutes))
    } else {
        seg
    };
    SystemPrompt::new(vec![seg])
}

fn make_user(content: Vec<PromptContent>) -> ConversationItem {
    ConversationItem::User(UserItem::from_prompt(Prompt {
        id: PromptId::now_v7(),
        source: PromptSource::User,
        delivery: Delivery::Steering,
        created_at: Timestamp::new(1_765_000_000_000),
        trust: TrustLevel::Human,
        content,
    }))
}

fn make_user_text(text: &str) -> ConversationItem {
    make_user(vec![PromptContent::Text(Text::new(text, None))])
}

fn make_assistant(model: &str, content: Vec<ContentBlock>) -> AssistantItem {
    AssistantItem::new(
        ResponseId::now_v7(),
        Timestamp::new(1_765_000_000_001),
        model_id(model),
        ReasoningEffort::High,
        content,
    )
}

fn weather_schema_strict() -> Value {
    json!({
        "type": "object",
        "properties": {
            "city": { "type": "string", "description": "City name in English" },
            "unit": { "type": "string", "enum": ["celsius", "fahrenheit"] }
        },
        "required": ["city", "unit"],
        "additionalProperties": false
    })
}

fn calc_schema_loose() -> Value {
    json!({
        "type": "object",
        "properties": {
            "expression": { "type": "string", "description": "Arithmetic expression" }
        },
        "required": ["expression"]
    })
}

fn answer_schema_strict() -> Value {
    json!({
        "type": "object",
        "properties": {
            "answer": { "type": "string" },
            "ok": { "type": "boolean" }
        },
        "required": ["answer", "ok"],
        "additionalProperties": false
    })
}

fn make_roundtrip_items(model: &str, include_error_image: bool) -> Vec<ConversationItem> {
    let c1 = call_id("call_weather_1");
    let c2 = call_id("call_calc_2");
    let cc = CacheControlEphemeral::ephemeral();
    let err_outputs = if include_error_image {
        vec![
            ToolExecOutput::text("division by zero", None),
            ToolExecOutput::Image(Image::base64_png(REAL_PNG_1X1_BASE64, None)),
        ]
    } else {
        vec![ToolExecOutput::text("division by zero", None)]
    };
    vec![
        make_user_text("What is the weather in Tokyo and what is 1 divided by 0?"),
        ConversationItem::Assistant(make_assistant(
            model,
            vec![
                ContentBlock::ToolUse(ToolUse::new(
                    c1.clone(),
                    tool_name("get_weather"),
                    ToolInput::new(json!({"city": "Tokyo", "unit": "celsius"})),
                )),
                ContentBlock::ToolUse(ToolUse::new(
                    c2.clone(),
                    tool_name("calculate"),
                    ToolInput::new(json!({"expression": "1 / 0"})),
                )),
            ],
        )),
        ConversationItem::ToolResult(ToolResultItem::with_outputs(
            c1,
            vec![ToolExecOutput::text(
                r#"{"city":"Tokyo","temp_c":22,"condition":"clear"}"#,
                Some(cc),
            )],
            false,
        )),
        ConversationItem::ToolResult(ToolResultItem::with_outputs(c2, err_outputs, true)),
        make_user_text("Reply briefly in one sentence summarizing both results."),
    ]
}

#[test]
fn anthropic_body_fields_and_combinations() {
    let v_ga = compile_schema(SCHEMA_ANTHROPIC_GA);
    let v_beta = compile_schema(SCHEMA_ANTHROPIC_BETA);
    let mut seen = BTreeSet::new();

    let model = model_id("claude-opus-5-5");
    let sys = make_system("You are a precise assistant.", true);
    let weather_name = tool_name("get_weather");
    let weather_schema = weather_schema_strict();
    let cc_5m = CacheControlEphemeral::ephemeral_with_ttl(CacheTtl::FiveMinutes);
    let defs = [ToolDefinition::new(&weather_name, Some("Fetch weather"), &weather_schema)
        .with_cache_control(&cc_5m)
        .with_strict(true)];
    let stops = StopSequences::try_from_strs(&["END_TURN", "</answer>"]).unwrap();
    let items = make_roundtrip_items("claude-opus-5-5", true);

    let mut messages_fields = json!({
        "betas": ["compact-2026-01-12", "mcp-client-2025-11-20"],
        "billing_policy": { "type": "billing_policy", "bill_to": "self" },
        "cache_control": { "type": "ephemeral", "ttl": "5m" },
        "compaction": { "type": "summarize", "instructions": "Keep tool results." },
        "container": {
            "id": "cntr_01",
            "skills": [{ "skill_id": "pdf", "type": "anthropic", "version": "latest" }]
        },
        "context_management": {
            "edits": [{ "type": "clear_thinking_20251015", "keep": "all" }]
        },
        "diagnostics": { "previous_message_id": "msg_prev_0" },
        "fallback_credit_token": { "token": "tok_demo", "mode": "best_effort" },
        "fallbacks": [{ "model": "claude-sonnet-5-5", "max_tokens": 0 }],
        "inference_geo": "us",
        "mcp_servers": [{
            "name": "docs",
            "type": "url",
            "url": "https://mcp.example.com/sse"
        }],
        "metadata": { "user_id": "user-42" },
        "output_config": {
            "effort": "high",
            "format": {
                "type": "json_schema",
                "schema": answer_schema_strict()
            },
            "task_budget": { "type": "tokens", "total": 4096, "remaining": 2048 }
        },
        "service_tier": "auto",
        "speed": "fast",
        "thinking": { "type": "adaptive", "display": "summarized" },
        "thread": { "type": "create" },
        "user_profile_id": "up_123",
        "workspace_id": "ws_456"
    });
    let full_opts: AnthropicRequestOptions =
        serde_json::from_value(messages_fields.clone()).unwrap();

    let choice_auto = ToolChoice::Auto;
    let tools_auto_par = ToolsConfig::try_new(Some(&defs), &[], Some(&choice_auto), Some(true)).unwrap();
    let cfg_full = InferenceConfig::new(&model, max_tok(1024))
        .with_stream(false)
        .with_system(&sys)
        .with_tools(tools_auto_par)
        .with_stop_sequences(stops)
        .with_anthropic(&full_opts);
    let val_full = serialize_checked(
        ApiProtocol::AnthropicMessages,
        &SerializationRequest::from_items(&items, &cfg_full),
        Some(&v_beta),
        &mut seen,
        "anthropic_full_beta",
    );
    // 头参数不写入正文，线程模式不发送按需压缩。其余选项逐值核对。
    for excluded in ["betas", "user_profile_id", "workspace_id", "compaction"] {
        assert!(messages_fields.as_object_mut().unwrap().remove(excluded).is_some());
        assert!(val_full.get(excluded).is_none(), "{excluded}");
    }
    assert_wire_fields(&val_full, &messages_fields, "anthropic_full_beta");
    assert_eq!(val_full["model"], model.as_str());
    assert_eq!(val_full["max_tokens"], 1024);
    assert_eq!(val_full["stream"], false);
    assert_eq!(val_full["stop_sequences"], json!(["END_TURN", "</answer>"]));
    assert_eq!(val_full["system"], json!([{
        "type":"text", "text":sys.segments[0].content.as_ref(), "cache_control":cc_5m
    }]));
    assert_eq!(val_full["tools"], json!([{
        "name":weather_name.as_str(), "description":"Fetch weather", "input_schema":weather_schema,
        "strict":true, "cache_control":cc_5m
    }]));
    assert_eq!(val_full["tool_choice"], json!({"type": "auto", "disable_parallel_tool_use": false}));
    // 线程保留支持的编辑，按需压缩仅在普通请求上发送。
    assert_eq!(val_full["context_management"]["edits"][0]["keep"], "all");
    let mut unthreaded = full_opts.clone();
    unthreaded.thread = None;
    let cfg_without_thread = cfg_full.with_anthropic(&unthreaded);
    let ordinary = serialize_checked(
        ApiProtocol::AnthropicMessages,
        &SerializationRequest::from_items(&items, &cfg_without_thread),
        Some(&v_beta),
        &mut seen,
        "anthropic_compaction_without_thread",
    );
    assert_eq!(ordinary["compaction"]["instructions"], "Keep tool results.");
    assert!(ordinary.get("thread").is_none());
    // 按需压缩沿用本轮的系统提示、工具定义、思考和任务总预算，不能携带生成专属设置。
    assert!(ordinary.get("context_management").is_none());
    assert!(ordinary.get("stop_sequences").is_none());
    assert!(ordinary["output_config"].get("format").is_none());
    assert_eq!(ordinary["output_config"]["task_budget"], json!({"type":"tokens","total":4096}));
    assert_eq!(ordinary["output_config"]["effort"], "high");
    for field in ["system", "tools", "thinking"] {
        assert_eq!(ordinary[field], val_full[field]);
    }
    assert_eq!(val_full["output_config"]["task_budget"]["remaining"], 2048);
    assert!(val_full["output_config"]["format"].is_object());
    assert!(val_full["stop_sequences"].is_array());
    let mut native: CreateMessageRequest = serde_json::from_value(val_full.clone()).unwrap();
    native.thread = None;
    native.compaction.clone_from(&unthreaded.compaction);
    let native_body: Value = serde_json::from_slice(&serialize_anthropic_messages_request(&native).unwrap()).unwrap();
    assert_eq!(native_body, ordinary);

    // Inner cache_control preserved on non-error text tool_result and error image hoisted after tool_results.
    let user_blocks = val_full["messages"][2]["content"].as_array().unwrap();
    assert_eq!(user_blocks[0]["content"][0]["cache_control"], json!({"type": "ephemeral"}));
    assert!(user_blocks.iter().any(|b| b["type"] == "image"));

    // Deprecated `output_format` path (mutually exclusive with `output_config.format`).
    let legacy_fmt_opts: AnthropicRequestOptions = serde_json::from_value(json!({
        "output_format": { "type": "json_schema", "schema": answer_schema_strict() }
    }))
    .unwrap();
    let simple_items = [make_user_text("Prewarm prompt cache.")];
    let cfg_legacy_fmt = InferenceConfig::new(&model, max_tok(64))
        .with_stream(false)
        .with_anthropic(&legacy_fmt_opts);
    let val_legacy_fmt = serialize_checked(
        ApiProtocol::AnthropicMessages,
        &SerializationRequest::from_items(&simple_items, &cfg_legacy_fmt),
        Some(&v_beta),
        &mut seen,
        "anthropic_legacy_output_format",
    );
    assert!(val_legacy_fmt.get("output_format").is_some());

    // `max_tokens: 0` cache prewarm via typed `CreateMessageRequest`.
    let prewarm_req: CreateMessageRequest = serde_json::from_value(json!({
        "model": "claude-opus-5-5",
        "max_tokens": 0,
        "messages": [{ "role": "user", "content": "Prewarm prompt cache." }]
    }))
    .unwrap();
    let prewarm_bytes = serialize_anthropic_messages_request(&prewarm_req).unwrap();
    let prewarm_val = assert_parity_and_parse(
        &prewarm_bytes,
        &AnthropicMessageRequestView::new(&prewarm_req),
        "anthropic_max_tokens_zero",
    );
    assert_eq!(prewarm_val["max_tokens"], 0);

    // `thread: continue` without `system` or `tools`.
    let thread_cont_opts: AnthropicRequestOptions = serde_json::from_value(json!({
        "thread": { "type": "continue", "previous_message_id": "msg_123" }
    }))
    .unwrap();
    let cfg_cont = InferenceConfig::new(&model, max_tok(256))
        .with_stream(true)
        .with_anthropic(&thread_cont_opts);
    serialize_checked(
        ApiProtocol::AnthropicMessages,
        &SerializationRequest::from_items(&simple_items, &cfg_cont),
        Some(&v_beta),
        &mut seen,
        "anthropic_thread_continue",
    );

    // Unified GA request matrix: reasoning variants x tool_choice x parallel + container_id + compact mode.
    let choice_req = ToolChoice::Required;
    let choice_fn = ToolChoice::Function { name: weather_name.clone() };
    let choice_none = ToolChoice::None;
    // 显式压缩和原生 compaction 使用同一字段规则。强制工具选择不影响工具定义。
    let mut generation = unthreaded.clone();
    generation.compaction = None;
    for choice in [&choice_req, &choice_fn] {
        let forced = ToolsConfig::try_new(Some(&defs), &[], Some(choice), Some(false)).unwrap();
        let cfg = cfg_full.with_anthropic(&generation).with_tools(forced);
        let request = SerializationRequest::from_items(&items, &cfg).with_mode(RequestMode::Compact);
        let summary = serialize_checked(
            ApiProtocol::AnthropicMessages,
            &request,
            Some(&v_beta),
            &mut seen,
            "anthropic_compaction_omits_forced_choice",
        );
        assert_eq!(summary["compaction"], json!({"type": "summarize"}));
        assert!(summary.get("tool_choice").is_none());
        assert!(summary.get("stop_sequences").is_none());
        assert!(summary.get("context_management").is_none());
        for key in ["system", "tools", "thinking", "max_tokens", "output_config"] {
            assert_eq!(summary[key], ordinary[key], "{key}");
        }
    }
    for (idx, (choice, parallel)) in [
        (&choice_auto, None),
        (&choice_auto, Some(true)),
        (&choice_auto, Some(false)),
        (&choice_req, Some(true)),
        (&choice_req, Some(false)),
        (&choice_fn, Some(false)),
        (&choice_none, None),
    ]
    .into_iter()
    .enumerate()
    {
        let tc = ToolsConfig::try_new(Some(&defs), &[], Some(choice), parallel).unwrap();
        let cfg = InferenceConfig::new(&model, max_tok(512))
            .with_stream(idx % 2 == 0)
            .with_system(&sys)
            .with_tools(tc)
            .with_reasoning(ReasoningConfig::Effort(EffortReasoning {
                effort: ReasoningLevel::Medium,
                summary: Some(ReasoningSummary::Auto),
            }))
            .with_user_id("u-ga")
            .with_service_tier(ServiceTier::Standard);
        serialize_checked(
            ApiProtocol::AnthropicMessages,
            &SerializationRequest::from_items(&simple_items, &cfg),
            Some(&v_ga),
            &mut seen,
            &format!("anthropic_ga_tool_combo_{idx}"),
        );
    }

    // Budget thinking + compact mode + container_id + refusal projection.
    let container = ContainerId::try_new("cntr_direct").unwrap();
    let refusal_items = [
        make_user_text("Hi"),
        ConversationItem::Assistant(make_assistant(
            "claude-opus-5-5",
            vec![ContentBlock::Refusal(RefusalContentPart {
                refusal: "Cannot assist.".to_owned(),
            })],
        )),
        make_user_text("Okay, say hello."),
    ];
    let cfg_budget = InferenceConfig::new(&model, max_tok(2048))
        .with_reasoning(ReasoningConfig::Budget(BudgetReasoning {
            budget_tokens: ThinkingBudget::try_new(1024).unwrap(),
            summary: Some(ReasoningSummary::None),
        }))
        .with_container_id(&container);
    let val_budget = serialize_checked(
        ApiProtocol::AnthropicMessages,
        &SerializationRequest::from_items(&refusal_items, &cfg_budget)
            .with_mode(RequestMode::Compact),
        Some(&v_beta),
        &mut seen,
        "anthropic_budget_compact_refusal",
    );
    assert_eq!(val_budget["compaction"], json!({"type": "summarize"}));
    assert_eq!(val_budget["messages"][1]["content"][0]["text"], "Cannot assist.");

    // Mid-conversation `role: "system"` after assistant server tool result via typed `CreateMessageRequest`.
    let typed_req: CreateMessageRequest = serde_json::from_value(json!({
        "model": "claude-opus-5-5",
        "max_tokens": 128,
        "messages": [
            { "role": "user", "content": "Search docs." },
            {
                "role": "assistant",
                "content": [
                    { "type": "server_tool_use", "id": "srvtoolu_1", "name": "future_search", "input": {"q": "rust"} },
                    { "type": "web_search_tool_result", "tool_use_id": "srvtoolu_1", "content": [] }
                ]
            },
            { "role": "system", "content": "Prefer primary sources." }
        ]
    }))
    .unwrap();
    let typed_bytes = serialize_anthropic_messages_request(&typed_req).unwrap();
    assert_parity_and_parse(
        &typed_bytes,
        &AnthropicMessageRequestView::new(&typed_req),
        "anthropic_typed_mid_system_after_server_tool",
    );

    let mut expected = request_keys(
        SCHEMA_ANTHROPIC_BETA,
        &["MessageCreateParamsNonStreaming", "MessageCreateParamsStreaming"],
    );
    for header in ["betas", "user_profile_id", "workspace_id"] {
        assert!(expected.remove(header));
    }
    assert_eq!(seen, expected, "Messages 正文");
}

#[test]
fn openai_chat_all_37_fields_and_combinations() {
    let v_chat = compile_schema(SCHEMA_OPENAI_CHAT);
    let mut seen = BTreeSet::new();

    let model = model_id("gpt-5.4");
    let sys = make_system("Follow instructions accurately.", false);
    let weather_name = tool_name("get_weather");
    let weather_schema = weather_schema_strict();
    let defs = [ToolDefinition::new(&weather_name, Some("Fetch weather"), &weather_schema)
        .with_strict(true)];
    let items = [make_user_text("Give weather for Tokyo.")];

    let chat_fields = json!({
        "audio": { "format": "wav", "voice": "alloy" },
        "frequency_penalty": 0.25,
        "logit_bias": { "42": -5 },
        "logprobs": true,
        "top_logprobs": 3,
        "metadata": { "env": "test", "suite": "exhaustive" },
        "modalities": ["text", "audio"],
        "moderation": { "model": "omni-moderation-latest", "policy": { "input": { "mode": "score" } } },
        "n": 1,
        "parallel_tool_calls": true,
        "prediction": { "type": "content", "content": "Tokyo is clear." },
        "presence_penalty": 0.1,
        "prompt_cache_key": "aelita-chat-full",
        "prompt_cache_options": { "mode": "explicit", "ttl": "30m" },
        "prompt_cache_retention": "in_memory",
        "reasoning_effort": "low",
        "response_format": {
            "type": "json_schema",
            "json_schema": {
                "name": "weather_reply",
                "description": "Structured weather reply",
                "schema": answer_schema_strict(),
                "strict": true
            }
        },
        "safety_identifier": "safety-user-1",
        "seed": 7,
        "service_tier": "auto",
        "stop": ["DONE", "STOP"],
        "store": false,
        "temperature": 0.2,
        "tool_choice": "auto",
        "top_p": 0.9,
        "user": "user-42",
        "verbosity": "low",
        "web_search_options": {
            "search_context_size": "low",
            "user_location": {
                "type": "approximate",
                "approximate": { "country": "JP", "city": "Tokyo" }
            }
        }
    });
    let full_opts_a: ChatCompletionRequestOptions =
        serde_json::from_value(chat_fields.clone()).unwrap();
    let cfg_a = InferenceConfig::new(&model, max_tok(256))
        .with_stream(false)
        .with_system(&sys)
        .with_tools(ToolsConfig::from_custom(&defs))
        .with_openai_chat_completions(&full_opts_a);
    let val_a = serialize_checked(
        ApiProtocol::OpenAiChatCompletions,
        &SerializationRequest::from_items(&items, &cfg_a),
        Some(&v_chat),
        &mut seen,
        "chat_full_a",
    );
    assert_wire_fields(&val_a, &chat_fields, "chat_full_a");
    assert_eq!(val_a["model"], model.as_str());
    assert_eq!(val_a["stream"], false);
    assert_eq!(val_a["messages"], json!([
        {"role":"developer","content":[{"type":"text","text":sys.segments[0].content.as_ref()}]},
        {"role":"user","content":[{"type":"text","text":"Give weather for Tokyo."}]}
    ]));
    assert_eq!(val_a["tools"], json!([{"type":"function","function":{
        "name":weather_name.as_str(), "description":"Fetch weather",
        "parameters":weather_schema, "strict":true
    }}]));
    assert_eq!(val_a["max_completion_tokens"], 256);
    assert_eq!(val_a.get("max_tokens"), None);
    assert_eq!(val_a["messages"][0]["role"], "developer");

    // Mutually exclusive / streaming branch: `max_tokens` (suppresses `max_completion_tokens`),
    // `functions` + `function_call`, `stream: true` + `stream_options`, streaming audio `pcm16`,
    // and Pass-2 fix: `ReasoningConfig::Budget` + `opts.reasoning_effort = "none"` => `role: "system"`.
    let legacy_fields = json!({
        "audio": { "format": "pcm16", "voice": "alloy" },
        "modalities": ["text", "audio"],
        "max_tokens": 64,
        "functions": [{
            "name": "legacy_lookup",
            "description": "Legacy function definition",
            "parameters": calc_schema_loose()
        }],
        "function_call": "auto",
        "reasoning_effort": "none",
        "stop": "HALT",
        "stream_options": { "include_usage": true, "include_obfuscation": false }
    });
    let full_opts_b: ChatCompletionRequestOptions =
        serde_json::from_value(legacy_fields.clone()).unwrap();
    let cfg_b = InferenceConfig::new(&model, max_tok(2048))
        .with_stream(true)
        .with_system(&sys)
        .with_reasoning(ReasoningConfig::Budget(BudgetReasoning {
            budget_tokens: ThinkingBudget::try_new(1024).unwrap(),
            summary: None,
        }))
        .with_openai_chat_completions(&full_opts_b);
    let val_b = serialize_checked(
        ApiProtocol::OpenAiChatCompletions,
        &SerializationRequest::from_items(&items, &cfg_b),
        Some(&v_chat),
        &mut seen,
        "chat_full_b_stream_legacy_and_budget_override_none",
    );
    assert_wire_fields(&val_b, &legacy_fields, "chat_full_b_stream_legacy_and_budget_override_none");
    assert_eq!(val_b["stream"], true);
    assert!(val_b.get("tools").is_none());
    assert_eq!(val_b["max_tokens"], 64);
    assert_eq!(val_b.get("max_completion_tokens"), None);
    assert_eq!(val_b["messages"][0]["role"], "system");

    // Non-strict `OutputFormat::JsonSchema` with non-object root type (`array`) must succeed.
    let arr_schema = json!({"type": "array", "items": {"type": "string"}});
    let fmt_arr = OutputFormat::JsonSchema(JsonSchemaFormat {
        name: SchemaName::try_new("string_list").unwrap(),
        description: Some("List of items"),
        schema: &arr_schema,
        strict: false,
    });
    // Typed `opts.tools` without `ToolsConfig::custom` must keep `tool_choice` and `parallel_tool_calls`.
    let tool_fields = json!({
        "tools": [{
            "type": "function",
            "function": {
                "name": "get_weather",
                "parameters": weather_schema_strict(),
                "strict": true
            }
        }],
        "tool_choice": "required",
        "parallel_tool_calls": false
    });
    let typed_tools_opts: ChatCompletionRequestOptions =
        serde_json::from_value(tool_fields.clone()).unwrap();
    let cfg_c = InferenceConfig::new(&model, max_tok(128))
        .with_stream(false)
        .with_output_format(&fmt_arr)
        .with_openai_chat_completions(&typed_tools_opts);
    let val_c = serialize_checked(
        ApiProtocol::OpenAiChatCompletions,
        &SerializationRequest::from_items(&items, &cfg_c),
        Some(&v_chat),
        &mut seen,
        "chat_typed_tools_and_nonstrict_array_schema",
    );
    assert_wire_fields(&val_c, &tool_fields, "chat_typed_tools_and_nonstrict_array_schema");
    assert_eq!(val_c["tool_choice"], "required");
    assert_eq!(val_c["parallel_tool_calls"], false);

    // Typed `CreateChatCompletionRequest` byte parity check.
    let typed_req: CreateChatCompletionRequest = serde_json::from_value(json!({
        "model": "gpt-5.4",
        "messages": [{"role": "user", "content": "ping"}],
        "max_completion_tokens": 32,
        "stream": false
    }))
    .unwrap();
    let typed_bytes = serialize_openai_chat_completions_request(&typed_req).unwrap();
    assert_parity_and_parse(
        &typed_bytes,
        &OpenAiChatCompletionsRequestView::new(&typed_req),
        "chat_typed_parity",
    );

    // 把带图回执放在前面，在两条并行回执间插入调研中的独立思考块。
    let mut parallel = make_roundtrip_items(model.as_str(), true);
    parallel.swap(2, 3);
    let survey =
        include_str!("../../../Doc/References/Anthropic/Anthropic_Messages_API调研_2026-12-11.md");
    let response = survey
        .split_once("```json")
        .unwrap()
        .1
        .split_once("```")
        .unwrap()
        .0;
    let response: Value = serde_json::from_str(response).unwrap();
    let block = serde_json::from_value(response["content"][0].clone()).unwrap();
    parallel.insert(
        3,
        ConversationItem::Reasoning(ReasoningItem::from_anthropic(block)),
    );
    let config = InferenceConfig::new(&model, max_tok(256));
    let output = serialize_checked(
        ApiProtocol::OpenAiChatCompletions,
        &SerializationRequest::from_items(&parallel, &config),
        Some(&v_chat),
        &mut seen,
        "并行工具回执保持相邻",
    );
    assert_eq!(output["messages"][2]["role"], "tool");
    assert_eq!(output["messages"][3]["role"], "tool");
    assert_eq!(output["messages"][4]["content"][0]["type"], "image_url");

    let expected = request_keys(
        SCHEMA_OPENAI_CHAT,
        &["ChatCompletionCreateParamsNonStreaming", "ChatCompletionCreateParamsStreaming"],
    );
    assert_eq!(seen, expected, "Chat 正文");
}

#[test]
fn openai_responses_all_38_fields_compact_and_ws_combinations() {
    let v_resp = compile_schema(SCHEMA_OPENAI_RESPONSES);
    let v_compact = compile_schema(SCHEMA_OPENAI_RESPONSES_COMPACT);
    let v_ws = compile_schema(SCHEMA_OPENAI_RESPONSES_WS);
    let mut seen = BTreeSet::new();
    let mut seen_ws = BTreeSet::new();
    let mut seen_compact = BTreeSet::new();
    let compact_keys = request_keys(SCHEMA_OPENAI_RESPONSES_COMPACT, &["ResponseCompactParams"]);

    let model = model_id("gpt-5.4");
    let sys = make_system("Be concise and exact.", false);
    let weather_name = tool_name("get_weather");
    let raw_weather = serde_json::to_string(&weather_schema_strict()).unwrap();
    let out_schema = answer_schema_strict();
    let callers = [ToolCallerKind::Direct];
    let defs = [
        ToolDefinition::from_raw_schema(&weather_name, Some("Fetch weather"), &raw_weather)
            .with_strict(true)
            .with_defer_loading(false)
            .with_allowed_callers(&callers)
            .with_async(false)
            .with_output_schema(ToolSchemaRef::Value(&out_schema)),
    ];
    let hosted = [HostedTool::WebSearch, HostedTool::CodeExecution];
    let choice_auto = ToolChoice::Auto;
    let tools_cfg = ToolsConfig::try_new(Some(&defs), &hosted, Some(&choice_auto), Some(true)).unwrap();
    let strict_fmt = OutputFormat::JsonSchema(JsonSchemaFormat {
        name: SchemaName::try_new("answer_box").unwrap(),
        description: Some("Answer object"),
        schema: &out_schema,
        strict: true,
    });
    let items = vec![
        make_user_text("Search and summarize."),
        ConversationItem::Reasoning(ReasoningItem::from_responses(ResponsesReasoningItem {
            id: "rs_no_ty".to_owned(),
            summary: vec![SummaryTextContent {
                ty: None,
                text: "Brief thought summary".to_owned(),
            }],
            content: vec![ReasoningTextContent {
                ty: None,
                text: "Raw reasoning text".to_owned(),
            }],
            encrypted_content: Some("enc_payload".to_owned()),
            status: Some(ItemStatus::Completed),
        })),
        ConversationItem::ResponsesOutput(ResponsesOutputHistory {
            output: Arc::from([OutputItem::WebSearchCall(WebSearchToolCall {
                id: "ws_call_1".to_owned(),
                status: Some(WebSearchCallStatus::Completed),
                action: Some(WebSearchAction::FindInPage {
                    pattern: "Aelita".to_owned(),
                    url: Some("https://example.com/docs".to_owned()),
                }),
                results: Some(vec![serde_json::from_value(json!({
                    "type": "text_result",
                    "title": "Aelita Docs",
                    "url": "https://example.com/docs",
                    "snippet": "Documentation"
                }))
                .unwrap()]),
            })]),
            items: Vec::new(),
        }),
        ConversationItem::Assistant(make_assistant(
            "gpt-5.4",
            vec![
                ContentBlock::Refusal(RefusalContentPart {
                    refusal: "Refusal part 1".to_owned(),
                }),
                ContentBlock::Refusal(RefusalContentPart {
                    refusal: "Refusal part 2".to_owned(),
                }),
            ],
        )),
        make_user_text("Continue with allowed detail."),
    ];

    let mut response_fields = json!({
        "access_programs": { "cyber": "standard" },
        "background": true,
        "background_options": { "completion_window": "soonest", "continuation_id": "cont_1" },
        "context_management": [{ "type": "compaction", "compact_threshold": 2000 }],
        "image": { "context_compression": "auto" },
        "include": ["reasoning.encrypted_content", "web_search_call.results"],
        "max_tool_calls": 0,
        "metadata": { "trace": "t-1" },
        "moderation": { "model": "omni-moderation-latest", "policy": { "output": { "mode": "block" } } },
        "previous_response_id": "resp_prev_1",
        "prompt": { "id": "pmpt_1", "version": "1" },
        "prompt_cache_options": { "mode": "explicit", "ttl": "30m", "prewarm": false },
        "prompt_cache_retention": "in_memory",
        "reasoning": { "context": "auto", "mode": "standard" },
        "safety_identifier": "safe-1",
        "storage_routing": { "routing_key": "shard-a" },
        "stream_options": { "include_obfuscation": false },
        "top_logprobs": 2,
        "truncation": "auto"
    });
    let full_opts_a: ResponsesRequestOptions =
        serde_json::from_value(response_fields.clone()).unwrap();
    let cfg_a = InferenceConfig::new(&model, max_tok(512))
        .with_stream(true)
        .with_system(&sys)
        .with_tools(tools_cfg)
        .with_temperature(Temperature::try_new(0.3).unwrap())
        .with_top_p(TopP::try_new(0.95).unwrap())
        .with_reasoning(ReasoningConfig::Effort(EffortReasoning {
            effort: ReasoningLevel::High,
            summary: Some(ReasoningSummary::Detailed),
        }))
        .with_output_format(&strict_fmt)
        .with_text_verbosity(TextVerbosity::Medium)
        .with_service_tier(ServiceTier::Priority)
        .with_prompt_cache_key("resp-cache-key")
        .with_store(false)
        .with_user_id("user-resp-1")
        .with_openai_responses(&full_opts_a);
    let val_a = serialize_checked(
        ApiProtocol::OpenAiResponses,
        &SerializationRequest::from_items(&items, &cfg_a),
        Some(&v_resp),
        &mut seen,
        "responses_full_http",
    );
    // 协议选项只指定了 context 和 mode，通用配置补齐另两个子字段。
    response_fields["reasoning"]["effort"] = json!("high");
    response_fields["reasoning"]["summary"] = json!("detailed");
    assert_wire_fields(&val_a, &response_fields, "responses_full_http");
    assert_wire_fields(&val_a, &json!({
        "instructions":sys.segments[0].content.as_ref(), "max_output_tokens":512,
        "model":model.as_str(), "parallel_tool_calls":true, "prompt_cache_key":"resp-cache-key",
        "service_tier":"priority", "store":false, "stream":true, "temperature":0.3,
        "text":{"verbosity":"medium","format":{
            "type":"json_schema","name":"answer_box","description":"Answer object",
            "strict":true,"schema":out_schema
        }},
        "tool_choice":"auto", "top_p":0.95, "user":"user-resp-1",
        "tools":[
            {"type":"function","name":weather_name.as_str(),"description":"Fetch weather",
            "parameters":weather_schema_strict(),"output_schema":out_schema,"strict":true,
            "defer_loading":false,"async":false,"allowed_callers":["direct"]},
            {"type":"web_search"},{"type":"code_interpreter","container":{"type":"auto"}}
        ]
    }), "Responses 共用字段");
    assert_eq!(val_a["tools"][1]["type"], "web_search");
    assert_eq!(val_a["input"][1]["summary"][0]["type"], "summary_text");
    assert_eq!(val_a["input"][1]["content"][0]["type"], "reasoning_text");
    // SDK 快照缺少这两处扩展，直接对比传入值和未裁剪的请求。
    assert_eq!(
        val_a["storage_routing"],
        serde_json::to_value(&full_opts_a.storage_routing).unwrap()
    );
    let ConversationItem::ResponsesOutput(history) = &items[2] else {
        panic!("缺少搜索历史");
    };
    let OutputItem::WebSearchCall(search) = &history.output[0] else {
        panic!("缺少搜索调用");
    };
    assert_eq!(
        val_a["input"][2]["results"],
        serde_json::to_value(&search.results).unwrap()
    );
    let refusal_parts = val_a["input"][3]["content"].as_array().unwrap();
    assert_eq!(refusal_parts.len(), 2);
    // `reasoning.encrypted_content` must not be duplicated.
    let enc_count = val_a["include"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|v| *v == "reasoning.encrypted_content")
        .count();
    assert_eq!(enc_count, 1);

    // `conversation` branch (mutually exclusive with `previous_response_id`) + non-strict string schema.
    let str_schema = json!({"type": "string"});
    let loose_str_fmt = OutputFormat::JsonSchema(JsonSchemaFormat {
        name: SchemaName::try_new("plain_string").unwrap(),
        description: None,
        schema: &str_schema,
        strict: false,
    });
    let conv_opts: ResponsesRequestOptions = serde_json::from_value(json!({
        "conversation": "conv_abc"
    }))
    .unwrap();
    let simple_items = [make_user_text("Hello.")];
    let cfg_conv = InferenceConfig::new(&model, max_tok(64))
        .with_stream(false)
        .with_output_format(&loose_str_fmt)
        .with_openai_responses(&conv_opts);
    let http_conv = serialize_checked(
        ApiProtocol::OpenAiResponses,
        &SerializationRequest::from_items(&simple_items, &cfg_conv),
        Some(&v_resp),
        &mut seen,
        "responses_conversation_and_loose_string_schema",
    );

    // `RequestMode::WebSocket`: emits `type`, `generate`, `stream_id`, omits HTTP-only `stream`, `background`, `background_options`.
    let ws_opts: ResponsesRequestOptions = serde_json::from_value(json!({
        "background": true,
        "background_options": { "completion_window": "soonest" }
    }))
    .unwrap();
    let ws_frame = WebSocketFrame {
        delta_items: &simple_items,
        previous_response_id: Some("resp_ws_prev"),
        metadata: Some(WebSocketMetadata {
            session_id: "sess_1",
            thread_id: "thr_1",
            turn_state: Some("state_tok"),
        }),
        generate: Some(true),
        stream_id: Some("stream_01"),
    };
    let cfg_ws = InferenceConfig::new(&model, max_tok(128))
        .with_stream(true)
        .with_openai_responses(&ws_opts);
    let val_ws = serialize_checked(
        ApiProtocol::OpenAiResponses,
        &SerializationRequest::from_items(&simple_items, &cfg_ws)
            .with_mode(RequestMode::WebSocket(ws_frame)),
        Some(&v_ws),
        &mut seen_ws,
        "responses_websocket_create",
    );
    assert_eq!(val_ws["type"], "response.create");
    assert_eq!(val_ws["generate"], true);
    assert_eq!(val_ws["stream_id"], "stream_01");
    assert_eq!(val_ws.get("stream"), None);
    assert_eq!(val_ws.get("background"), None);
    assert_eq!(val_ws.get("background_options"), None);

    // 同一个完整请求切换传输方式，只能移除 HTTP 专属选项并追加创建帧字段。
    let full_frame = WebSocketFrame {
        delta_items: &items,
        previous_response_id: None,
        metadata: None,
        ..ws_frame
    };
    let frame = serialize_checked(
        ApiProtocol::OpenAiResponses,
        &SerializationRequest::from_items(&items, &cfg_a).with_mode(RequestMode::WebSocket(full_frame)),
        Some(&v_ws),
        &mut seen_ws,
        "responses_full_websocket",
    );
    let mut expected_frame = val_a.clone();
    for field in ["background", "background_options", "stream", "stream_options"] {
        assert!(expected_frame.as_object_mut().unwrap().remove(field).is_some());
    }
    expected_frame["type"] = json!("response.create");
    expected_frame["generate"] = json!(true);
    expected_frame["stream_id"] = json!("stream_01");
    assert_eq!(frame, expected_frame);

    let conversation_frame = WebSocketFrame { delta_items: &simple_items, ..full_frame };
    let ws_conv = serialize_checked(
        ApiProtocol::OpenAiResponses,
        &SerializationRequest::from_items(&simple_items, &cfg_conv)
            .with_mode(RequestMode::WebSocket(conversation_frame)),
        Some(&v_ws),
        &mut seen_ws,
        "responses_websocket_conversation",
    );
    assert_eq!(http_conv["conversation"], "conv_abc");
    assert_eq!(ws_conv["conversation"], http_conv["conversation"]);
    assert_eq!(ws_conv["input"], http_conv["input"]);

    // `RequestMode::CompactTrigger`: appends trailing `compaction_trigger`.
    let val_trigger = serialize_checked(
        ApiProtocol::OpenAiResponses,
        &SerializationRequest::from_items(
            &simple_items,
            &InferenceConfig::new(&model, max_tok(64)).with_stream(false),
        )
        .with_mode(RequestMode::CompactTrigger),
        Some(&v_resp),
        &mut seen,
        "responses_compact_trigger",
    );
    assert_eq!(val_trigger["input"].as_array().unwrap().last().unwrap()["type"], "compaction_trigger");

    // `RequestMode::Compact`: verifies all 10 compact fields including `prompt_cache_key` and `service_tier`.
    let mut compact_fields = json!({
        "image": { "context_compression": "enabled" },
        "previous_response_id": "resp_prev_c",
        "prompt_cache_options": {
            "mode": "implicit",
            "ttl": "30m",
            "prewarm": true,
            "comparison_response_id": "resp_cmp"
        },
        "prompt_cache_retention": "24h",
        "safety_identifier": "safe-compact-1"
    });
    let compact_opts: ResponsesRequestOptions =
        serde_json::from_value(compact_fields.clone()).unwrap();
    let cfg_compact = InferenceConfig::new(&model, max_tok(64))
        .with_system(&sys)
        .with_prompt_cache_key("compact-cache-key")
        .with_service_tier(ServiceTier::Priority)
        .with_openai_responses(&compact_opts);
    let val_compact = serialize_checked(
        ApiProtocol::OpenAiResponses,
        &SerializationRequest::from_items(&simple_items, &cfg_compact).with_mode(RequestMode::Compact),
        Some(&v_compact),
        &mut seen_compact,
        "responses_compact_all_10_fields",
    );
    compact_fields["prompt_cache_options"] = json!({"mode": "implicit", "ttl": "30m"});
    assert_wire_fields(&val_compact, &compact_fields, "responses_compact_all_10_fields");
    assert_eq!(val_compact["model"], model.as_str());
    assert_eq!(val_compact["instructions"], sys.segments[0].content.as_ref());
    assert_eq!(val_compact["input"], val_ws["input"]);
    assert_eq!(val_compact["prompt_cache_key"], "compact-cache-key");
    assert_eq!(val_compact["service_tier"], "priority");
    assert_eq!(val_compact.as_object().unwrap().len(), compact_keys.len());

    // Standard-only `12h` TTL is omitted when projecting into `/v1/responses/compact`.
    let compact_12h_opts: ResponsesRequestOptions = serde_json::from_value(json!({
        "prompt_cache_options": { "mode": "implicit", "ttl": "12h" }
    }))
    .unwrap();
    let val_compact_12h = serialize_checked(
        ApiProtocol::OpenAiResponses,
        &SerializationRequest::from_items(
            &simple_items,
            &InferenceConfig::new(&model, max_tok(64)).with_openai_responses(&compact_12h_opts),
        )
        .with_mode(RequestMode::Compact),
        Some(&v_compact),
        &mut seen_compact,
        "responses_compact_omits_12h_ttl",
    );
    assert_eq!(
        val_compact_12h["prompt_cache_options"],
        json!({"mode": "implicit"})
    );

    // Compact 省略仅普通 Responses 支持的服务档位。
    for tier in [ServiceTier::Scale, ServiceTier::Ultrafast] {
        let cfg = InferenceConfig::new(&model, max_tok(64)).with_service_tier(tier);
        let body = serialize_checked(
            ApiProtocol::OpenAiResponses,
            &SerializationRequest::from_items(&simple_items, &cfg).with_mode(RequestMode::Compact),
            Some(&v_compact),
            &mut seen_compact,
            "compact_service_tier",
        );
        assert!(body.get("service_tier").is_none());
    }

    // Typed `CreateResponseRequest` parity.
    let typed_req: CreateResponseRequest = serde_json::from_value(json!({
        "model": "gpt-5.4",
        "input": "hello",
        "max_output_tokens": 32,
        "stream": false
    }))
    .unwrap();
    let typed_bytes = serialize_openai_responses_request(&typed_req).unwrap();
    assert_parity_and_parse(
        &typed_bytes,
        &OpenAiResponsesRequestView::new(&typed_req),
        "responses_typed_parity",
    );

    // HTTP、创建帧与独立压缩分别核对，不能由另一种传输补齐漏发字段。
    let mut http_keys = request_keys(
        SCHEMA_OPENAI_RESPONSES,
        &["ResponseCreateParamsNonStreaming", "ResponseCreateParamsStreaming"],
    );
    let mut ws_keys = request_keys(SCHEMA_OPENAI_RESPONSES_WS, &["ResponseCreate"]);
    for field in ["background", "background_options", "stream", "stream_options"] {
        ws_keys.remove(field);
    }
    // crate_responses.md 已收录 storage_routing，当前 SDK 快照尚未包含。
    http_keys.insert("storage_routing".to_owned());
    ws_keys.insert("storage_routing".to_owned());
    assert_eq!(seen, http_keys, "Responses HTTP 正文");
    assert_eq!(seen_ws, ws_keys, "Responses WebSocket 创建帧");
    assert_eq!(seen_compact, compact_keys, "Responses 独立压缩正文");
}

#[test]
fn pass2_negative_regressions_rejected() {
    let chat_model = model_id("gpt-5.4");
    let anth_model = model_id("claude-opus-5-5");
    let items = [make_user_text("check")];

    // 1. Chat file input rejects empty `file_data` or empty `file_id` even when sibling field is populated.
    for file_obj in [
        json!({"file_id": "file_1", "file_data": ""}),
        json!({"file_id": "", "file_data": "ZGF0YQ=="}),
    ] {
        let opts: ChatCompletionRequestOptions = serde_json::from_value(json!({
            "messages": [{
                "role": "user",
                "content": [{ "type": "file", "file": file_obj }]
            }]
        }))
        .unwrap();
        let cfg = InferenceConfig::new(&chat_model, max_tok(64)).with_openai_chat_completions(&opts);
        assert!(serialize_request(ApiProtocol::OpenAiChatCompletions, &SerializationRequest::from_items(&items, &cfg)).is_err());
    }

    // 2. Typed Chat request rejects simultaneous `max_completion_tokens` and `max_tokens`.
    let both_max: CreateChatCompletionRequest = serde_json::from_value(json!({
        "model": "gpt-5.4",
        "messages": [{"role": "user", "content": "hi"}],
        "max_completion_tokens": 64,
        "max_tokens": 64
    }))
    .unwrap();
    assert!(serialize_openai_chat_completions_request(&both_max).is_err());

    // 3. Chat streaming audio requires `pcm16` (rejects `wav`).
    let bad_stream_audio: ChatCompletionRequestOptions = serde_json::from_value(json!({
        "modalities": ["text", "audio"],
        "audio": { "format": "wav", "voice": "alloy" }
    }))
    .unwrap();
    let cfg_audio = InferenceConfig::new(&chat_model, max_tok(64))
        .with_stream(true)
        .with_openai_chat_completions(&bad_stream_audio);
    assert!(serialize_request(ApiProtocol::OpenAiChatCompletions, &SerializationRequest::from_items(&items, &cfg_audio)).is_err());

    // 4. Responses `Tool::Mcp` rejects empty `server_url` / `tunnel_id` even alongside another valid target.
    for mcp in [
        json!({"type": "mcp", "server_label": "srv", "server_url": "", "connector_id": "connector_dropbox"}),
        json!({"type": "mcp", "server_label": "srv", "tunnel_id": "", "server_url": "https://mcp.example"}),
    ] {
        let opts: ResponsesRequestOptions = serde_json::from_value(json!({ "tools": [mcp] })).unwrap();
        let cfg = InferenceConfig::new(&chat_model, max_tok(64)).with_openai_responses(&opts);
        assert!(serialize_request(ApiProtocol::OpenAiResponses, &SerializationRequest::from_items(&items, &cfg)).is_err());
    }

    // 5. Responses `InputItem::ConfigurationUpdate` validates strict `JsonSchema` and schema name.
    for fmt in [
        json!({
            "type": "json_schema",
            "name": "missing_ap",
            "strict": true,
            "schema": { "type": "object", "properties": { "a": { "type": "string" } }, "required": ["a"] }
        }),
        json!({
            "type": "json_schema",
            "name": "bad name with spaces",
            "strict": false,
            "schema": { "type": "object" }
        }),
    ] {
        let opts: ResponsesRequestOptions = serde_json::from_value(json!({
            "input": [{ "type": "configuration_update", "text": { "format": fmt } }]
        }))
        .unwrap();
        let cfg = InferenceConfig::new(&chat_model, max_tok(64)).with_openai_responses(&opts);
        assert!(serialize_request(ApiProtocol::OpenAiResponses, &SerializationRequest::from_items(&items, &cfg)).is_err());
    }

    // 6. Responses empty `WebSocketFrame.stream_id` rejected.
    let bad_ws = WebSocketFrame {
        delta_items: &items,
        previous_response_id: None,
        metadata: None,
        generate: None,
        stream_id: Some(""),
    };
    assert!(
        serialize_request(
            ApiProtocol::OpenAiResponses,
            &SerializationRequest::from_items(&items, &InferenceConfig::new(&chat_model, max_tok(64)))
                .with_mode(RequestMode::WebSocket(bad_ws)),
        )
        .is_err()
    );

    // 7. Responses replay rejects missing `call_id`/`name`/`arguments` on `FunctionCall` and `container_id` on `CodeInterpreterCall`.
    for bad_item in [
        OutputItem::FunctionCall(FunctionCallItem {
            id: None,
            call_id: Some(String::new()),
            caller: None,
            is_async: None,
            name: Some("f".to_owned()),
            namespace: None,
            arguments: Some("{}".to_owned()),
            status: None,
        }),
        OutputItem::FunctionCall(FunctionCallItem {
            id: None,
            call_id: Some("c1".to_owned()),
            caller: None,
            is_async: None,
            name: Some(String::new()),
            namespace: None,
            arguments: Some("{}".to_owned()),
            status: None,
        }),
        OutputItem::FunctionCall(FunctionCallItem {
            id: None,
            call_id: Some("c1".to_owned()),
            caller: None,
            is_async: None,
            name: Some("f".to_owned()),
            namespace: None,
            arguments: None,
            status: None,
        }),
        OutputItem::CodeInterpreterCall(CodeInterpreterToolCall {
            id: "ci_1".to_owned(),
            status: None,
            code: Some("1+1".to_owned()),
            container_id: None,
            outputs: None,
        }),
    ] {
        let mut ctx = Context::new();
        ctx.push(make_user_text("run"));
        ctx.push(ConversationItem::ResponsesOutput(ResponsesOutputHistory {
            output: Arc::from([bad_item]),
            items: Vec::new(),
        }));
        ctx.push(make_user_text("next"));
        assert!(
            serialize_request(
                ApiProtocol::OpenAiResponses,
                &SerializationRequest::new(&ctx, &InferenceConfig::new(&chat_model, max_tok(64))),
            )
            .is_err()
        );
    }

    // 8. Anthropic replayed native `messages_content` rejects empty IDs/names/URLs/file_ids.
    for bad_block_json in [
        json!({"type": "tool_use", "id": "", "name": "f", "input": {}}),
        json!({"type": "tool_use", "id": "tu_1", "name": "", "input": {}}),
        json!({"type": "server_tool_use", "id": "", "name": "web_search", "input": {}}),
        json!({"type": "server_tool_use", "id": "stu_1", "name": "", "input": {}}),
        json!({"type": "mcp_tool_use", "id": "", "name": "t", "server_name": "s", "input": {}}),
        json!({"type": "mcp_tool_use", "id": "m_1", "name": "", "server_name": "s", "input": {}}),
        json!({"type": "mcp_tool_use", "id": "m_1", "name": "t", "server_name": "", "input": {}}),
        json!({
            "type": "web_fetch_tool_result",
            "tool_use_id": "stu_1",
            "content": {
                "type": "web_fetch_result",
                "url": "",
                "content": {
                    "type": "document",
                    "source": { "type": "text", "media_type": "text/plain", "data": "body" }
                }
            }
        }),
        json!({"type": "container_upload", "file_id": ""}),
    ] {
        let block: MessagesContentBlock = serde_json::from_value(bad_block_json.clone()).unwrap();
        let mut assistant = make_assistant("claude-opus-5-5", vec![]);
        assistant.messages_content = Some(Arc::from([
            MessagesContentBlock::Thinking(ThinkingBlock::new("t", Some("sig".to_owned()))),
            block,
        ]));
        let conv = [
            make_user_text("hi"),
            ConversationItem::Assistant(assistant),
            make_user_text("next"),
        ];
        assert!(
            serialize_request(
                ApiProtocol::AnthropicMessages,
                &SerializationRequest::from_items(&conv, &InferenceConfig::new(&anth_model, max_tok(64))),
            )
            .is_err(),
            "expected Anthropic native replay block rejection for {bad_block_json}"
        );
    }

    // 9. Anthropic rejects simultaneous `output_config.format` and deprecated `output_format`.
    let both_fmt: AnthropicRequestOptions = serde_json::from_value(json!({
        "output_config": { "format": { "type": "json_schema", "schema": answer_schema_strict() } },
        "output_format": { "type": "json_schema", "schema": answer_schema_strict() }
    }))
    .unwrap();
    assert!(
        serialize_request(
            ApiProtocol::AnthropicMessages,
            &SerializationRequest::from_items(
                &items,
                &InferenceConfig::new(&anth_model, max_tok(64)).with_anthropic(&both_fmt),
            ),
        )
        .is_err()
    );

    // 续传使用服务端保存的系统提示，统一配置不重复下发。
    let cont: AnthropicRequestOptions = serde_json::from_value(json!({
        "thread": { "type": "continue", "previous_message_id": "msg_1" }
    }))
    .unwrap();
    let sys = make_system("Forbidden on continue", false);
    let cfg = InferenceConfig::new(&anth_model, max_tok(64))
        .with_system(&sys)
        .with_anthropic(&cont);
    let bytes = serialize_request(
        ApiProtocol::AnthropicMessages,
        &SerializationRequest::from_items(&items, &cfg),
    )
    .unwrap();
    let body: Value = serde_json::from_slice(&bytes).unwrap();
    assert!(body.get("system").is_none());
    assert!(body.get("messages").is_some());
}

#[test]
fn pass3_deep_review_regressions() {
    let v_resp = compile_schema(SCHEMA_OPENAI_RESPONSES);
    let resp_model = model_id("gpt-5.4");
    let anth_model = model_id("claude-opus-5-5");
    let items = [make_user_text("ping")];

    // 1. Replayed `OutputMessageItem` filters unknown future `Annotation::Unknown` while keeping known citations.
    let mut ctx_ann = Context::new();
    ctx_ann.push(make_user_text("cite"));
    ctx_ann.push(ConversationItem::ResponsesOutput(ResponsesOutputHistory {
        output: Arc::from([OutputItem::Message(OutputMessageItem {
            id: "msg_ann_1".to_owned(),
            role: None,
            status: Some(ItemStatus::Completed),
            phase: None,
            content: vec![OutputContent::OutputText {
                text: "Verified fact.".to_owned(),
                annotations: vec![
                    Annotation::UrlCitation {
                        url: "https://example.com".to_owned(),
                        start_index: 0,
                        end_index: 8,
                        title: Some("Example".to_owned()),
                    },
                    Annotation::Unknown,
                ],
                logprobs: Vec::new(),
            }],
        })]),
        items: Vec::new(),
    }));
    ctx_ann.push(make_user_text("continue"));
    let mut seen_ann = BTreeSet::new();
    let val_ann = serialize_checked(
        ApiProtocol::OpenAiResponses,
        &SerializationRequest::new(&ctx_ann, &InferenceConfig::new(&resp_model, max_tok(64))),
        Some(&v_resp),
        &mut seen_ann,
        "responses_replay_filters_unknown_annotation",
    );
    let anns = val_ann["input"][1]["content"][0]["annotations"].as_array().unwrap();
    assert_eq!(anns.len(), 1);
    assert_eq!(anns[0]["type"], "url_citation");

    // 回放中的未知附加信息不影响原始工具调用，核心字段仍需完整保留。
    let replay = [
        OutputItem::FunctionCall(FunctionCallItem {
            id: None,
            call_id: Some("call_1".to_owned()),
            caller: Some(ItemCaller::Unknown),
            is_async: None,
            name: Some("fn_a".to_owned()),
            namespace: None,
            arguments: Some("{}".to_owned()),
            status: None,
        }),
        OutputItem::CustomToolCall(CustomToolCall {
            id: None,
            call_id: "call_c1".to_owned(),
            caller: Some(ItemCaller::Unknown),
            input: "x".to_owned(),
            is_async: None,
            name: "cust".to_owned(),
            namespace: None,
        }),
        OutputItem::CodeInterpreterCall(CodeInterpreterToolCall {
            id: "ci_2".to_owned(),
            status: None,
            code: Some("1".to_owned()),
            container_id: Some("cntr_1".to_owned()),
            outputs: Some(vec![CodeInterpreterOutput::Unknown]),
        }),
        OutputItem::McpCall(McpToolCall {
            id: "mcp_1".to_owned(),
            arguments: "{}".to_owned(),
            name: "tool".to_owned(),
            server_label: "srv".to_owned(),
            approval_request_id: None,
            error: Some(McpCallError::Structured(McpToolCallError::Unknown)),
            output: None,
            status: None,
        }),
        OutputItem::WebSearchCall(WebSearchToolCall {
            id: "ws_2".to_owned(),
            status: Some(WebSearchCallStatus::Completed),
            action: Some(WebSearchAction::Search {
                queries: vec!["q".to_owned()],
                sources: Vec::new(),
                query: None,
            }),
            results: Some(vec![WebSearchResult::Unknown]),
        }),
    ];
    let history = [ConversationItem::ResponsesOutput(ResponsesOutputHistory {
        output: Arc::from(replay),
        items: Vec::new(),
    })];
    let config = InferenceConfig::new(&resp_model, max_tok(64));
    let req = SerializationRequest::from_items(&history, &config);
    let val = serialize_checked(
        ApiProtocol::OpenAiResponses,
        &req,
        Some(&v_resp),
        &mut BTreeSet::new(),
        "responses_replay_optional_metadata",
    );
    let input = val["input"].as_array().unwrap();
    assert_eq!(input.len(), 5);
    assert_eq!(input[0]["call_id"], "call_1");
    assert_eq!(input[0]["arguments"], "{}");
    assert!(input[0].get("caller").is_none());
    assert_eq!(input[1]["call_id"], "call_c1");
    assert_eq!(input[1]["input"], "x");
    assert!(input[1].get("caller").is_none());
    assert_eq!(input[2]["container_id"], "cntr_1");
    assert!(input[2]["outputs"].as_array().unwrap().is_empty());
    assert_eq!(input[3]["name"], "tool");
    assert!(input[3].get("error").is_none());
    assert_eq!(input[4]["action"]["queries"][0], "q");
    assert!(input[4]["results"].as_array().unwrap().is_empty());

    // 未知的操作、执行环境或退出状态会改变工具语义，必须明确失败。
    for bad_replay in [
        OutputItem::ApplyPatchCall(ApplyPatchToolCall {
            id: "ap_1".to_owned(),
            call_id: "call_ap_1".to_owned(),
            operation: ApplyPatchOperation::Unknown,
            status: None,
            caller: None,
            created_by: None,
        }),
        OutputItem::ApplyPatchCall(ApplyPatchToolCall {
            id: "ap_2".to_owned(),
            call_id: "call_ap_2".to_owned(),
            operation: ApplyPatchOperation::DeleteFile {
                path: String::new(),
            },
            status: None,
            caller: None,
            created_by: None,
        }),
        OutputItem::ShellCall(ShellToolCall {
            id: "sh_1".to_owned(),
            call_id: "call_sh_1".to_owned(),
            action: ShellAction {
                commands: vec!["ls".to_owned()],
                max_output_length: None,
                timeout_ms: None,
            },
            environment: Some(ShellEnvironment::Unknown),
            status: None,
            caller: None,
            created_by: None,
        }),
        OutputItem::ShellCall(ShellToolCall {
            id: "sh_2".to_owned(),
            call_id: "call_sh_2".to_owned(),
            action: ShellAction {
                commands: vec!["ls".to_owned()],
                max_output_length: None,
                timeout_ms: None,
            },
            environment: Some(ShellEnvironment::ContainerReference {
                container_id: String::new(),
            }),
            status: None,
            caller: None,
            created_by: None,
        }),
        OutputItem::ShellCallOutput(ShellToolCallOutput {
            id: "sho_1".to_owned(),
            call_id: "call_sh_1".to_owned(),
            output: vec![ShellOutputChunk {
                outcome: ShellOutcome::Unknown,
                stderr: String::new(),
                stdout: String::new(),
                created_by: None,
            }],
            max_output_length: None,
            status: None,
            caller: None,
            created_by: None,
        }),
    ] {
        let mut ctx = Context::new();
        ctx.push(make_user_text("go"));
        ctx.push(ConversationItem::ResponsesOutput(ResponsesOutputHistory {
            output: Arc::from([bad_replay]),
            items: Vec::new(),
        }));
        ctx.push(make_user_text("next"));
        assert!(
            serialize_request(
                ApiProtocol::OpenAiResponses,
                &SerializationRequest::new(&ctx, &InferenceConfig::new(&resp_model, max_tok(64))),
            )
            .is_err()
        );
    }

    // 3. Responses typed `InputItem` & request-level empty identifiers / unknown variants rejected.
    for bad_opts_json in [
        json!({"previous_response_id": ""}),
        json!({"conversation": ""}),
        json!({"conversation": {"id": ""}}),
        json!({"prompt": {"id": ""}}),
        json!({"prompt_cache_options": {"comparison_response_id": ""}}),
        json!({"tools": [{"type": "custom", "name": "g", "format": {"type": "grammar", "syntax": "lark", "definition": ""}}]}),
        json!({"input": [{"type": "item_reference", "id": ""}]}),
        json!({"input": [{"role": "user", "content": [{"type": "input_image"}]}]}),
        json!({"input": [{"role": "user", "content": [{"type": "input_file", "file_url": ""}]}]}),
        json!({"input": [{"role": "user", "content": [{"type": "future_part"}]}]}),
        json!({"input": [{"type": "message", "id": "m1", "role": "assistant", "status": "completed", "content": [{"type": "output_text", "text": "x", "annotations": [{"type": "future_ann"}]}]}]}),
        json!({"input": [{"type": "code_interpreter_call", "id": "ci1", "container_id": "", "status": "completed"}]}),
        json!({"input": [{"type": "shell_call", "call_id": "c1", "action": {"commands": ["ls"]}, "environment": {"type": "container_reference", "container_id": ""}}]}),
        json!({"input": [{"type": "shell_call_output", "call_id": "c1", "output": [{"outcome": {"type": "future_outcome"}, "stdout": "", "stderr": ""}]}]}),
        json!({"input": [{"type": "web_search_call", "id": "w1", "status": "completed", "action": {"type": "future_action"}}]}),
        json!({"input": [{"type": "function_call_output", "call_id": "c1", "output": [{"type": "future_out"}]}]}),
    ] {
        let opts: ResponsesRequestOptions = serde_json::from_value(bad_opts_json.clone()).unwrap();
        assert!(
            serialize_request(
                ApiProtocol::OpenAiResponses,
                &SerializationRequest::from_items(
                    &items,
                    &InferenceConfig::new(&resp_model, max_tok(64)).with_openai_responses(&opts),
                ),
            )
            .is_err(),
            "expected Responses validation failure for {bad_opts_json}"
        );
    }

    // Empty `model` on `CreateResponseRequest`, empty `previous_response_id` on WebSocket & Compact.
    let empty_model_req: CreateResponseRequest =
        serde_json::from_value(json!({"model": "", "input": "hi"})).unwrap();
    assert!(serialize_openai_responses_request(&empty_model_req).is_err());

    let empty_prev_ws = WebSocketFrame {
        delta_items: &items,
        previous_response_id: Some(""),
        metadata: None,
        generate: None,
        stream_id: None,
    };
    assert!(
        serialize_request(
            ApiProtocol::OpenAiResponses,
            &SerializationRequest::from_items(&items, &InferenceConfig::new(&resp_model, max_tok(64)))
                .with_mode(RequestMode::WebSocket(empty_prev_ws)),
        )
        .is_err()
    );
    let empty_prev_compact: ResponsesRequestOptions =
        serde_json::from_value(json!({"previous_response_id": ""})).unwrap();
    assert!(
        serialize_request(
            ApiProtocol::OpenAiResponses,
            &SerializationRequest::from_items(
                &items,
                &InferenceConfig::new(&resp_model, max_tok(64))
                    .with_openai_responses(&empty_prev_compact),
            )
            .with_mode(RequestMode::Compact),
        )
        .is_err()
    );

    // 4. 校验 Anthropic 原生回放与请求体参数。
    for bad_anth_block in [
        json!({"type": "fallback", "from": {"model": ""}, "to": {"model": "b"}, "trigger": {"type": "refusal"}}),
        json!({"type": "tool_search_tool_result", "tool_use_id": "t1", "content": {"type": "tool_search_tool_search_result", "tool_references": [{"type": "tool_reference", "tool_name": ""}]}}),
        json!({"type": "web_fetch_tool_result", "tool_use_id": "t1", "content": {"type": "web_fetch_result", "url": "https://example.com", "content": {"type": "document", "source": {"type": "text", "media_type": "text/plain", "data": ""}}}}),
        json!({"type": "mcp_tool_result", "tool_use_id": "t1", "is_error": false, "content": [{"type": "text", "text": ""}]}),
    ] {
        let block: MessagesContentBlock = serde_json::from_value(bad_anth_block.clone()).unwrap();
        let mut assistant = make_assistant("claude-opus-5-5", vec![]);
        assistant.messages_content = Some(Arc::from([block]));
        let conv = [make_user_text("hi"), ConversationItem::Assistant(assistant), make_user_text("ok")];
        assert!(
            serialize_request(
                ApiProtocol::AnthropicMessages,
                &SerializationRequest::from_items(&conv, &InferenceConfig::new(&anth_model, max_tok(64))),
            )
            .is_err(),
            "expected Anthropic native replay rejection for {bad_anth_block}"
        );
    }
    for bad_anth_opts in [
        json!({"diagnostics": {"previous_message_id": ""}}),
        json!({"fallback_credit_token": ""}),
        json!({"fallback_credit_token": {"token": ""}}),
        json!({"container": {"id": ""}}),
        json!({"container": {"skills": [{"skill_id": "", "type": "anthropic"}]}}),
    ] {
        let opts: AnthropicRequestOptions = serde_json::from_value(bad_anth_opts.clone()).unwrap();
        assert!(
            serialize_request(
                ApiProtocol::AnthropicMessages,
                &SerializationRequest::from_items(
                    &items,
                    &InferenceConfig::new(&anth_model, max_tok(64)).with_anthropic(&opts),
                ),
            )
            .is_err(),
            "expected Anthropic options rejection for {bad_anth_opts}"
        );
    }

    // 5. Projected `File` with empty `filename: Some("")` omits `"filename"` on both Chat and Responses.
    let mut empty_name_file = File::new().with_file_id(FileId::try_new(Arc::<str>::from("file_abc")).unwrap());
    empty_name_file.filename = Some(Arc::from(""));
    let file_items = [make_user(vec![PromptContent::File(empty_name_file)])];
    let chat_bytes = serialize_request(
        ApiProtocol::OpenAiChatCompletions,
        &SerializationRequest::from_items(&file_items, &InferenceConfig::new(&resp_model, max_tok(64))),
    )
    .unwrap();
    let chat_val: Value = serde_json::from_slice(&chat_bytes).unwrap();
    assert_eq!(chat_val["messages"][0]["content"][0]["file"].get("filename"), None);

    let resp_bytes = serialize_request(
        ApiProtocol::OpenAiResponses,
        &SerializationRequest::from_items(&file_items, &InferenceConfig::new(&resp_model, max_tok(64))),
    )
    .unwrap();
    let resp_val: Value = serde_json::from_slice(&resp_bytes).unwrap();
    assert_eq!(resp_val["input"][0]["content"][0].get("filename"), None);

    // 6. Anthropic effort-only mid-conversation system message still enforces placement & non-empty string rules.
    let v_anth_beta = compile_schema(SCHEMA_ANTHROPIC_BETA);
    for bad_effort_sys in [
        // Leading role: "system" forbidden even when effort-only.
        json!({
            "model": "claude-opus-5-5",
            "max_tokens": 64,
            "messages": [{ "role": "system", "content": [], "output_config": { "effort": "high" } }]
        }),
        // Following plain assistant text forbidden even when effort-only.
        json!({
            "model": "claude-opus-5-5",
            "max_tokens": 64,
            "messages": [
                { "role": "user", "content": "hi" },
                { "role": "assistant", "content": "hello" },
                { "role": "system", "content": [], "output_config": { "effort": "high" } }
            ]
        }),
        // Empty string content forbidden on effort-only system message.
        json!({
            "model": "claude-opus-5-5",
            "max_tokens": 64,
            "messages": [
                { "role": "user", "content": "hi" },
                { "role": "system", "content": "", "output_config": { "effort": "high" } }
            ]
        }),
    ] {
        let req: CreateMessageRequest = serde_json::from_value(bad_effort_sys.clone()).unwrap();
        assert!(
            serialize_anthropic_messages_request(&req).is_err(),
            "expected invalid effort-only system message rejection for {bad_effort_sys}"
        );
    }
    let ok_effort_sys: CreateMessageRequest = serde_json::from_value(json!({
        "model": "claude-opus-5-5",
        "max_tokens": 64,
        "messages": [
            { "role": "user", "content": "hi" },
            { "role": "system", "content": [], "output_config": { "effort": "high" } }
        ]
    }))
    .unwrap();
    let ok_effort_val = assert_parity_and_parse(
        &serialize_anthropic_messages_request(&ok_effort_sys).unwrap(),
        &AnthropicMessageRequestView::new(&ok_effort_sys),
        "anthropic_valid_effort_only_mid_system",
    );
    assert_schema(&v_anth_beta, &ok_effort_val, "anthropic_valid_effort_only_mid_system");

    // 7. Anthropic empty `OutputConfig::default()` omits `output_config`, empty `allowed_callers` rejected, and all-unknown replay citations omitted.
    let empty_oc_opts: AnthropicRequestOptions =
        serde_json::from_value(json!({ "output_config": {} })).unwrap();
    let empty_oc_val = assert_parity_and_parse(
        &serialize_request(
            ApiProtocol::AnthropicMessages,
            &SerializationRequest::from_items(
                &items,
                &InferenceConfig::new(&anth_model, max_tok(64)).with_anthropic(&empty_oc_opts),
            ),
        )
        .unwrap(),
        &SerializationRequest::from_items(
            &items,
            &InferenceConfig::new(&anth_model, max_tok(64)).with_anthropic(&empty_oc_opts),
        )
        .view(ApiProtocol::AnthropicMessages),
        "anthropic_omit_empty_output_config",
    );
    assert!(empty_oc_val.get("output_config").is_none());

    let empty_caller_name = tool_name("bad_callers");
    let empty_caller_schema = calc_schema_loose();
    let empty_caller_defs = [
        ToolDefinition::new(&empty_caller_name, None, &empty_caller_schema).with_allowed_callers(&[]),
    ];
    let empty_caller_cfg = InferenceConfig::new(&anth_model, max_tok(64))
        .with_tools(ToolsConfig::from_custom(&empty_caller_defs));
    assert!(
        serialize_request(
            ApiProtocol::AnthropicMessages,
            &SerializationRequest::from_items(&items, &empty_caller_cfg),
        )
        .is_err()
    );

    let mut only_unknown_cite_assistant = make_assistant("claude-opus-5-5", Vec::new());
    only_unknown_cite_assistant.messages_content = Some(Arc::from([MessagesContentBlock::Text(
        TextBlock {
            text: "cited answer".to_owned(),
            citations: Some(vec![Citation::Unknown]),
            cache_control: None,
        },
    )]));
    let cite_conv = [
        make_user_text("ask"),
        ConversationItem::Assistant(only_unknown_cite_assistant),
        make_user_text("next"),
    ];
    let cite_val: Value = serde_json::from_slice(
        &serialize_request(
            ApiProtocol::AnthropicMessages,
            &SerializationRequest::from_items(
                &cite_conv,
                &InferenceConfig::new(&anth_model, max_tok(64)),
            ),
        )
        .unwrap(),
    )
    .unwrap();
    assert!(cite_val["messages"][1]["content"][0].get("citations").is_none());

    // 8. Responses merged WebSocket metadata validates conflict, >16 entry limit, and value length upfront (0 bytes written).
    let ws_conflict_opts = ResponsesRequestOptions {
        metadata: Some(BTreeMap::from([("session_id".to_owned(), "other".to_owned())])),
        ..ResponsesRequestOptions::default()
    };
    let ws_frame = WebSocketFrame {
        delta_items: &items,
        previous_response_id: None,
        metadata: Some(WebSocketMetadata {
            session_id: "sess_1",
            thread_id: "thread_1",
            turn_state: None,
        }),
        generate: None,
        stream_id: None,
    };
    let mut sink = Vec::new();
    let ws_conflict_cfg =
        InferenceConfig::new(&resp_model, max_tok(64)).with_openai_responses(&ws_conflict_opts);
    assert!(
        serialize_request_to_writer(
            ApiProtocol::OpenAiResponses,
            &SerializationRequest::from_items(&items, &ws_conflict_cfg)
                .with_mode(RequestMode::WebSocket(ws_frame)),
            &mut sink,
        )
        .is_err()
    );
    assert!(sink.is_empty(), "WebSocket metadata conflict must fail before writing any bytes");

    let mut fifteen_meta = BTreeMap::new();
    for i in 0..15 {
        fifteen_meta.insert(format!("k{i}"), "v".to_owned());
    }
    let ws_overflow_opts = ResponsesRequestOptions {
        metadata: Some(fifteen_meta),
        ..ResponsesRequestOptions::default()
    };
    let ws_overflow_cfg =
        InferenceConfig::new(&resp_model, max_tok(64)).with_openai_responses(&ws_overflow_opts);
    assert!(
        serialize_request(
            ApiProtocol::OpenAiResponses,
            &SerializationRequest::from_items(&items, &ws_overflow_cfg)
                .with_mode(RequestMode::WebSocket(ws_frame)),
        )
        .is_err()
    );

    let too_long_val = "x".repeat(513);
    let ws_long_frame = WebSocketFrame {
        delta_items: &items,
        previous_response_id: None,
        metadata: Some(WebSocketMetadata {
            session_id: &too_long_val,
            thread_id: "thread_1",
            turn_state: None,
        }),
        generate: None,
        stream_id: None,
    };
    assert!(
        serialize_request(
            ApiProtocol::OpenAiResponses,
            &SerializationRequest::from_items(&items, &InferenceConfig::new(&resp_model, max_tok(64)))
                .with_mode(RequestMode::WebSocket(ws_long_frame)),
        )
        .is_err()
    );

    // 9. Chat Completions `ReasoningConfig::Budget` without `opts.reasoning_effort` omits `reasoning_effort` and stays `"system"`.
    let sys_chat = make_system("Stay concise.", false);
    let budget_chat_cfg = InferenceConfig::new(&resp_model, max_tok(64))
        .with_system(&sys_chat)
        .with_reasoning(ReasoningConfig::Budget(BudgetReasoning {
            budget_tokens: ThinkingBudget::try_new(1024).unwrap(),
            summary: None,
        }));
    let budget_chat_val: Value = serde_json::from_slice(
        &serialize_request(
            ApiProtocol::OpenAiChatCompletions,
            &SerializationRequest::from_items(&items, &budget_chat_cfg),
        )
        .unwrap(),
    )
    .unwrap();
    assert!(budget_chat_val.get("reasoning_effort").is_none());
    assert_eq!(budget_chat_val["messages"][0]["role"], "system");
}

fn write_payload(dir: &Path, name: &str, protocol: ApiProtocol, req: &SerializationRequest<'_>) {
    let bytes = serialize_request(protocol, req)
        .unwrap_or_else(|err| panic!("failed to serialize live payload {name}: {err}"));
    let _ = assert_parity_and_parse(&bytes, &req.view(protocol), name);
    fs::write(dir.join(format!("{name}.json")), &bytes).unwrap();
}

#[test]
fn dump_real_live_payloads_when_env_set() {
    let Ok(out_dir) = env::var("AELITA_DUMP_REAL_PAYLOADS_DIR") else {
        return;
    };
    let model_str = env::var("AELITA_DUMP_MODEL").unwrap_or_else(|_| "local/qwen".to_owned());
    let dir = Path::new(&out_dir);
    fs::create_dir_all(dir).unwrap();

    let model = model_id(&model_str);
    let sys_plain = make_system("You are concise. Follow instructions strictly.", false);
    let sys_cached = make_system("You are concise. Follow instructions strictly.", true);
    let basic_items = [make_user_text("Reply with the single word: PONG")];
    let json_items = [make_user_text(
        "Return a JSON object with answer set to \"ok\" and ok set to true.",
    )];
    let tool_prompt_items = [make_user_text("Check the current weather in Tokyo in celsius.")];
    let image_items = [make_user(vec![
        PromptContent::Text(Text::new("What is the color of this 1x1 image? One word.", None)),
        PromptContent::Image(
            Image::base64_png(REAL_PNG_1X1_BASE64, None).with_detail(ImageDetail::Low),
        ),
    ])];
    let pdf_items = [make_user(vec![
        PromptContent::Text(Text::new("What two words appear in this PDF document?", None)),
        PromptContent::File(File::new().with_file_data(REAL_PDF_HELLO_DATA_URL, "hello.pdf")),
    ])];
    let roundtrip_items = make_roundtrip_items(&model_str, false);
    let roundtrip_err_media = make_roundtrip_items(&model_str, true);

    let weather_name = tool_name("get_weather");
    let calc_name = tool_name("calculate");
    let weather_schema = weather_schema_strict();
    let calc_schema = calc_schema_loose();
    let cc = CacheControlEphemeral::ephemeral();
    let tools_two = [
        ToolDefinition::new(&weather_name, Some("Get current weather for a city"), &weather_schema)
            .with_strict(true)
            .with_cache_control(&cc),
        ToolDefinition::new(&calc_name, Some("Evaluate a math expression"), &calc_schema),
    ];
    let choice_auto = ToolChoice::Auto;
    let choice_req = ToolChoice::Required;
    let choice_fn = ToolChoice::Function { name: weather_name.clone() };
    let choice_none = ToolChoice::None;
    let tc_auto_par = ToolsConfig::try_new(Some(&tools_two), &[], Some(&choice_auto), Some(true)).unwrap();
    let tc_req_seq = ToolsConfig::try_new(Some(&tools_two), &[], Some(&choice_req), Some(false)).unwrap();
    let tc_fn_seq = ToolsConfig::try_new(Some(&tools_two), &[], Some(&choice_fn), Some(false)).unwrap();
    let tc_none = ToolsConfig::try_new(Some(&tools_two), &[], Some(&choice_none), None).unwrap();

    let answer_schema = answer_schema_strict();
    let fmt_strict = OutputFormat::JsonSchema(JsonSchemaFormat {
        name: SchemaName::try_new("simple_answer").unwrap(),
        description: Some("Simple answer object"),
        schema: &answer_schema,
        strict: true,
    });
    let fmt_loose = OutputFormat::JsonSchema(JsonSchemaFormat {
        name: SchemaName::try_new("simple_answer_loose").unwrap(),
        description: Some("Non-strict answer object"),
        schema: &answer_schema,
        strict: false,
    });
    let fmt_json_obj = OutputFormat::JsonObject;
    let stops = StopSequences::try_from_strs(&["END_STOP"]).unwrap();

    // --- OpenAI Chat Completions ---
    let chat = ApiProtocol::OpenAiChatCompletions;
    write_payload(dir, "chat_01_basic", chat, &SerializationRequest::from_items(
        &basic_items,
        &InferenceConfig::new(&model, max_tok(48)).with_stream(false).with_system(&sys_plain),
    ));
    write_payload(dir, "chat_02_stream", chat, &SerializationRequest::from_items(
        &basic_items,
        &InferenceConfig::new(&model, max_tok(48)).with_stream(true).with_system(&sys_plain),
    ));
    let chat_sampling: ChatCompletionRequestOptions = serde_json::from_value(json!({
        "frequency_penalty": 0.1,
        "presence_penalty": 0.1,
        "seed": 42,
        "n": 1
    }))
    .unwrap();
    write_payload(dir, "chat_03_sampling_stop", chat, &SerializationRequest::from_items(
        &basic_items,
        &InferenceConfig::new(&model, max_tok(48))
            .with_stream(false)
            .with_temperature(Temperature::try_new(0.2).unwrap())
            .with_top_p(TopP::try_new(0.9).unwrap())
            .with_stop_sequences(stops)
            .with_user_id("aelita-probe")
            .with_store(false)
            .with_openai_chat_completions(&chat_sampling),
    ));
    write_payload(dir, "chat_04_reasoning_low", chat, &SerializationRequest::from_items(
        &basic_items,
        &InferenceConfig::new(&model, max_tok(128))
            .with_stream(false)
            .with_system(&sys_plain)
            .with_reasoning(ReasoningConfig::Effort(EffortReasoning {
                effort: ReasoningLevel::Low,
                summary: None,
            })),
    ));
    write_payload(dir, "chat_05_reasoning_high", chat, &SerializationRequest::from_items(
        &basic_items,
        &InferenceConfig::new(&model, max_tok(192))
            .with_stream(false)
            .with_system(&sys_plain)
            .with_reasoning(ReasoningConfig::Effort(EffortReasoning {
                effort: ReasoningLevel::High,
                summary: None,
            })),
    ));
    write_payload(dir, "chat_06_reasoning_disabled", chat, &SerializationRequest::from_items(
        &basic_items,
        &InferenceConfig::new(&model, max_tok(48))
            .with_stream(false)
            .with_system(&sys_plain)
            .with_reasoning(ReasoningConfig::Disabled),
    ));
    let chat_effort_none: ChatCompletionRequestOptions =
        serde_json::from_value(json!({"reasoning_effort": "none"})).unwrap();
    write_payload(dir, "chat_07_reasoning_budget_override_none", chat, &SerializationRequest::from_items(
        &basic_items,
        &InferenceConfig::new(&model, max_tok(64))
            .with_stream(false)
            .with_system(&sys_plain)
            .with_reasoning(ReasoningConfig::Budget(BudgetReasoning {
                budget_tokens: ThinkingBudget::try_new(1024).unwrap(),
                summary: None,
            }))
            .with_openai_chat_completions(&chat_effort_none),
    ));
    write_payload(dir, "chat_08_tools_auto_parallel", chat, &SerializationRequest::from_items(
        &tool_prompt_items,
        &InferenceConfig::new(&model, max_tok(128)).with_stream(false).with_tools(tc_auto_par),
    ));
    write_payload(dir, "chat_09_tools_required_seq", chat, &SerializationRequest::from_items(
        &tool_prompt_items,
        &InferenceConfig::new(&model, max_tok(128)).with_stream(false).with_tools(tc_req_seq),
    ));
    write_payload(dir, "chat_10_tools_forced_fn", chat, &SerializationRequest::from_items(
        &tool_prompt_items,
        &InferenceConfig::new(&model, max_tok(128)).with_stream(false).with_tools(tc_fn_seq),
    ));
    write_payload(dir, "chat_11_tools_none", chat, &SerializationRequest::from_items(
        &basic_items,
        &InferenceConfig::new(&model, max_tok(48)).with_stream(false).with_tools(tc_none),
    ));
    write_payload(dir, "chat_12_tools_roundtrip", chat, &SerializationRequest::from_items(
        &roundtrip_items,
        &InferenceConfig::new(&model, max_tok(128)).with_stream(false).with_tools(tc_auto_par),
    ));
    let chat_typed_tools: ChatCompletionRequestOptions = serde_json::from_value(json!({
        "tools": [{
            "type": "function",
            "function": { "name": "get_weather", "description": "Get weather", "parameters": weather_schema, "strict": true }
        }],
        "tool_choice": "required",
        "parallel_tool_calls": false
    }))
    .unwrap();
    write_payload(dir, "chat_13_typed_tools_override", chat, &SerializationRequest::from_items(
        &tool_prompt_items,
        &InferenceConfig::new(&model, max_tok(128))
            .with_stream(false)
            .with_openai_chat_completions(&chat_typed_tools),
    ));
    write_payload(dir, "chat_14_json_schema_strict", chat, &SerializationRequest::from_items(
        &json_items,
        &InferenceConfig::new(&model, max_tok(96)).with_stream(false).with_output_format(&fmt_strict),
    ));
    write_payload(dir, "chat_15_json_schema_nonstrict", chat, &SerializationRequest::from_items(
        &json_items,
        &InferenceConfig::new(&model, max_tok(96)).with_stream(false).with_output_format(&fmt_loose),
    ));
    write_payload(dir, "chat_16_json_object", chat, &SerializationRequest::from_items(
        &json_items,
        &InferenceConfig::new(&model, max_tok(96)).with_stream(false).with_output_format(&fmt_json_obj),
    ));
    write_payload(dir, "chat_17_vision_png", chat, &SerializationRequest::from_items(
        &image_items,
        &InferenceConfig::new(&model, max_tok(64)).with_stream(false),
    ));
    write_payload(dir, "chat_17b_vision_png_nothink", chat, &SerializationRequest::from_items(
        &image_items,
        &InferenceConfig::new(&model, max_tok(64))
            .with_stream(false)
            .with_reasoning(ReasoningConfig::Disabled),
    ));
    write_payload(dir, "chat_18_pdf_file", chat, &SerializationRequest::from_items(
        &pdf_items,
        &InferenceConfig::new(&model, max_tok(64)).with_stream(false),
    ));
    write_payload(dir, "chat_18b_pdf_file_nothink", chat, &SerializationRequest::from_items(
        &pdf_items,
        &InferenceConfig::new(&model, max_tok(64))
            .with_stream(false)
            .with_reasoning(ReasoningConfig::Disabled),
    ));
    let chat_meta: ChatCompletionRequestOptions = serde_json::from_value(json!({
        "metadata": { "probe": "aelita" },
        "safety_identifier": "aelita-safe-1",
        "logprobs": true,
        "top_logprobs": 2
    }))
    .unwrap();
    write_payload(dir, "chat_19_cache_meta_tier_logprobs", chat, &SerializationRequest::from_items(
        &basic_items,
        &InferenceConfig::new(&model, max_tok(48))
            .with_stream(false)
            .with_prompt_cache_key("aelita-probe-key")
            .with_service_tier(ServiceTier::Auto)
            .with_text_verbosity(TextVerbosity::Low)
            .with_openai_chat_completions(&chat_meta),
    ));
    let chat_meta_nologprobs: ChatCompletionRequestOptions = serde_json::from_value(json!({
        "metadata": { "probe": "aelita" },
        "safety_identifier": "aelita-safe-1"
    }))
    .unwrap();
    write_payload(dir, "chat_19b_cache_meta_tier", chat, &SerializationRequest::from_items(
        &basic_items,
        &InferenceConfig::new(&model, max_tok(48))
            .with_stream(false)
            .with_prompt_cache_key("aelita-probe-key")
            .with_service_tier(ServiceTier::Auto)
            .with_text_verbosity(TextVerbosity::Low)
            .with_openai_chat_completions(&chat_meta_nologprobs),
    ));
    let chat_legacy_max: ChatCompletionRequestOptions =
        serde_json::from_value(json!({"max_tokens": 48})).unwrap();
    write_payload(dir, "chat_20_legacy_max_tokens", chat, &SerializationRequest::from_items(
        &basic_items,
        &InferenceConfig::new(&model, max_tok(256))
            .with_stream(false)
            .with_openai_chat_completions(&chat_legacy_max),
    ));
    let mut kitchen_items = make_roundtrip_items(&model_str, false);
    kitchen_items.push(make_user(vec![
        PromptContent::Text(Text::new(
            "Also glance at this 1x1 pixel and return JSON with answer and ok=true.",
            None,
        )),
        PromptContent::Image(
            Image::base64_png(REAL_PNG_1X1_BASE64, None).with_detail(ImageDetail::Low),
        ),
    ]));
    let chat_kitchen_opts: ChatCompletionRequestOptions = serde_json::from_value(json!({
        "metadata": { "case": "kitchen_sink" },
        "seed": 99
    }))
    .unwrap();
    write_payload(dir, "chat_21_kitchen_sink", chat, &SerializationRequest::from_items(
        &kitchen_items,
        &InferenceConfig::new(&model, max_tok(160))
            .with_stream(false)
            .with_system(&sys_plain)
            .with_tools(tc_auto_par)
            .with_temperature(Temperature::try_new(0.1).unwrap())
            .with_top_p(TopP::try_new(0.95).unwrap())
            .with_stop_sequences(stops)
            .with_reasoning(ReasoningConfig::Effort(EffortReasoning {
                effort: ReasoningLevel::Low,
                summary: None,
            }))
            .with_output_format(&fmt_strict)
            .with_prompt_cache_key("aelita-kitchen")
            .with_user_id("aelita-probe")
            .with_store(false)
            .with_openai_chat_completions(&chat_kitchen_opts),
    ));
    write_payload(dir, "chat_22_stream_tools", chat, &SerializationRequest::from_items(
        &tool_prompt_items,
        &InferenceConfig::new(&model, max_tok(128)).with_stream(true).with_tools(tc_req_seq),
    ));

    // --- OpenAI Responses ---
    let resp = ApiProtocol::OpenAiResponses;
    write_payload(dir, "resp_01_basic", resp, &SerializationRequest::from_items(
        &basic_items,
        &InferenceConfig::new(&model, max_tok(48)).with_stream(false).with_system(&sys_plain),
    ));
    write_payload(dir, "resp_02_stream", resp, &SerializationRequest::from_items(
        &basic_items,
        &InferenceConfig::new(&model, max_tok(48)).with_stream(true).with_system(&sys_plain),
    ));
    let resp_meta: ResponsesRequestOptions = serde_json::from_value(json!({
        "metadata": { "probe": "aelita" },
        "truncation": "auto"
    }))
    .unwrap();
    write_payload(dir, "resp_03_sampling_meta", resp, &SerializationRequest::from_items(
        &basic_items,
        &InferenceConfig::new(&model, max_tok(48))
            .with_stream(false)
            .with_temperature(Temperature::try_new(0.2).unwrap())
            .with_top_p(TopP::try_new(0.9).unwrap())
            .with_prompt_cache_key("aelita-resp-key")
            .with_user_id("aelita-probe")
            .with_store(false)
            .with_text_verbosity(TextVerbosity::Low)
            .with_openai_responses(&resp_meta),
    ));
    let resp_meta_disabled: ResponsesRequestOptions = serde_json::from_value(json!({
        "metadata": { "probe": "aelita" },
        "truncation": "disabled"
    }))
    .unwrap();
    write_payload(dir, "resp_03b_sampling_meta_trunc_disabled", resp, &SerializationRequest::from_items(
        &basic_items,
        &InferenceConfig::new(&model, max_tok(48))
            .with_stream(false)
            .with_temperature(Temperature::try_new(0.2).unwrap())
            .with_top_p(TopP::try_new(0.9).unwrap())
            .with_prompt_cache_key("aelita-resp-key")
            .with_user_id("aelita-probe")
            .with_store(false)
            .with_text_verbosity(TextVerbosity::Low)
            .with_openai_responses(&resp_meta_disabled),
    ));
    let resp_inc: ResponsesRequestOptions =
        serde_json::from_value(json!({"include": ["reasoning.encrypted_content"]})).unwrap();
    write_payload(dir, "resp_04_reasoning_low", resp, &SerializationRequest::from_items(
        &basic_items,
        &InferenceConfig::new(&model, max_tok(128))
            .with_stream(false)
            .with_system(&sys_plain)
            .with_reasoning(ReasoningConfig::Effort(EffortReasoning {
                effort: ReasoningLevel::Low,
                summary: Some(ReasoningSummary::Auto),
            }))
            .with_openai_responses(&resp_inc),
    ));
    write_payload(dir, "resp_05_tools_auto", resp, &SerializationRequest::from_items(
        &tool_prompt_items,
        &InferenceConfig::new(&model, max_tok(128)).with_stream(false).with_tools(tc_auto_par),
    ));
    write_payload(dir, "resp_06_tools_forced_fn", resp, &SerializationRequest::from_items(
        &tool_prompt_items,
        &InferenceConfig::new(&model, max_tok(128)).with_stream(false).with_tools(tc_fn_seq),
    ));
    write_payload(dir, "resp_07_tools_roundtrip", resp, &SerializationRequest::from_items(
        &roundtrip_items,
        &InferenceConfig::new(&model, max_tok(128)).with_stream(false).with_tools(tc_auto_par),
    ));
    write_payload(dir, "resp_08_json_schema_strict", resp, &SerializationRequest::from_items(
        &json_items,
        &InferenceConfig::new(&model, max_tok(96)).with_stream(false).with_output_format(&fmt_strict),
    ));
    write_payload(dir, "resp_09_json_object", resp, &SerializationRequest::from_items(
        &json_items,
        &InferenceConfig::new(&model, max_tok(96)).with_stream(false).with_output_format(&fmt_json_obj),
    ));
    write_payload(dir, "resp_10_vision_png", resp, &SerializationRequest::from_items(
        &image_items,
        &InferenceConfig::new(&model, max_tok(64)).with_stream(false),
    ));
    write_payload(dir, "resp_10b_vision_png_nothink", resp, &SerializationRequest::from_items(
        &image_items,
        &InferenceConfig::new(&model, max_tok(64))
            .with_stream(false)
            .with_reasoning(ReasoningConfig::Disabled),
    ));
    write_payload(dir, "resp_11_pdf_file", resp, &SerializationRequest::from_items(
        &pdf_items,
        &InferenceConfig::new(&model, max_tok(64)).with_stream(false),
    ));
    write_payload(dir, "resp_11b_pdf_file_nothink", resp, &SerializationRequest::from_items(
        &pdf_items,
        &InferenceConfig::new(&model, max_tok(64))
            .with_stream(false)
            .with_reasoning(ReasoningConfig::Disabled),
    ));
    write_payload(dir, "resp_12_kitchen_sink", resp, &SerializationRequest::from_items(
        &kitchen_items,
        &InferenceConfig::new(&model, max_tok(160))
            .with_stream(false)
            .with_system(&sys_plain)
            .with_tools(tc_auto_par)
            .with_reasoning(ReasoningConfig::Effort(EffortReasoning {
                effort: ReasoningLevel::Low,
                summary: Some(ReasoningSummary::Auto),
            }))
            .with_output_format(&fmt_strict)
            .with_prompt_cache_key("aelita-resp-kitchen")
            .with_user_id("aelita-probe")
            .with_store(false)
            .with_openai_responses(&resp_meta),
    ));
    write_payload(dir, "resp_12b_kitchen_sink_trunc_disabled", resp, &SerializationRequest::from_items(
        &kitchen_items,
        &InferenceConfig::new(&model, max_tok(160))
            .with_stream(false)
            .with_system(&sys_plain)
            .with_tools(tc_auto_par)
            .with_reasoning(ReasoningConfig::Effort(EffortReasoning {
                effort: ReasoningLevel::Low,
                summary: Some(ReasoningSummary::Auto),
            }))
            .with_output_format(&fmt_strict)
            .with_prompt_cache_key("aelita-resp-kitchen")
            .with_user_id("aelita-probe")
            .with_store(false)
            .with_openai_responses(&resp_meta_disabled),
    ));
    write_payload(dir, "resp_13_stream_tools", resp, &SerializationRequest::from_items(
        &tool_prompt_items,
        &InferenceConfig::new(&model, max_tok(128)).with_stream(true).with_tools(tc_req_seq),
    ));
    write_payload(dir, "resp_compact_01", resp, &SerializationRequest::from_items(
        &roundtrip_items,
        &InferenceConfig::new(&model, max_tok(64))
            .with_system(&sys_plain)
            .with_prompt_cache_key("aelita-compact-key")
            .with_service_tier(ServiceTier::Auto),
    )
    .with_mode(RequestMode::Compact));

    // --- Anthropic Messages ---
    let anth = ApiProtocol::AnthropicMessages;
    write_payload(dir, "anth_01_basic", anth, &SerializationRequest::from_items(
        &basic_items,
        &InferenceConfig::new(&model, max_tok(48)).with_stream(false).with_system(&sys_plain),
    ));
    write_payload(dir, "anth_02_stream", anth, &SerializationRequest::from_items(
        &basic_items,
        &InferenceConfig::new(&model, max_tok(48)).with_stream(true).with_system(&sys_plain),
    ));
    let anth_cache_opts: AnthropicRequestOptions =
        serde_json::from_value(json!({"cache_control": {"type": "ephemeral", "ttl": "5m"}}))
            .unwrap();
    write_payload(dir, "anth_03_stop_meta_tier_cache", anth, &SerializationRequest::from_items(
        &basic_items,
        &InferenceConfig::new(&model, max_tok(48))
            .with_stream(false)
            .with_system(&sys_cached)
            .with_stop_sequences(stops)
            .with_user_id("aelita-probe")
            .with_service_tier(ServiceTier::Auto)
            .with_anthropic(&anth_cache_opts),
    ));
    write_payload(dir, "anth_04_reasoning_adaptive_low", anth, &SerializationRequest::from_items(
        &basic_items,
        &InferenceConfig::new(&model, max_tok(128))
            .with_stream(false)
            .with_reasoning(ReasoningConfig::Effort(EffortReasoning {
                effort: ReasoningLevel::Low,
                summary: Some(ReasoningSummary::Auto),
            })),
    ));
    write_payload(dir, "anth_05_reasoning_budget", anth, &SerializationRequest::from_items(
        &basic_items,
        &InferenceConfig::new(&model, max_tok(1200))
            .with_stream(false)
            .with_reasoning(ReasoningConfig::Budget(BudgetReasoning {
                budget_tokens: ThinkingBudget::try_new(1024).unwrap(),
                summary: Some(ReasoningSummary::Auto),
            })),
    ));
    write_payload(dir, "anth_06_reasoning_disabled", anth, &SerializationRequest::from_items(
        &basic_items,
        &InferenceConfig::new(&model, max_tok(48))
            .with_stream(false)
            .with_reasoning(ReasoningConfig::Disabled),
    ));
    write_payload(dir, "anth_07_tools_auto_parallel", anth, &SerializationRequest::from_items(
        &tool_prompt_items,
        &InferenceConfig::new(&model, max_tok(128)).with_stream(false).with_tools(tc_auto_par),
    ));
    write_payload(dir, "anth_08_tools_forced_fn_seq", anth, &SerializationRequest::from_items(
        &tool_prompt_items,
        &InferenceConfig::new(&model, max_tok(128)).with_stream(false).with_tools(tc_fn_seq),
    ));
    write_payload(dir, "anth_09_tools_none", anth, &SerializationRequest::from_items(
        &basic_items,
        &InferenceConfig::new(&model, max_tok(48)).with_stream(false).with_tools(tc_none),
    ));
    write_payload(dir, "anth_10_tools_roundtrip_error_media", anth, &SerializationRequest::from_items(
        &roundtrip_err_media,
        &InferenceConfig::new(&model, max_tok(128)).with_stream(false).with_tools(tc_auto_par),
    ));
    write_payload(dir, "anth_11_json_schema", anth, &SerializationRequest::from_items(
        &json_items,
        &InferenceConfig::new(&model, max_tok(96)).with_stream(false).with_output_format(&fmt_strict),
    ));
    write_payload(dir, "anth_12_vision_png", anth, &SerializationRequest::from_items(
        &image_items,
        &InferenceConfig::new(&model, max_tok(64)).with_stream(false),
    ));
    write_payload(dir, "anth_13_pdf_document", anth, &SerializationRequest::from_items(
        &pdf_items,
        &InferenceConfig::new(&model, max_tok(64)).with_stream(false),
    ));
    let prewarm_anth: CreateMessageRequest = serde_json::from_value(json!({
        "model": model_str,
        "max_tokens": 0,
        "stream": false,
        "messages": [{ "role": "user", "content": "Reply with the single word: PONG" }]
    }))
    .unwrap();
    let prewarm_bytes = serialize_anthropic_messages_request(&prewarm_anth).unwrap();
    let _ = assert_parity_and_parse(
        &prewarm_bytes,
        &AnthropicMessageRequestView::new(&prewarm_anth),
        "anth_14_max_tokens_zero",
    );
    fs::write(dir.join("anth_14_max_tokens_zero.json"), &prewarm_bytes).unwrap();
    write_payload(dir, "anth_15_kitchen_sink", anth, &SerializationRequest::from_items(
        &kitchen_items,
        &InferenceConfig::new(&model, max_tok(160))
            .with_stream(false)
            .with_system(&sys_cached)
            .with_tools(tc_auto_par)
            .with_stop_sequences(stops)
            .with_user_id("aelita-probe")
            .with_service_tier(ServiceTier::Auto)
            .with_output_format(&fmt_strict),
    ));
    write_payload(dir, "anth_16_stream_tools", anth, &SerializationRequest::from_items(
        &tool_prompt_items,
        &InferenceConfig::new(&model, max_tok(128)).with_stream(true).with_tools(tc_req_seq),
    ));
}
