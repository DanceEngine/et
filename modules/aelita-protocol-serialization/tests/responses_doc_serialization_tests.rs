#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::str_to_string
)]

use std::collections::BTreeMap;
use std::sync::Arc;
use std::{env, fs};

use aelita_protocol_serialization::anthropic_types::types::request::AnthropicRequestOptions;
use aelita_protocol_serialization::anthropic_types::types::tools::{
    BuiltInTool as AnthropicBuiltInTool, Tool as AnthropicTool,
};
use aelita_protocol_serialization::openai_responses_types::items::ToolSearchExecution;
use aelita_protocol_serialization::openai_responses_types::request::{
    BackgroundCompletionWindow, BackgroundOptions, ContextManagementEntry, ContextManagementType,
    ConversationParam, CreateResponseRequest, ModerationPolicyMode, ModerationPolicyRule,
    RequestAccessPrograms, RequestImageConfig, RequestImageContextCompression,
    RequestModerationConfig, RequestModerationPolicy, RequestPromptCacheOptions, ResponseIncludable, ResponseInput, ResponsesReasoningOptions,
    ResponsesRequestOptions, StorageRouting, StreamOptions,
};
use aelita_protocol_serialization::openai_responses_types::tools::{
    ApplyPatchTool, CodeInterpreterContainer, CodeInterpreterContainerAuto, CodeInterpreterTool,
    ComputerEnvironment, ComputerUsePreviewTool, ContainerAutoType, ContainerMemoryLimit,
    ContainerNetworkPolicy, CustomTool, CustomToolGrammarSyntax, CustomToolInputFormat,
    FileSearchTool, FunctionTool, ImageGenerationTool, ImageOutputFormat, ImageQuality, ImageSize,
    McpTool, NamespaceFunctionTool, NamespaceTool, NamespaceToolDef, SearchContentType,
    SearchContextSize, ShellTool, ShellToolEnvironment, Tool, ToolCallerKind, ToolSearchTool,
    WebSearchImageSettings, WebSearchPreviewTool, WebSearchTool, WebSearchToolFilters,
};
use aelita_protocol_serialization::openai_responses_types::types::{
    AllowedToolDefinition, AllowedToolSelector, AllowedToolsMode, CyberAccessProgram,
    PromptCacheMode, PromptCacheRetention, PromptCacheTtl, ReasoningConfig as WireReasoningConfig,
    ReasoningContext, ReasoningEffort, ReasoningMode, ReasoningSummaryMode, ResponsePrompt,
    ResponsePromptVariable, SpecificToolChoice, ToolChoice as ResponsesToolChoice, ToolChoiceMode, Truncation,
};
use aelita_protocol::openai::completions::input::RefusalContentPart as RefusalContent;
use aelita_protocol::openai::responses::items::{
    AdditionalToolsItem, AdditionalToolsOutputRole, ComputerAction, ComputerToolCall,
    FileSearchAttributeValue, FileSearchCallStatus, FileSearchResult, FileSearchToolCall,
    FunctionCallItem, FunctionCallOutputItem, ItemStatus, McpCallError, McpCallStatus, McpToolCall,
    OutputItem, ToolCallOutputContent, ToolOutputContentPart,
    ToolSearchExecution as TypesToolSearchExecution, ToolSearchOutput,
};
use aelita_protocol_serialization::{
    ApiProtocol, Context, EffortReasoning, HostedTool, InferenceConfig, MaxOutputTokens, ModelId,
    ReasoningConfig, ReasoningLevel, ReasoningSummary, RequestMode, SerializationRequest,
    ServiceTier, Temperature, TextVerbosity, ToolChoice, ToolDefinition, ToolSchemaRef,
    ToolsConfig, TopP, WebSocketFrame, WebSocketMetadata, serialize_openai_responses_request, serialize_request,
};
use aelita_types::basic_types::ContentBlock;
use aelita_types::context::{
    AssistantItem, ConversationItem, ResponsesOutputHistory, SystemItem, UserItem,
};
use aelita_types::id::{
    ModelId as TypesModelId, PromptId, PromptSegmentSource, ResponseId, Timestamp,
    ToolName,
};
use aelita_types::prompt::{
    Delivery, Prompt, PromptContent, PromptSource, SystemPrompt, SystemPromptSegment, TrustLevel,
};
use aelita_types::protocol::ReasoningEffort as TypesReasoningEffort;
use jsonschema::Validator;
use serde_json::{Value, json};

const OFFICIAL_DOC: &str = include_str!("../../../Doc/References/openai/crate_responses.md");
const SCHEMA_OPENAI_RESPONSES: &str =
    include_str!("official_schemas/openai_responses.schema.json");

fn compile_responses_schema() -> Validator {
    let schema: Value = serde_json::from_str(SCHEMA_OPENAI_RESPONSES).unwrap();
    jsonschema::validator_for(&schema).unwrap()
}

fn assert_matches_schema(validator: &Validator, value: &Value, label: &str) {
    let errors: Vec<String> = validator
        .iter_errors(value)
        .take(5)
        .map(|err| format!("{}: {err}", err.instance_path))
        .collect();
    assert!(
        errors.is_empty(),
        "{label}: schema validation failed:\n{}\nPAYLOAD:\n{}",
        errors.join("\n"),
        serde_json::to_string_pretty(value).unwrap()
    );
}

fn user_item(text: &str) -> ConversationItem {
    ConversationItem::User(UserItem::from_prompt(Prompt {
        id: PromptId::now_v7(),
        source: PromptSource::User,
        delivery: Delivery::Steering,
        created_at: Timestamp::new(1_765_000_000_000),
        trust: TrustLevel::Human,
        content: vec![PromptContent::text(text)],
    }))
}

fn model_id(raw: &str) -> ModelId {
    TypesModelId::try_new(Arc::<str>::from(raw)).unwrap()
}

fn assert_exact_json(expected: &Value, actual: &Value, path: &str, skip_function_nulls: bool) {
    match (expected, actual) {
        (Value::Object(em), Value::Object(am)) => {
            for (k, ev) in em {
                let av = am
                    .get(k)
                    .unwrap_or_else(|| panic!("missing key {path}.{k} in {actual}"));
                assert_exact_json(ev, av, &format!("{path}.{k}"), skip_function_nulls);
            }
            for (k, av) in am {
                if !em.contains_key(k) {
                    if skip_function_nulls && k == "strict" && av.is_null() {
                        continue;
                    }
                    panic!("unexpected key {path}.{k} = {av}");
                }
            }
        }
        (Value::Array(ea), Value::Array(aa)) => {
            assert_eq!(ea.len(), aa.len(), "array length mismatch at {path}");
            for (i, (ev, av)) in ea.iter().zip(aa.iter()).enumerate() {
                assert_exact_json(ev, av, &format!("{path}[{i}]"), skip_function_nulls);
            }
        }
        (Value::Number(en), Value::Number(an)) => {
            assert_eq!(
                en.is_i64() || en.is_u64(),
                an.is_i64() || an.is_u64(),
                "numeric type mismatch at {path}: {en} vs {an}"
            );
            assert_eq!(en, an, "number value mismatch at {path}");
        }
        (ev, av) => assert_eq!(ev, av, "value mismatch at {path}"),
    }
}

