#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::str_to_string,
    clippy::string_slice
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
use std::{env, fs};

use aelita_protocol_serialization::anthropic_types::types::input::{
    MessageContent, MessageParam, SystemMessageContent,
};
use aelita_protocol_serialization::anthropic_types::types::request::{
    JsonOutputFormat, JsonOutputFormatType, Metadata, OutputConfig, RequestSpeed,
};
use aelita_protocol_serialization::anthropic_types::types::tools::{
    BuiltInTool as AnthropicBuiltInTool, Tool as AnthropicTool,
};
use aelita_protocol_serialization::openai_chat_completions_types::input::{
    AssistantContentPart, AssistantMessageContent, AssistantMessageParam,
    ChatCompletionMessageParam, RefusalContentPart, TextContentPart,
};
use aelita_protocol::openai::utils::WireNumber;
use aelita_protocol_serialization::openai_chat_completions_types::request::{
    ChatCompletionStreamOptions, ChatModality,
};
use aelita_protocol_serialization::openai_chat_completions_types::tools::{
    AllowedToolRef, AllowedToolsChoice, AllowedToolsMode, ChatCompletionAllowedTools,
    ChatCompletionCustomTool, ChatCompletionTool, ChatCompletionToolChoice,
    ChatCompletionToolChoiceObject, CustomToolDefinition, CustomToolFormat, CustomToolGrammar,
    CustomToolGrammarFormat, GrammarSyntax, NamedCustomToolRef, ToolNameRef,
};
use aelita_protocol::anthropic::types::content::{
    AdvisorResultBlock, AdvisorToolResultBlock, AdvisorToolResultContent,
    BashCodeExecutionOutputBlock, BashCodeExecutionOutputType, BashCodeExecutionResultBlock,
    BashCodeExecutionToolResultBlock, BashCodeExecutionToolResultContent, CodeExecutionOutputBlock,
    CodeExecutionOutputType, CodeExecutionResultBlock, CodeExecutionToolResultBlock,
    CodeExecutionToolResultContent, CompactionBlock as AnthropicCompactionBlock,
    ContainerUploadBlock, ContentBlock as MessagesContentBlock, DocumentBlock, DocumentBlockType,
    DocumentSource, FallbackBlock, FallbackInfo, FallbackRefusalTrigger, ImageBlock,
    ImageSource as AnthImageSource, McpToolListingBlock, McpToolResultBlock, McpToolResultContent,
    McpToolUseBlock, PlainTextMediaType, RedactedThinkingBlock, RefusalType, ServerToolName,
    ServerToolUseBlock, TextBlock, TextEditorCodeExecutionCreateResultBlock,
    TextEditorCodeExecutionToolResultBlock, TextEditorCodeExecutionToolResultContent,
    ThinkingBlock, ToolCaller, ToolReferenceBlock, ToolReferenceType, ToolSearchToolResultBlock,
    ToolSearchToolResultContent, ToolSearchToolSearchResultBlock, ToolUseBlock, WebFetchBlock,
    WebFetchToolResultBlock, WebFetchToolResultContent, WebSearchResultBlock,
    WebSearchResultType, WebSearchToolResultBlock, WebSearchToolResultContent,
};
use aelita_protocol::anthropic::types::tools::{CacheTtl, McpToolDefinition};
use aelita_protocol::openai::completions::input::{
    AssistantAudioRef as AudioReference, RefusalContentPart as RefusalContent,
};
use aelita_protocol::openai::responses::items::{
    AdditionalToolsItem, AdditionalToolsOutputRole, AgentInfo, AgentMessageContent,
    AgentMessageItem, ApplyPatchOperation, ApplyPatchToolCall, ApplyPatchToolCallOutput,
    AssistantPhase, CodeInterpreterOutput, CodeInterpreterToolCall, CompactionOutputItem,
    ComputerAction, ComputerCallOutputStatus, ComputerScreenshot, ComputerToolCall,
    ComputerToolCallOutput, CustomToolCall, CustomToolCallOutput, FileSearchToolCall,
    FunctionCallItem, FunctionCallOutputItem, ImageGenerationToolCall, ItemStatus,
    LocalShellAction, LocalShellToolCall, LocalShellToolCallOutput, McpApprovalRequest,
    McpApprovalResponse, McpCallStatus, McpListTools, McpToolCall, MouseButton, MultiAgentAction,
    MultiAgentCall, MultiAgentCallOutput, OutputContent, OutputItem, OutputMessageItem,
    ProgramCall, ProgramOutput, ReasoningItem as ResponsesReasoningItem, ReasoningTextContent,
    ShellAction, ShellEnvironment, ShellOutcome, ShellOutputChunk, ShellToolCall,
    ShellToolCallOutput, SummaryTextContent, ToolCallOutputContent, ToolSearchCall,
    ToolSearchExecution, ToolSearchOutput, WebSearchAction, WebSearchToolCall,
};
use aelita_protocol::openai::responses::tools::ResponsesToolCall;
use aelita_protocol_serialization::{
    AnthropicMessageRequestView, AnthropicRequestOptions, ApiProtocol,
    CacheControlEphemeral as CacheControl, ChatCompletionRequestOptions, ConfigError, Context,
    CreateChatCompletionRequest, CreateMessageRequest, HostedTool, InferenceConfig,
    JsonSchemaFormat, MaxOutputTokens, OpenAiChatCompletionsRequestView, OutputFormat,
    ReasoningConfig, ReasoningEffort, ReasoningSummary, RequestMode, SchemaName,
    SerializationRequest, ServiceTier, StopSequences, Temperature, TextVerbosity, ThinkingBudget,
    ToolChoice, ToolDefinition, ToolSpec, ToolsConfig, TopP, WebSocketFrame, WebSocketMetadata,
    serialize_anthropic_messages_request, serialize_openai_chat_completions_request,
    serialize_request, serialize_request_to_writer,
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
use aelita_types::prompt::{
    Delivery, Prompt, PromptContent, PromptSource, SystemPrompt, SystemPromptSegment, TrustLevel,
};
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
    validate_value(validator, &val, label);
    val
}

