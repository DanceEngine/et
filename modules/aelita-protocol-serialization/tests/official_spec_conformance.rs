#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::str_to_string
)]

//! Real official JSON Schema conformance tests.
//!
//! All 6 JSON Schemas under `tests/official_schemas/` are machine-extracted directly from
//! unmodified official npm SDK packages via the TypeScript compiler API (`additionalProperties: false`):
//! - `openai_chat_completions.schema.json` <- `openai@7.69.0` (`ChatCompletionCreateParams`)
//! - `openai_responses.schema.json` <- `openai@7.69.0` (`ResponseCreateParams`)
//! - `openai_responses_compact.schema.json` <- `openai@7.69.0` (`ResponseCompactParams`)
//! - `openai_responses_ws_create.schema.json` <- `openai@7.69.0` (`ResponsesClientEvent.ResponseCreate`)
//! - `anthropic_messages.schema.json` <- `@anthropic-ai/sdk@1.17.0` (`Messages.MessageCreateParams`)
//! - `anthropic_beta_messages.schema.json` <- `@anthropic-ai/sdk@1.17.0` (`Beta.Messages.MessageCreateParams`)
//!
//! Zero hand-written Rust DTO structs are used as the oracle. Every test validates the raw
//! zero-copy serialized JSON bytes directly against the extracted official JSON Schema AND
//! enforces semantic API invariants that static schemas alone cannot capture.

use std::collections::BTreeMap;
use std::sync::Arc;

use aelita_protocol_serialization::{
    ApiProtocol, CacheControl, ConfigError, Context, HostedTool, InferenceConfig, MaxOutputTokens,
    OutputFormat, ReasoningConfig, ReasoningEffort, ReasoningSummary, RequestMode, SchemaName,
    SerializationRequest, ServiceTier, StopSequences, Temperature, TextVerbosity, ThinkingBudget,
    ToolChoice, ToolDefinition, ToolSpec, ToolsConfig, TopP, WebSocketFrame, WebSocketMetadata,
    serialize_request, serialize_request_to_writer,
};
use aelita_types::anthropic::{
    AdvisorResultBlock, AdvisorToolResultBlock, AdvisorToolResultContent,
    BashCodeExecutionOutputBlock, BashCodeExecutionResultBlock, BashCodeExecutionToolResultBlock,
    BashCodeExecutionToolResultContent, CacheTtl, CodeExecutionOutputBlock,
    CodeExecutionResultBlock, CodeExecutionToolResultBlock, CodeExecutionToolResultContent,
    CompactionBlock as AnthropicCompactionBlock, ContainerUploadBlock, DocumentBlock,
    DocumentSource, FallbackBlock, FallbackInfo, FallbackRefusalTrigger, ImageBlock,
    ImageSource as AnthImageSource, McpToolDefinition, McpToolListingBlock, McpToolResultBlock,
    McpToolResultContent, McpToolUseBlock, MessagesContentBlock, RedactedThinkingBlock,
    ServerToolUseBlock, TextBlock, TextEditorCodeExecutionCreateResultBlock,
    TextEditorCodeExecutionToolResultBlock, TextEditorCodeExecutionToolResultContent,
    ThinkingBlock, ToolReferenceBlock, ToolSearchToolResultBlock, ToolSearchToolResultContent,
    ToolSearchToolSearchResultBlock, ToolUseBlock, WebFetchBlock, WebFetchToolResultBlock,
    WebFetchToolResultContent, WebSearchResultBlock, WebSearchToolResultBlock,
    WebSearchToolResultContent,
};
use aelita_types::basic_types::{
    Audio, Base64Image, ContentBlock, File, Image, ImageDetail, ImageMediaType, ImageSource, Text,
    ToolCallResult, ToolExecOutput, ToolInput, ToolUse, Video,
};
use aelita_types::context::{
    AssistantItem, BackendToolCallItem, BackendToolKind, CompactionItem, CompactionOrigin,
    ConversationItem, NativeCompaction, ReasoningItem, ResponsesOutputHistory, SystemItem,
    ToolResultItem, UserItem,
};
use aelita_types::id::{
    CompactionSummaryText, EndpointUrl, FileId, MediaUrl, ModelId, PromptId, PromptSegmentSource,
    ProviderMessageId, ResponseId, Timestamp, ToolCallId, ToolName,
};
use aelita_types::openai::completions::{AudioReference, RefusalContent};
use aelita_types::openai::responses::{
    AdditionalToolsItem, AgentInfo, AgentMessageContent, AgentMessageItem, ApplyPatchOperation,
    ApplyPatchToolCall, ApplyPatchToolCallOutput, CodeInterpreterOutput, CodeInterpreterToolCall,
    CompactionOutputItem, ComputerAction, ComputerScreenshot, ComputerToolCall,
    ComputerToolCallOutput, CustomToolCall, CustomToolCallOutput, FileSearchToolCall,
    FunctionCallItem, FunctionCallOutputItem, ImageGenerationToolCall, LocalShellAction,
    LocalShellToolCall, LocalShellToolCallOutput, McpApprovalRequest, McpApprovalResponse,
    McpListTools, McpToolCall, MouseButton, MultiAgentAction, MultiAgentCall, MultiAgentCallOutput,
    OutputContent, OutputItem, OutputMessageItem, ProgramCall, ProgramOutput,
    ReasoningItem as ResponsesReasoningItem, ReasoningTextContent, ResponsesToolCall, ShellAction,
    ShellEnvironment, ShellOutcome, ShellOutputChunk, ShellToolCall, ShellToolCallOutput,
    SummaryTextContent, ToolCallOutputContent, ToolSearchCall, ToolSearchExecution,
    ToolSearchOutput, WebSearchAction, WebSearchToolCall,
};
use aelita_types::prompt::{
    Delivery, Prompt, PromptContent, PromptSource, SystemPrompt, SystemPromptSegment, TrustLevel,
};
use aelita_types::protocol::AssistantPhase;
use jsonschema::Validator;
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

fn compile_schema(raw: &str) -> Validator {
    let schema: Value = serde_json::from_str(raw).unwrap();
    jsonschema::validator_for(&schema).unwrap()
}

fn validate_bytes(validator: &Validator, bytes: &[u8], label: &str) -> Value {
    let val: Value = serde_json::from_slice(bytes)
        .unwrap_or_else(|e| panic!("{label}: invalid JSON emitted: {e}"));
    let errors: Vec<String> = validator
        .iter_errors(&val)
        .take(5)
        .map(|err| format!("{}: {err}", err.instance_path))
        .collect();
    assert!(
        errors.is_empty(),
        "{label}: official JSON Schema validation failed:\n{}\nPAYLOAD:\n{}",
        errors.join("\n"),
        serde_json::to_string_pretty(&val).unwrap()
    );
    val
}

fn assert_anthropic_semantic_invariants(val: &Value, label: &str) {
    let messages = val["messages"]
        .as_array()
        .unwrap_or_else(|| panic!("{label}: missing messages array"));
    assert!(
        !messages.is_empty(),
        "{label}: Anthropic messages must not be empty"
    );
    for (idx, msg) in messages.iter().enumerate() {
        let role = msg["role"].as_str().unwrap();
        if role == "assistant"
            && let Some(blocks) = msg["content"].as_array()
        {
            for block in blocks {
                let ty = block["type"].as_str().unwrap_or("");
                assert!(
                    !matches!(ty, "image" | "document" | "tool_result"),
                    "{label}: assistant message[{idx}] contains illegal block type `{ty}`"
                );
            }
        }
    }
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

fn model_id(raw: &str) -> ModelId {
    ModelId::try_new(Arc::<str>::from(raw)).unwrap()
}

fn max_tok(n: u32) -> MaxOutputTokens {
    MaxOutputTokens::try_new(n).unwrap()
}

fn schema_name(raw: &str) -> SchemaName<'_> {
    SchemaName::try_new(raw).unwrap()
}