#[test]
fn official_doc_curl_requests_serialize_matching_exact_json_values_and_types() {
    let (_, tail) = OFFICIAL_DOC.split_once("\n### Example").unwrap();
    let mut section = String::from("Example");
    let mut in_http = false;
    let mut buf = String::new();
    let mut count = 0usize;

    for raw_line in tail.lines() {
        let line = raw_line.trim_end_matches('\r');
        if let Some(heading) = line.strip_prefix("### ") {
            heading.trim().clone_into(&mut section);
            continue;
        }
        if in_http {
            if line == "```" {
                let (_, after_d) = buf.split_once("-d '").unwrap();
                let body = after_d.rsplit_once('\'').unwrap().0.trim();
                let expected: Value = serde_json::from_str(body).unwrap();
                let req: CreateResponseRequest = serde_json::from_str(body).unwrap();
                let serialized_bytes = serialize_openai_responses_request(&req).unwrap();
                let actual: Value = serde_json::from_slice(&serialized_bytes).unwrap();
                assert_exact_json(
                    &expected,
                    &actual,
                    &format!("doc.curl.{section}"),
                    section == "Functions",
                );
                count += 1;
                in_http = false;
                buf.clear();
            } else {
                buf.push_str(line);
                buf.push('\n');
            }
        } else if line.trim() == "```http" {
            in_http = true;
            buf.clear();
        }
    }
    assert_eq!(count, 9);
}

// 调研 §1.5 的完整请求包含工具、流式选项和两条带缓存配置的输入。
fn documented_responses_http_body() -> &'static str {
    include_str!("../../../Doc/References/openai/OpenAI_Responses_API调研_2026-12-11.md")
        .split_once("### 1.5 完整 HTTP 请求示例")
        .unwrap()
        .1
        .split_once("Accept: text/event-stream")
        .unwrap()
        .1
        .split_once("```")
        .unwrap()
        .0
}

#[test]
fn documented_http_input_survives_transport_and_compaction_changes() {
    let example = documented_responses_http_body();
    let source: CreateResponseRequest = serde_json::from_str(example).unwrap();
    let options: ResponsesRequestOptions = serde_json::from_str(example).unwrap();
    let model = model_id(source.model.as_deref().unwrap());
    let max_tokens = MaxOutputTokens::try_new(source.max_output_tokens.unwrap()).unwrap();
    let base = InferenceConfig::new(&model, max_tokens).with_store(source.store.unwrap());
    let cfg = base.with_openai_responses(&options);
    let ctx = Context::new();
    let encode = |config: &InferenceConfig<'_>, mode| -> Value {
        let request = SerializationRequest::new(&ctx, config).with_mode(mode);
        serde_json::from_slice(&serialize_request(ApiProtocol::OpenAiResponses, &request).unwrap()).unwrap()
    };
    let streaming = encode(&cfg.with_stream(true), RequestMode::Standard);
    assert_eq!(streaming["stream_options"], serde_json::to_value(&source.stream_options).unwrap());
    let normal = encode(&cfg.with_stream(false), RequestMode::Standard);
    assert_eq!(normal["input"], serde_json::to_value(&source.input).unwrap());
    assert!(normal.get("stream_options").is_none());
    assert_eq!(normal["tools"], streaming["tools"]);
    assert_eq!(normal["tool_choice"], streaming["tool_choice"]);

    // 复用调研中的流式请求，原生和统一入口都只移除闲置的流式选项。
    for stream in [Some(false), None] {
        let mut non_stream = source.clone();
        non_stream.stream = stream;
        let bytes = serialize_openai_responses_request(&non_stream).unwrap();
        non_stream.stream_options = None;
        assert_eq!(
            bytes,
            serialize_openai_responses_request(&non_stream).unwrap()
        );
    }

    let mut triggered = encode(&cfg, RequestMode::CompactTrigger);
    let mut already_triggered = options.clone();
    already_triggered.input = Some(serde_json::from_value(triggered["input"].clone()).unwrap());
    assert_eq!(encode(&base.with_openai_responses(&already_triggered), RequestMode::CompactTrigger), triggered);
    let last = triggered["input"].as_array_mut().unwrap().pop().unwrap();
    assert_eq!(last["type"], "compaction_trigger");
    assert_eq!(triggered["input"], normal["input"]);

    // 用文档中真实的请求标识和缓存键同时覆盖同值去重和独立键合并。
    let response_example = OFFICIAL_DOC.split_once("### Example").unwrap().1
        .split_once("```json").unwrap().1.split_once("```").unwrap().0;
    let response: Value = serde_json::from_str(response_example).unwrap();
    let session_id = response["id"].as_str().unwrap();
    let thread_id = source.prompt_cache_key.as_deref().unwrap();
    // 缓存键上限对原生请求、统一入口及 compact 均生效。
    let key_text = normal["input"][1]["content"][0]["text"].as_str().unwrap();
    for len in [64, 65] {
        let mut native = source.clone();
        native.prompt_cache_key = Some(key_text.chars().cycle().take(len).collect());
        assert_eq!(
            serialize_openai_responses_request(&native).is_ok(),
            len == 64
        );
        let keyed = cfg.with_prompt_cache_key(native.prompt_cache_key.as_deref().unwrap());
        for mode in [RequestMode::Standard, RequestMode::Compact] {
            let req = SerializationRequest::new(&ctx, &keyed).with_mode(mode);
            assert_eq!(
                serialize_request(ApiProtocol::OpenAiResponses, &req).is_ok(),
                len == 64
            );
        }
    }
    let frame = WebSocketFrame {
        delta_items: &[],
        previous_response_id: None,
        metadata: Some(WebSocketMetadata { session_id, thread_id, turn_state: None }),
        generate: None,
        stream_id: None,
    };
    let mut ws_options = options.clone();
    ws_options.metadata = Some(BTreeMap::from([
        ("session_id".to_owned(), session_id.to_owned()),
        ("model".to_owned(), model.as_str().to_owned()),
    ]));
    let ws = encode(&base.with_openai_responses(&ws_options), RequestMode::WebSocket(frame));
    assert_eq!(ws["input"], normal["input"]);
    assert_eq!(ws["metadata"]["session_id"], session_id);
    assert_eq!(ws["metadata"]["thread_id"], thread_id);
    assert_eq!(ws["metadata"]["model"], model.as_str());
    assert!(ws.get("stream").is_none());
    assert!(ws.get("stream_options").is_none());

    // 把示例的 read_file 从顶层移至 developer 的 additional_tools，选择策略应保持有效。
    let mut dynamic = options.clone();
    let tools = dynamic.tools.take().unwrap();
    let mut input = normal["input"].clone();
    input.as_array_mut().unwrap().insert(
        1,
        json!({
            "type": "additional_tools", "role": "developer", "tools": tools
        }),
    );
    dynamic.input = Some(serde_json::from_value(input.clone()).unwrap());
    dynamic.tool_choice = None;
    let Tool::Function(function) = &tools[0] else {
        panic!("文档首个工具应是函数");
    };
    let choice = ToolChoice::Function {
        name: ToolName::try_new(Arc::<str>::from(function.name.as_str())).unwrap(),
    };
    let forced =
        base.with_tools(ToolsConfig::try_new(None, &[], Some(&choice), Some(false)).unwrap());
    let added = encode(
        &forced.with_openai_responses(&dynamic),
        RequestMode::Standard,
    );
    assert_eq!(added["input"], input);
    assert!(added.get("tools").is_none());
    assert_eq!(added["tool_choice"]["name"], function.name);
    assert_eq!(added["parallel_tool_calls"], false);
    dynamic.input = options.input.clone();
    let local = forced.with_openai_responses(&dynamic);
    assert!(
        serialize_request(
            ApiProtocol::OpenAiResponses,
            &SerializationRequest::new(&ctx, &local)
        )
        .is_err()
    );
    let mixed = [HostedTool::WebSearch];
    let mismatched =
        local.with_tools(ToolsConfig::try_new(None, &mixed, Some(&choice), None).unwrap());
    assert!(
        serialize_request(
            ApiProtocol::OpenAiResponses,
            &SerializationRequest::new(&ctx, &mismatched)
        )
        .is_err()
    );
    let continued = encode(
        &local,
        RequestMode::WebSocket(WebSocketFrame {
            previous_response_id: Some(session_id),
            ..frame
        }),
    );
    assert_eq!(continued["tool_choice"], added["tool_choice"]);

    // 无状态首轮没有历史推理项。HTTP 与 WS 均应请求调研示例里的加密推理内容。
    let mut first_turn = options.clone();
    first_turn.include = None;
    first_turn.reasoning = None;
    let first = base.with_openai_responses(&first_turn);
    for mode in [RequestMode::Standard, RequestMode::WebSocket(frame)] {
        let request = encode(&first, mode);
        assert_eq!(
            request["include"],
            serde_json::to_value(&source.include).unwrap()
        );
        assert_eq!(request["input"], normal["input"]);
    }
    assert!(
        encode(&first, RequestMode::Compact)
            .get("include")
            .is_none()
    );

    // 官方 curl 的字符串输入在追加压缩项时转换为等价的用户消息。
    let body = OFFICIAL_DOC
        .split_once("### Example")
        .unwrap()
        .1
        .split_once("-d '")
        .unwrap()
        .1
        .split_once('\'')
        .unwrap()
        .0;
    let text: ResponsesRequestOptions = serde_json::from_str(body).unwrap();
    let result = encode(&base.with_openai_responses(&text), RequestMode::CompactTrigger);
    assert_eq!(result["input"][0]["role"], "user");
    assert_eq!(
        result["input"][0]["content"],
        serde_json::to_value(&text.input).unwrap()
    );
    assert_eq!(result["input"][1]["type"], "compaction_trigger");
}