fn validate_value(validator: &Validator, val: &Value, label: &str) {
    let errors: Vec<String> = validator
        .iter_errors(val)
        .take(5)
        .map(|err| format!("{}: {err}", err.instance_path))
        .collect();
    assert!(
        errors.is_empty(),
        "{label}: official JSON Schema validation failed:\n{}\nPAYLOAD:\n{}",
        errors.join("\n"),
        serde_json::to_string_pretty(val).unwrap()
    );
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
            status: Some(ItemStatus::Completed),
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
            ContentBlock::Refusal(RefusalContent {
                refusal: "Policy note".to_owned(),
            }),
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
            .with_phase(AssistantPhase::Unknown("partial_answer".to_owned())),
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
    let fmt_schema = OutputFormat::JsonSchema(JsonSchemaFormat {
        name: schema_name("result_schema"),
        description: Some("Structured result"),
        schema: &schema,
        strict: true,
    });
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
    let fmt_loose = OutputFormat::JsonSchema(JsonSchemaFormat {
        name: schema_name("loose"),
        description: None,
        schema: &schema,
        strict: false,
    });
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
        generate: Some(true),
        stream_id: Some("stream_main"),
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
            id: "audio_id_1".to_owned(),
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
    // 官方搜索响应只包含 id、type 和 status。回放不能补造搜索动作。
    let response = include_str!("../../../Doc/References/openai/crate_responses.md")
        .split("```json")
        .filter_map(|block| block.split_once("```").map(|(body, _)| body))
        .find(|body| body.contains("\"type\": \"web_search_call\""))
        .unwrap();
    let sample: Value = serde_json::from_str(response).unwrap();
    let search = &sample["output"][0];
    assert_eq!(search["type"], "web_search_call");
    assert!(search.get("action").is_none());

    let all_output_items = vec![
        OutputItem::Compaction(CompactionOutputItem {
            id: Some("cmp_1".to_owned()),
            encrypted_content: "enc_cmp".to_owned(),
            created_by: Some("server_strip_me".to_owned()),
        }),
        OutputItem::Message(OutputMessageItem {
            id: "msg_1".to_owned(),
            phase: Some(AssistantPhase::Unknown("partial_answer".to_owned())),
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
            status: Some(ItemStatus::Completed),
            is_async: None,
            caller: None,
            namespace: None,
        }),
        OutputItem::FunctionCallOutput(FunctionCallOutputItem {
            id: Some("fco_1".to_owned()),
            call_id: Some("call_fc_1".to_owned()),
            output: Some(ToolCallOutputContent::Text("ok".to_owned())),
            status: Some(ItemStatus::Completed),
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
            status: Some(ItemStatus::Completed),
        }),
        serde_json::from_value(search.clone()).unwrap(),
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
            status: Some(ComputerCallOutputStatus::Completed),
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
            status: Some(ItemStatus::Completed),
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
            status: Some(ItemStatus::Completed),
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
            status: Some(ItemStatus::Completed),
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
            status: Some(McpCallStatus::Completed),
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
            status: Some(ItemStatus::Unknown("completed_strip_me".to_owned())),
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
            status: Some(ItemStatus::Completed),
            created_by: Some("server_strip_me".to_owned()),
        }),
        OutputItem::ToolSearchOutput(ToolSearchOutput {
            id: "tso_1".to_owned(),
            call_id: Some("call_tsc_1".to_owned()),
            execution: ToolSearchExecution::Server,
            status: Some(ItemStatus::Completed),
            tools: Vec::new(),
            created_by: Some("server_strip_me".to_owned()),
        }),
        OutputItem::AdditionalTools(AdditionalToolsItem {
            id: "at_1".to_owned(),
            role: AdditionalToolsOutputRole::Developer,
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
                url: Some("https://example.com".to_owned()),
            }),
            results: None,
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
            container_id: Some("cntr_backend_1".to_owned()),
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
            status: Some(ItemStatus::Unknown("strip".to_owned())),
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
    let bytes = serialize_request(
        ApiProtocol::OpenAiResponses,
        &SerializationRequest::new(&ctx, &cfg),
    )
    .unwrap();
    let mut val: Value = serde_json::from_slice(&bytes).unwrap();
    // 28 valid OutputItems + 22 valid ResponsesToolCalls = 50 items (AgentMessage/MultiAgent*/Unknown filtered)
    assert_eq!(val["input"].as_array().unwrap().len(), 50);
    // SDK 7.69 将 action 标为必填。该项逐字段对比 HTTP 原文，其余仍按 SDK 校验。
    assert_eq!(&val["input"].as_array_mut().unwrap().remove(5), search);
    validate_value(
        &v_resp,
        &val,
        "responses_all_30_output_and_24_backend_calls",
    );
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
            input: serde_json::from_value(json!({"k": "v"})).unwrap(),
            name: "read_file".to_owned(),
            partial_json: String::new(),
            caller: None,
            toolset_name: None,
            cache_control: None,
        }),
        MessagesContentBlock::ServerToolUse(ServerToolUseBlock {
            id: "stu_1".to_owned(),
            input: serde_json::from_value(json!({"query": "rust"})).unwrap(),
            name: ServerToolName::WebSearch,
            partial_json: String::new(),
            caller: None,
            cache_control: None,
        }),
        MessagesContentBlock::WebSearchToolResult(WebSearchToolResultBlock {
            tool_use_id: "stu_1".to_owned(),
            content: WebSearchToolResultContent::Results(vec![WebSearchResultBlock {
                ty: WebSearchResultType::WebSearchResult,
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
                    ty: DocumentBlockType::Document,
                    citations: None,
                    source: DocumentSource::Text {
                        data: "body".to_owned(),
                        media_type: PlainTextMediaType::TextPlain,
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
                    ty: CodeExecutionOutputType::CodeExecutionOutput,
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
                    ty: BashCodeExecutionOutputType::BashCodeExecutionOutput,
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
                    ty: ToolReferenceType::ToolReference,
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
            input: serde_json::from_value(json!({})).unwrap(),
            name: "ping".to_owned(),
            partial_json: String::new(),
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
                input_schema: serde_json::from_value(json!({"type": "object"})).unwrap(),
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
                ty: RefusalType::Refusal,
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

const OFFICIAL_ANTHROPIC_DOC: &str =
    include_str!("../../../Doc/References/Anthropic/messages.md");

fn extract_anthropic_doc_curl_requests(doc: &str) -> Vec<Value> {
    let mut out = Vec::new();
    let mut rest = doc;
    while let Some(fence_pos) = rest.find("```bash cURL") {
        let after_fence = &rest[fence_pos + "```bash cURL".len()..];
        let end_pos = after_fence.find("```").unwrap();
        let block = &after_fence[..end_pos];
        let mut cursor = block;
        while let Some(d_pos) = cursor.find("-d ") {
            let after_d = cursor[d_pos + 3..].trim_start();
            if let Some(after_quote) = after_d.strip_prefix('\'') {
                let close = after_quote.find('\'').unwrap();
                let json_str = after_quote[..close].trim();
                if json_str.starts_with('{') {
                    out.push(serde_json::from_str(json_str).unwrap());
                }
                cursor = &after_quote[close + 1..];
            } else if let Some(after_eof) = after_d.strip_prefix("@- <<EOF") {
                let close = after_eof
                    .find("\r\n  EOF")
                    .or_else(|| after_eof.find("\n  EOF"))
                    .or_else(|| after_eof.find("\r\nEOF"))
                    .or_else(|| after_eof.find("\nEOF"))
                    .unwrap();
                out.push(serde_json::from_str(after_eof[..close].trim()).unwrap());
                cursor = &after_eof[close..];
            } else {
                cursor = after_d;
            }
        }
        rest = &after_fence[end_pos + 3..];
    }
    out
}

fn assert_exact_json(expected: &Value, actual: &Value, path: &str) {
    match (expected, actual) {
        (Value::Null, Value::Null) => {}
        (Value::Bool(eb), Value::Bool(ab)) => assert_eq!(eb, ab, "bool mismatch at {path}"),
        (Value::String(es), Value::String(as_)) => assert_eq!(es, as_, "string mismatch at {path}"),
        (Value::Number(en), Value::Number(an)) => {
            assert_eq!(en.is_u64(), an.is_u64(), "u64 kind mismatch at {path}");
            assert_eq!(en.is_i64(), an.is_i64(), "i64 kind mismatch at {path}");
            assert_eq!(en.is_f64(), an.is_f64(), "f64 kind mismatch at {path}");
            assert_eq!(en, an, "number mismatch at {path}");
        }
        (Value::Array(ea), Value::Array(aa)) => {
            assert_eq!(ea.len(), aa.len(), "array length mismatch at {path}");
            for (i, (ev, av)) in ea.iter().zip(aa.iter()).enumerate() {
                assert_exact_json(ev, av, &format!("{path}[{i}]"));
            }
        }
        (Value::Object(em), Value::Object(am)) => {
            assert_eq!(em.len(), am.len(), "key count mismatch at {path}: {actual}");
            for (k, ev) in em {
                let av = am
                    .get(k)
                    .unwrap_or_else(|| panic!("missing key {path}.{k} in {actual}"));
                assert_exact_json(ev, av, &format!("{path}.{k}"));
            }
        }
        (exp, act) => panic!("type mismatch at {path}: expected {exp}, got {act}"),
    }
}

#[test]
fn anthropic_thread_continuation_reuses_tools_and_allows_empty_pause_turn_delta() {
    use aelita_protocol::anthropic::types::request::ThreadParam;
    use aelita_protocol::anthropic::types::tools::ToolChoice as MessagesChoice;

    // 调研 §1.4 的请求与 §1.5 的消息 ID 用于校验续传正文。工具和系统提示由首轮保存。
    let survey = include_str!(
        "../../../Doc/References/Anthropic/Anthropic_Messages_API调研_2026-12-11.md"
    );
    let http = survey.split_once("```http").unwrap().1;
    let http = http.split_once("```").unwrap().0;
    let expected: Value = serde_json::from_str(&http[http.find("\n{").unwrap()..]).unwrap();
    let response = survey.split_once("```json").unwrap().1;
    let response = response.split_once("```").unwrap().0;
    let response: Value = serde_json::from_str(response).unwrap();
    let mut req: CreateMessageRequest = serde_json::from_value(expected.clone()).unwrap();
    let validator = compile_schema(SCHEMA_ANTHROPIC_BETA);
    let original = serialize_anthropic_messages_request(&req).unwrap();
    assert_exact_json(&expected, &validate_bytes(&validator, &original, "首轮"), "首轮");

    // 空摘要仍要回传签名；未收到签名的流式分片不得转成普通助手文本。
    let model = model_id(&req.model);
    let mut history = Context::new();
    let prompt = expected["messages"][0]["content"][0]["text"].as_str().unwrap();
    history.push(make_user(vec![PromptContent::text(prompt)]));
    let mut blocks: Vec<MessagesContentBlock> =
        serde_json::from_value(response["content"].clone()).unwrap();
    blocks.push(MessagesContentBlock::Thinking(ThinkingBlock {
        thinking: response["content"][1]["text"].as_str().unwrap().to_owned(),
        signature: None,
    }));
    history.push(ConversationItem::Assistant(
        make_assistant(Vec::new()).with_messages_content(blocks),
    ));
    let config = InferenceConfig::new(&model, max_tok(req.max_tokens));
    let replay = serialize_request(
        ApiProtocol::AnthropicMessages,
        &SerializationRequest::new(&history, &config),
    )
    .unwrap();
    let replay = validate_bytes(&validator, &replay, "思考块回放");
    assert_eq!(replay["messages"][1]["content"], response["content"]);

    let tool_name = expected["tools"][0]["name"].as_str().unwrap();
    req.tool_choice = Some(MessagesChoice::Tool {
        name: tool_name.to_owned(),
        disable_parallel_tool_use: None,
    });
    req.thread = Some(ThreadParam::Continue {
        previous_message_id: response["id"].as_str().unwrap().to_owned(),
    });
    req.betas = Some(vec!["message-threads-2026-08-12".to_owned()]);
    req.messages.clear();
    assert!(serialize_anthropic_messages_request(&req).is_err());
    req.system = None;
    req.tools = None;
    let bytes = serialize_anthropic_messages_request(&req).unwrap();
    let continued = validate_bytes(&validator, &bytes, "续传");
    assert_eq!(continued["messages"], json!([]));
    assert_eq!(continued["tool_choice"], json!({"type": "tool", "name": tool_name}));
    assert_eq!(continued["thread"]["previous_message_id"], response["id"]);
    for key in ["tools", "system", "betas"] {
        assert!(continued.get(key).is_none(), "续传正文包含 {key}");
    }

    // 显式给空增量和从空上下文投影两条路径都应与原生请求完全相同。
    let context = Context::new();
    for messages in [Some(req.messages.clone()), None] {
        let opts = AnthropicRequestOptions {
            betas: req.betas.clone(),
            cache_control: req.cache_control,
            messages,
            output_config: req.output_config.clone(),
            thinking: req.thinking,
            thread: req.thread.clone(),
            tool_choice: req.tool_choice.clone(),
            ..AnthropicRequestOptions::default()
        };
        let config = InferenceConfig::new(&model, max_tok(req.max_tokens))
            .with_stream(req.stream.unwrap())
            .with_anthropic(&opts);
        let unified = serialize_request(
            ApiProtocol::AnthropicMessages,
            &SerializationRequest::new(&context, &config),
        )
        .unwrap();
        let actual = validate_bytes(&validator, &unified, "统一入口续传");
        assert_exact_json(&continued, &actual, "统一入口续传");
    }
}

#[test]
fn anthropic_replay_projects_citations_to_request_fields_only() {
    use aelita_protocol::anthropic::types::content::{Citation, CitationCharLocation};

    // Anthropic 官方 citations 示例的第一处引用。以 Files API 示例 ID 和无标题文档验证回传差异。
    // https://platform.claude.com/docs/en/build-with-claude/citations
    // https://platform.claude.com/docs/en/build-with-claude/files
    let citation = Citation::CharLocation(CitationCharLocation {
        cited_text: "The grass is green. ".to_owned(),
        document_index: 0,
        document_title: None,
        start_char_index: 0,
        end_char_index: 20,
        file_id: Some("file_011CNha8iCJcU1wXNR6q4V8w".to_owned()),
    });
    let assistant = make_assistant(Vec::new()).with_messages_content(vec![
        MessagesContentBlock::Text(TextBlock {
            text: "green".to_owned(),
            citations: Some(vec![Citation::Unknown, citation]),
            cache_control: None,
        }),
    ]);
    let mut context = Context::new();
    context.push(make_user(vec![PromptContent::text(
        "Extract these fields from the document: grass_color, sky_color.",
    )]));
    context.push(ConversationItem::Assistant(assistant));
    let requests = extract_anthropic_doc_curl_requests(OFFICIAL_ANTHROPIC_DOC);
    let template: CreateMessageRequest = serde_json::from_value(requests[0].clone()).unwrap();
    let model = model_id(&template.model);
    let config = InferenceConfig::new(&model, max_tok(template.max_tokens));
    let bytes = serialize_request(
        ApiProtocol::AnthropicMessages,
        &SerializationRequest::new(&context, &config),
    )
    .unwrap();
    let body = validate_bytes(&compile_schema(SCHEMA_ANTHROPIC_GA), &bytes, "回放引用");
    let citations = body["messages"][1]["content"][0]["citations"].as_array().unwrap();
    assert_eq!(citations.len(), 1);
    assert_eq!(citations[0]["type"], "char_location");
    assert_eq!(citations[0]["cited_text"], "The grass is green. ");
    assert_eq!(citations[0].get("document_title"), Some(&Value::Null));
    assert!(citations[0].get("file_id").is_none());
}

#[test]
fn official_anthropic_messages_md_requests_serialize_and_match_schema_and_live() {
    let v_anth_ga = compile_schema(SCHEMA_ANTHROPIC_GA);
    let doc_requests = extract_anthropic_doc_curl_requests(OFFICIAL_ANTHROPIC_DOC);
    assert_eq!(doc_requests.len(), 6);

    for (idx, expected) in doc_requests.iter().enumerate() {
        let typed: CreateMessageRequest = serde_json::from_value(expected.clone()).unwrap();
        let bytes = serialize_anthropic_messages_request(&typed).unwrap();
        assert_eq!(
            bytes,
            serde_json::to_vec(&AnthropicMessageRequestView::new(&typed)).unwrap(),
            "FastJsonSerializer drifted from serde_json on messages.md request[{idx}]"
        );
        let actual = validate_bytes(&v_anth_ga, &bytes, &format!("messages_md_req_{idx}"));
        assert_exact_json(expected, &actual, &format!("messages_md_req_{idx}"));
    }

    // Unified SerializationRequest with InferenceConfig::with_anthropic preserves string system & messages.
    let sys_req: CreateMessageRequest = serde_json::from_value(doc_requests[3].clone()).unwrap();
    let model = model_id(&sys_req.model);
    let opts = AnthropicRequestOptions {
        system: sys_req.system.clone(),
        messages: Some(sys_req.messages.clone()),
        ..AnthropicRequestOptions::default()
    };
    let empty_ctx = Context::new();
    let cfg = InferenceConfig::new(&model, max_tok(sys_req.max_tokens))
        .with_stream(false)
        .with_anthropic(&opts);
    let unified_bytes = serialize_request(
        ApiProtocol::AnthropicMessages,
        &SerializationRequest::new(&empty_ctx, &cfg),
    )
    .unwrap();
    let unified_val = validate_bytes(&v_anth_ga, &unified_bytes, "messages_md_req_3_unified");
    let mut expected_with_stream = doc_requests[3].clone();
    expected_with_stream["stream"] = json!(false);
    assert_exact_json(&expected_with_stream, &unified_val, "messages_md_req_3_unified");

    // Live HTTP-200 requests captured from configured endpoint match byte-typed serialization & schema.
    if let Ok(path) = env::var("AELITA_LIVE_ANTHROPIC_CAPTURE_PATH") {
        let raw = fs::read_to_string(path).unwrap();
        let root: Value = serde_json::from_str(&raw).unwrap();
        let mut verified = 0usize;
        for (ep_name, ep_val) in root["endpoints"].as_object().unwrap() {
            for (case_name, case_val) in ep_val["cases"].as_object().unwrap() {
                if case_val["status"].as_i64() != Some(200) {
                    continue;
                }
                let expected = &case_val["request"];
                let typed: CreateMessageRequest =
                    serde_json::from_value(expected.clone()).unwrap();
                let bytes = serialize_anthropic_messages_request(&typed).unwrap();
                let actual =
                    validate_bytes(&v_anth_ga, &bytes, &format!("live_{ep_name}_{case_name}"));
                assert_exact_json(expected, &actual, &format!("live_{ep_name}_{case_name}"));
                verified += 1;
            }
        }
        assert!(verified > 0, "expected at least one HTTP 200 live request capture");
    }

    // Regression checks derived from real messages.md requests (T5):
    // POST /v1/messages permits max_tokens: 0 for Prompt Cache prewarming.
    let mut zero_max: CreateMessageRequest =
        serde_json::from_value(doc_requests[0].clone()).unwrap();
    zero_max.max_tokens = 0;
    let zero_max_json: Value =
        serde_json::from_slice(&serialize_anthropic_messages_request(&zero_max).unwrap()).unwrap();
    assert_eq!(zero_max_json["max_tokens"], 0);
    use aelita_protocol::anthropic::types::request::ThinkingConfig;
    zero_max.thinking = Some(ThinkingConfig::Enabled {
        budget_tokens: 1024,
        block_binding: None,
        display: None,
    });
    assert!(serialize_anthropic_messages_request(&zero_max).is_err());

    let mut mid_system: CreateMessageRequest =
        serde_json::from_value(doc_requests[0].clone()).unwrap();
    mid_system.messages.push(MessageParam::System {
        content: Some(SystemMessageContent::Text("Answer in one line.".to_owned())),
        clear_at: None,
        output_config: None,
    });
    let mid_bytes = serialize_anthropic_messages_request(&mid_system).unwrap();
    validate_bytes(&v_anth_ga, &mid_bytes, "anthropic_mid_conversation_system");
    // 连续填写 system 时逐条原样写入。
    mid_system.messages.push(MessageParam::System {
        content: Some(SystemMessageContent::Text(
            doc_requests[3]["system"].as_str().unwrap().to_owned(),
        )),
        clear_at: None,
        output_config: None,
    });
    let grouped = serialize_anthropic_messages_request(&mid_system).unwrap();
    validate_bytes(&v_anth_ga, &grouped, "anthropic_consecutive_system");

    let mut leading_system: CreateMessageRequest =
        serde_json::from_value(doc_requests[0].clone()).unwrap();
    leading_system.messages.insert(
        0,
        MessageParam::System {
            content: Some(SystemMessageContent::Text("Invalid position.".to_owned())),
            clear_at: None,
            output_config: None,
        },
    );
    assert!(serialize_anthropic_messages_request(&leading_system).is_err());

    let mut ws_prefill: CreateMessageRequest =
        serde_json::from_value(doc_requests[2].clone()).unwrap();
    ws_prefill.messages[1] = MessageParam::Assistant {
        content: MessageContent::Text("The answer is ( ".to_owned()),
    };
    assert!(serialize_anthropic_messages_request(&ws_prefill).is_err());

    let mut prefill_with_schema: CreateMessageRequest =
        serde_json::from_value(doc_requests[2].clone()).unwrap();
    let strict_schema: BTreeMap<String, Value> = serde_json::from_value(json!({
        "type": "object",
        "properties": {"answer": {"type": "string"}},
        "required": ["answer"],
        "additionalProperties": false
    }))
    .unwrap();
    prefill_with_schema.output_config = Some(OutputConfig {
        effort: None,
        format: Some(JsonOutputFormat {
            ty: JsonOutputFormatType::JsonSchema,
            schema: strict_schema,
        }),
        task_budget: None,
    });
    assert!(serialize_anthropic_messages_request(&prefill_with_schema).is_err());

    // ToolDefinition regressions: preserve defer_loading: Some(false), reject non-object input_schema,
    // reject unsupported CacheControl scope, reject OpenAI-only tool knobs, accept typed HostedTool::Anthropic.
    let mut ctx_user = Context::new();
    ctx_user.push(make_user(vec![PromptContent::text("Hello, Claude")]));
    let tool_name = ToolName::try_new(Arc::<str>::from("get_weather")).unwrap();
    let ok_params = json!({"type": "object", "properties": {"city": {"type": "string"}}});
    let bad_params = json!({"type": "string"});
    let ws_tool = AnthropicTool::BuiltIn(AnthropicBuiltInTool::WebSearch20250305(Box::default()));
    let defer_false = [ToolDefinition::new(&tool_name, None, &ok_params).with_defer_loading(false)];
    let hosted_typed = [HostedTool::Anthropic(&ws_tool)];
    let cfg_defer = InferenceConfig::new(&model, max_tok(1024))
        .with_tools(ToolsConfig::try_new(Some(&defer_false), &hosted_typed, None, None).unwrap());
    let defer_val = validate_bytes(
        &v_anth_ga,
        &serialize_request(
            ApiProtocol::AnthropicMessages,
            &SerializationRequest::new(&ctx_user, &cfg_defer),
        )
        .unwrap(),
        "anthropic_defer_loading_false",
    );
    assert_eq!(defer_val["tools"][0]["defer_loading"], false);

    let bad_tool_val = [ToolDefinition::new(&tool_name, None, &bad_params)];
    let cfg_bad_tool =
        InferenceConfig::new(&model, max_tok(1024)).with_tools(ToolsConfig::from_custom(&bad_tool_val));
    assert!(
        serialize_request(
            ApiProtocol::AnthropicMessages,
            &SerializationRequest::new(&ctx_user, &cfg_bad_tool),
        )
        .is_err()
    );

    let bad_tool_raw = [ToolDefinition::from_raw_schema(&tool_name, None, r#"{"type":"array"}"#)];
    let cfg_bad_raw =
        InferenceConfig::new(&model, max_tok(1024)).with_tools(ToolsConfig::from_custom(&bad_tool_raw));
    assert!(
        serialize_request(
            ApiProtocol::AnthropicMessages,
            &SerializationRequest::new(&ctx_user, &cfg_bad_raw),
        )
        .is_err()
    );

    let async_tool = [ToolDefinition::new(&tool_name, None, &ok_params).with_async(true)];
    let cfg_async =
        InferenceConfig::new(&model, max_tok(1024)).with_tools(ToolsConfig::from_custom(&async_tool));
    assert!(
        serialize_request(
            ApiProtocol::AnthropicMessages,
            &SerializationRequest::new(&ctx_user, &cfg_async),
        )
        .is_err()
    );

    // Unsupported raw un-prefixed file extension must not be emitted as application/pdf.
    let mut ctx_zip = Context::new();
    ctx_zip.push(make_user(vec![PromptContent::File(
        File::new().with_file_data("UEsDBAo=", "archive.zip"),
    )]));
    let cfg_plain = InferenceConfig::new(&model, max_tok(1024));
    assert!(
        serialize_request(
            ApiProtocol::AnthropicMessages,
            &SerializationRequest::new(&ctx_zip, &cfg_plain),
        )
        .is_err()
    );

    // 不能回放的可选 caller 不应阻止工具调用和输入原样回传。
    let mut ctx_replay = Context::new();
    ctx_replay.push(make_user(vec![PromptContent::text("Hello, Claude")]));
    ctx_replay.push(ConversationItem::Assistant(
        make_assistant(Vec::new()).with_messages_content(vec![MessagesContentBlock::ToolUse(
            ToolUseBlock {
                id: "toolu_1".to_owned(),
                input: serde_json::from_value(json!({})).unwrap(),
                name: "get_weather".to_owned(),
                partial_json: String::new(),
                caller: Some(ToolCaller::Unknown),
                toolset_name: None,
                cache_control: None,
            },
        )]),
    ));
    let mut sink = Vec::new();
    serialize_request_to_writer(
        ApiProtocol::AnthropicMessages,
        &SerializationRequest::new(&ctx_replay, &cfg_plain),
        &mut sink,
    )
    .unwrap();
    let replay = validate_bytes(&v_anth_ga, &sink, "anthropic_optional_caller");
    let call = &replay["messages"][1]["content"][0];
    assert_eq!(call["id"], "toolu_1");
    assert_eq!(call["name"], "get_weather");
    assert_eq!(call["input"], json!({}));
    assert!(call.get("caller").is_none());

    // Conflicting InferenceConfig and AnthropicRequestOptions fail fast.
    let conflict_opts = AnthropicRequestOptions {
        metadata: Some(Metadata {
            user_id: Some("u2".to_owned()),
        }),
        speed: Some(RequestSpeed::Fast),
        ..AnthropicRequestOptions::default()
    };
    let cfg_conflict = InferenceConfig::new(&model, max_tok(1024))
        .with_user_id("u1")
        .with_service_tier(ServiceTier::Standard)
        .with_anthropic(&conflict_opts);
    assert!(
        serialize_request(
            ApiProtocol::AnthropicMessages,
            &SerializationRequest::new(&ctx_user, &cfg_conflict),
        )
        .is_err()
    );
}

const OFFICIAL_COMPLETION_DOC: &str = include_str!("../../../Doc/References/openai/completion.md");

fn extract_completion_doc_curl_requests(doc: &str) -> Vec<Value> {
    let mut out = Vec::new();
    let mut rest = doc;
    while let Some(fence) = rest.find("```http") {
        let after = &rest[fence + "```http".len()..];
        let end = after.find("```").unwrap();
        let block = &after[..end];
        if let Some(d_pos) = block.find("-d '") {
            let after_d = &block[d_pos + 4..];
            let close = after_d.rfind('\'').unwrap();
            out.push(serde_json::from_str(after_d[..close].trim()).unwrap());
        }
        rest = &after[end + 3..];
    }
    out
}

#[test]
fn official_openai_completion_md_requests_serialize_and_match_schema_and_live() {
    let v_chat = compile_schema(SCHEMA_OPENAI_CHAT);
    let doc_requests = extract_completion_doc_curl_requests(OFFICIAL_COMPLETION_DOC);
    assert_eq!(doc_requests.len(), 5);

    for (idx, expected) in doc_requests.iter().enumerate() {
        let typed: CreateChatCompletionRequest = serde_json::from_value(expected.clone()).unwrap();
        let bytes = serialize_openai_chat_completions_request(&typed).unwrap();
        assert_eq!(
            bytes,
            serde_json::to_vec(&OpenAiChatCompletionsRequestView::new(&typed)).unwrap(),
            "FastJsonSerializer drifted from serde_json on completion.md request[{idx}]"
        );
        let actual = validate_bytes(&v_chat, &bytes, &format!("completion_md_req_{idx}"));
        assert_exact_json(expected, &actual, &format!("completion_md_req_{idx}"));
    }

    // Unified SerializationRequest with InferenceConfig::with_openai_chat_completions preserves logprobs/top_logprobs.
    let logprob_req: CreateChatCompletionRequest =
        serde_json::from_value(doc_requests[3].clone()).unwrap();
    let model = model_id(&logprob_req.model);
    let chat_opts = ChatCompletionRequestOptions {
        messages: Some(logprob_req.messages.clone()),
        reasoning_effort: logprob_req.reasoning_effort,
        logprobs: logprob_req.logprobs,
        top_logprobs: logprob_req.top_logprobs,
        ..ChatCompletionRequestOptions::default()
    };
    let empty_ctx = Context::new();
    let cfg_unified = InferenceConfig::new(&model, max_tok(512))
        .with_stream(false)
        .with_openai_chat_completions(&chat_opts);
    let unified_bytes = serialize_request(
        ApiProtocol::OpenAiChatCompletions,
        &SerializationRequest::new(&empty_ctx, &cfg_unified),
    )
    .unwrap();
    let unified_val = validate_bytes(&v_chat, &unified_bytes, "completion_md_req_3_unified");
    let mut expected_unified = doc_requests[3].clone();
    expected_unified["max_completion_tokens"] = json!(512);
    expected_unified["stream"] = json!(false);
    assert_exact_json(&expected_unified, &unified_val, "completion_md_req_3_unified");

    // Live HTTP-200 requests captured from configured endpoint match serialization & official schema.
    if let Ok(path) = env::var("AELITA_LIVE_COMPLETION_CAPTURE_PATH") {
        let raw = fs::read_to_string(path).unwrap();
        let root: Value = serde_json::from_str(&raw).unwrap();
        let mut verified = 0usize;
        for (ep_name, ep_val) in root["endpoints"].as_object().unwrap() {
            for (case_name, case_val) in ep_val["cases"].as_object().unwrap() {
                if case_val["status"].as_i64() != Some(200) {
                    continue;
                }
                let expected = &case_val["request"];
                let typed: CreateChatCompletionRequest =
                    serde_json::from_value(expected.clone()).unwrap();
                let bytes = serialize_openai_chat_completions_request(&typed).unwrap();
                let actual =
                    validate_bytes(&v_chat, &bytes, &format!("live_chat_{ep_name}_{case_name}"));
                assert_exact_json(expected, &actual, &format!("live_chat_{ep_name}_{case_name}"));
                verified += 1;
            }
        }
        assert!(verified > 0, "expected HTTP 200 live chat completion requests");
    }

    // Targeted constraint regressions derived from real completion.md requests (T5).
    let base: CreateChatCompletionRequest =
        serde_json::from_value(doc_requests[0].clone()).unwrap();

    let mut bad_stream_opts = base.clone();
    bad_stream_opts.stream = Some(false);
    bad_stream_opts.stream_options = Some(ChatCompletionStreamOptions {
        include_obfuscation: None,
        include_usage: Some(true),
    });
    assert!(serialize_openai_chat_completions_request(&bad_stream_opts).is_err());

    let mut bad_top_logprobs = base.clone();
    bad_top_logprobs.top_logprobs = Some(2);
    assert!(serialize_openai_chat_completions_request(&bad_top_logprobs).is_err());

    let mut over_top_logprobs = base.clone();
    over_top_logprobs.logprobs = Some(true);
    over_top_logprobs.top_logprobs = Some(21);
    assert!(serialize_openai_chat_completions_request(&over_top_logprobs).is_err());

    let mut bad_temp = base.clone();
    bad_temp.temperature = Some(WireNumber::Float(2.5));
    assert!(serialize_openai_chat_completions_request(&bad_temp).is_err());

    let mut bad_penalty = base.clone();
    bad_penalty.frequency_penalty = Some(WireNumber::Float(-2.5));
    assert!(serialize_openai_chat_completions_request(&bad_penalty).is_err());

    let mut bad_bias = base.clone();
    bad_bias.logit_bias = Some(BTreeMap::from([("1".to_owned(), WireNumber::Int(101))]));
    assert!(serialize_openai_chat_completions_request(&bad_bias).is_err());

    let mut bad_n = base.clone();
    bad_n.n = Some(0);
    assert!(serialize_openai_chat_completions_request(&bad_n).is_err());

    let mut missing_audio = base.clone();
    missing_audio.modalities = Some(vec![ChatModality::Audio]);
    assert!(serialize_openai_chat_completions_request(&missing_audio).is_err());

    let mut mixed_assistant = base.clone();
    mixed_assistant
        .messages
        .push(ChatCompletionMessageParam::Assistant(AssistantMessageParam {
            content: Some(AssistantMessageContent::Parts(vec![
                AssistantContentPart::Text(TextContentPart {
                    text: "hi".to_owned(),
                    prompt_cache_breakpoint: None,
                }),
                AssistantContentPart::Refusal(RefusalContentPart {
                    refusal: "no".to_owned(),
                }),
            ])),
            ..AssistantMessageParam::default()
        }));
    assert!(serialize_openai_chat_completions_request(&mixed_assistant).is_err());

    // Custom grammar tool + strongly typed allowed_tools validate against official schema.
    let mut custom_tool_req = base;
    custom_tool_req.tools = Some(vec![ChatCompletionTool::Custom(ChatCompletionCustomTool {
        custom: CustomToolDefinition {
            name: "sql_exec".to_owned(),
            description: Some("Execute read-only SQL".to_owned()),
            format: Some(CustomToolFormat::Grammar(CustomToolGrammarFormat {
                grammar: CustomToolGrammar {
                    definition: "start: \"SELECT 1\"".to_owned(),
                    syntax: GrammarSyntax::Lark,
                },
            })),
        },
    })]);
    custom_tool_req.tool_choice = Some(ChatCompletionToolChoice::Named(
        ChatCompletionToolChoiceObject::AllowedTools(AllowedToolsChoice {
            allowed_tools: ChatCompletionAllowedTools {
                mode: AllowedToolsMode::Required,
                tools: vec![AllowedToolRef::Custom(NamedCustomToolRef {
                    custom: ToolNameRef {
                        name: "sql_exec".to_owned(),
                    },
                })],
            },
        }),
    ));
    let custom_bytes = serialize_openai_chat_completions_request(&custom_tool_req).unwrap();
    validate_bytes(&v_chat, &custom_bytes, "completion_custom_tool_allowed");

    // 非对象参数会破坏工具定义，显式关闭的扩展选项不影响直接调用。
    let mut ctx_user = Context::new();
    ctx_user.push(make_user(vec![PromptContent::text("Hello!")]));
    let tool_name = ToolName::try_new(Arc::<str>::from("get_current_weather")).unwrap();
    let arr_params = json!([]);
    let bad_val_tools = [ToolDefinition::new(&tool_name, None, &arr_params)];
    let cfg_bad_val = InferenceConfig::new(&model, max_tok(512))
        .with_tools(ToolsConfig::from_custom(&bad_val_tools));
    assert!(
        serialize_request(
            ApiProtocol::OpenAiChatCompletions,
            &SerializationRequest::new(&ctx_user, &cfg_bad_val),
        )
        .is_err()
    );

    let bad_raw_tools = [ToolDefinition::from_raw_schema(&tool_name, None, "[1,2]")];
    let cfg_bad_raw = InferenceConfig::new(&model, max_tok(512))
        .with_tools(ToolsConfig::from_custom(&bad_raw_tools));
    assert!(
        serialize_request(
            ApiProtocol::OpenAiChatCompletions,
            &SerializationRequest::new(&ctx_user, &cfg_bad_raw),
        )
        .is_err()
    );

    let ok_params = json!({"type": "object"});
    let defer_tools = [ToolDefinition::new(&tool_name, None, &ok_params)
        .with_defer_loading(false)
        .with_async(false)];
    let cfg_defer = InferenceConfig::new(&model, max_tok(512))
        .with_tools(ToolsConfig::from_custom(&defer_tools));
    let direct = serialize_request(
        ApiProtocol::OpenAiChatCompletions,
        &SerializationRequest::new(&ctx_user, &cfg_defer),
    )
    .unwrap();
    let direct = validate_bytes(&v_chat, &direct, "chat_direct_tool");
    assert_eq!(direct["tools"][0]["function"]["name"], tool_name.as_str());
    assert!(direct["tools"][0]["function"].get("defer_loading").is_none());
    assert!(direct["tools"][0]["function"].get("async").is_none());
    let deferred = [defer_tools[0].with_defer_loading(true)];
    let cfg = InferenceConfig::new(&model, max_tok(512))
        .with_tools(ToolsConfig::from_custom(&deferred));
    assert!(
        serialize_request(
            ApiProtocol::OpenAiChatCompletions,
            &SerializationRequest::new(&ctx_user, &cfg),
        )
        .is_err()
    );

    // 切换协议不需要调用方清除闲置选项。目标协议内互相矛盾的采样值仍在写出前拒绝。
    let empty_opts = ChatCompletionRequestOptions::default();
    let cfg_other = InferenceConfig::new(&model, max_tok(512))
        .with_openai_chat_completions(&empty_opts);
    let plain = InferenceConfig::new(&model, max_tok(512));
    for protocol in [ApiProtocol::OpenAiResponses, ApiProtocol::AnthropicMessages] {
        assert_eq!(
            serialize_request(protocol, &SerializationRequest::new(&ctx_user, &cfg_other)).unwrap(),
            serialize_request(protocol, &SerializationRequest::new(&ctx_user, &plain)).unwrap(),
        );
    }

    let conflict_opts = ChatCompletionRequestOptions {
        temperature: Some(WireNumber::Float(0.5)),
        ..ChatCompletionRequestOptions::default()
    };
    let same = InferenceConfig::new(&model, max_tok(512))
        .with_temperature(temp(0.5))
        .with_openai_chat_completions(&conflict_opts);
    let same_bytes = serialize_request(
        ApiProtocol::OpenAiChatCompletions,
        &SerializationRequest::new(&ctx_user, &same),
    )
    .unwrap();
    assert_eq!(validate_bytes(&v_chat, &same_bytes, "chat_same_sampling")["temperature"], 0.5);
    let cfg_conflict = InferenceConfig::new(&model, max_tok(512))
        .with_temperature(temp(0.2))
        .with_openai_chat_completions(&conflict_opts);
    let mut sink = Vec::new();
    assert!(
        serialize_request_to_writer(
            ApiProtocol::OpenAiChatCompletions,
            &SerializationRequest::new(&ctx_user, &cfg_conflict),
            &mut sink,
        )
        .is_err()
    );
    assert!(sink.is_empty());
}

const OSS_RECORDED_CHAT_CASSETTES: &str =
    include_str!("../../aelita-protocol/tests/fixtures/openai_chat_recorded_cassettes.json");

#[test]
fn chat_recorded_web_search_and_stream_options() {
    let entries: Vec<Value> = serde_json::from_str(OSS_RECORDED_CHAT_CASSETTES).unwrap();
    // 从流式录制切到非流式时不发送 stream_options，搜索选项仍走顶层字段。
    let entry = entries.iter()
        .find(|entry| entry["name"] == "web_search_options_low" && entry["status"] == 200)
        .unwrap();
    let search: CreateChatCompletionRequest = serde_json::from_value(entry["request"].clone()).unwrap();
    let model = model_id(&search.model);
    let hosted = [HostedTool::WebSearch];
    let mut options = ChatCompletionRequestOptions {
        messages: Some(search.messages),
        stream_options: Some(ChatCompletionStreamOptions {
            include_usage: Some(true),
            include_obfuscation: None,
        }),
        ..ChatCompletionRequestOptions::default()
    };
    for expected in [json!({}), json!({"search_context_size": "low"})] {
        let config = InferenceConfig::new(&model, max_tok(512))
            .with_stream(false)
            .with_tools(ToolsConfig::from_hosted(&hosted))
            .with_openai_chat_completions(&options);
        let bytes = serialize_request(
            ApiProtocol::OpenAiChatCompletions,
            &SerializationRequest::from_items(&[], &config),
        )
        .unwrap();
        let out: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(out["web_search_options"], expected);
        assert!(out.get("stream_options").is_none());
        assert!(out.get("tools").is_none());
        options.web_search_options = search.web_search_options.clone();
    }
}

#[test]
fn oss_recorded_openai_chat_cassettes_serialize_and_match_schema() {
    let v_chat = compile_schema(SCHEMA_OPENAI_CHAT);
    let entries: Vec<Value> = serde_json::from_str(OSS_RECORDED_CHAT_CASSETTES).unwrap();
    let mut verified = 0usize;

    for entry in &entries {
        if entry["status"].as_i64() != Some(200) {
            continue;
        }
        let Some(req) = entry.get("request").filter(|v| v.is_object()) else {
            continue;
        };
        let name = entry["name"].as_str().unwrap();
        let typed: CreateChatCompletionRequest = serde_json::from_value(req.clone())
            .unwrap_or_else(|err| panic!("{name} deserialize failed: {err}"));
        let bytes = serialize_openai_chat_completions_request(&typed)
            .unwrap_or_else(|err| panic!("{name} serialize failed: {err}"));
        assert_eq!(
            bytes,
            serde_json::to_vec(&OpenAiChatCompletionsRequestView::new(&typed)).unwrap(),
            "FastJsonSerializer drifted from serde_json on {name}"
        );
        let actual = validate_bytes(&v_chat, &bytes, &format!("oss_chat_{name}"));
        let mut expected = req.clone();
        if name == "allowed_tools_turn1_assistant_null_content" {
            // Optional nullable assistant.content: null is normalized to omission when serialized.
            let assistant = expected["messages"][1].as_object_mut().unwrap();
            assert_eq!(assistant.remove("content"), Some(Value::Null));
        }
        assert_exact_json(&expected, &actual, &format!("oss_chat_{name}"));
        verified += 1;
    }
    assert_eq!(verified, 19);
}

#[test]
fn official_doc_audit_regressions() {
    use aelita_types::context::CompactionPayload;
    use aelita_protocol::anthropic::types::input::{InputContentBlock, SystemPromptParam};
    use aelita_protocol::anthropic::types::request::{
        JsonOutputFormat, JsonOutputFormatType, OutputConfig, ThreadParam,
    };
    use aelita_protocol::openai::completions::input::StandaloneTextContentPart;
    use aelita_protocol::openai::completions::request::ChatReasoningEffort;
    use aelita_protocol::openai::responses::compaction::CompactItem;
    use aelita_protocol::openai::responses::input::{InputCompactionTrigger, InputItem};
    use aelita_protocol::openai::responses::request::{
        BackgroundCompletionWindow, BackgroundOptions, ConversationParam, ResponseInput,
        ResponsesRequestOptions,
    };
    use aelita_protocol::openai::responses::tools::{McpTool, Tool as ResponsesTool};

    // 1. Anthropic real doc request regressions.
    let anth_docs = extract_anthropic_doc_curl_requests(OFFICIAL_ANTHROPIC_DOC);
    let base_anth: CreateMessageRequest = serde_json::from_value(anth_docs[0].clone()).unwrap();

    // 1a. Mid-conversation role: "system" allowed immediately after assistant ending in server tool result.
    let mut after_server_tool = base_anth.clone();
    let srv_res: InputContentBlock = serde_json::from_value(json!({
        "type": "web_search_tool_result",
        "tool_use_id": "srvtoolu_1",
        "content": []
    }))
    .unwrap();
    after_server_tool.messages.push(MessageParam::Assistant {
        content: MessageContent::Blocks(vec![srv_res.clone()]),
    });
    after_server_tool.messages.push(MessageParam::System {
        content: Some(SystemMessageContent::Text("Keep answer concise.".to_owned())),
        clear_at: None,
        output_config: None,
    });
    assert!(serialize_anthropic_messages_request(&after_server_tool).is_ok());

    // 1b. Trailing assistant ending with server tool result (pause_turn) is NOT rejected with output_config.format.
    let mut pause_with_schema = base_anth.clone();
    pause_with_schema.messages.push(MessageParam::Assistant {
        content: MessageContent::Blocks(vec![srv_res]),
    });
    pause_with_schema.output_config = Some(OutputConfig {
        effort: None,
        format: Some(JsonOutputFormat {
            ty: JsonOutputFormatType::JsonSchema,
            schema: serde_json::from_value(json!({
                "type": "object",
                "properties": { "ok": { "type": "boolean" } },
                "additionalProperties": false
            }))
            .unwrap(),
        }),
        task_budget: None,
    });
    assert!(serialize_anthropic_messages_request(&pause_with_schema).is_ok());

    // 1c. Forward-compatible non-empty unknown ServerToolName accepted; empty rejected.
    let mut unknown_srv = base_anth.clone();
    unknown_srv.messages.push(MessageParam::Assistant {
        content: MessageContent::Blocks(vec![
            serde_json::from_value(json!({
                "type": "server_tool_use",
                "id": "srvtoolu_new",
                "name": "future_search_2027",
                "input": {}
            }))
            .unwrap(),
        ]),
    });
    assert!(serialize_anthropic_messages_request(&unknown_srv).is_ok());
    let mut empty_srv = base_anth.clone();
    empty_srv.messages.push(MessageParam::Assistant {
        content: MessageContent::Blocks(vec![
            serde_json::from_value(json!({
                "type": "server_tool_use",
                "id": "srvtoolu_empty",
                "name": "",
                "input": {}
            }))
            .unwrap(),
        ]),
    });
    assert!(serialize_anthropic_messages_request(&empty_srv).is_err());

    // 1d. thread.continue rejects empty previous_message_id, system, or tools.
    let mut thread_cont = base_anth.clone();
    thread_cont.system = None;
    thread_cont.tools = None;
    thread_cont.thread = Some(ThreadParam::Continue {
        previous_message_id: "msg_prev_1".to_owned(),
    });
    assert!(serialize_anthropic_messages_request(&thread_cont).is_ok());
    let mut thread_with_sys = thread_cont.clone();
    thread_with_sys.system = Some(SystemPromptParam::Text("sys".to_owned()));
    assert!(serialize_anthropic_messages_request(&thread_with_sys).is_err());
    let mut thread_empty_id = thread_cont;
    thread_empty_id.thread = Some(ThreadParam::Continue {
        previous_message_id: String::new(),
    });
    assert!(serialize_anthropic_messages_request(&thread_empty_id).is_err());

    // 1e. 2026-10-21 rejects non-empty citations inside user message text block.
    let mut user_cite = base_anth;
    user_cite.messages = vec![
        serde_json::from_value(json!({
            "role": "user",
            "content": [{
                "type": "text",
                "text": "hello",
                "citations": [{
                    "type": "char_location",
                    "cited_text": "h",
                    "document_index": 0,
                    "document_title": null,
                    "start_char_index": 0,
                    "end_char_index": 1
                }]
            }]
        }))
        .unwrap(),
    ];
    assert!(serialize_anthropic_messages_request(&user_cite).is_err());

    // 1f. Anthropic projection preserves tool_result inner cache_control, hoists error File, projects Refusal, keeps seam newline, ignores unused compaction in a.content when messages_content is sendable.
    let m = model_id("claude-opus-5-5");
    let ep_other = EndpointUrl::try_new(Arc::<str>::from("https://api.openai.com/v1")).unwrap();
    let call_ok = ToolCallId::try_new(Arc::<str>::from("toolu_ok")).unwrap();
    let call_err = ToolCallId::try_new(Arc::<str>::from("toolu_err")).unwrap();
    let mut ctx_anth = Context::new();
    ctx_anth.push(ConversationItem::ToolResult(ToolResultItem::with_outputs(
        call_ok,
        vec![ToolExecOutput::Text(Text::new(
            "cached output",
            Some(CacheControl::ephemeral()),
        ))],
        false,
    )));
    ctx_anth.push(ConversationItem::ToolResult(ToolResultItem::with_outputs(
        call_err,
        vec![
            ToolExecOutput::Text(Text::new("failed", None)),
            ToolExecOutput::File(File::new().with_file_data("plain err doc", "err.txt")),
        ],
        true,
    )));
    ctx_anth.push(ConversationItem::Assistant(
        make_assistant(vec![
            ContentBlock::text("first", None),
            ContentBlock::Image(Image::base64_png("AAAA", None)),
            ContentBlock::Refusal(RefusalContent {
                refusal: "declined".to_owned(),
            }),
        ]),
    ));
    ctx_anth.push(make_user(vec![PromptContent::text("next")]));
    ctx_anth.push(ConversationItem::Assistant(
        make_assistant(vec![ContentBlock::Compaction(Box::new(NativeCompaction {
            origin: CompactionOrigin::new(ApiProtocol::OpenAiResponses, ep_other.clone(), m.clone()),
            payload: CompactionPayload::Responses {
                output: vec![CompactItem::Compaction {
                    id: None,
                    encrypted_content: "enc".to_owned(),
                }],
            },
        }))])
        .with_messages_content(vec![MessagesContentBlock::Text(TextBlock {
            text: "native answer".to_owned(),
            citations: None,
            cache_control: None,
        })]),
    ));
    let anth_out: Value = serde_json::from_slice(
        &serialize_request(
            ApiProtocol::AnthropicMessages,
            &SerializationRequest::new(&ctx_anth, &InferenceConfig::new(&m, max_tok(1024))),
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(
        anth_out["messages"][0]["content"][0]["content"][0]["cache_control"]["type"],
        "ephemeral"
    );
    assert_eq!(anth_out["messages"][0]["content"][2]["type"], "document");
    assert_eq!(anth_out["messages"][1]["content"][0]["text"], "first\n");
    assert_eq!(anth_out["messages"][1]["content"][1]["text"], "declined");
    assert_eq!(anth_out["messages"][3]["content"][0]["text"], "native answer");

    // 2. OpenAI Chat Completions regressions grounded in recorded HTTP-200 cassette.
    let cassettes: Vec<Value> = serde_json::from_str(include_str!(
        "../../aelita-protocol/tests/fixtures/openai_chat_recorded_cassettes.json"
    ))
    .unwrap();
    let first_ok_req = cassettes
        .iter()
        .find(|entry| entry["status"].as_i64() == Some(200))
        .unwrap()["request"]
        .clone();
    let mut many_bp: CreateChatCompletionRequest =
        serde_json::from_value(first_ok_req).unwrap();
    let bp_part: StandaloneTextContentPart = serde_json::from_value(json!({
        "type": "text",
        "text": "seg",
        "prompt_cache_breakpoint": { "mode": "explicit" }
    }))
    .unwrap();
    many_bp.messages.insert(
        0,
        serde_json::from_value(json!({
            "role": "system",
            "content": vec![bp_part; 85]
        }))
        .unwrap(),
    );
    assert!(serialize_openai_chat_completions_request(&many_bp).is_ok());

    // 2b. tool_choice & parallel_tool_calls preserved when tools are passed through opts.tools; opts.max_tokens suppresses max_completion_tokens; opts.reasoning_effort switches system role to developer; empty file_data is stripped.
    let chat_tool = serde_json::from_value(json!({
        "type": "function",
        "function": { "name": "lookup", "parameters": { "type": "object" } }
    }))
    .unwrap();
    let chat_opts = ChatCompletionRequestOptions {
        tools: Some(vec![chat_tool]),
        max_tokens: Some(256),
        reasoning_effort: Some(ChatReasoningEffort::High),
        ..ChatCompletionRequestOptions::default()
    };
    let hosted_placeholder = [HostedTool::WebSearch];
    let tc_req = ToolChoice::Required;
    let tools_cfg =
        ToolsConfig::try_new(None, &hosted_placeholder, Some(&tc_req), Some(false)).unwrap();
    let mut ctx_chat = Context::new();
    ctx_chat.push(ConversationItem::System(SystemItem::primary("Be precise.")));
    let mut file_with_empty_data = File::new();
    file_with_empty_data.file_id = Some(FileId::try_new(Arc::<str>::from("file_123")).unwrap());
    file_with_empty_data.file_data = Some(Arc::<str>::from(""));
    ctx_chat.push(make_user(vec![PromptContent::File(file_with_empty_data)]));
    let chat_model = model_id("gpt-5.4");
    let chat_cfg = InferenceConfig::new(&chat_model, max_tok(1024))
        .with_tools(tools_cfg)
        .with_openai_chat_completions(&chat_opts);
    let chat_out: Value = serde_json::from_slice(
        &serialize_request(
            ApiProtocol::OpenAiChatCompletions,
            &SerializationRequest::new(&ctx_chat, &chat_cfg),
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(chat_out["tool_choice"], "required");
    assert_eq!(chat_out["parallel_tool_calls"], false);
    assert_eq!(chat_out["max_tokens"], 256);
    assert!(chat_out.get("max_completion_tokens").is_none());
    assert_eq!(chat_out["messages"][0]["role"], "developer");
    assert!(chat_out["messages"][1]["content"][0]["file"].get("file_data").is_none());

    // 3. OpenAI Responses regressions: WebSocket omits HTTP-only background/background_options and writes generate/stream_id; multiple refusals kept; opts.input override skips unused compaction; conversation + previous_response_id, non-final compaction_trigger, and ambiguous mcp target rejected.
    let resp_model = model_id("gpt-5.4");
    let mut ctx_ref = Context::new();
    ctx_ref.push(ConversationItem::Assistant(make_assistant(vec![
        ContentBlock::Refusal(RefusalContent {
            refusal: "reason 1".to_owned(),
        }),
        ContentBlock::Refusal(RefusalContent {
            refusal: "reason 2".to_owned(),
        }),
    ])));
    let ref_out: Value = serde_json::from_slice(
        &serialize_request(
            ApiProtocol::OpenAiResponses,
            &SerializationRequest::new(&ctx_ref, &InferenceConfig::new(&resp_model, max_tok(1024))),
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(ref_out["input"][0]["content"].as_array().unwrap().len(), 2);
    assert_eq!(ref_out["input"][0]["content"][0]["refusal"], "reason 1");
    assert_eq!(ref_out["input"][0]["content"][1]["refusal"], "reason 2");

    let ws_opts = ResponsesRequestOptions {
        background: Some(true),
        background_options: Some(BackgroundOptions {
            completion_window: Some(BackgroundCompletionWindow::Hours2),
            continuation_id: None,
        }),
        ..ResponsesRequestOptions::default()
    };
    let ws_cfg = InferenceConfig::new(&resp_model, max_tok(1024))
        .with_stream(true)
        .with_openai_responses(&ws_opts);
    let ws_out: Value = serde_json::from_slice(
        &serialize_request(
            ApiProtocol::OpenAiResponses,
            &SerializationRequest::new(&ctx_ref, &ws_cfg).with_mode(RequestMode::WebSocket(
                WebSocketFrame {
                    delta_items: &[],
                    previous_response_id: Some("resp_1"),
                    metadata: None,
                    generate: Some(false),
                    stream_id: Some("fork_a"),
                },
            )),
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(ws_out["generate"], false);
    assert_eq!(ws_out["stream_id"], "fork_a");
    assert!(ws_out.get("stream").is_none());
    assert!(ws_out.get("background").is_none());
    assert!(ws_out.get("background_options").is_none());

    let mut ctx_override = Context::new();
    ctx_override.push(ConversationItem::Compaction(CompactionItem::native(
        NativeCompaction {
            origin: CompactionOrigin::new(
                ApiProtocol::AnthropicMessages,
                ep_other,
                m,
            ),
            payload: CompactionPayload::Anthropic(AnthropicCompactionBlock {
                content: Some("anth".to_owned()),
                encrypted_content: None,
                signature: None,
                tool_changes: None,
            }),
        },
        None,
        None,
    )));
    let override_opts = ResponsesRequestOptions {
        input: Some(ResponseInput::Text("override".to_owned())),
        ..ResponsesRequestOptions::default()
    };
    assert!(
        serialize_request(
            ApiProtocol::OpenAiResponses,
            &SerializationRequest::new(
                &ctx_override,
                &InferenceConfig::new(&resp_model, max_tok(1024))
                    .with_openai_responses(&override_opts),
            ),
        )
        .is_ok()
    );

    let conflict_conv = ResponsesRequestOptions {
        previous_response_id: Some("resp_1".to_owned()),
        conversation: Some(ConversationParam::Id("conv_1".to_owned())),
        ..ResponsesRequestOptions::default()
    };
    assert!(
        serialize_request(
            ApiProtocol::OpenAiResponses,
            &SerializationRequest::new(
                &ctx_ref,
                &InferenceConfig::new(&resp_model, max_tok(1024))
                    .with_openai_responses(&conflict_conv),
            ),
        )
        .is_err()
    );

    let non_final_trigger = ResponsesRequestOptions {
        input: Some(ResponseInput::Items(vec![
            InputItem::CompactionTrigger(InputCompactionTrigger::default()),
            serde_json::from_value(json!({"role": "user", "content": "after"})).unwrap(),
        ])),
        ..ResponsesRequestOptions::default()
    };
    assert!(
        serialize_request(
            ApiProtocol::OpenAiResponses,
            &SerializationRequest::new(
                &ctx_ref,
                &InferenceConfig::new(&resp_model, max_tok(1024))
                    .with_openai_responses(&non_final_trigger),
            ),
        )
        .is_err()
    );

    let mcp_no_target = ResponsesRequestOptions {
        tools: Some(vec![ResponsesTool::Mcp(Box::new(McpTool {
            server_label: "srv".to_owned(),
            allowed_callers: None,
            allowed_tools: None,
            authorization: None,
            connector_id: None,
            defer_loading: None,
            headers: None,
            require_approval: None,
            server_description: None,
            server_url: None,
            tunnel_id: None,
        }))]),
        ..ResponsesRequestOptions::default()
    };
    assert!(
        serialize_request(
            ApiProtocol::OpenAiResponses,
            &SerializationRequest::new(
                &ctx_ref,
                &InferenceConfig::new(&resp_model, max_tok(1024))
                    .with_openai_responses(&mcp_no_target),
            ),
        )
        .is_err()
    );
}
