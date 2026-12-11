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
use aelita_protocol_serialization::{
    ApiProtocol, Context, HostedTool, InferenceConfig, MaxOutputTokens, ModelId, ReasoningConfig,
    ReasoningLevel, ReasoningSummary, RequestMode, SerializationRequest, ServiceTier, Temperature,
    TextVerbosity, ToolChoice, ToolDefinition, ToolSchemaRef, ToolsConfig, TopP,
    serialize_openai_responses_request, serialize_request,
};
use aelita_types::basic_types::ContentBlock;
use aelita_types::context::{
    AssistantItem, CompactionItem, CompactionOrigin, CompactionPayload, ConversationItem,
    NativeCompaction, ResponsesOutputHistory, UserItem,
};
use aelita_types::id::{
    EndpointUrl, ModelId as TypesModelId, PromptId, PromptSegmentSource, ResponseId, Timestamp,
    ToolName,
};
use aelita_types::openai::completions::RefusalContent;
use aelita_types::openai::responses::{
    AdditionalToolsItem, CompactAudio, CompactContentBlock, CompactItem, CompactMessageContent,
    ComputerAction, ComputerToolCall, FileSearchResult, FileSearchToolCall,
    FunctionCallOutputItem, McpCallError, McpToolCall, OutputItem, ToolCallOutputContent,
    ToolSearchExecution as TypesToolSearchExecution, ToolSearchOutput,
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
            tunnel_id: Some("tunnel_0123456789abcdef0123456789abcdef".to_owned()),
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
        conversation: Some(ConversationParam::Id("conv_1".to_owned())),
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
        .with_reasoning(ReasoningConfig::Effort {
            effort: ReasoningLevel::High,
            summary: Some(ReasoningSummary::Detailed),
        })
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

    // All 35 crate_responses.md top-level keys must be present.
    assert_eq!(payload.as_object().unwrap().len(), 35);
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
                status: Some("completed".to_owned()),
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
            ContentBlock::Refusal(RefusalContent::new("cannot finish")),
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
    assert!(serialize_request(
        ApiProtocol::OpenAiResponses,
        &SerializationRequest::new(&ctx_hi, &cfg_small),
    )
    .is_err());
    assert!(serialize_request(
        ApiProtocol::OpenAiResponses,
        &SerializationRequest::new(&ctx_hi, &cfg_small).with_mode(RequestMode::Compact),
    )
    .is_ok());

    // 4. Anthropic-only hosted tools and options rejected for OpenAI protocols.
    let anth_tool =
        AnthropicTool::BuiltIn(AnthropicBuiltInTool::WebSearch20250305(Box::default()));
    let anth_hosted = [HostedTool::Anthropic(&anth_tool)];
    let cfg_anth_tool = InferenceConfig::new(&model, ok_max)
        .with_stream(false)
        .with_tools(ToolsConfig::from_hosted(&anth_hosted));
    assert!(
        serialize_request(
            ApiProtocol::OpenAiResponses,
            &SerializationRequest::new(&ctx_hi, &cfg_anth_tool),
        )
        .is_err()
    );
    assert!(
        serialize_request(
            ApiProtocol::OpenAiChatCompletions,
            &SerializationRequest::new(&ctx_hi, &cfg_anth_tool),
        )
        .is_err()
    );
    let anth_opts = AnthropicRequestOptions::default();
    let cfg_anth_opts = InferenceConfig::new(&model, ok_max).with_anthropic(&anth_opts);
    assert!(
        serialize_request(
            ApiProtocol::OpenAiResponses,
            &SerializationRequest::new(&ctx_hi, &cfg_anth_opts),
        )
        .is_err()
    );
    assert!(
        serialize_request(
            ApiProtocol::OpenAiChatCompletions,
            &SerializationRequest::new(&ctx_hi, &cfg_anth_opts),
        )
        .is_err()
    );

    // 5. Cross-protocol guards for Responses-only options / tool / service_tier.
    let empty_opts = ResponsesRequestOptions::default();
    let cfg_opts = InferenceConfig::new(&model, ok_max).with_openai_responses(&empty_opts);
    assert!(serialize_request(ApiProtocol::AnthropicMessages, &SerializationRequest::new(&ctx_hi, &cfg_opts)).is_err());
    assert!(serialize_request(ApiProtocol::OpenAiChatCompletions, &SerializationRequest::new(&ctx_hi, &cfg_opts)).is_err());
    let cfg_ultra = InferenceConfig::new(&model, ok_max).with_service_tier(ServiceTier::Ultrafast);
    assert!(serialize_request(ApiProtocol::AnthropicMessages, &SerializationRequest::new(&ctx_hi, &cfg_ultra)).is_err());
    assert!(serialize_request(ApiProtocol::OpenAiChatCompletions, &SerializationRequest::new(&ctx_hi, &cfg_ultra)).is_err());
    assert!(serialize_request(ApiProtocol::OpenAiResponses, &SerializationRequest::new(&ctx_hi, &cfg_ultra)).is_ok());
    let cfg_scale = InferenceConfig::new(&model, ok_max).with_service_tier(ServiceTier::Scale);
    assert!(serialize_request(ApiProtocol::AnthropicMessages, &SerializationRequest::new(&ctx_hi, &cfg_scale)).is_err());

    // 6. Replay validations for untyped/looser aelita-types items.
    let bad_replay_items = vec![
        OutputItem::AdditionalTools(AdditionalToolsItem {
            id: "at_1".to_owned(),
            role: "assistant".to_owned(),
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
            status: Some("failed".to_owned()),
        }),
        OutputItem::FunctionCallOutput(FunctionCallOutputItem {
            id: None,
            call_id: Some("c1".to_owned()),
            output: Some(ToolCallOutputContent::Other(json!({"bad": true}))),
            status: None,
            caller: None,
            created_by: None,
            name: None,
            namespace: None,
        }),
        OutputItem::FileSearchCall(FileSearchToolCall {
            id: "fs_1".to_owned(),
            queries: vec!["q".to_owned()],
            status: Some("completed".to_owned()),
            results: Some(vec![FileSearchResult {
                attributes: Some(BTreeMap::from([("nested".to_owned(), json!([1, 2]))])),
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
            tools: vec![json!({"type": "unknown_tool"})],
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

    // 7. Native compaction containing input_audio rejected on OpenAI Responses.
    let mut ctx_cmp = Context::new();
    let ep = EndpointUrl::try_new(Arc::<str>::from("https://api.openai.com/v1")).unwrap();
    let cfg_cmp = cfg.with_endpoint_url(&ep);
    ctx_cmp.push(ConversationItem::Compaction(CompactionItem::native(
        NativeCompaction {
            origin: CompactionOrigin::new(ApiProtocol::OpenAiResponses, ep.clone(), model.clone()),
            payload: CompactionPayload::Responses {
                output: vec![CompactItem::Message {
                    id: None,
                    role: "user".to_owned(),
                    content: CompactMessageContent::Blocks(vec![CompactContentBlock::InputAudio {
                        input_audio: CompactAudio {
                            data: "AAAA".to_owned(),
                            format: "wav".to_owned(),
                        },
                    }]),
                    status: None,
                    phase: None,
                }],
            },
        },
        Some(Timestamp::new(1_765_000_000_000)),
        None,
    )));
    assert!(serialize_request(
        ApiProtocol::OpenAiResponses,
        &SerializationRequest::new(&ctx_cmp, &cfg_cmp),
    )
    .is_err());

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
            stream: Some(false),
            stream_options: Some(StreamOptions {
                include_obfuscation: Some(true),
            }),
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