#[test]
fn documented_responses_prewarm_and_background_windows_are_transport_specific() {
    let example = documented_responses_http_body();
    let source: CreateResponseRequest = serde_json::from_str(example).unwrap();
    let model = model_id(source.model.as_deref().unwrap());
    let max_tokens = MaxOutputTokens::try_new(source.max_output_tokens.unwrap()).unwrap();
    let base = InferenceConfig::new(&model, max_tokens).with_store(false);
    let mut options: ResponsesRequestOptions = serde_json::from_str(example).unwrap();
    let frame = WebSocketFrame {
        delta_items: &[],
        previous_response_id: None,
        metadata: None,
        generate: Some(true),
        stream_id: None,
    };
    let encode = |opts: &ResponsesRequestOptions, stream, tier, mode| {
        let cfg = base
            .with_stream(stream)
            .with_service_tier(tier)
            .with_openai_responses(opts);
        serialize_request(
            ApiProtocol::OpenAiResponses,
            &SerializationRequest::from_items(&[], &cfg).with_mode(mode),
        )
        .map(|bytes| serde_json::from_slice::<Value>(&bytes).unwrap())
    };
    let standard = ServiceTier::Standard;
    for (window, literal) in [
        (BackgroundCompletionWindow::Hours2, "2h"),
        (BackgroundCompletionWindow::Hours8, "8h"),
    ] {
        options.background_options = Some(BackgroundOptions {
            completion_window: Some(window),
            continuation_id: None,
        });
        options.background = Some(true);
        let http = encode(&options, false, standard, RequestMode::Standard).unwrap();
        assert_eq!(http["background_options"]["completion_window"], literal);
        assert_eq!(http["background"], true);
        assert!(encode(&options, true, standard, RequestMode::Standard).is_err());
        assert!(
            encode(
                &options,
                false,
                ServiceTier::Priority,
                RequestMode::Standard
            )
            .is_err()
        );
        options.background = Some(false);
        assert!(encode(&options, false, standard, RequestMode::Standard).is_err());
        // 仅 HTTP 后台请求检查窗口。不能因 WS 不发送的选项中止。
        let ws = encode(
            &options,
            true,
            ServiceTier::Priority,
            RequestMode::WebSocket(frame),
        )
        .unwrap();
        for key in [
            "stream",
            "stream_options",
            "background",
            "background_options",
        ] {
            assert!(ws.get(key).is_none());
        }
        assert_eq!(ws["generate"], true);
    }

    options.background = None;
    options.background_options = None;
    let cache = options.prompt_cache_options.as_mut().unwrap();
    let response = OFFICIAL_DOC
        .split_once("### Example")
        .unwrap()
        .1
        .split_once("```json")
        .unwrap()
        .1
        .split_once("```")
        .unwrap()
        .0;
    let response: Value = serde_json::from_str(response).unwrap();
    let id = response["id"].as_str().unwrap();
    cache.prewarm = Some(true);
    cache.comparison_response_id = Some(id.to_owned());
    cache.ttl = Some(PromptCacheTtl::Ttl12h);
    let http = encode(&options, false, standard, RequestMode::Standard).unwrap();
    assert_eq!(http["prompt_cache_options"]["prewarm"], true);
    assert_eq!(http["prompt_cache_options"]["comparison_response_id"], id);
    assert_eq!(http["prompt_cache_options"]["ttl"], "12h");
    assert!(http.get("generate").is_none());
    let compact = encode(&options, false, standard, RequestMode::Compact).unwrap();
    assert_eq!(compact["prompt_cache_options"], json!({"mode":"implicit"}));
    for key in [
        "stream",
        "stream_options",
        "background",
        "include",
        "tools",
        "tool_choice",
        "store",
    ] {
        assert!(compact.get(key).is_none(), "compact 携带了 {key}");
    }
    let ws = encode(&options, true, standard, RequestMode::WebSocket(frame)).unwrap();
    assert_eq!(ws["prompt_cache_options"], http["prompt_cache_options"]);
    assert_eq!(ws["generate"], false);

    // 提供两段不同的真实输入，续传时只重发指令和新增消息。
    let history = &http["input"];
    let directive = history[0]["content"][0]["text"].as_str().unwrap();
    let previous = history[1]["content"][0]["text"].as_str().unwrap();
    let prompt = OFFICIAL_DOC
        .split_once("### Example")
        .unwrap()
        .1
        .split_once("-d '")
        .unwrap()
        .1
        .split_once('\'')
        .unwrap()
        .0;
    let curl: Value = serde_json::from_str(prompt).unwrap();
    let next = curl["input"].as_str().unwrap();
    assert_ne!(previous, next);
    let full = [
        ConversationItem::System(SystemItem::primary(directive)),
        user_item(previous),
        user_item(next),
    ];
    let delta = WebSocketFrame {
        previous_response_id: Some(id),
        delta_items: &full[2..],
        generate: Some(false),
        ..frame
    };
    let incremental =
        SerializationRequest::from_items(&full, &base).with_mode(RequestMode::WebSocket(delta));
    let bytes = serialize_request(ApiProtocol::OpenAiResponses, &incremental).unwrap();
    let sent: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(sent["type"], "response.create");
    assert_eq!(sent["generate"], false);
    assert_eq!(sent["previous_response_id"], id);
    assert_eq!(sent["instructions"], directive);
    assert_eq!(sent["input"].as_array().unwrap().len(), 1);
    assert_eq!(sent["input"][0]["role"], "user");
    assert_eq!(sent["input"][0]["content"][0]["text"], next);

    // 用同一份可发送的 HTTP 输入验证会话关联冲突，排除 input 缺失造成的误判。
    options.conversation = Some(ConversationParam::Id("conv_1".to_owned()));
    assert!(encode(&options, false, standard, RequestMode::Standard).is_ok());
    options.previous_response_id = Some(id.to_owned());
    let error = encode(&options, false, standard, RequestMode::Standard).unwrap_err();
    assert!(error.to_string().contains("previous_response_id"));
    assert!(error.to_string().contains("conversation"));
}