fn endpoint_url(raw: &str) -> EndpointUrl {
    EndpointUrl::try_new(Arc::<str>::from(raw)).unwrap()
}

fn temp(v: f64) -> Temperature {
    Temperature::try_new(v).unwrap()
}

fn top_p(v: f64) -> TopP {
    TopP::try_new(v).unwrap()
}

fn budget(n: u32) -> ThinkingBudget {
    ThinkingBudget::try_new(n).unwrap()
}

fn make_assistant(content: Vec<ContentBlock>) -> AssistantItem {
    AssistantItem::new(
        ResponseId::now_v7(),
        Timestamp::new(1_765_000_000_001),
        ModelId::try_new(Arc::<str>::from("model-a")).unwrap(),
        ReasoningEffort::High,
        content,
    )
}

#[test]
fn official_schema_validators_reject_invalid_payloads() {
    let v_chat = compile_schema(SCHEMA_OPENAI_CHAT);
    let v_resp = compile_schema(SCHEMA_OPENAI_RESPONSES);
    let v_anth = compile_schema(SCHEMA_ANTHROPIC_GA);

    // Unknown field must fail (`additionalProperties: false`)
    assert!(!v_chat.is_valid(&json!({
        "model": "gpt-5.4",
        "messages": [{"role": "user", "content": "hi"}],
        "bogus_field": 123
    })));
    // Invalid OpenAI Responses content type (`input_audio` / `input_video`) must fail
    assert!(!v_resp.is_valid(&json!({
        "model": "gpt-5.4",
        "input": [{"type": "message", "role": "user", "content": [{"type": "input_video", "url": "x"}]}]
    })));
    // Anthropic `2026-10-21` GA schema must reject `temperature` and invalid `service_tier: "fast"`
    assert!(!v_anth.is_valid(&json!({
        "model": "claude-sonnet-4-6",
        "max_tokens": 1024,
        "messages": [{"role": "user", "content": "hi"}],
        "temperature": 0.5
    })));
    assert!(!v_anth.is_valid(&json!({
        "model": "claude-sonnet-4-6",
        "max_tokens": 1024,
        "messages": [{"role": "user", "content": "hi"}],
        "service_tier": "fast"
    })));
}