#[test]
fn documented_tool_output_preserves_empty_values_and_rejects_missing_payloads() {
    use aelita_protocol_serialization::{serialize_request_into, serialize_request_to_writer};

    // 调研中的 WebSocket 续传帧提供真实的工具结果字段与关联 ID。
    let survey =
        include_str!("../../../Doc/References/openai/OpenAI_Responses_API调研_2026-12-11.md");
    let frame = survey
        .split_once("// 2. 工具执行完毕后的增量续传帧")
        .unwrap()
        .1;
    let frame = frame
        .split_once('\n')
        .unwrap()
        .1
        .split_once("// 3.")
        .unwrap()
        .0;
    let frame: Value = serde_json::from_str(frame).unwrap();
    let model = model_id(frame["model"].as_str().unwrap());
    let config = InferenceConfig::new(&model, MaxOutputTokens::try_new(2048).unwrap());
    let original = &frame["input"][0];
    let OutputItem::FunctionCallOutput(mut result) =
        serde_json::from_value(original.clone()).unwrap()
    else {
        panic!("调研中的续传帧缺少函数结果");
    };
    let protocol = ApiProtocol::OpenAiResponses;
    let encode = |result: &FunctionCallOutputItem| {
        let history = ResponsesOutputHistory::new(
            vec![OutputItem::FunctionCallOutput(result.clone())],
            Vec::new(),
        );
        let items = [ConversationItem::ResponsesOutput(history)];
        let request = SerializationRequest::from_items(&items, &config);
        let mut buf = frame["previous_response_id"]
            .as_str()
            .unwrap()
            .as_bytes()
            .to_vec();
        let prefix = buf.clone();
        let status = serialize_request_into(protocol, &request, &mut buf);
        assert_eq!(&buf[..prefix.len()], prefix.as_slice());
        if status.is_err() {
            assert_eq!(buf, prefix);
        }
        status.map(|()| {
            let mut writer = Vec::new();
            serialize_request_to_writer(protocol, &request, &mut writer).unwrap();
            assert_eq!(writer, &buf[prefix.len()..]);
            let body: Value = serde_json::from_slice(&writer).unwrap();
            body["input"][0].clone()
        })
    };
    assert_eq!(encode(&result).unwrap(), *original);
    let text = original["output"].as_str().unwrap();
    let known = ToolOutputContentPart::InputText {
        text: text.to_owned(),
        prompt_cache_breakpoint: None,
    };
    result.output = Some(ToolCallOutputContent::Items(vec![
        ToolOutputContentPart::Unknown,
        known.clone(),
    ]));
    let mixed = encode(&result).unwrap();
    assert_eq!(mixed["output"], serde_json::to_value([known]).unwrap());
    result.output = Some(ToolCallOutputContent::Text(String::new()));
    assert_eq!(encode(&result).unwrap()["output"], "");
    result.output = None;
    assert!(encode(&result).is_err());
}

#[test]
fn documented_strict_tool_has_matching_raw_and_value_validation() {
    // 从调研 HTTP 请求提取有效参数，逐项改变约束验证两种输入的处理一致。
    let source: Value = serde_json::from_str(documented_responses_http_body()).unwrap();
    let model = model_id(source["model"].as_str().unwrap());
    let tool = &source["tools"][0];
    let name = ToolName::try_new(Arc::<str>::from(tool["name"].as_str().unwrap())).unwrap();
    let items = [user_item(
        source["input"][1]["content"][0]["text"].as_str().unwrap(),
    )];
    let config = InferenceConfig::new(&model, MaxOutputTokens::try_new(2048).unwrap());
    let check = |schema: &Value, valid: bool| {
        let raw = serde_json::to_string(schema).unwrap();
        for definition in [
            ToolDefinition::new(&name, None, schema),
            ToolDefinition::from_raw_schema(&name, None, &raw),
        ] {
            let tools = [definition.with_strict(true)];
            let cfg = config.with_tools(ToolsConfig::from_custom(&tools));
            for protocol in [
                ApiProtocol::OpenAiResponses,
                ApiProtocol::OpenAiChatCompletions,
            ] {
                let result =
                    serialize_request(protocol, &SerializationRequest::from_items(&items, &cfg));
                assert_eq!(result.is_ok(), valid, "{protocol:?} {schema}");
            }
        }
    };
    let schema = &tool["parameters"];
    check(schema, true);
    let mut extra = schema.clone();
    extra["required"]
        .as_array_mut()
        .unwrap()
        .push(tool["name"].clone());
    check(&extra, false);
    let mut invalid = schema.clone();
    invalid["required"][0] = tool["strict"].clone();
    check(&invalid, false);
    for key in ["anyOf", "allOf"] {
        let mut root = schema.clone();
        root[key] = Value::Array(vec![schema.clone()]);
        check(&root, false);
    }
    let mut nested = schema.clone();
    let path = nested["properties"]["path"].take();
    nested["properties"]["path"] = json!({"anyOf": [path]});
    check(&nested, true);
}

#[test]
fn unified_inference_config_emits_all_35_responses_fields_and_15_tools() {
    let validator = compile_responses_schema();
    let model = model_id("gpt-6.2-astra");
    let max_tokens = MaxOutputTokens::try_new(2048).unwrap();
    let fn_name = ToolName::try_new(Arc::<str>::from("lookup")).unwrap();
    let fn_params = json!({
        "type": "object",
        "properties": {"id": {"type": "string"}},
        "required": ["id"],
        "additionalProperties": false
    });
    let out_schema = json!({"type": "object", "properties": {"ok": {"type": "boolean"}}});
    let callers = [ToolCallerKind::Direct, ToolCallerKind::Programmatic];
    let defs = [ToolDefinition::new(&fn_name, Some("Lookup item"), &fn_params)
        .with_strict(true)
        .with_allowed_callers(&callers)
        .with_async(true)
        .with_defer_loading(false)
        .with_output_schema(ToolSchemaRef::Value(&out_schema))];

    let hosted_ws = Tool::WebSearch(WebSearchTool {
        external_web_access: Some(true),
        filters: Some(WebSearchToolFilters {
            allowed_domains: Some(vec!["openai.com".to_owned()]),
        }),
        image_settings: None,
        search_content_types: Some(vec![SearchContentType::Text]),
        search_context_size: Some(SearchContextSize::Medium),
        user_location: None,
    });
    let hosted = [HostedTool::OpenAiResponses(&hosted_ws)];
    let tools_cfg = ToolsConfig::try_new(Some(&defs), &hosted, None, Some(true)).unwrap();

    let mut metadata = BTreeMap::new();
    metadata.insert("trace_id".to_owned(), "tr_123".to_owned());
    let mut prompt_vars = BTreeMap::new();
    prompt_vars.insert(
        "topic".to_owned(),
        ResponsePromptVariable::Text("rust".to_owned()),
    );
    let mut func_params_map = BTreeMap::new();
    func_params_map.insert("type".to_owned(), json!("object"));

    let extra_tools = vec![
        Tool::Function(FunctionTool {
            name: "extra_fn".to_owned(),
            parameters: Some(func_params_map),
            strict: Some(false),
            allowed_callers: None,
            is_async: None,
            defer_loading: None,
            description: None,
            output_schema: None,
        }),
        Tool::FileSearch(FileSearchTool {
            vector_store_ids: vec!["vs_1".to_owned()],
            filters: None,
            max_num_results: Some(5),
            ranking_options: None,
        }),
        Tool::Computer,
        Tool::ComputerUsePreview(ComputerUsePreviewTool {
            display_height: 720,
            display_width: 1280,
            environment: ComputerEnvironment::Linux,
        }),
        Tool::Mcp(Box::new(McpTool {
            server_label: "docs".to_owned(),
            allowed_callers: None,
            allowed_tools: None,
            authorization: None,
            connector_id: None,
            defer_loading: None,
            headers: None,
            require_approval: None,
            server_description: None,
            server_url: Some("https://mcp.example.com".to_owned()),
            tunnel_id: None,
        })),
        Tool::CodeInterpreter(CodeInterpreterTool {
            container: CodeInterpreterContainer::Auto(CodeInterpreterContainerAuto {
                ty: ContainerAutoType::Auto,
                file_ids: None,
                memory_limit: Some(ContainerMemoryLimit::Mem4g),
                network_policy: Some(ContainerNetworkPolicy::Disabled),
            }),
            allowed_callers: None,
        }),
        Tool::ProgrammaticToolCalling,
        Tool::ImageGeneration(Box::new(ImageGenerationTool {
            output_format: Some(ImageOutputFormat::Png),
            quality: Some(ImageQuality::High),
            size: Some(ImageSize::Size1024x1024),
            ..ImageGenerationTool::default()
        })),
        Tool::Shell(ShellTool {
            allowed_callers: None,
            environment: Some(ShellToolEnvironment::ContainerReference {
                container_id: "cntr_1".to_owned(),
            }),
        }),
        Tool::Custom(CustomTool {
            name: "raw_sql".to_owned(),
            allowed_callers: None,
            is_async: None,
            defer_loading: None,
            description: None,
            format: Some(CustomToolInputFormat::Grammar {
                definition: "start: \"ok\"".to_owned(),
                syntax: CustomToolGrammarSyntax::Lark,
            }),
        }),
        Tool::Namespace(NamespaceToolDef {
            description: "ns".to_owned(),
            name: "ops".to_owned(),
            tools: vec![NamespaceTool::Function(NamespaceFunctionTool {
                name: "ping".to_owned(),
                allowed_callers: None,
                is_async: None,
                defer_loading: None,
                description: None,
                output_schema: None,
                parameters: None,
                strict: None,
            })],
        }),
        Tool::ToolSearch(ToolSearchTool {
            description: Some("find".to_owned()),
            execution: Some(ToolSearchExecution::Server),
            parameters: None,
        }),
        Tool::WebSearchPreview(WebSearchPreviewTool::default()),
        Tool::ApplyPatch(ApplyPatchTool::default()),
    ];

    let opts = ResponsesRequestOptions {
        access_programs: Some(RequestAccessPrograms {
            cyber: Some(CyberAccessProgram::Standard),
        }),
        background: Some(false),
        background_options: Some(BackgroundOptions {
            completion_window: Some(BackgroundCompletionWindow::Soonest),
            continuation_id: Some("cont_1".to_owned()),
        }),
        context_management: Some(vec![ContextManagementEntry {
            ty: ContextManagementType::Compaction,
            compact_threshold: Some(4096),
        }]),
        conversation: None,
        image: Some(RequestImageConfig {
            context_compression: Some(RequestImageContextCompression::Auto),
        }),
        include: Some(vec![
            ResponseIncludable::WebSearchCallActionSources,
            ResponseIncludable::ReasoningEncryptedContent,
            ResponseIncludable::MessageOutputTextLogprobs,
        ]),
        input: Some(ResponseInput::Text("hello".to_owned())),
        max_tool_calls: Some(8),
        metadata: Some(metadata),
        moderation: Some(RequestModerationConfig {
            model: "omni-moderation-latest".to_owned(),
            policy: Some(RequestModerationPolicy {
                input: Some(ModerationPolicyRule {
                    mode: ModerationPolicyMode::Score,
                }),
                output: Some(ModerationPolicyRule {
                    mode: ModerationPolicyMode::Block,
                }),
            }),
        }),
        previous_response_id: Some("resp_prev".to_owned()),
        prompt: Some(ResponsePrompt {
            id: "pmpt_1".to_owned(),
            variables: Some(prompt_vars),
            version: Some("1".to_owned()),
        }),
        prompt_cache_options: Some(RequestPromptCacheOptions {
            comparison_response_id: Some("resp_prev".to_owned()),
            mode: Some(PromptCacheMode::Explicit),
            prewarm: Some(true),
            ttl: Some(PromptCacheTtl::Ttl12h),
        }),
        prompt_cache_retention: Some(PromptCacheRetention::Hours24),
        reasoning: Some(ResponsesReasoningOptions {
            context: Some(ReasoningContext::AllTurns),
            generate_summary: Some(ReasoningSummaryMode::Concise),
            mode: Some(ReasoningMode::Pro),
        }),
        safety_identifier: Some("safe_user_1".to_owned()),
        storage_routing: Some(StorageRouting {
            routing_key: Some("psp_route_1".to_owned()),
        }),
        stream_options: Some(StreamOptions {
            include_obfuscation: Some(false),
        }),
        tool_choice: Some(ResponsesToolChoice::Specific(
            SpecificToolChoice::AllowedTools {
                mode: AllowedToolsMode::Auto,
                tools: vec![
                    AllowedToolDefinition::Known(AllowedToolSelector::Function {
                        name: "lookup".to_owned(),
                    }),
                    AllowedToolDefinition::Known(AllowedToolSelector::ImageGeneration),
                ],
            },
        )),
        tools: Some(extra_tools),
        top_logprobs: Some(5),
        truncation: Some(Truncation::Auto),
    };

    let mut cfg = InferenceConfig::new(&model, max_tokens)
        .with_stream(true)
        .with_store(true)
        .with_service_tier(ServiceTier::Scale)
        .with_prompt_cache_key("pck_1")
        .with_user_id("u_1")
        .with_tools(tools_cfg)
        .with_reasoning(ReasoningConfig::Effort(EffortReasoning {
            effort: ReasoningLevel::High,
            summary: Some(ReasoningSummary::Detailed),
        }))
        .with_openai_responses(&opts);
    cfg.temperature = Some(Temperature::try_new(0.5).unwrap());
    cfg.top_p = Some(TopP::try_new(0.9).unwrap());
    cfg.text_verbosity = Some(TextVerbosity::High);
    let sp = SystemPrompt::new([SystemPromptSegment::new(
        PromptSegmentSource::try_new(Arc::<str>::from("system")).unwrap(),
        "Be accurate.",
    )]);
    cfg.system = Some(&sp);

    let ctx = Context::new();
    let req = SerializationRequest::new(&ctx, &cfg);
    let bytes = serialize_request(ApiProtocol::OpenAiResponses, &req).unwrap();
    let mut payload: Value = serde_json::from_slice(&bytes).unwrap();

    // `include` must not duplicate `reasoning.encrypted_content`.
    assert_eq!(
        payload["include"],
        json!([
            "web_search_call.action.sources",
            "reasoning.encrypted_content",
            "message.output_text.logprobs"
        ])
    );
    // Explicit `defer_loading: false` and extended function fields must be preserved.
    assert_eq!(payload["tools"][0]["defer_loading"], json!(false));
    assert_eq!(payload["tools"][0]["async"], json!(true));
    assert_eq!(
        payload["tools"][0]["allowed_callers"],
        json!(["direct", "programmatic"])
    );
    assert_eq!(payload["tools"][0]["output_schema"], out_schema);
    assert_eq!(payload["tools"].as_array().unwrap().len(), 16);
    assert_eq!(payload["service_tier"], json!("scale"));
    assert_eq!(payload["reasoning"]["context"], json!("all_turns"));
    assert_eq!(payload["reasoning"]["generate_summary"], json!("concise"));
    assert_eq!(payload["reasoning"]["mode"], json!("pro"));
    assert_eq!(payload["reasoning"]["effort"], json!("high"));
    assert_eq!(payload["reasoning"]["summary"], json!("detailed"));

    // All 34 non-mutually-exclusive crate_responses.md top-level keys must be present (`conversation` is tested separately because it conflicts with `previous_response_id`).
    assert_eq!(payload.as_object().unwrap().len(), 34);
    let mut conv_opts = opts.clone();
    conv_opts.previous_response_id = None;
    conv_opts.conversation = Some(ConversationParam::Id("conv_1".to_owned()));
    let conv_cfg = cfg.with_openai_responses(&conv_opts);
    let conv_payload: Value = serde_json::from_slice(
        &serialize_request(ApiProtocol::OpenAiResponses, &SerializationRequest::new(&ctx, &conv_cfg))
            .unwrap(),
    )
    .unwrap();
    assert_eq!(conv_payload["conversation"], json!("conv_1"));
    assert!(conv_payload.get("previous_response_id").is_none());
    assert_eq!(
        payload.as_object_mut().unwrap().remove("storage_routing"),
        Some(json!({"routing_key": "psp_route_1"}))
    );
    assert_eq!(
        payload["tools"][1]
            .as_object_mut()
            .unwrap()
            .remove("search_content_types"),
        Some(json!(["text"]))
    );
    // Remaining 34 top-level keys and all 15 tool types must strictly conform to openai@7.69.0 schema (additionalProperties: false).
    assert_matches_schema(&validator, &payload, "unified_all_34_schema_fields");

    // Verify all 9 tool_choice branches conform strictly to the schema.
    let all_choices = [
        ResponsesToolChoice::Mode(ToolChoiceMode::None),
        ResponsesToolChoice::Mode(ToolChoiceMode::Auto),
        ResponsesToolChoice::Mode(ToolChoiceMode::Required),
        ResponsesToolChoice::Specific(SpecificToolChoice::AllowedTools {
            mode: AllowedToolsMode::Required,
            tools: vec![AllowedToolDefinition::Known(AllowedToolSelector::Mcp {
                server_label: "docs".to_owned(),
                name: Some("search".to_owned()),
            })],
        }),
        ResponsesToolChoice::Specific(SpecificToolChoice::FileSearch),
        ResponsesToolChoice::Specific(SpecificToolChoice::WebSearchPreview),
        ResponsesToolChoice::Specific(SpecificToolChoice::WebSearchPreview20250311),
        ResponsesToolChoice::Specific(SpecificToolChoice::Computer),
        ResponsesToolChoice::Specific(SpecificToolChoice::ComputerUsePreview),
        ResponsesToolChoice::Specific(SpecificToolChoice::ComputerUse),
        ResponsesToolChoice::Specific(SpecificToolChoice::ImageGeneration),
        ResponsesToolChoice::Specific(SpecificToolChoice::CodeInterpreter),
        ResponsesToolChoice::Specific(SpecificToolChoice::Function {
            name: "lookup".to_owned(),
        }),
        ResponsesToolChoice::Specific(SpecificToolChoice::Mcp {
            server_label: "docs".to_owned(),
            name: None,
        }),
        ResponsesToolChoice::Specific(SpecificToolChoice::Custom {
            name: "raw_sql".to_owned(),
        }),
        ResponsesToolChoice::Specific(SpecificToolChoice::ProgrammaticToolCalling),
        ResponsesToolChoice::Specific(SpecificToolChoice::ApplyPatch),
        ResponsesToolChoice::Specific(SpecificToolChoice::Shell),
    ];
    for (idx, choice) in all_choices.into_iter().enumerate() {
        let tc_req = CreateResponseRequest {
            model: Some("gpt-5.4".to_owned()),
            input: Some(ResponseInput::Text("hi".to_owned())),
            tool_choice: Some(choice),
            ..Default::default()
        };
        let tc_val: Value =
            serde_json::from_slice(&serialize_openai_responses_request(&tc_req).unwrap()).unwrap();
        assert_matches_schema(&validator, &tc_val, &format!("tool_choice[{idx}]"));
    }

    // Verify fields added in crate_responses.md beyond openai@7.69.0 (`storage_routing`, `web_search.image_settings`).
    let newer_req = CreateResponseRequest {
        model: Some("gpt-6.2-astra".to_owned()),
        storage_routing: Some(StorageRouting {
            routing_key: Some("rk_1".to_owned()),
        }),
        tools: Some(vec![Tool::WebSearch(WebSearchTool {
            image_settings: Some(WebSearchImageSettings {
                caption: Some(true),
                max_results: Some(3),
            }),
            ..WebSearchTool::default()
        })]),
        reasoning: Some(WireReasoningConfig {
            effort: Some(ReasoningEffort::Xhigh),
            ..Default::default()
        }),
        ..CreateResponseRequest::default()
    };
    let newer_val: Value =
        serde_json::from_slice(&serialize_openai_responses_request(&newer_req).unwrap()).unwrap();
    assert_eq!(newer_val["storage_routing"]["routing_key"], json!("rk_1"));
    assert_eq!(
        newer_val["tools"][0]["image_settings"],
        json!({"caption": true, "max_results": 3})
    );
}