#[test]
fn full_three_protocol_matrix_validates_against_official_schemas() {
    let v_chat = compile_schema(SCHEMA_OPENAI_CHAT);
    let v_resp = compile_schema(SCHEMA_OPENAI_RESPONSES);
    let v_resp_compact = compile_schema(SCHEMA_OPENAI_RESPONSES_COMPACT);
    let v_resp_ws = compile_schema(SCHEMA_OPENAI_RESPONSES_WS);
    let v_anth_ga = compile_schema(SCHEMA_ANTHROPIC_GA);
    let v_anth_beta = compile_schema(SCHEMA_ANTHROPIC_BETA);

    let sp = SystemPrompt::new(vec![
        SystemPromptSegment::new(
            PromptSegmentSource::try_new(Arc::<str>::from("core")).unwrap(),
            "You are Aelita.",
        )
        .with_cache_control(CacheControl::ephemeral()),
        SystemPromptSegment::new(
            PromptSegmentSource::try_new(Arc::<str>::from("rules")).unwrap(),
            "Return exact facts.",
        )
        .with_cache_control(CacheControl::ephemeral_with_ttl(CacheTtl::OneHour)),
    ]);

    let call_1 = ToolCallId::try_new(Arc::<str>::from("call_1")).unwrap();
    let call_2 = ToolCallId::try_new(Arc::<str>::from("call_2")).unwrap();
    let tool_read = ToolName::try_new(Arc::<str>::from("read_file")).unwrap();
    let tool_write = ToolName::try_new(Arc::<str>::from("write_file")).unwrap();

    let mut ctx = Context::new();
    ctx.push(ConversationItem::System(SystemItem::primary(
        "Session rules.",
    )));
    ctx.push(ConversationItem::Compaction(CompactionItem::summary(
        CompactionSummaryText::try_new(Arc::<str>::from("Prior summary.")).unwrap(),
        None,
        None,
    )));
    ctx.push(make_user(vec![
        PromptContent::Text(Text::new("Line 1", Some(CacheControl::ephemeral()))),
        PromptContent::text("Line 2"),
        PromptContent::Image(
            Image::base64_png("iVBORw0KGgo=", Some(CacheControl::ephemeral()))
                .with_detail(ImageDetail::High),
        ),
        PromptContent::Image(
            Image::new(
                ImageSource::Base64(Base64Image {
                    media_type: ImageMediaType::Jpeg,
                    data: Arc::from("/9j/4AAQ"),
                }),
                None,
            )
            .with_detail(ImageDetail::Auto),
        ),
        PromptContent::Image(
            Image::from_url(
                MediaUrl::try_new(Arc::<str>::from("https://example.com/a.png")).unwrap(),
                None,
            )
            .with_detail(ImageDetail::Low),
        ),
        PromptContent::Audio(Audio::new("UklGRg==", "wav")),
        PromptContent::Audio(Audio::new("SUQzBAAAAAA=", "mp3")),
        PromptContent::Video(Video::new(
            MediaUrl::try_new(Arc::<str>::from("https://example.com/clip.mp4")).unwrap(),
        )),
        PromptContent::File(
            File::new().with_file_data("data:application/pdf;base64,JVBERi0=", "doc.pdf"),
        ),
        PromptContent::File(
            File::new().with_file_id(FileId::try_new(Arc::<str>::from("file_123")).unwrap()),
        ),
    ]));
    ctx.push(ConversationItem::Reasoning(ReasoningItem::from_anthropic(
        ThinkingBlock::new("Anthropic thought", Some("sig_123".to_owned())),
    )));
    ctx.push(ConversationItem::Reasoning(
        ReasoningItem::from_anthropic_redacted(RedactedThinkingBlock {
            data: "redacted_blob".to_owned(),
        }),
    ));
    ctx.push(ConversationItem::Reasoning(ReasoningItem::from_responses(
        ResponsesReasoningItem {
            id: "rs_1".to_owned(),
            summary: vec![SummaryTextContent::new("Summary 1")],
            content: vec![ReasoningTextContent::new("Detail 1")],
            encrypted_content: Some("enc_1".to_owned()),
            status: Some("completed".to_owned()),
        },
    )));
    ctx.push(ConversationItem::Assistant(
        make_assistant(vec![
            ContentBlock::text("Assistant part 1", None),
            // Illegal in Anthropic assistant role -> must be filtered cleanly
            ContentBlock::Image(Image::base64_png("iVBORw0KGgo=", None)),
            ContentBlock::File(File::new().with_file_data("plain", "a.txt")),
            ContentBlock::ToolResult(ToolCallResult {
                tool_use_id: call_1.clone(),
                content: vec![ToolExecOutput::text("should not leak into assistant", None)],
                is_error: None,
                cache_control: None,
            }),
            ContentBlock::Refusal(RefusalContent::new("Policy note")),
            ContentBlock::ToolUse(
                ToolUse::new(
                    call_1.clone(),
                    tool_read.clone(),
                    ToolInput::new(json!({"path": "a.rs"})),
                )
                .with_raw_arguments(r#"{"path":"a.rs"}"#),
            ),
            ContentBlock::ToolUse(ToolUse::new(
                call_2.clone(),
                tool_write,
                ToolInput::new(json!({"path": "b.rs"})),
            )),
        ])
        .with_provider_id(ProviderMessageId::try_new("srv_1".to_owned()).unwrap())
        .with_phase(AssistantPhase::Commentary),
    ));
    ctx.push(ConversationItem::ToolResult(ToolResultItem::ok_text(
        call_1,
        "fn main() {}",
    )));
    ctx.push(ConversationItem::ToolResult(ToolResultItem::with_outputs(
        call_2,
        vec![
            ToolExecOutput::text("written", None),
            ToolExecOutput::base64_image("iVBORw0KGgo=", ImageMediaType::Png, None),
            ToolExecOutput::File(
                File::new().with_file_data("data:application/pdf;base64,JVBERi0=", "out.pdf"),
            ),
        ],
        false,
    )));
    ctx.push(ConversationItem::Assistant(
        make_assistant(vec![ContentBlock::text("Partial step", None)])
            .with_phase(AssistantPhase::PartialAnswer),
    ));
    ctx.push(ConversationItem::Assistant(
        make_assistant(vec![ContentBlock::text("Final answer", None)])
            .with_phase(AssistantPhase::FinalAnswer),
    ));

    let tool_params_strict = json!({
        "type": "object",
        "properties": { "path": { "type": "string" } },
        "required": ["path"],
        "additionalProperties": false
    });
    let tool_loose = ToolName::try_new(Arc::<str>::from("loose_tool")).unwrap();
    let cc = CacheControl::ephemeral();
    let tools = [
        ToolDefinition::new(&tool_read, Some("Read file"), &tool_params_strict)
            .with_strict(true)
            .with_cache_control(&cc),
        ToolDefinition::new(&tool_loose, None, &tool_params_strict).with_strict(false),
    ];
    let hosted = [HostedTool::WebSearch, HostedTool::CodeExecution];
    let schema = json!({
        "type": "object",
        "properties": {
            "name": { "type": "string" },
            "age": { "type": ["integer", "null"] }
        },
        "required": ["name", "age"],
        "additionalProperties": false
    });
    let fmt_schema = OutputFormat::JsonSchema {
        name: schema_name("result_schema"),
        description: Some("Structured result"),
        schema: &schema,
        strict: true,
    };
    let stops = StopSequences::try_from_strs(&["</END>", "</STOP>"]).unwrap();

    let test_model = model_id("test-model");
    let reasoning_model = model_id("reasoning-model");
    let sonnet = model_id("claude-sonnet-4-6");
    let m = model_id("m");
    let gpt5 = model_id("gpt-5.4");

    // 1. All ToolChoice x parallel_tool_calls x stream across all 3 protocols
    for (idx, tc) in [
        ToolChoice::Auto,
        ToolChoice::Required,
        ToolChoice::None,
        ToolChoice::Function {
            name: tool_read.clone(),
        },
    ]
    .iter()
    .enumerate()
    {
        let tools_cfg =
            ToolsConfig::try_new(Some(&tools), &hosted, Some(tc), Some(idx % 2 == 0)).unwrap();
        let cfg = InferenceConfig::new(&test_model, max_tok(8192))
            .with_stream(idx % 2 == 0)
            .with_system(&sp)
            .with_tools(tools_cfg)
            .with_stop_sequences(stops)
            .with_output_format(&fmt_schema)
            .with_text_verbosity(TextVerbosity::Medium)
            .with_prompt_cache_key("ck_1")
            .with_store(false)
            .with_user_id("u_1");
        let req = SerializationRequest::new(&ctx, &cfg);

        let anth = validate_bytes(
            &v_anth_ga,
            &serialize_request(ApiProtocol::AnthropicMessages, &req).unwrap(),
            &format!("anth_tc_{idx}"),
        );
        assert_anthropic_semantic_invariants(&anth, &format!("anth_tc_{idx}"));
        assert_eq!(anth["tools"][0]["strict"], true);
        assert_eq!(anth["tools"][1]["strict"], false);
        assert!(anth.get("store").is_none());

        let chat = validate_bytes(
            &v_chat,
            &serialize_request(ApiProtocol::OpenAiChatCompletions, &req).unwrap(),
            &format!("chat_tc_{idx}"),
        );
        assert_eq!(chat["prompt_cache_key"], "ck_1");
        assert_eq!(chat["store"], false);
        assert!(chat["max_completion_tokens"].is_number());

        let resp = validate_bytes(
            &v_resp,
            &serialize_request(ApiProtocol::OpenAiResponses, &req).unwrap(),
            &format!("resp_tc_{idx}"),
        );
        assert_eq!(resp["store"], false);
    }

    // 2. All ReasoningEffort x ReasoningSummary pairs across all 3 protocols (zero protocol-specific config)
    for (idx, (effort, summary)) in [
        (ReasoningEffort::None, ReasoningSummary::None),
        (ReasoningEffort::Minimal, ReasoningSummary::Auto),
        (ReasoningEffort::Low, ReasoningSummary::Concise),
        (ReasoningEffort::Medium, ReasoningSummary::Detailed),
        (ReasoningEffort::High, ReasoningSummary::None),
        (ReasoningEffort::Xhigh, ReasoningSummary::Detailed),
        (ReasoningEffort::Max, ReasoningSummary::Concise),
    ]
    .iter()
    .enumerate()
    {
        let cfg = InferenceConfig::new(&reasoning_model, max_tok(32768))
            .with_system(&sp)
            .with_reasoning(ReasoningConfig::from_effort(*effort, Some(*summary)))
            .with_output_format(&fmt_schema);
        let req = SerializationRequest::new(&ctx, &cfg);
        let anth = validate_bytes(
            &v_anth_ga,
            &serialize_request(ApiProtocol::AnthropicMessages, &req).unwrap(),
            &format!("anth_reason_{idx}"),
        );
        assert_anthropic_semantic_invariants(&anth, &format!("anth_reason_{idx}"));
        if *effort == ReasoningEffort::None {
            assert_eq!(anth["thinking"]["type"], "disabled");
        } else {
            assert_eq!(anth["thinking"]["type"], "adaptive");
            let expected_display = if *summary == ReasoningSummary::None {
                "omitted"
            } else {
                "summarized"
            };
            assert_eq!(anth["thinking"]["display"], expected_display);
        }
        validate_bytes(
            &v_chat,
            &serialize_request(ApiProtocol::OpenAiChatCompletions, &req).unwrap(),
            &format!("chat_reason_{idx}"),
        );
        validate_bytes(
            &v_resp,
            &serialize_request(ApiProtocol::OpenAiResponses, &req).unwrap(),
            &format!("resp_reason_{idx}"),
        );
    }

    // 3. Manual thinking budget on Anthropic with summarized & omitted display
    for (summary, expected_display) in [
        (ReasoningSummary::Detailed, "summarized"),
        (ReasoningSummary::None, "omitted"),
    ] {
        let cfg = InferenceConfig::new(&sonnet, max_tok(16384))
            .with_reasoning(ReasoningConfig::budget(budget(4096), Some(summary)));
        let anth = validate_bytes(
            &v_anth_ga,
            &serialize_request(
                ApiProtocol::AnthropicMessages,
                &SerializationRequest::new(&ctx, &cfg),
            )
            .unwrap(),
            &format!("anth_budget_{expected_display}"),
        );
        assert_eq!(anth["thinking"]["type"], "enabled");
        assert_eq!(anth["thinking"]["budget_tokens"], 4096);
        assert_eq!(anth["thinking"]["display"], expected_display);
    }

    // 4. All unified ServiceTier variants across all 3 protocols
    for tier in [
        ServiceTier::Auto,
        ServiceTier::Standard,
        ServiceTier::Flex,
        ServiceTier::Priority,
        ServiceTier::Fast,
    ] {
        let cfg = InferenceConfig::new(&m, max_tok(2048)).with_service_tier(tier);
        let req = SerializationRequest::new(&ctx, &cfg);
        let anth = validate_bytes(
            &v_anth_ga,
            &serialize_request(ApiProtocol::AnthropicMessages, &req).unwrap(),
            &format!("anth_tier_{tier:?}"),
        );
        let chat = validate_bytes(
            &v_chat,
            &serialize_request(ApiProtocol::OpenAiChatCompletions, &req).unwrap(),
            &format!("chat_tier_{tier:?}"),
        );
        let resp = validate_bytes(
            &v_resp,
            &serialize_request(ApiProtocol::OpenAiResponses, &req).unwrap(),
            &format!("resp_tier_{tier:?}"),
        );
        match tier {
            ServiceTier::Fast => {
                assert_eq!(anth["speed"], "fast");
                assert!(anth.get("service_tier").is_none());
                assert_eq!(chat["service_tier"], "fast");
                assert_eq!(resp["service_tier"], "fast");
            }
            ServiceTier::Standard => {
                assert_eq!(anth["service_tier"], "standard_only");
                assert_eq!(chat["service_tier"], "default");
                assert_eq!(resp["service_tier"], "default");
            }
            _ => {}
        }
    }

    // 5. All OutputFormat & TextVerbosity variants
    let tools_spec = [ToolSpec {
        name: ToolName::try_new(Arc::<str>::from("ping")).unwrap(),
        description: None,
        parameters: json!({"type": "object"}),
    }];
    let fmt_text = OutputFormat::Text;
    let fmt_obj = OutputFormat::JsonObject;
    let fmt_loose = OutputFormat::JsonSchema {
        name: schema_name("loose"),
        description: None,
        schema: &schema,
        strict: false,
    };
    for verb in [
        TextVerbosity::Low,
        TextVerbosity::Medium,
        TextVerbosity::High,
    ] {
        let cfg = InferenceConfig::new(&m, max_tok(2048))
            .with_tools(ToolsConfig::from_custom(&tools_spec))
            .with_output_format(&fmt_text)
            .with_text_verbosity(verb);
        let req = SerializationRequest::new(&ctx, &cfg);
        validate_bytes(
            &v_anth_ga,
            &serialize_request(ApiProtocol::AnthropicMessages, &req).unwrap(),
            &format!("anth_text_{verb:?}"),
        );
        validate_bytes(
            &v_chat,
            &serialize_request(ApiProtocol::OpenAiChatCompletions, &req).unwrap(),
            &format!("chat_text_{verb:?}"),
        );
        validate_bytes(
            &v_resp,
            &serialize_request(ApiProtocol::OpenAiResponses, &req).unwrap(),
            &format!("resp_text_{verb:?}"),
        );
    }
    let cfg_obj = InferenceConfig::new(&m, max_tok(2048)).with_output_format(&fmt_obj);
    let req_obj = SerializationRequest::new(&ctx, &cfg_obj);
    assert!(serialize_request(ApiProtocol::AnthropicMessages, &req_obj).is_err());
    validate_bytes(
        &v_chat,
        &serialize_request(ApiProtocol::OpenAiChatCompletions, &req_obj).unwrap(),
        "chat_json_object",
    );
    validate_bytes(
        &v_resp,
        &serialize_request(ApiProtocol::OpenAiResponses, &req_obj).unwrap(),
        "resp_json_object",
    );

    let cfg_loose = InferenceConfig::new(&m, max_tok(2048)).with_output_format(&fmt_loose);
    let req_loose = SerializationRequest::new(&ctx, &cfg_loose);
    validate_bytes(
        &v_chat,
        &serialize_request(ApiProtocol::OpenAiChatCompletions, &req_loose).unwrap(),
        "chat_loose_schema",
    );
    validate_bytes(
        &v_resp,
        &serialize_request(ApiProtocol::OpenAiResponses, &req_loose).unwrap(),
        "resp_loose_schema",
    );

    // 6. Derived modes: Anthropic Beta Compact, Responses Compact, CompactTrigger, WebSocket, Codex, Chat audio ref
    let cfg_base = InferenceConfig::new(&gpt5, max_tok(4096)).with_system(&sp);
    let req_base = SerializationRequest::new(&ctx, &cfg_base);
    validate_bytes(
        &v_anth_beta,
        &serialize_request(
            ApiProtocol::AnthropicMessages,
            &req_base.with_mode(RequestMode::Compact),
        )
        .unwrap(),
        "anth_beta_compact",
    );
    validate_bytes(
        &v_resp_compact,
        &serialize_request(
            ApiProtocol::OpenAiResponses,
            &req_base.with_mode(RequestMode::Compact),
        )
        .unwrap(),
        "resp_compact",
    );
    validate_bytes(
        &v_resp,
        &serialize_request(
            ApiProtocol::OpenAiResponses,
            &req_base.with_mode(RequestMode::CompactTrigger),
        )
        .unwrap(),
        "resp_compact_trigger",
    );
    let ws = WebSocketFrame {
        delta_items: &ctx.conversations()[2..3],
        previous_response_id: Some("resp_prev_1"),
        metadata: Some(WebSocketMetadata {
            session_id: "s1",
            thread_id: "t1",
            turn_state: Some("ts1"),
        }),
    };
    validate_bytes(
        &v_resp_ws,
        &serialize_request(
            ApiProtocol::OpenAiResponses,
            &req_base.with_mode(RequestMode::WebSocket(ws)),
        )
        .unwrap(),
        "resp_ws_create",
    );

    let mut ctx_audio_ref = Context::new();
    ctx_audio_ref.push(make_user(vec![PromptContent::text("hi")]));
    ctx_audio_ref.push(ConversationItem::Assistant(
        make_assistant(vec![ContentBlock::text("hello", None)]).with_audio(AudioReference {
            id: Arc::from("audio_id_1"),
            expires_at: None,
            transcript: None,
        }),
    ));
    validate_bytes(
        &v_chat,
        &serialize_request(
            ApiProtocol::OpenAiChatCompletions,
            &SerializationRequest::new(&ctx_audio_ref, &cfg_base),
        )
        .unwrap(),
        "chat_audio_ref",
    );
}

#[test]
fn all_30_responses_output_items_and_24_tool_calls_validate_against_official_schema() {
    let v_resp = compile_schema(SCHEMA_OPENAI_RESPONSES);

    let all_output_items = vec![
        OutputItem::Compaction(CompactionOutputItem {
            id: Some("cmp_1".to_owned()),
            encrypted_content: "enc_cmp".to_owned(),
            created_by: Some("server_strip_me".to_owned()),
        }),
        OutputItem::Message(OutputMessageItem {
            id: "msg_1".to_owned(),
            phase: Some(AssistantPhase::PartialAnswer),
            role: None,
            content: vec![OutputContent::OutputText {
                text: "hello".to_owned(),
                annotations: Vec::new(),
                logprobs: Vec::new(),
            }],
            status: None,
        }),
        OutputItem::FunctionCall(FunctionCallItem {
            id: Some("fc_1".to_owned()),
            call_id: Some("call_fc_1".to_owned()),
            name: Some("read_file".to_owned()),
            arguments: Some("{}".to_owned()),
            status: Some("completed".to_owned()),
            is_async: None,
            caller: None,
            namespace: None,
        }),
        OutputItem::FunctionCallOutput(FunctionCallOutputItem {
            id: Some("fco_1".to_owned()),
            call_id: Some("call_fc_1".to_owned()),
            output: Some(ToolCallOutputContent::Text("ok".to_owned())),
            status: Some("completed".to_owned()),
            caller: None,
            created_by: Some("server_strip_me".to_owned()),
            name: None,
            namespace: None,
        }),
        OutputItem::Reasoning(ResponsesReasoningItem {
            id: "rs_all_1".to_owned(),
            summary: vec![SummaryTextContent::new("sum")],
            content: vec![ReasoningTextContent::new("detail")],
            encrypted_content: Some("enc_rs".to_owned()),
            status: Some("completed".to_owned()),
        }),
        OutputItem::WebSearchCall(WebSearchToolCall {
            id: "ws_1".to_owned(),
            status: None,
            action: None,
        }),
        OutputItem::FileSearchCall(FileSearchToolCall {
            id: "fs_1".to_owned(),
            queries: vec!["rust".to_owned()],
            status: None,
            results: None,
        }),
        OutputItem::ComputerCall(ComputerToolCall {
            id: "cc_1".to_owned(),
            call_id: "call_cc_1".to_owned(),
            pending_safety_checks: Vec::new(),
            status: None,
            action: Some(ComputerAction::Click {
                button: MouseButton::Left,
                x: 10,
                y: 20,
                keys: None,
            }),
            actions: None,
        }),
        OutputItem::ComputerCallOutput(ComputerToolCallOutput {
            id: "cco_1".to_owned(),
            call_id: "call_cc_1".to_owned(),
            output: ComputerScreenshot {
                ty: None,
                file_id: Some("file_ss_1".to_owned()),
                image_url: None,
            },
            status: Some("completed".to_owned()),
            acknowledged_safety_checks: None,
            created_by: Some("server_strip_me".to_owned()),
        }),
        OutputItem::CodeInterpreterCall(CodeInterpreterToolCall {
            id: "ci_1".to_owned(),
            code: Some("print(1)".to_owned()),
            container_id: Some("cntr_1".to_owned()),
            outputs: None,
            status: None,
        }),
        OutputItem::ImageGenerationCall(ImageGenerationToolCall {
            id: "ig_1".to_owned(),
            result: None,
            status: None,
            action: None,
            background: None,
            error: None,
            output_format: None,
            quality: None,
            revised_prompt: None,
            size: None,
            svg_usage: None,
        }),
        OutputItem::LocalShellCall(LocalShellToolCall {
            id: "lsc_1".to_owned(),
            action: LocalShellAction {
                ty: None,
                command: vec!["ls".to_owned()],
                env: BTreeMap::new(),
                timeout_ms: None,
                user: None,
                working_directory: None,
            },
            call_id: "call_lsc_1".to_owned(),
            status: None,
        }),
        OutputItem::LocalShellCallOutput(LocalShellToolCallOutput {
            id: "lsco_1".to_owned(),
            output: "ok".to_owned(),
            status: Some("completed".to_owned()),
        }),
        OutputItem::ShellCall(ShellToolCall {
            id: "sc_1".to_owned(),
            action: ShellAction {
                commands: vec!["pwd".to_owned()],
                max_output_length: None,
                timeout_ms: None,
            },
            call_id: "call_sc_1".to_owned(),
            environment: Some(ShellEnvironment::Local),
            status: Some("completed".to_owned()),
            caller: None,
            created_by: Some("server_strip_me".to_owned()),
        }),
        OutputItem::ShellCallOutput(ShellToolCallOutput {
            id: "sco_1".to_owned(),
            call_id: "call_sc_1".to_owned(),
            max_output_length: None,
            output: vec![ShellOutputChunk {
                outcome: ShellOutcome::Exit { exit_code: 0 },
                stderr: String::new(),
                stdout: "/tmp\n".to_owned(),
                created_by: Some("server_strip_me".to_owned()),
            }],
            status: Some("completed".to_owned()),
            caller: None,
            created_by: Some("server_strip_me".to_owned()),
        }),
        OutputItem::ApplyPatchCall(ApplyPatchToolCall {
            id: "ap_1".to_owned(),
            call_id: "call_ap_1".to_owned(),
            operation: ApplyPatchOperation::DeleteFile {
                path: "tmp.txt".to_owned(),
            },
            status: None,
            caller: None,
            created_by: Some("server_strip_me".to_owned()),
        }),
        OutputItem::ApplyPatchCallOutput(ApplyPatchToolCallOutput {
            id: "apo_1".to_owned(),
            call_id: "call_ap_1".to_owned(),
            status: None,
            output: Some("deleted".to_owned()),
            caller: None,
            created_by: Some("server_strip_me".to_owned()),
        }),
        OutputItem::McpCall(McpToolCall {
            id: "mcp_1".to_owned(),
            arguments: "{}".to_owned(),
            name: "list".to_owned(),
            server_label: "srv".to_owned(),
            approval_request_id: None,
            error: None,
            output: Some("[]".to_owned()),
            status: Some("completed".to_owned()),
        }),
        OutputItem::McpListTools(McpListTools {
            id: "mlt_1".to_owned(),
            server_label: "srv".to_owned(),
            tools: Vec::new(),
            error: None,
        }),
        OutputItem::McpApprovalRequest(McpApprovalRequest {
            id: "mar_1".to_owned(),
            arguments: "{}".to_owned(),
            name: "list".to_owned(),
            server_label: "srv".to_owned(),
        }),
        OutputItem::McpApprovalResponse(McpApprovalResponse {
            id: "maresp_1".to_owned(),
            approval_request_id: "mar_1".to_owned(),
            approve: true,
            reason: None,
        }),
        OutputItem::CustomToolCall(CustomToolCall {
            id: Some("ct_1".to_owned()),
            call_id: "call_ct_1".to_owned(),
            input: "q".to_owned(),
            name: "custom_fn".to_owned(),
            is_async: None,
            caller: None,
            namespace: None,
        }),
        OutputItem::CustomToolCallOutput(CustomToolCallOutput {
            id: Some("cto_1".to_owned()),
            call_id: "call_ct_1".to_owned(),
            output: ToolCallOutputContent::Text("res".to_owned()),
            status: Some("completed_strip_me".to_owned()),
            caller: None,
            created_by: Some("server_strip_me".to_owned()),
        }),
        OutputItem::Program(ProgramCall {
            id: "prg_1".to_owned(),
            call_id: "call_prg_1".to_owned(),
            code: "1+1".to_owned(),
            fingerprint: "fp_1".to_owned(),
        }),
        OutputItem::ProgramOutput(ProgramOutput {
            id: "prgo_1".to_owned(),
            call_id: "call_prg_1".to_owned(),
            result: "2".to_owned(),
            status: None,
        }),
        OutputItem::ToolSearchCall(ToolSearchCall {
            id: "tsc_1".to_owned(),
            arguments: json!({"query": "files"}),
            call_id: Some("call_tsc_1".to_owned()),
            execution: ToolSearchExecution::Server,
            status: Some("completed".to_owned()),
            created_by: Some("server_strip_me".to_owned()),
        }),
        OutputItem::ToolSearchOutput(ToolSearchOutput {
            id: "tso_1".to_owned(),
            call_id: Some("call_tsc_1".to_owned()),
            execution: ToolSearchExecution::Server,
            status: Some("completed".to_owned()),
            tools: Vec::new(),
            created_by: Some("server_strip_me".to_owned()),
        }),
        OutputItem::AdditionalTools(AdditionalToolsItem {
            id: "at_1".to_owned(),
            role: "developer".to_owned(),
            tools: Vec::new(),
        }),
        // Non-ResponseInputItem internal items -> must be filtered cleanly
        OutputItem::AgentMessage(AgentMessageItem {
            id: "am_1".to_owned(),
            author: "a".to_owned(),
            content: vec![AgentMessageContent::Text {
                text: "hi".to_owned(),
            }],
            recipient: "b".to_owned(),
            agent: Some(AgentInfo {
                agent_name: "sub".to_owned(),
            }),
        }),
        OutputItem::MultiAgentCall(MultiAgentCall {
            id: "mac_1".to_owned(),
            action: MultiAgentAction::ListAgents,
            arguments: "{}".to_owned(),
            call_id: "call_mac_1".to_owned(),
            agent: None,
        }),
        OutputItem::MultiAgentCallOutput(MultiAgentCallOutput {
            id: "maco_1".to_owned(),
            action: MultiAgentAction::ListAgents,
            call_id: "call_mac_1".to_owned(),
            output: Vec::new(),
            agent: None,
        }),
        OutputItem::Unknown,
    ];

    let all_backend_calls: Vec<ResponsesToolCall> = vec![
        ResponsesToolCall::WebSearchCall(WebSearchToolCall {
            id: "b_ws".to_owned(),
            status: None,
            action: Some(WebSearchAction::FindInPage {
                pattern: "fn".to_owned(),
                url: "https://example.com".to_owned(),
            }),
        }),
        ResponsesToolCall::FileSearchCall(FileSearchToolCall {
            id: "b_fs".to_owned(),
            queries: vec!["q".to_owned()],
            status: None,
            results: None,
        }),
        ResponsesToolCall::ComputerCall(ComputerToolCall {
            id: "b_cc".to_owned(),
            call_id: "b_call_cc".to_owned(),
            pending_safety_checks: Vec::new(),
            status: None,
            action: Some(ComputerAction::Wait),
            actions: None,
        }),
        ResponsesToolCall::ComputerCallOutput(ComputerToolCallOutput {
            id: "b_cco".to_owned(),
            call_id: "b_call_cc".to_owned(),
            output: ComputerScreenshot {
                ty: None,
                file_id: None,
                image_url: Some("https://example.com/s.png".to_owned()),
            },
            status: None,
            acknowledged_safety_checks: None,
            created_by: Some("strip".to_owned()),
        }),
        ResponsesToolCall::CodeInterpreterCall(CodeInterpreterToolCall {
            id: "b_ci".to_owned(),
            code: None,
            container_id: None,
            outputs: Some(vec![CodeInterpreterOutput::Logs {
                logs: "ok".to_owned(),
            }]),
            status: None,
        }),
        ResponsesToolCall::ImageGenerationCall(ImageGenerationToolCall {
            id: "b_ig".to_owned(),
            result: None,
            status: None,
            action: None,
            background: None,
            error: None,
            output_format: None,
            quality: None,
            revised_prompt: None,
            size: None,
            svg_usage: None,
        }),
        ResponsesToolCall::LocalShellCall(LocalShellToolCall {
            id: "b_lsc".to_owned(),
            action: LocalShellAction {
                ty: None,
                command: vec!["echo".to_owned()],
                env: BTreeMap::new(),
                timeout_ms: None,
                user: None,
                working_directory: None,
            },
            call_id: "b_call_lsc".to_owned(),
            status: None,
        }),
        ResponsesToolCall::LocalShellCallOutput(LocalShellToolCallOutput {
            id: "b_lsco".to_owned(),
            output: String::new(),
            status: None,
        }),
        ResponsesToolCall::ShellCall(ShellToolCall {
            id: "b_sc".to_owned(),
            action: ShellAction {
                commands: vec!["id".to_owned()],
                max_output_length: None,
                timeout_ms: None,
            },
            call_id: "b_call_sc".to_owned(),
            environment: None,
            status: None,
            caller: None,
            created_by: Some("strip".to_owned()),
        }),
        ResponsesToolCall::ShellCallOutput(ShellToolCallOutput {
            id: "b_sco".to_owned(),
            call_id: "b_call_sc".to_owned(),
            max_output_length: None,
            output: Vec::new(),
            status: None,
            caller: None,
            created_by: Some("strip".to_owned()),
        }),
        ResponsesToolCall::ApplyPatchCall(ApplyPatchToolCall {
            id: "b_ap".to_owned(),
            call_id: "b_call_ap".to_owned(),
            operation: ApplyPatchOperation::CreateFile {
                diff: "+hi".to_owned(),
                path: "a.txt".to_owned(),
            },
            status: None,
            caller: None,
            created_by: Some("strip".to_owned()),
        }),
        ResponsesToolCall::ApplyPatchCallOutput(ApplyPatchToolCallOutput {
            id: "b_apo".to_owned(),
            call_id: "b_call_ap".to_owned(),
            status: None,
            output: None,
            caller: None,
            created_by: Some("strip".to_owned()),
        }),
        ResponsesToolCall::McpCall(McpToolCall {
            id: "b_mcp".to_owned(),
            arguments: "{}".to_owned(),
            name: "ping".to_owned(),
            server_label: "s".to_owned(),
            approval_request_id: None,
            error: None,
            output: None,
            status: None,
        }),
        ResponsesToolCall::McpListTools(McpListTools {
            id: "b_mlt".to_owned(),
            server_label: "s".to_owned(),
            tools: Vec::new(),
            error: None,
        }),
        ResponsesToolCall::McpApprovalRequest(McpApprovalRequest {
            id: "b_mar".to_owned(),
            arguments: "{}".to_owned(),
            name: "ping".to_owned(),
            server_label: "s".to_owned(),
        }),
        ResponsesToolCall::McpApprovalResponse(McpApprovalResponse {
            id: "b_maresp".to_owned(),
            approval_request_id: "b_mar".to_owned(),
            approve: false,
            reason: Some("no".to_owned()),
        }),
        ResponsesToolCall::CustomToolCall(CustomToolCall {
            id: None,
            call_id: "b_call_ct".to_owned(),
            input: "x".to_owned(),
            name: "custom".to_owned(),
            is_async: None,
            caller: None,
            namespace: None,
        }),
        ResponsesToolCall::CustomToolCallOutput(CustomToolCallOutput {
            id: None,
            call_id: "b_call_ct".to_owned(),
            output: ToolCallOutputContent::Text("y".to_owned()),
            status: Some("strip".to_owned()),
            caller: None,
            created_by: Some("strip".to_owned()),
        }),
        ResponsesToolCall::Program(ProgramCall {
            id: "b_prg".to_owned(),
            call_id: "b_call_prg".to_owned(),
            code: "2+2".to_owned(),
            fingerprint: "fp_2".to_owned(),
        }),
        ResponsesToolCall::ProgramOutput(ProgramOutput {
            id: "b_prgo".to_owned(),
            call_id: "b_call_prg".to_owned(),
            result: "4".to_owned(),
            status: None,
        }),
        ResponsesToolCall::ToolSearchCall(ToolSearchCall {
            id: "b_tsc".to_owned(),
            arguments: json!({}),
            call_id: None,
            execution: ToolSearchExecution::Client,
            status: None,
            created_by: Some("strip".to_owned()),
        }),
        ResponsesToolCall::ToolSearchOutput(ToolSearchOutput {
            id: "b_tso".to_owned(),
            call_id: None,
            execution: ToolSearchExecution::Client,
            status: None,
            tools: Vec::new(),
            created_by: Some("strip".to_owned()),
        }),
        // Filtered non-ResponseInputItem variants
        ResponsesToolCall::MultiAgentCall(MultiAgentCall {
            id: "b_mac".to_owned(),
            action: MultiAgentAction::ListAgents,
            arguments: "{}".to_owned(),
            call_id: "b_call_mac".to_owned(),
            agent: None,
        }),
        ResponsesToolCall::MultiAgentCallOutput(MultiAgentCallOutput {
            id: "b_maco".to_owned(),
            action: MultiAgentAction::ListAgents,
            call_id: "b_call_mac".to_owned(),
            output: Vec::new(),
            agent: None,
        }),
    ];

    let mut ctx = Context::new();
    ctx.push(ConversationItem::ResponsesOutput(
        ResponsesOutputHistory::new(all_output_items, Vec::new()),
    ));
    for call in all_backend_calls {
        ctx.push(ConversationItem::BackendToolCall(BackendToolCallItem::new(
            BackendToolKind::Responses {
                call: Box::new(call),
            },
        )));
    }

    let gpt5 = model_id("gpt-5.4");
    let cfg = InferenceConfig::new(&gpt5, max_tok(4096));
    let val = validate_bytes(
        &v_resp,
        &serialize_request(
            ApiProtocol::OpenAiResponses,
            &SerializationRequest::new(&ctx, &cfg),
        )
        .unwrap(),
        "responses_all_30_output_and_24_backend_calls",
    );
    // 28 valid OutputItems + 22 valid ResponsesToolCalls = 50 items (AgentMessage/MultiAgent*/Unknown filtered)
    assert_eq!(val["input"].as_array().unwrap().len(), 50);
    let sco = val["input"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["id"] == "sco_1")
        .unwrap();
    assert!(sco.get("created_by").is_none());
    assert!(sco["output"][0].get("created_by").is_none());
}

#[test]
fn all_19_anthropic_messages_content_blocks_validate_against_official_beta_schema() {
    let v_anth_beta = compile_schema(SCHEMA_ANTHROPIC_BETA);

    let all_blocks = vec![
        MessagesContentBlock::Text(TextBlock {
            text: "hello".to_owned(),
            citations: None,
            cache_control: None,
        }),
        // Illegal in assistant role -> must be filtered out!
        MessagesContentBlock::Image(ImageBlock {
            source: AnthImageSource::Url {
                url: "https://example.com/a.png".to_owned(),
            },
            cache_control: None,
        }),
        MessagesContentBlock::Thinking(ThinkingBlock::new("plan", Some("sig_1".to_owned()))),
        MessagesContentBlock::RedactedThinking(RedactedThinkingBlock::new("opaque")),
        MessagesContentBlock::ToolUse(ToolUseBlock {
            id: "tu_1".to_owned(),
            input: json!({"k": "v"}),
            name: "read_file".to_owned(),
            caller: None,
            toolset_name: None,
            cache_control: None,
        }),
        MessagesContentBlock::ServerToolUse(ServerToolUseBlock {
            id: "stu_1".to_owned(),
            input: json!({"query": "rust"}),
            name: "web_search".to_owned(),
            caller: None,
            cache_control: None,
        }),
        MessagesContentBlock::WebSearchToolResult(WebSearchToolResultBlock {
            tool_use_id: "stu_1".to_owned(),
            content: WebSearchToolResultContent::Results(vec![WebSearchResultBlock {
                ty: Some("web_search_result".to_owned()),
                encrypted_content: "enc".to_owned(),
                title: "Rust".to_owned(),
                url: "https://rust-lang.org".to_owned(),
                page_age: None,
            }]),
            caller: None,
            cache_control: None,
        }),
        MessagesContentBlock::WebFetchToolResult(WebFetchToolResultBlock {
            tool_use_id: "stu_2".to_owned(),
            content: WebFetchToolResultContent::Result(WebFetchBlock {
                content: DocumentBlock {
                    ty: Some("document".to_owned()),
                    citations: None,
                    source: DocumentSource::Text {
                        data: "body".to_owned(),
                        media_type: "text/plain".to_owned(),
                    },
                    title: Some("doc".to_owned()),
                },
                url: "https://example.com".to_owned(),
                retrieved_at: None,
            }),
            caller: None,
            cache_control: None,
        }),
        MessagesContentBlock::CodeExecutionToolResult(CodeExecutionToolResultBlock {
            tool_use_id: "stu_3".to_owned(),
            content: CodeExecutionToolResultContent::Result(CodeExecutionResultBlock {
                content: vec![CodeExecutionOutputBlock {
                    ty: Some("code_execution_output".to_owned()),
                    file_id: "file_1".to_owned(),
                }],
                return_code: 0,
                stderr: String::new(),
                stdout: "ok".to_owned(),
            }),
            cache_control: None,
        }),
        MessagesContentBlock::BashCodeExecutionToolResult(BashCodeExecutionToolResultBlock {
            tool_use_id: "stu_4".to_owned(),
            content: BashCodeExecutionToolResultContent::Result(BashCodeExecutionResultBlock {
                content: vec![BashCodeExecutionOutputBlock {
                    ty: Some("bash_code_execution_output".to_owned()),
                    file_id: "file_2".to_owned(),
                }],
                return_code: 0,
                stderr: String::new(),
                stdout: "ok".to_owned(),
            }),
            cache_control: None,
        }),
        MessagesContentBlock::TextEditorCodeExecutionToolResult(
            TextEditorCodeExecutionToolResultBlock {
                tool_use_id: "stu_5".to_owned(),
                content: TextEditorCodeExecutionToolResultContent::CreateResult(
                    TextEditorCodeExecutionCreateResultBlock {
                        is_file_update: false,
                    },
                ),
                cache_control: None,
            },
        ),
        MessagesContentBlock::ToolSearchToolResult(ToolSearchToolResultBlock {
            tool_use_id: "stu_6".to_owned(),
            content: ToolSearchToolResultContent::Result(ToolSearchToolSearchResultBlock {
                tool_references: vec![ToolReferenceBlock {
                    ty: Some("tool_reference".to_owned()),
                    tool_name: "read_file".to_owned(),
                }],
            }),
            cache_control: None,
        }),
        MessagesContentBlock::ContainerUpload(ContainerUploadBlock {
            file_id: "file_up_1".to_owned(),
            cache_control: None,
        }),
        MessagesContentBlock::AdvisorToolResult(AdvisorToolResultBlock {
            tool_use_id: "stu_7".to_owned(),
            content: AdvisorToolResultContent::Result(AdvisorResultBlock {
                stop_reason: None,
                text: "advice".to_owned(),
            }),
            cache_control: None,
        }),
        MessagesContentBlock::McpToolUse(McpToolUseBlock {
            id: "mtu_1".to_owned(),
            input: json!({}),
            name: "ping".to_owned(),
            server_name: "srv".to_owned(),
            cache_control: None,
        }),
        MessagesContentBlock::McpToolResult(McpToolResultBlock {
            content: McpToolResultContent::Text("pong".to_owned()),
            is_error: false,
            tool_use_id: "mtu_1".to_owned(),
            cache_control: None,
        }),
        MessagesContentBlock::McpToolListing(McpToolListingBlock {
            mcp_server_name: "srv".to_owned(),
            tools: vec![McpToolDefinition {
                input_schema: json!({"type": "object"}),
                name: "ping".to_owned(),
                description: None,
            }],
        }),
        MessagesContentBlock::Compaction(AnthropicCompactionBlock {
            content: Some("summary".to_owned()),
            encrypted_content: Some("enc".to_owned()),
            signature: Some("sig".to_owned()),
            tool_changes: None,
        }),
        MessagesContentBlock::Fallback(FallbackBlock {
            from: FallbackInfo {
                model: "claude-opus-4-6".to_owned(),
            },
            to: FallbackInfo {
                model: "claude-sonnet-4-6".to_owned(),
            },
            trigger: FallbackRefusalTrigger {
                ty: "refusal".to_owned(),
                category: None,
            },
        }),
        MessagesContentBlock::Unknown,
    ];

    let mut ctx = Context::new();
    ctx.push(make_user(vec![PromptContent::text("continue")]));
    ctx.push(ConversationItem::Assistant(
        make_assistant(Vec::new()).with_messages_content(all_blocks),
    ));
    let sonnet = model_id("claude-sonnet-4-6");
    let ep_anth = endpoint_url("https://api.anthropic.com");
    let cfg = InferenceConfig::new(&sonnet, max_tok(4096)).with_endpoint_url(&ep_anth);
    let val = validate_bytes(
        &v_anth_beta,
        &serialize_request(
            ApiProtocol::AnthropicMessages,
            &SerializationRequest::new(&ctx, &cfg),
        )
        .unwrap(),
        "anthropic_all_19_beta_blocks",
    );
    assert_anthropic_semantic_invariants(&val, "anthropic_all_19_beta_blocks");
    // 18 valid blocks (Image + Unknown filtered out)
    assert_eq!(val["messages"][1]["content"].as_array().unwrap().len(), 18);

    // Also test embedded native Anthropic Compaction block inside AssistantItem
    let mut ctx_cmp = Context::new();
    ctx_cmp.push(ConversationItem::Compaction(CompactionItem::native(
        NativeCompaction::anthropic(
            CompactionOrigin::new(
                ApiProtocol::AnthropicMessages,
                EndpointUrl::try_new(Arc::<str>::from("https://api.anthropic.com")).unwrap(),
                ModelId::try_new(Arc::<str>::from("claude-sonnet-4-6")).unwrap(),
            ),
            AnthropicCompactionBlock {
                content: Some("compacted".to_owned()),
                encrypted_content: Some("enc_c".to_owned()),
                signature: Some("sig_c".to_owned()),
                tool_changes: None,
            },
        ),
        None,
        None,
    )));
    ctx_cmp.push(make_user(vec![PromptContent::text("next")]));
    validate_bytes(
        &v_anth_beta,
        &serialize_request(
            ApiProtocol::AnthropicMessages,
            &SerializationRequest::new(&ctx_cmp, &cfg),
        )
        .unwrap(),
        "anthropic_beta_compaction_item",
    );
}

#[test]
fn semantic_rejections_and_cross_protocol_invariants() {
    let v_anth_ga = compile_schema(SCHEMA_ANTHROPIC_GA);
    let v_chat = compile_schema(SCHEMA_OPENAI_CHAT);
    let v_resp = compile_schema(SCHEMA_OPENAI_RESPONSES);

    // 1. Empty context rejected upfront (0 bytes written to streaming writer) on Anthropic and Chat
    let m = model_id("m");
    let gpt5 = model_id("gpt-5.4");
    let unified = model_id("unified-model");
    let sonnet = model_id("claude-sonnet-4-6");
    let empty_ctx = Context::new();
    let cfg = InferenceConfig::new(&m, max_tok(1024));
    let empty_req = SerializationRequest::new(&empty_ctx, &cfg);
    for proto in [
        ApiProtocol::AnthropicMessages,
        ApiProtocol::OpenAiChatCompletions,
    ] {
        let mut sink = Vec::new();
        assert!(serialize_request_to_writer(proto, &empty_req, &mut sink).is_err());
        assert!(
            sink.is_empty(),
            "{proto:?} emitted partial JSON on empty context"
        );
    }

    // 2. Chat rejects > 4 stop sequences and unsupported audio formats
    let mut ctx_user = Context::new();
    ctx_user.push(make_user(vec![PromptContent::text("hi")]));
    let five_stops = StopSequences::try_from_strs(&["1", "2", "3", "4", "5"]).unwrap();
    let cfg_stops = InferenceConfig::new(&gpt5, max_tok(1024)).with_stop_sequences(five_stops);
    assert!(
        serialize_request(
            ApiProtocol::OpenAiChatCompletions,
            &SerializationRequest::new(&ctx_user, &cfg_stops),
        )
        .is_err()
    );

    let mut ctx_bad_audio = Context::new();
    ctx_bad_audio.push(make_user(vec![PromptContent::Audio(Audio::new(
        "AAAA", "ogg",
    ))]));
    assert!(
        serialize_request(
            ApiProtocol::OpenAiChatCompletions,
            &SerializationRequest::new(&ctx_bad_audio, &cfg),
        )
        .is_err()
    );

    // 3. Domain invariants rejected at type construction boundary (no invalid states representable)
    let tc_req = ToolChoice::Required;
    assert_eq!(
        ToolsConfig::try_new(None, &[], Some(&tc_req), None).unwrap_err(),
        ConfigError::ForcedToolChoiceWithoutTools
    );
    assert_eq!(
        StopSequences::try_from_strs(&[]).unwrap_err(),
        ConfigError::EmptyStopSequences
    );
    assert_eq!(
        StopSequences::try_from_strs(&["END", ""]).unwrap_err(),
        ConfigError::EmptyStopSequences
    );
    assert_eq!(
        SchemaName::try_new("bad name!").unwrap_err(),
        ConfigError::InvalidSchemaName
    );
    assert!(MaxOutputTokens::try_new(0).is_err());
    assert!(ThinkingBudget::try_new(512).is_err());
    assert!(Temperature::try_new(f64::NAN).is_err());
    assert!(Temperature::try_new(2.5).is_err());
    assert!(TopP::try_new(1.5).is_err());

    // 4. Unified sampling params: Anthropic omits them per 2026-10-21 GA schema while OpenAI protocols emit them
    let cfg_samp = InferenceConfig::new(&unified, max_tok(2048))
        .with_temperature(temp(0.3))
        .with_top_p(top_p(0.9));
    let req_samp = SerializationRequest::new(&ctx_user, &cfg_samp);
    let anth_val = validate_bytes(
        &v_anth_ga,
        &serialize_request(ApiProtocol::AnthropicMessages, &req_samp).unwrap(),
        "anthropic_no_sampling",
    );
    assert!(anth_val.get("temperature").is_none());
    assert!(anth_val.get("top_p").is_none());

    let chat_val = validate_bytes(
        &v_chat,
        &serialize_request(ApiProtocol::OpenAiChatCompletions, &req_samp).unwrap(),
        "chat_with_sampling",
    );
    assert_eq!(chat_val["temperature"], 0.3);
    assert_eq!(chat_val["top_p"], 0.9);

    let resp_val = validate_bytes(
        &v_resp,
        &serialize_request(ApiProtocol::OpenAiResponses, &req_samp).unwrap(),
        "resp_with_sampling",
    );
    assert_eq!(resp_val["temperature"], 0.3);
    assert_eq!(resp_val["top_p"], 0.9);

    // 5. parallel_tool_calls: false without explicit tool_choice still enforces disable_parallel_tool_use on Anthropic
    let tools = [ToolSpec {
        name: ToolName::try_new(Arc::<str>::from("ping")).unwrap(),
        description: None,
        parameters: json!({"type": "object"}),
    }];
    let tools_no_par = ToolsConfig::try_new(Some(&tools), &[], None, Some(false)).unwrap();
    let cfg_no_par = InferenceConfig::new(&sonnet, max_tok(2048)).with_tools(tools_no_par);
    let no_par_val = validate_bytes(
        &v_anth_ga,
        &serialize_request(
            ApiProtocol::AnthropicMessages,
            &SerializationRequest::new(&ctx_user, &cfg_no_par),
        )
        .unwrap(),
        "anthropic_disable_parallel_default_auto",
    );
    assert_eq!(no_par_val["tool_choice"]["type"], "auto");
    assert_eq!(no_par_val["tool_choice"]["disable_parallel_tool_use"], true);

    // 6. Assistant with ONLY illegal blocks (e.g., Image) produces no empty assistant message on Anthropic
    let mut ctx_only_img = Context::new();
    ctx_only_img.push(make_user(vec![PromptContent::text("hi")]));
    ctx_only_img.push(ConversationItem::Assistant(make_assistant(vec![
        ContentBlock::Image(Image::base64_png("iVBORw0KGgo=", None)),
    ])));
    let img_val = validate_bytes(
        &v_anth_ga,
        &serialize_request(
            ApiProtocol::AnthropicMessages,
            &SerializationRequest::new(&ctx_only_img, &cfg),
        )
        .unwrap(),
        "anthropic_skip_image_only_assistant",
    );
    assert_eq!(img_val["messages"].as_array().unwrap().len(), 1);
    assert_anthropic_semantic_invariants(&img_val, "anthropic_skip_image_only_assistant");
}