#[test]
fn bugfix_regressions_and_validation_rejections() {
    let validator = compile_responses_schema();
    let model = model_id("gpt-6.2-astra");
    let ok_max = MaxOutputTokens::try_new(64).unwrap();

    // 1. ComputerAction::DoubleClick with keys: None must emit `"keys": null`.
    let mut ctx_dc = Context::new();
    ctx_dc.push(ConversationItem::ResponsesOutput(
        ResponsesOutputHistory::new(
            Arc::from([OutputItem::ComputerCall(ComputerToolCall {
                id: "cc_1".to_owned(),
                call_id: "call_1".to_owned(),
                pending_safety_checks: Vec::new(),
                status: Some(ItemStatus::Completed),
                action: Some(ComputerAction::DoubleClick {
                    x: 10,
                    y: 20,
                    keys: None,
                }),
                actions: None,
            })]),
            Vec::new(),
        ),
    ));
    let cfg = InferenceConfig::new(&model, ok_max).with_stream(false);
    let dc_val: Value = serde_json::from_slice(
        &serialize_request(ApiProtocol::OpenAiResponses, &SerializationRequest::new(&ctx_dc, &cfg))
            .unwrap(),
    )
    .unwrap();
    assert!(dc_val["input"][0]["action"].as_object().unwrap().contains_key("keys"));
    assert!(dc_val["input"][0]["action"]["keys"].is_null());
    assert_matches_schema(&validator, &dc_val, "double_click_null_keys");

    // 2. Assistant message containing both text and refusal emits `logprobs: []` on output_text.
    let mut ctx_ref = Context::new();
    ctx_ref.push(ConversationItem::Assistant(AssistantItem::new(
        ResponseId::now_v7(),
        Timestamp::new(1_765_000_000_000),
        model.clone(),
        TypesReasoningEffort::None,
        vec![
            ContentBlock::text("partial", None),
            ContentBlock::Refusal(RefusalContent {
                refusal: "cannot finish".to_owned(),
            }),
        ],
    )));
    let ref_val: Value = serde_json::from_slice(
        &serialize_request(ApiProtocol::OpenAiResponses, &SerializationRequest::new(&ctx_ref, &cfg))
            .unwrap(),
    )
    .unwrap();
    assert_eq!(ref_val["input"][0]["content"][0]["logprobs"], json!([]));
    assert_matches_schema(&validator, &ref_val, "assistant_refusal_output_text_logprobs");

    // 3. max_output_tokens < 16 rejected on standard request, allowed on Compact.
    let too_small = MaxOutputTokens::try_new(15).unwrap();
    let cfg_small = InferenceConfig::new(&model, too_small).with_stream(false);
    let mut ctx_hi = Context::new();
    ctx_hi.push(user_item("hi"));
    assert!(
        serialize_request(
            ApiProtocol::OpenAiResponses,
            &SerializationRequest::new(&ctx_hi, &cfg_small),
        )
        .is_err()
    );
    assert!(
        serialize_request(
            ApiProtocol::OpenAiResponses,
            &SerializationRequest::new(&ctx_hi, &cfg_small).with_mode(RequestMode::Compact),
        )
        .is_ok()
    );

    // 4. 外部协议的托管工具不参与当前投影，强制选择仍需要可用工具。
    let anth_tool = AnthropicTool::BuiltIn(AnthropicBuiltInTool::WebSearch20250305(Box::default()));
    let anth_hosted = [HostedTool::Anthropic(&anth_tool)];
    let cfg_anth_tool = InferenceConfig::new(&model, ok_max)
        .with_stream(false)
        .with_tools(ToolsConfig::from_hosted(&anth_hosted));
    let required = ToolChoice::Required;
    let forced = cfg_anth_tool
        .with_tools(ToolsConfig::try_new(None, &anth_hosted, Some(&required), Some(true)).unwrap());
    for protocol in [
        ApiProtocol::OpenAiResponses,
        ApiProtocol::OpenAiChatCompletions,
    ] {
        let bytes = serialize_request(
            protocol,
            &SerializationRequest::new(&ctx_hi, &cfg_anth_tool),
        )
        .unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        for field in ["tools", "tool_choice", "parallel_tool_calls"] {
            assert!(body.get(field).is_none());
        }
        assert!(serialize_request(protocol, &SerializationRequest::new(&ctx_hi, &forced)).is_err());
    }
    let anth_opts = AnthropicRequestOptions::default();
    let empty_opts = ResponsesRequestOptions::default();
    let base = InferenceConfig::new(&model, ok_max);
    for (protocol, configured) in [
        (ApiProtocol::OpenAiResponses, base.with_anthropic(&anth_opts)),
        (ApiProtocol::OpenAiChatCompletions, base.with_anthropic(&anth_opts)),
        (ApiProtocol::AnthropicMessages, base.with_openai_responses(&empty_opts)),
        (ApiProtocol::OpenAiChatCompletions, base.with_openai_responses(&empty_opts)),
    ] {
        let expected = serialize_request(protocol, &SerializationRequest::new(&ctx_hi, &base)).unwrap();
        let actual = serialize_request(protocol, &SerializationRequest::new(&ctx_hi, &configured)).unwrap();
        assert_eq!(actual, expected);
    }

    // 5. 目标协议支持的档位原样发送，不支持时省略且不改写为其他档位。
    let cfg_ultra = base.with_service_tier(ServiceTier::Ultrafast);
    let cfg_scale = base.with_service_tier(ServiceTier::Scale);
    for (protocol, config) in [
        (ApiProtocol::AnthropicMessages, cfg_ultra),
        (ApiProtocol::OpenAiChatCompletions, cfg_ultra),
        (ApiProtocol::AnthropicMessages, cfg_scale),
    ] {
        let expected =
            serialize_request(protocol, &SerializationRequest::new(&ctx_hi, &base)).unwrap();
        let actual =
            serialize_request(protocol, &SerializationRequest::new(&ctx_hi, &config)).unwrap();
        assert_eq!(actual, expected);
    }
    let bytes = serialize_request(
        ApiProtocol::OpenAiResponses,
        &SerializationRequest::new(&ctx_hi, &cfg_ultra),
    )
    .unwrap();
    let body: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(body["service_tier"], "ultrafast");

    // 6. 下行专有角色不能冒充 developer，旧版可选错误字段不影响失败状态回放。
    let history = vec![
        OutputItem::AdditionalTools(AdditionalToolsItem {
            id: "at_1".to_owned(),
            role: AdditionalToolsOutputRole::Assistant,
            tools: Vec::new(),
        }),
        OutputItem::McpCall(McpToolCall {
            id: "mc_1".to_owned(),
            arguments: "{}".to_owned(),
            name: "t".to_owned(),
            server_label: "s".to_owned(),
            approval_request_id: None,
            error: Some(McpCallError::Message("legacy".to_owned())),
            output: None,
            status: Some(McpCallStatus::Failed),
        }),
    ];
    let mut history_ctx = Context::new();
    history_ctx.push(ConversationItem::ResponsesOutput(
        ResponsesOutputHistory::new(history, Vec::new()),
    ));
    let payload: Value = serde_json::from_slice(&serialize_request(
        ApiProtocol::OpenAiResponses, &SerializationRequest::new(&history_ctx, &cfg)
    ).unwrap()).unwrap();
    let replay = payload["input"].as_array().unwrap();
    assert_eq!(replay.len(), 1);
    assert_eq!(replay[0]["type"], "mcp_call");
    assert_eq!(replay[0]["status"], "failed");
    assert!(replay[0].get("error").is_none());

    // 7. 工具调用、结果正文和工具定义仍须满足输入约束。
    let bad_replay_items = vec![
        OutputItem::FunctionCall(FunctionCallItem {
            id: Some("fc_1".to_owned()),
            call_id: None,
            name: Some("lookup".to_owned()),
            arguments: Some("{}".to_owned()),
            status: None,
            is_async: None,
            caller: None,
            namespace: None,
        }),
        OutputItem::FunctionCallOutput(FunctionCallOutputItem {
            id: None,
            call_id: Some("c1".to_owned()),
            output: Some(ToolCallOutputContent::Items(vec![
                ToolOutputContentPart::Unknown,
            ])),
            status: None,
            caller: None,
            created_by: None,
            name: None,
            namespace: None,
        }),
        OutputItem::FileSearchCall(FileSearchToolCall {
            id: "fs_1".to_owned(),
            queries: vec!["q".to_owned()],
            status: Some(FileSearchCallStatus::Completed),
            results: Some(vec![FileSearchResult {
                attributes: Some(BTreeMap::from([(
                    "too_long".to_owned(),
                    FileSearchAttributeValue::String("x".repeat(513)),
                )])),
                file_id: None,
                filename: None,
                score: None,
                text: None,
            }]),
        }),
        OutputItem::ToolSearchOutput(ToolSearchOutput {
            id: "tso_1".to_owned(),
            call_id: None,
            execution: TypesToolSearchExecution::Server,
            status: None,
            tools: vec![Tool::Unknown],
            created_by: None,
        }),
    ];
    for (idx, item) in bad_replay_items.into_iter().enumerate() {
        let mut ctx_bad = Context::new();
        ctx_bad.push(ConversationItem::ResponsesOutput(
            ResponsesOutputHistory::new(Arc::from([item]), Vec::new()),
        ));
        assert!(
            serialize_request(
                ApiProtocol::OpenAiResponses,
                &SerializationRequest::new(&ctx_bad, &cfg),
            )
            .is_err(),
            "expected bad_replay_items[{idx}] to fail serialization"
        );
    }

    // 8. Spec range / format constraint rejections on CreateResponseRequest.
    let invalid_requests = [
        CreateResponseRequest {
            max_output_tokens: Some(8),
            ..Default::default()
        },
        CreateResponseRequest {
            top_logprobs: Some(21),
            ..Default::default()
        },
        CreateResponseRequest {
            safety_identifier: Some("a".repeat(129)),
            ..Default::default()
        },
        CreateResponseRequest {
            storage_routing: Some(StorageRouting {
                routing_key: Some(String::new()),
            }),
            ..Default::default()
        },
        CreateResponseRequest {
            context_management: Some(Vec::new()),
            ..Default::default()
        },
        CreateResponseRequest {
            context_management: Some(vec![ContextManagementEntry {
                ty: ContextManagementType::Compaction,
                compact_threshold: Some(999),
            }]),
            ..Default::default()
        },
        CreateResponseRequest {
            background: Some(false),
            background_options: Some(BackgroundOptions {
                completion_window: Some(BackgroundCompletionWindow::Hours2),
                continuation_id: None,
            }),
            ..Default::default()
        },
        CreateResponseRequest {
            tools: Some(vec![Tool::Mcp(Box::new(McpTool {
                server_label: "s".to_owned(),
                allowed_callers: None,
                allowed_tools: None,
                authorization: None,
                connector_id: None,
                defer_loading: None,
                headers: None,
                require_approval: None,
                server_description: None,
                server_url: None,
                tunnel_id: Some("tunnel_short".to_owned()),
            }))]),
            ..Default::default()
        },
        CreateResponseRequest {
            tools: Some(vec![Tool::WebSearch(WebSearchTool {
                image_settings: Some(WebSearchImageSettings {
                    caption: None,
                    max_results: Some(0),
                }),
                ..Default::default()
            })]),
            ..Default::default()
        },
    ];
    for (idx, bad_req) in invalid_requests.iter().enumerate() {
        assert!(
            serialize_openai_responses_request(bad_req).is_err(),
            "expected invalid_requests[{idx}] to be rejected"
        );
    }

    // 9. Verify real HTTP-200 requests captured in AELITA_LIVE_CAPTURE_PATH serialize identically.
    if let Ok(path) = env::var("AELITA_LIVE_CAPTURE_PATH") {
        let raw = fs::read_to_string(&path).expect("read AELITA_LIVE_CAPTURE_PATH");
        let entries: Vec<Value> = serde_json::from_str(&raw).expect("parse capture array");
        for entry in &entries {
            if entry["status"].as_u64() != Some(200) {
                continue;
            }
            let expected = &entry["request"];
            let typed: CreateResponseRequest = serde_json::from_value(expected.clone()).unwrap();
            let bytes = serialize_openai_responses_request(&typed).unwrap();
            let actual: Value = serde_json::from_slice(&bytes).unwrap();
            assert_exact_json(
                expected,
                &actual,
                &format!(
                    "live.{}.{}",
                    entry["endpoint"].as_str().unwrap(),
                    entry["case"].as_str().unwrap()
                ),
                false,
            );
        }

        // Also match primary function_unary request through unified SerializationRequest + InferenceConfig.
        let primary_fn = entries
            .iter()
            .find(|e| e["endpoint"] == "primary" && e["case"] == "function_unary")
            .unwrap();
        let live_model = model_id("local/qwen");
        let ping_name = ToolName::try_new(Arc::<str>::from("ping")).unwrap();
        let ping_params = json!({
            "type": "object",
            "properties": {"value": {"type": "string"}},
            "required": ["value"],
            "additionalProperties": false
        });
        let defs = [ToolDefinition::new(&ping_name, Some("Echo a short string"), &ping_params).with_strict(true)];
        let tc = ToolChoice::Function {
            name: ping_name.clone(),
        };
        let tools_cfg = ToolsConfig::try_new(Some(&defs), &[], Some(&tc), None).unwrap();
        let live_cfg = InferenceConfig::new(&live_model, MaxOutputTokens::try_new(64).unwrap())
            .with_stream(false)
            .with_store(false)
            .with_tools(tools_cfg);
        let mut live_ctx = Context::new();
        live_ctx.push(user_item("Call ping with value hi."));
        let mut unified_val: Value = serde_json::from_slice(
            &serialize_request(
                ApiProtocol::OpenAiResponses,
                &SerializationRequest::new(&live_ctx, &live_cfg),
            )
            .unwrap(),
        )
        .unwrap();
        // Unified serializer explicitly sets optional `type: "message"` on EasyInputMessage.
        assert_eq!(unified_val["input"][0].as_object_mut().unwrap().remove("type"), Some(json!("message")));
        assert_exact_json(&primary_fn["request"], &unified_val, "live.primary.function_unary.unified", false);
    }
}
