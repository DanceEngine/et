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

#[path = "official_spec_conformance/live.rs"]
mod live;

use std::collections::BTreeMap;
use std::sync::Arc;
use std::{env, fs};

use aelita_protocol_serialization::anthropic_types::types::input::{
    MessageContent, MessageParam, SystemMessageContent,
};
use aelita_protocol_serialization::anthropic_types::types::request::{
    JsonOutputFormat, JsonOutputFormatType, Metadata, OutputConfig, RequestSpeed, ThreadParam,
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
    ToolCallerKind, ToolChoice, ToolDefinition, ToolSchemaRef, ToolSpec, ToolsConfig, TopP,
    WebSocketFrame, WebSocketMetadata, serialize_anthropic_messages_request,
    serialize_openai_chat_completions_request, serialize_request, serialize_request_to_writer,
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
    CompactionSummaryText, ContainerId, EndpointUrl, FileId, MediaUrl, ModelId, PromptId, PromptSegmentSource,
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
        .with_cache_control(CacheControl::ephemeral_with_ttl(CacheTtl::FiveMinutes)),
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
        PromptContent::Text(Text::new("Line 1", None)),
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

    // 工具选择、并行开关和流式开关分别取值，核对三个协议不同的嵌套与极性。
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
        for (parallel, stream) in [(false, false), (true, false), (false, true), (true, true)] {
            let tools_cfg =
                ToolsConfig::try_new(Some(&tools), &hosted, Some(tc), Some(parallel)).unwrap();
            let cfg = InferenceConfig::new(&test_model, max_tok(8192))
                .with_stream(stream)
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
            for body in [&chat, &resp, &anth] {
                assert_eq!(body["stream"], stream);
            }
            assert_eq!(chat["parallel_tool_calls"], parallel);
            assert_eq!(resp["parallel_tool_calls"], parallel);
            assert!(anth.get("parallel_tool_calls").is_none());
            let (chat_choice, response_choice, messages_choice) = match tc {
                ToolChoice::Auto => (
                    json!("auto"),
                    json!("auto"),
                    json!({"type":"auto", "disable_parallel_tool_use":!parallel}),
                ),
                ToolChoice::Required => (
                    json!("required"),
                    json!("required"),
                    json!({"type":"any", "disable_parallel_tool_use":!parallel}),
                ),
                ToolChoice::None => (json!("none"), json!("none"), json!({"type":"none"})),
                ToolChoice::Function { name } => (
                    json!({"type":"function","function":{"name":name.as_str()}}),
                    json!({"type":"function","name":name.as_str()}),
                    json!({"type":"tool","name":name.as_str(),"disable_parallel_tool_use":!parallel}),
                ),
            };
            assert_eq!(chat["tool_choice"], chat_choice);
            assert_eq!(resp["tool_choice"], response_choice);
            assert_eq!(anth["tool_choice"], messages_choice);
            assert_eq!(chat["verbosity"], "medium");
            assert_eq!(resp["text"]["verbosity"], "medium");
            assert_eq!(chat["stop"], anth["stop_sequences"]);
            assert!(resp.get("stop").is_none() && resp.get("stop_sequences").is_none());
        }
    }

    // 七档推理强度分别检查 Chat 平铺、Responses 嵌套和 Messages 的可用档位。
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
        let chat = validate_bytes(
            &v_chat,
            &serialize_request(ApiProtocol::OpenAiChatCompletions, &req).unwrap(),
            &format!("chat_reason_{idx}"),
        );
        let resp = validate_bytes(
            &v_resp,
            &serialize_request(ApiProtocol::OpenAiResponses, &req).unwrap(),
            &format!("resp_reason_{idx}"),
        );
        let wire_effort = ["none", "minimal", "low", "medium", "high", "xhigh", "max"][idx];
        assert_eq!(chat["reasoning_effort"], wire_effort);
        assert_eq!(
            chat["messages"][0]["role"],
            if idx == 0 { "system" } else { "developer" }
        );
        assert!(chat.get("reasoning").is_none() && chat.get("include").is_none());
        assert_eq!(resp["reasoning"]["effort"], wire_effort);
        assert_eq!(
            resp["reasoning"]["summary"].as_str(),
            match summary {
                ReasoningSummary::None => None,
                ReasoningSummary::Auto => Some("auto"),
                ReasoningSummary::Concise => Some("concise"),
                ReasoningSummary::Detailed => Some("detailed"),
            }
        );
        assert_eq!(
            anth["output_config"]["effort"].as_str(),
            (idx >= 2).then_some(wire_effort)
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

    // 七档服务级别在三个接口上的字段不同，未支持的级别应完全省略。
    for (tier, value) in [
        (ServiceTier::Auto, "auto"),
        (ServiceTier::Standard, "default"),
        (ServiceTier::Flex, "flex"),
        (ServiceTier::Scale, "scale"),
        (ServiceTier::Priority, "priority"),
        (ServiceTier::Fast, "fast"),
        (ServiceTier::Ultrafast, "ultrafast"),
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
        assert_eq!(resp["service_tier"], value);
        if tier == ServiceTier::Ultrafast {
            assert!(chat.get("service_tier").is_none());
        } else {
            assert_eq!(chat["service_tier"], value);
        }
        let (messages_tier, speed) = match tier {
            ServiceTier::Auto => (Some("auto"), None),
            ServiceTier::Standard => (Some("standard_only"), None),
            ServiceTier::Fast => (None, Some("fast")),
            ServiceTier::Flex
            | ServiceTier::Priority
            | ServiceTier::Scale
            | ServiceTier::Ultrafast => (None, None),
        };
        assert_eq!(
            anth.get("service_tier"),
            messages_tier.map(Value::from).as_ref()
        );
        assert_eq!(anth.get("speed"), speed.map(Value::from).as_ref());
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
    for (verb, literal) in [
        (TextVerbosity::Low, "low"),
        (TextVerbosity::Medium, "medium"),
        (TextVerbosity::High, "high"),
    ] {
        let cfg = InferenceConfig::new(&m, max_tok(2048))
            .with_tools(ToolsConfig::from_custom(&tools_spec))
            .with_output_format(&fmt_text)
            .with_text_verbosity(verb);
        let req = SerializationRequest::new(&ctx, &cfg);
        let anth = validate_bytes(
            &v_anth_ga,
            &serialize_request(ApiProtocol::AnthropicMessages, &req).unwrap(),
            &format!("anth_text_{verb:?}"),
        );
        let chat = validate_bytes(
            &v_chat,
            &serialize_request(ApiProtocol::OpenAiChatCompletions, &req).unwrap(),
            &format!("chat_text_{verb:?}"),
        );
        let responses = validate_bytes(
            &v_resp,
            &serialize_request(ApiProtocol::OpenAiResponses, &req).unwrap(),
            &format!("resp_text_{verb:?}"),
        );
        assert!(anth.get("output_config").is_none() && anth.get("verbosity").is_none());
        assert_eq!(chat["verbosity"], literal);
        assert_eq!(chat["response_format"], json!({"type":"text"}));
        assert_eq!(
            responses["text"],
            json!({"format":{"type":"text"},"verbosity":literal})
        );
    }
    let cfg_obj = InferenceConfig::new(&m, max_tok(2048)).with_output_format(&fmt_obj);
    let req_obj = SerializationRequest::new(&ctx, &cfg_obj);
    let anth_obj = validate_bytes(
        &v_anth_ga,
        &serialize_request(ApiProtocol::AnthropicMessages, &req_obj).unwrap(),
        "anthropic_omits_json_object",
    );
    assert!(anth_obj.get("output_config").is_none());
    assert!(anth_obj.get("output_format").is_none());
    let chat_obj = validate_bytes(
        &v_chat,
        &serialize_request(ApiProtocol::OpenAiChatCompletions, &req_obj).unwrap(),
        "chat_json_object",
    );
    let resp_obj = validate_bytes(
        &v_resp,
        &serialize_request(ApiProtocol::OpenAiResponses, &req_obj).unwrap(),
        "resp_json_object",
    );
    assert_eq!(chat_obj["response_format"], json!({"type":"json_object"}));
    assert_eq!(resp_obj["text"]["format"], chat_obj["response_format"]);

    let cfg_loose = InferenceConfig::new(&m, max_tok(2048)).with_output_format(&fmt_loose);
    let req_loose = SerializationRequest::new(&ctx, &cfg_loose);
    let chat_schema = validate_bytes(
        &v_chat,
        &serialize_request(ApiProtocol::OpenAiChatCompletions, &req_loose).unwrap(),
        "chat_loose_schema",
    );
    let response_schema = validate_bytes(
        &v_resp,
        &serialize_request(ApiProtocol::OpenAiResponses, &req_loose).unwrap(),
        "resp_loose_schema",
    );
    for schema_obj in [
        &chat_schema["response_format"]["json_schema"],
        &response_schema["text"]["format"],
    ] {
        assert_eq!(schema_obj["strict"], false);
        assert_eq!(schema_obj["name"], "loose");
        assert_eq!(schema_obj["schema"], schema);
    }

    // 6. Derived modes: Anthropic Beta Compact, Responses Compact, CompactTrigger, WebSocket, Codex, Chat audio ref
    let cfg_base = InferenceConfig::new(&gpt5, max_tok(4096)).with_system(&sp);
    let req_base = SerializationRequest::new(&ctx, &cfg_base);
    let anth_compact = validate_bytes(
        &v_anth_beta,
        &serialize_request(
            ApiProtocol::AnthropicMessages,
            &req_base.with_mode(RequestMode::Compact),
        )
        .unwrap(),
        "anth_beta_compact",
    );
    let compact = validate_bytes(
        &v_resp_compact,
        &serialize_request(
            ApiProtocol::OpenAiResponses,
            &req_base.with_mode(RequestMode::Compact),
        )
        .unwrap(),
        "resp_compact",
    );
    let trigger = validate_bytes(
        &v_resp,
        &serialize_request(
            ApiProtocol::OpenAiResponses,
            &req_base.with_mode(RequestMode::CompactTrigger),
        )
        .unwrap(),
        "resp_compact_trigger",
    );
    assert_eq!(anth_compact["compaction"]["type"], "summarize");
    assert!(compact.get("stream").is_none() && compact.get("max_output_tokens").is_none());
    assert_eq!(
        trigger["input"].as_array().unwrap().last().unwrap()["type"],
        "compaction_trigger"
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
    let ws_event = validate_bytes(
        &v_resp_ws,
        &serialize_request(
            ApiProtocol::OpenAiResponses,
            &req_base.with_mode(RequestMode::WebSocket(ws)),
        )
        .unwrap(),
        "resp_ws_create",
    );
    assert_eq!(
        ws_event["previous_response_id"],
        ws.previous_response_id.unwrap()
    );
    assert_eq!(ws_event["stream_id"], ws.stream_id.unwrap());
    assert_eq!(
        ws_event["metadata"]["x-codex-turn-state"],
        ws.metadata.unwrap().turn_state.unwrap()
    );

    let mut ctx_audio_ref = Context::new();
    ctx_audio_ref.push(make_user(vec![PromptContent::text("hi")]));
    ctx_audio_ref.push(ConversationItem::Assistant(
        make_assistant(vec![ContentBlock::text("hello", None)]).with_audio(AudioReference {
            id: "audio_id_1".to_owned(),
        }),
    ));
    let audio = validate_bytes(
        &v_chat,
        &serialize_request(
            ApiProtocol::OpenAiChatCompletions,
            &SerializationRequest::new(&ctx_audio_ref, &cfg_base),
        )
        .unwrap(),
        "chat_audio_ref",
    );
    assert_eq!(
        audio["messages"].as_array().unwrap().last().unwrap()["audio"],
        json!({"id":"audio_id_1"})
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
        // 按需压缩块替换了已摘要的消息，在历史中必须排第一。
        MessagesContentBlock::Compaction(AnthropicCompactionBlock {
            content: Some("summary".to_owned()),
            encrypted_content: Some("enc".to_owned()),
            signature: Some("sig".to_owned()),
            tool_changes: None,
        }),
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
    ctx.push(ConversationItem::Assistant(
        make_assistant(Vec::new()).with_messages_content(all_blocks),
    ));
    ctx.push(make_user(vec![PromptContent::text("continue")]));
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
    assert_eq!(val["messages"][0]["content"].as_array().unwrap().len(), 18);
    assert_eq!(val["messages"][0]["content"][0]["type"], "compaction");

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
    let compaction = validate_bytes(
        &v_anth_beta,
        &serialize_request(
            ApiProtocol::AnthropicMessages,
            &SerializationRequest::new(&ctx_cmp, &cfg),
        )
        .unwrap(),
        "anthropic_beta_compaction_item",
    );

    // 带签名的按需压缩历史不能随线程发送，也不能通过丢掉历史来继续生成。
    let opts = AnthropicRequestOptions {
        thread: Some(ThreadParam::Create),
        ..Default::default()
    };
    let mut native: CreateMessageRequest = serde_json::from_value(compaction).unwrap();
    assert!(serialize_anthropic_messages_request(&native).is_ok());
    let mut misplaced = native.clone();
    misplaced.messages.reverse();
    assert!(serialize_anthropic_messages_request(&misplaced).is_err());
    let mut duplicate = native.clone();
    duplicate.messages.push(native.messages[0].clone());
    assert!(serialize_anthropic_messages_request(&duplicate).is_err());

    // 续轮只去掉不兼容的阈值压缩和任务剩余量，继续发送普通回复的配置。
    let replay: AnthropicRequestOptions = serde_json::from_value(json!({
        "context_management":{"edits":[
            {"type":"compact_20260112","pause_after_compaction":true},
            {"type":"clear_thinking_20251015","keep":"all"}
        ]},
        "output_config":{"task_budget":{"type":"tokens","total":4096,"remaining":2048}}
    })).unwrap();
    let cfg_replay = cfg.with_anthropic(&replay);
    let continued = serialize_request(
        ApiProtocol::AnthropicMessages,
        &SerializationRequest::new(&ctx_cmp, &cfg_replay),
    ).unwrap();
    let continued = validate_bytes(&v_anth_beta, &continued, "带签名压缩历史的续轮");
    assert_eq!(continued["context_management"]["edits"], json!([
        {"type":"clear_thinking_20251015","keep":"all"}
    ]));
    assert_eq!(continued["output_config"]["task_budget"], json!({"type":"tokens","total":4096}));
    let mut replay_native = native.clone();
    replay_native.context_management = replay.context_management;
    replay_native.output_config = replay.output_config;
    let bytes = serialize_anthropic_messages_request(&replay_native).unwrap();
    assert_eq!(serde_json::from_slice::<Value>(&bytes).unwrap(), continued);
    native.thread.clone_from(&opts.thread);
    let err = serialize_anthropic_messages_request(&native).unwrap_err();
    assert!(err.to_string().contains("signature"), "{err}");

    // 官方阈值压缩示例可用无签名的摘要块重新建立线程。
    let mut threshold = serde_json::to_value(&native).unwrap();
    let summary = &mut threshold["messages"][0]["content"][0];
    summary.as_object_mut().unwrap().remove("signature");
    summary.as_object_mut().unwrap().remove("encrypted_content");
    let threshold: CreateMessageRequest = serde_json::from_value(threshold).unwrap();
    let bytes = serialize_anthropic_messages_request(&threshold).unwrap();
    let sent = validate_bytes(&v_anth_beta, &bytes, "阈值压缩后新建线程");
    assert_eq!(sent["messages"][0]["content"][0]["type"], "compaction");
    assert_eq!(sent["thread"]["type"], "create");

    let threaded = cfg.with_anthropic(&opts);
    for history in [&ctx, &ctx_cmp] {
        let request = SerializationRequest::new(history, &threaded);
        let mut buf = Vec::new();
        let err = serialize_request_to_writer(ApiProtocol::AnthropicMessages, &request, &mut buf)
            .unwrap_err();
        assert!(err.to_string().contains("signature"), "{err}");
        assert!(buf.is_empty());
    }
}

#[test]
fn responses_pdf_preserves_supported_detail_and_ignores_image_only_detail() {
    // 同一份实测 PDF 经共用入口发送，文件不支持的图片精度不能使正文和附件一起丢失。
    let pdf = include_str!("official_spec_conformance/hello_pdf.data");
    let samples: Vec<Value> = serde_json::from_str(OSS_RECORDED_CHAT_CASSETTES).unwrap();
    let request = &recorded_chat(&samples, "allowed_tools_turn0")["request"];
    let model = model_id(request["model"].as_str().unwrap());
    let cfg = InferenceConfig::new(&model, max_tok(2048));
    let schema = compile_schema(SCHEMA_OPENAI_RESPONSES);
    let encode = |file| {
        let items = [make_user(vec![
            PromptContent::text("what is in this file?"),
            PromptContent::File(file),
        ])];
        serialize_request(
            ApiProtocol::OpenAiResponses,
            &SerializationRequest::from_items(&items, &cfg),
        ).unwrap()
    };
    let file = File::new().with_file_data(pdf, "hello.pdf");
    let plain = encode(file.clone());
    for detail in ["auto", "low", "high"] {
        let bytes = encode(file.clone().with_detail(detail));
        let body = validate_bytes(&schema, &bytes, "Responses PDF 精度");
        let parts = &body["input"][0]["content"];
        assert_eq!(parts[0]["text"], "what is in this file?");
        assert_eq!(parts[1]["detail"], detail);
        assert_eq!(parts[1]["filename"], "hello.pdf");
        assert!(parts[1]["file_data"] == pdf);
    }
    assert!(encode(file.with_detail("original")) == plain);
}

#[test]
fn shared_settings_only_affect_protocols_that_support_them() {
    let recordings: Vec<Value> = serde_json::from_str(OSS_RECORDED_CHAT_CASSETTES).unwrap();
    let request = &recorded_chat(&recordings, "allowed_tools_turn0")["request"];
    let model = model_id(request["model"].as_str().unwrap());
    let items = [make_user(vec![PromptContent::text(
        request["messages"][0]["content"].as_str().unwrap(),
    )])];
    let function = &request["tools"][0]["function"];
    let name = ToolName::try_new(Arc::<str>::from(function["name"].as_str().unwrap())).unwrap();
    let result = &request["tools"][2]["function"]["parameters"];
    let basic = ToolDefinition::new(
        &name,
        function["description"].as_str(),
        &function["parameters"],
    )
    .with_strict(function["strict"].as_bool().unwrap());
    let callers = [
        ToolCallerKind::Programmatic,
        ToolCallerKind::Direct,
        ToolCallerKind::Unknown("code_execution_20260120".to_owned()),
    ];
    let extended = basic
        .with_allowed_callers(&callers)
        .with_defer_loading(true)
        .with_async(true)
        .with_output_schema(ToolSchemaRef::Value(result));
    let base = InferenceConfig::new(&model, max_tok(4096));
    let encode = |protocol, tool: ToolDefinition<'_>, config: InferenceConfig<'_>| {
        let tools = [tool];
        let cfg = config.with_tools(ToolsConfig::from_custom(&tools));
        serialize_request(protocol, &SerializationRequest::from_items(&items, &cfg)).unwrap()
    };
    let chat = ApiProtocol::OpenAiChatCompletions;
    let anth = ApiProtocol::AnthropicMessages;
    let responses = ApiProtocol::OpenAiResponses;
    let ultra = base.with_service_tier(ServiceTier::Ultrafast);
    // Chat 只发送基础函数定义，忽略的属性不能改变请求的其他部分。
    let plain_chat = encode(chat, basic, base);
    assert_eq!(encode(chat, extended, ultra), plain_chat);
    assert_eq!(
        encode(chat, basic.with_allowed_callers(&callers[..1]), base),
        plain_chat
    );

    // 同一份调用方列表分别保留各接口支持的值，不把不支持的值映射为其他权限。
    let anth_body = validate_bytes(
        &compile_schema(SCHEMA_ANTHROPIC_GA),
        &encode(anth, extended, ultra),
        "anthropic_shared_tool",
    );
    let tool = &anth_body["tools"][0];
    assert_eq!(
        tool["allowed_callers"],
        json!(["direct", "code_execution_20260120"])
    );
    assert_eq!(tool["defer_loading"], true);
    assert!(tool.get("async").is_none());
    assert!(tool.get("output_schema").is_none());
    assert!(anth_body.get("service_tier").is_none());
    assert!(anth_body.get("speed").is_none());
    let resp_body = validate_bytes(
        &compile_schema(SCHEMA_OPENAI_RESPONSES),
        &encode(responses, extended, ultra),
        "responses_shared_tool",
    );
    let tool = &resp_body["tools"][0];
    assert_eq!(tool["allowed_callers"], json!(["programmatic", "direct"]));
    assert_eq!(tool["defer_loading"], true);
    assert_eq!(tool["async"], true);
    assert_eq!(&tool["output_schema"], result);
    assert_eq!(resp_body["service_tier"], "ultrafast");

    let plain_anth = encode(anth, basic, base);
    // 旧版录制的 Schema 没有关闭额外属性，作为输出定义时不继承输入的 strict。
    let legacy = recorded_chat(&recordings, "deprecated_functions_and_function_call");
    let output = &legacy["request"]["functions"][0]["parameters"];
    let raw = serde_json::to_string(output).unwrap();
    let raw_tool = basic.with_output_schema(ToolSchemaRef::RawJson(&raw));
    let value_tool = basic.with_output_schema(ToolSchemaRef::Value(output));
    let bytes = encode(responses, raw_tool, base);
    assert_eq!(bytes, encode(responses, value_tool, base));
    let body: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(body["tools"][0]["strict"], true);
    assert_eq!(&body["tools"][0]["output_schema"], output);

    // 同一份不完整的原文只影响声明该字段的 Responses 请求。
    let truncated = raw.strip_suffix('}').unwrap();
    let invalid = basic.with_output_schema(ToolSchemaRef::RawJson(truncated));
    assert_eq!(encode(chat, invalid, base), plain_chat);
    assert_eq!(encode(anth, invalid, base), plain_anth);
    let definitions = [invalid];
    let cfg = base.with_tools(ToolsConfig::from_custom(&definitions));
    let request = SerializationRequest::from_items(&items, &cfg);
    assert!(serialize_request(responses, &request).is_err());

    // 过滤后没有适用值时，整个字段省略，避免空列表或额外开启推理。
    let plain_resp = encode(responses, basic, base);
    assert_eq!(
        encode(anth, basic.with_allowed_callers(&callers[..1]), base),
        plain_anth
    );
    assert_eq!(
        encode(responses, basic.with_allowed_callers(&callers[2..]), base),
        plain_resp
    );
    let minimal = ReasoningConfig::from_effort(ReasoningEffort::Minimal, None);
    assert_eq!(
        encode(anth, basic, base.with_reasoning(minimal)),
        plain_anth
    );
    let manual = ReasoningConfig::budget(budget(1024), None);
    assert_eq!(
        encode(responses, basic, base.with_reasoning(manual)),
        plain_resp
    );

    // 相同预算下，仍应按独立的摘要或无状态配置请求加密内容。
    let stateless = base.with_store(false);
    assert_eq!(
        encode(responses, basic, stateless.with_reasoning(manual)),
        encode(responses, basic, stateless),
    );
    let summarized = ReasoningConfig::budget(budget(1024), Some(ReasoningSummary::Auto));
    let body: Value =
        serde_json::from_slice(&encode(responses, basic, base.with_reasoning(summarized))).unwrap();
    assert_eq!(body["reasoning"], json!({"summary": "auto"}));
    assert_eq!(body["include"], json!(["reasoning.encrypted_content"]));
}

#[test]
fn messages_merges_thinking_fields_and_checks_interleaved_budget() {
    use aelita_protocol::anthropic::types::request::{ThinkingConfig, ThinkingDisplay};

    // 使用已录制的天气工具和问题，分别经过共用入口与原生入口。
    let entries: Vec<Value> = serde_json::from_str(OSS_RECORDED_CHAT_CASSETTES).unwrap();
    let sample = &recorded_chat(&entries, "allowed_tools_turn0")["request"];
    let items = [make_user(vec![PromptContent::text(
        sample["messages"][0]["content"].as_str().unwrap(),
    )])];
    let function = &sample["tools"][0]["function"];
    let name = ToolName::try_new(Arc::<str>::from(function["name"].as_str().unwrap())).unwrap();
    let defs = [ToolDefinition::new(
        &name,
        function["description"].as_str(),
        &function["parameters"],
    )];
    let model = model_id("claude-sonnet-4-6");
    let base = InferenceConfig::new(&model, max_tok(2048));
    let encode = |opts: &AnthropicRequestOptions, reasoning, with_tools| {
        let config = base.with_anthropic(opts).with_reasoning(reasoning);
        let config = if with_tools {
            config.with_tools(ToolsConfig::from_custom(&defs))
        } else {
            config
        };
        serialize_request(
            ApiProtocol::AnthropicMessages,
            &SerializationRequest::from_items(&items, &config),
        )
    };
    let mut opts = AnthropicRequestOptions {
        thinking: Some(ThinkingConfig::Adaptive {
            display: Some(ThinkingDisplay::Summarized),
            block_binding: None,
        }),
        ..Default::default()
    };
    let effort = ReasoningConfig::from_effort(ReasoningEffort::Max, None);
    let bytes = encode(&opts, effort, true).unwrap();
    let body: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(body["thinking"], json!({"type":"adaptive","display":"summarized"}));
    assert_eq!(body["output_config"]["effort"], "max");
    let omitted = ReasoningConfig::from_effort(ReasoningEffort::Max, Some(ReasoningSummary::None));
    assert!(encode(&opts, omitted, true).is_err());
    let manual = ReasoningConfig::budget(budget(4096), None);
    assert!(encode(&opts, manual, true).is_err());
    opts.thinking = Some(ThinkingConfig::Enabled {
        budget_tokens: 4096,
        display: Some(ThinkingDisplay::Summarized),
        block_binding: None,
    });
    assert!(encode(&opts, manual, true).is_err());
    opts.betas = Some(vec!["interleaved-thinking-2025-05-14".to_owned()]);
    assert!(encode(&opts, manual, false).is_err());
    let bytes = encode(&opts, manual, true).unwrap();
    let body = validate_bytes(&compile_schema(SCHEMA_ANTHROPIC_GA), &bytes, "手动交错思考");
    assert_eq!(body["thinking"], json!({"type":"enabled","budget_tokens":4096,"display":"summarized"}));
    assert_eq!(body["max_tokens"], 2048);
    assert!(body.get("betas").is_none());
    assert!(encode(&opts, ReasoningConfig::budget(budget(1024), None), true).is_err());
    let mut native: CreateMessageRequest = serde_json::from_slice(&bytes).unwrap();
    assert!(serialize_anthropic_messages_request(&native).is_err());
    native.betas = opts.betas;
    let direct = serialize_anthropic_messages_request(&native).unwrap();
    assert_exact_json(&body, &serde_json::from_slice(&direct).unwrap(), "手动交错思考");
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

    // 2. Chat 拒绝超量停止序列。仅有不支持的音频时，过滤后没有可发送消息。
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
    let ogg = PromptContent::Audio(Audio::new("AAAA", "ogg"));
    ctx_bad_audio.push(make_user(vec![ogg.clone()]));
    assert!(
        serialize_request(
            ApiProtocol::OpenAiChatCompletions,
            &SerializationRequest::new(&ctx_bad_audio, &cfg),
        )
        .is_err()
    );

    // 前一轮仅含不支持的附件，本轮同时包含正文和附件。过滤结果必须与单独发送正文一致。
    ctx_bad_audio.push(make_user(vec![ogg, PromptContent::text("hi")]));
    assert_eq!(
        serialize_request(
            ApiProtocol::OpenAiChatCompletions,
            &SerializationRequest::new(&ctx_bad_audio, &cfg),
        )
        .unwrap(),
        serialize_request(
            ApiProtocol::OpenAiChatCompletions,
            &SerializationRequest::new(&ctx_user, &cfg),
        )
        .unwrap(),
    );

    // 共用工具列表无法单独确定工具来源。合并当前协议的定义后仍无工具，才拒绝强制选择。
    let tc_req = ToolChoice::Required;
    let selection = ToolsConfig::try_new(None, &[], Some(&tc_req), None).unwrap();
    let forced = cfg.with_tools(selection);
    for protocol in [
        ApiProtocol::OpenAiChatCompletions,
        ApiProtocol::OpenAiResponses,
        ApiProtocol::AnthropicMessages,
    ] {
        let request = SerializationRequest::new(&ctx_user, &forced);
        let mut sink = Vec::new();
        let error = serialize_request_to_writer(protocol, &request, &mut sink).unwrap_err();
        assert!(error.to_string().contains("tool_choice"), "{error}");
        assert!(sink.is_empty());
    }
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

    // 5. 未指定工具选择策略时，显式的两种并行开关都要通过 auto 发出。
    let tools = [ToolSpec {
        name: ToolName::try_new(Arc::<str>::from("ping")).unwrap(),
        description: None,
        parameters: json!({"type": "object"}),
    }];
    for parallel in [false, true] {
        let options = ToolsConfig::try_new(Some(&tools), &[], None, Some(parallel)).unwrap();
        let config = InferenceConfig::new(&sonnet, max_tok(2048)).with_tools(options);
        let body = validate_bytes(
            &v_anth_ga,
            &serialize_request(
                ApiProtocol::AnthropicMessages,
                &SerializationRequest::new(&ctx_user, &config),
            )
            .unwrap(),
            "anthropic_parallel_default_auto",
        );
        assert_eq!(
            body["tool_choice"],
            json!({"type":"auto", "disable_parallel_tool_use":!parallel}),
        );
    }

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

    // 官方 Message threads 与 Compaction at a token threshold 的编辑组合。
    let mut threaded = req.clone();
    threaded.thread = Some(ThreadParam::Create);
    threaded.compaction = Some(serde_json::from_value(json!({"type":"summarize"})).unwrap());
    let keep_all = json!({"type":"clear_thinking_20251015", "keep":"all"});
    let paused = json!({"type":"compact_20260112", "pause_after_compaction":true});
    let unsupported = [
        json!({"type":"clear_thinking_20251015"}),
        json!({"type":"clear_tool_uses_20250919"}),
        json!({"type":"compact_20260112"}),
        json!({"type":"compact_20260112", "pause_after_compaction":true, "instructions":expected["system"][0]["text"]}),
    ];
    let mixed = json!({"edits":[keep_all, unsupported[1], paused]});
    for (management, sent) in [
        (mixed, Some(json!({"edits":[keep_all, paused]}))),
        (json!({"edits":unsupported}), None),
    ] {
        threaded.context_management = Some(serde_json::from_value(management).unwrap());
        let bytes = serialize_anthropic_messages_request(&threaded).unwrap();
        let wire = validate_bytes(&validator, &bytes, "线程上下文编辑");
        assert_eq!(wire["thread"], json!({"type":"create"}));
        assert!(wire.get("compaction").is_none());
        assert_eq!(wire.get("context_management"), sent.as_ref());
    }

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
    // 首轮必须指向已声明的工具。续传则可以使用服务端保存的同一个定义。
    assert!(serialize_anthropic_messages_request(&req).is_ok());
    let mut missing = req.clone();
    missing.tools.as_mut().unwrap()[0] = serde_json::from_value(json!({
        "type":"web_search_20250305", "name":"web_search"
    }))
    .unwrap();
    assert!(serialize_anthropic_messages_request(&missing).is_err());
    let choice = ToolChoice::Function {
        name: ToolName::try_new(Arc::<str>::from(tool_name)).unwrap(),
    };
    let hosted = [HostedTool::WebSearch];
    let forced = ToolsConfig::try_new(None, &hosted, Some(&choice), None).unwrap();
    let bad_config = config.with_tools(forced);
    assert!(
        serialize_request(
            ApiProtocol::AnthropicMessages,
            &SerializationRequest::new(&history, &bad_config)
        )
        .is_err()
    );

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
            .with_stream(req.stream.unwrap());
        let unified = serialize_request(
            ApiProtocol::AnthropicMessages,
            &SerializationRequest::new(&context, &config.with_anthropic(&opts)),
        )
        .unwrap();
        let actual = validate_bytes(&validator, &unified, "统一入口续传");
        assert_exact_json(&continued, &actual, "统一入口续传");
        // 续轮只从共用配置指定函数名，定义由线程提供，无需再传任意占位工具。
        let selection = ToolsConfig::try_new(None, &[], Some(&choice), None).unwrap();
        let mut stored = opts.clone();
        stored.tool_choice = None;
        let cfg = config.with_anthropic(&stored).with_tools(selection);
        let request = SerializationRequest::new(&context, &cfg);
        assert_eq!(serialize_request(ApiProtocol::AnthropicMessages, &request).unwrap(), unified);
        let with_edits = AnthropicRequestOptions {
            compaction: threaded.compaction.clone(),
            context_management: threaded.context_management.clone(),
            ..opts
        };
        let filtered = config.with_anthropic(&with_edits);
        let standard = SerializationRequest::new(&context, &filtered);
        assert_eq!(serialize_request(ApiProtocol::AnthropicMessages, &standard).unwrap(), unified);
        // 显式指定压缩操作时，不能把调用方请求的操作悄悄换成普通推理。
        let compact = standard.with_mode(RequestMode::Compact);
        assert!(serialize_request(ApiProtocol::AnthropicMessages, &compact).is_err());
    }
}

#[test]
fn anthropic_native_tool_results_precede_the_user_text() {
    // 为调研的 read_file 示例补入官方工具调用 ID、空结果和跟随文本。
    // https://platform.claude.com/docs/en/agents-and-tools/tool-use/handle-tool-calls
    let survey =
        include_str!("../../../Doc/References/Anthropic/Anthropic_Messages_API调研_2026-12-11.md");
    let http = survey
        .split_once("```http")
        .unwrap()
        .1
        .split_once("```")
        .unwrap()
        .0;
    let mut request: Value = serde_json::from_str(&http[http.find("\n{").unwrap()..]).unwrap();
    let call = json!({"type":"tool_use", "id":"toolu_01A09q90qw90lq917835lq9",
        "name":request["tools"][0]["name"], "input":{"path":"src/main.rs"}});
    let result = json!({"type":"tool_result", "tool_use_id":call["id"]});
    let text = request["messages"][0]["content"][0].clone();
    request["messages"]
        .as_array_mut()
        .unwrap()
        .push(json!({"role":"assistant","content":[call]}));
    request["messages"]
        .as_array_mut()
        .unwrap()
        .push(json!({"role":"user","content":[result, text]}));
    request["stop_sequences"] = json!([]);
    let valid: CreateMessageRequest = serde_json::from_value(request.clone()).unwrap();
    let bytes = serialize_anthropic_messages_request(&valid).unwrap();
    let body: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(body["messages"], request["messages"]);
    assert!(body.get("stop_sequences").is_none());

    // 把回执文本也标上断点。内层断点与工具、系统、回执、末尾正文共用四个名额。
    let mut nested = request.clone();
    nested["cache_control"] = Value::Null;
    nested["tools"][0]["cache_control"] = request["system"][0]["cache_control"].clone();
    let blocks = &mut nested["messages"][2]["content"];
    blocks[0]["content"] = json!([text]);
    blocks[0]["content"][0]["cache_control"] = request["cache_control"].clone();
    blocks[0]["cache_control"] = request["cache_control"].clone();
    let four: CreateMessageRequest = serde_json::from_value(nested.clone()).unwrap();
    let encoded = serialize_anthropic_messages_request(&four).unwrap();
    let body: Value = serde_json::from_slice(&encoded).unwrap();
    assert_eq!(body["messages"], nested["messages"]);
    nested["messages"][2]["content"][1]["cache_control"] = request["cache_control"].clone();
    let five: CreateMessageRequest = serde_json::from_value(nested).unwrap();
    assert!(serialize_anthropic_messages_request(&five).is_err());

    for content in [json!([text, result]), json!([call])] {
        request["messages"][2]["content"] = content;
        let invalid: CreateMessageRequest = serde_json::from_value(request.clone()).unwrap();
        assert!(serialize_anthropic_messages_request(&invalid).is_err());
    }
}

#[test]
fn responses_preserves_anthropic_text_on_both_sides_of_tool_use() {
    // Claude 官方 Handle tool calls 的天气示例，追加同页结果里的文本验证调用边界。
    // https://platform.claude.com/docs/en/agents-and-tools/tool-use/handle-tool-calls
    let source = json!([
        {"type": "text", "text": "I'll check the current weather in San Francisco for you."},
        {"type": "tool_use", "id": "toolu_01A09q90qw90lq917835lq9", "name": "get_weather",
         "input": {"location": "San Francisco, CA", "unit": "celsius"}},
        {"type": "text", "text": "15 degrees"}
    ]);
    let blocks: Vec<MessagesContentBlock> = serde_json::from_value(source.clone()).unwrap();
    let mut assistant = make_assistant(Vec::new()).with_messages_content(blocks);
    assistant.phase = Some(AssistantPhase::Commentary);
    let model = assistant.model_id.clone();
    let items = [ConversationItem::Assistant(assistant)];
    let config = InferenceConfig::new(&model, max_tok(512));
    let request = SerializationRequest::from_items(&items, &config);
    let bytes = serialize_request(ApiProtocol::OpenAiResponses, &request).unwrap();
    let mut writer = Vec::new();
    serialize_request_to_writer(ApiProtocol::OpenAiResponses, &request, &mut writer).unwrap();
    assert_eq!(writer, bytes);
    let validator = compile_schema(SCHEMA_OPENAI_RESPONSES);
    let body = validate_bytes(&validator, &bytes, "工具前后文本顺序");
    let input = body["input"].as_array().unwrap();
    assert_eq!(input.len(), 3);
    for index in [0, 2] {
        assert_eq!(input[index]["content"], source[index]["text"]);
        assert_eq!(input[index]["phase"], "commentary");
    }
    assert_eq!(input[1]["type"], "function_call");
    assert_eq!(input[1]["call_id"], source[1]["id"]);
    assert_eq!(input[1]["name"], source[1]["name"]);
    let arguments: Value = serde_json::from_str(input[1]["arguments"].as_str().unwrap()).unwrap();
    assert_eq!(arguments, source[1]["input"]);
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
    // Messages 保留工具定义和原生托管工具，省略 OpenAI 专有选项。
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
    let cfg_async = InferenceConfig::new(&model, max_tok(1024))
        .with_tools(ToolsConfig::from_custom(&async_tool));
    let bytes = serialize_request(
        ApiProtocol::AnthropicMessages,
        &SerializationRequest::new(&ctx_user, &cfg_async),
    )
    .unwrap();
    let body = validate_bytes(&v_anth_ga, &bytes, "anthropic_async");
    assert_eq!(body["tools"][0]["input_schema"], ok_params);
    assert!(body["tools"][0].get("async").is_none());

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

    // 复用流式参数切换到普通 HTTP 时，只去掉 stream_options。
    let mut non_stream = base.clone();
    non_stream.stream = Some(false);
    non_stream.stream_options = Some(ChatCompletionStreamOptions {
        include_obfuscation: None,
        include_usage: Some(true),
    });
    let bytes = serialize_openai_chat_completions_request(&non_stream).unwrap();
    non_stream.stream_options = None;
    assert_eq!(
        bytes,
        serialize_openai_chat_completions_request(&non_stream).unwrap()
    );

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
    assert!(
        direct["tools"][0]["function"]
            .get("defer_loading")
            .is_none()
    );
    assert!(direct["tools"][0]["function"].get("async").is_none());
    let deferred = [defer_tools[0].with_defer_loading(true).with_async(true)];
    let cfg =
        InferenceConfig::new(&model, max_tok(512)).with_tools(ToolsConfig::from_custom(&deferred));
    let bytes = serialize_request(
        ApiProtocol::OpenAiChatCompletions,
        &SerializationRequest::new(&ctx_user, &cfg),
    )
    .unwrap();
    assert_eq!(validate_bytes(&v_chat, &bytes, "chat_deferred"), direct);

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

// 统一使用录制的请求和对应响应，避免请求参数与预期结果取自不同轮次。
fn recorded_chat<'a>(entries: &'a [Value], name: &str) -> &'a Value {
    entries
        .iter()
        .find(|entry| entry["name"] == name && entry["status"] == 200)
        .unwrap_or_else(|| panic!("缺少 Chat 录制样本 {name}"))
}

// 容器 ID 来自 OpenAI Containers 的 Create container 响应示例，仅用于检查出站字段。
const EXAMPLE_CONTAINER: &str = "cntr_682e30645a488191b6363a0cbefc0f0a025ec61b66250591";

#[test]
fn messages_reuses_container_with_native_skills() {
    use aelita_protocol::anthropic::types::request::ContainerParam;

    // 官方 Skills 指南的两轮示例与公开的代码执行容器 ID。只核对出站内容，不访问示例容器。
    let model = model_id("claude-opus-5-5");
    let items = [make_user(vec![PromptContent::text("What was the total revenue?")])];
    let id = ContainerId::try_new("container_011CpZohnwH4vuy7gazohgSP").unwrap();
    let skills = json!([{"type":"anthropic","skill_id":"xlsx","version":"latest"}]);
    let opts = AnthropicRequestOptions {
        container: Some(serde_json::from_value(json!({"skills":skills})).unwrap()),
        ..Default::default()
    };
    let tools = [HostedTool::CodeExecution];
    let base = InferenceConfig::new(&model, max_tok(4096))
        .with_container_id(&id)
        .with_tools(ToolsConfig::from_hosted(&tools));
    let encode = |options: &AnthropicRequestOptions| {
        let cfg = base.with_anthropic(options);
        serialize_request(
            ApiProtocol::AnthropicMessages,
            &SerializationRequest::from_items(&items, &cfg),
        )
    };
    let bytes = encode(&opts).unwrap();
    let body = validate_bytes(&compile_schema(SCHEMA_ANTHROPIC_BETA), &bytes, "复用容器并保留技能");
    assert_eq!(body["container"], json!({"id":id.as_str(),"skills":skills}));
    let explicit = AnthropicRequestOptions {
        container: Some(serde_json::from_value(body["container"].clone()).unwrap()),
        ..Default::default()
    };
    assert_eq!(encode(&explicit).unwrap(), bytes);
    let other = AnthropicRequestOptions {
        container: Some(ContainerParam::Id(EXAMPLE_CONTAINER.to_owned())),
        ..Default::default()
    };
    assert!(encode(&other).is_err());
}

#[test]
fn responses_projection_selects_explicit_or_automatic_container() {
    let recordings: Vec<Value> = serde_json::from_str(OSS_RECORDED_CHAT_CASSETTES).unwrap();
    let sample = &recorded_chat(&recordings, "moderation_unary_clean")["request"];
    let model = model_id(sample["model"].as_str().unwrap());
    let items = [make_user(vec![PromptContent::text(
        sample["messages"][0]["content"].as_str().unwrap(),
    )])];
    let id = ContainerId::try_new(EXAMPLE_CONTAINER).unwrap();
    let base = InferenceConfig::new(&model, max_tok(512))
        .with_tools(ToolsConfig::from_hosted(&[HostedTool::CodeExecution]));
    let schema = compile_schema(SCHEMA_OPENAI_RESPONSES);
    for (cfg, expected) in [
        (base, json!({"type":"auto"})),
        (base.with_container_id(&id), json!(EXAMPLE_CONTAINER)),
    ] {
        let request = SerializationRequest::from_items(&items, &cfg);
        let body = validate_bytes(
            &schema,
            &serialize_request(ApiProtocol::OpenAiResponses, &request).unwrap(),
            "responses_container",
        );
        assert_eq!(body["tools"], json!([{"type":"code_interpreter","container":expected}]));
        assert!(body.get("container").is_none());
        let chat = serialize_request(ApiProtocol::OpenAiChatCompletions, &request).unwrap();
        let native: Value = serde_json::from_slice(&chat).unwrap();
        assert!(native.get("tools").is_none() && native.get("container").is_none());
    }
}

#[test]
fn chat_recorded_tool_calls_require_adjacent_matching_results() {
    let entries: Vec<Value> = serde_json::from_str(OSS_RECORDED_CHAT_CASSETTES).unwrap();
    let sample = recorded_chat(&entries, "allowed_tools_turn1_assistant_null_content");
    let source: CreateChatCompletionRequest =
        serde_json::from_value(sample["request"].clone()).unwrap();
    let model = model_id(&source.model);
    let verify = |request: &CreateChatCompletionRequest, valid: bool| {
        let opts = ChatCompletionRequestOptions {
            messages: Some(request.messages.clone()),
            ..Default::default()
        };
        let cfg = InferenceConfig::new(&model, max_tok(512)).with_openai_chat_completions(&opts);
        let mut sink = Vec::new();
        let result = serialize_request_to_writer(
            ApiProtocol::OpenAiChatCompletions,
            &SerializationRequest::from_items(&[], &cfg),
            &mut sink,
        );
        assert_eq!(result.is_ok(), valid);
        assert_eq!(
            serialize_openai_chat_completions_request(request).is_ok(),
            valid
        );
        if valid {
            let body: Value = serde_json::from_slice(&sink).unwrap();
            assert_eq!(
                body["messages"][1]["tool_calls"],
                sample["request"]["messages"][1]["tool_calls"]
            );
            assert_eq!(body["messages"][2], sample["request"]["messages"][2]);
        } else {
            assert!(sink.is_empty());
        }
    };
    verify(&source, true);
    // 分别重放被截断、漏掉调用、重复回执、正文插队及错用下一轮 ID 的历史。
    let mut missing = source.clone();
    missing.messages.pop();
    verify(&missing, false);
    let mut orphan = source.clone();
    orphan.messages.remove(1);
    verify(&orphan, false);
    let mut duplicate = source.clone();
    duplicate.messages.push(source.messages[2].clone());
    verify(&duplicate, false);
    let mut interrupted = source.clone();
    interrupted.messages.insert(2, source.messages[0].clone());
    verify(&interrupted, false);
    let mut mismatch = source;
    let ChatCompletionMessageParam::Tool(result) = &mut mismatch.messages[2] else {
        panic!("录制第三条消息应为工具回执");
    };
    result.tool_call_id = sample["response"]["choices"][0]["message"]["tool_calls"][0]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    verify(&mismatch, false);
}

#[test]
fn messages_documented_cache_order_limit_and_automatic_breakpoint() {
    use aelita_protocol::anthropic::types::input::{InputContentBlock, SystemPromptParam};
    let doc =
        include_str!("../../../Doc/References/Anthropic/Anthropic_Messages_API调研_2026-12-11.md");
    let sample = doc
        .split_once("```http")
        .unwrap()
        .1
        .split_once("content-type: application/json")
        .unwrap()
        .1
        .split_once("```")
        .unwrap()
        .0;
    let source: CreateMessageRequest = serde_json::from_str(sample).unwrap();
    let expected: Value = serde_json::from_str(sample).unwrap();
    let original = serialize_anthropic_messages_request(&source).unwrap();
    assert_eq!(
        validate_bytes(&compile_schema(SCHEMA_ANTHROPIC_GA), &original, "缓存示例"),
        expected
    );
    let model = model_id(&source.model);
    // 预热没有生成阶段。复用文档原始请求和录制的输出约束，分别触发四种生成冲突。
    use aelita_protocol::anthropic::types::tools::ToolChoice as MessagesChoice;
    let mut warm = source.clone();
    warm.max_tokens = 0;
    assert!(serialize_anthropic_messages_request(&warm).is_ok());
    warm.stream = Some(true);
    assert!(serialize_anthropic_messages_request(&warm).is_err());
    warm.stream = Some(false);
    for choice in [
        MessagesChoice::Any {
            disable_parallel_tool_use: None,
        },
        MessagesChoice::Tool {
            name: expected["tools"][0]["name"].as_str().unwrap().to_owned(),
            disable_parallel_tool_use: None,
        },
    ] {
        warm.tool_choice = Some(choice);
        assert!(serialize_anthropic_messages_request(&warm).is_err());
    }
    warm.tool_choice = source.tool_choice.clone();
    let entries: Vec<Value> = serde_json::from_str(OSS_RECORDED_CHAT_CASSETTES).unwrap();
    let function =
        &recorded_chat(&entries, "allowed_tools_turn0")["request"]["tools"][2]["function"];
    warm.output_config.as_mut().unwrap().format = Some(JsonOutputFormat {
        ty: JsonOutputFormatType::JsonSchema,
        schema: serde_json::from_value(function["parameters"].clone()).unwrap(),
    });
    assert!(serialize_anthropic_messages_request(&warm).is_err());
    warm.max_tokens = source.max_tokens;
    assert!(serialize_anthropic_messages_request(&warm).is_ok());

    let mut options = AnthropicRequestOptions {
        system: source.system.clone(),
        messages: Some(source.messages.clone()),
        cache_control: source.cache_control,
        ..Default::default()
    };
    let verify = |opts: &AnthropicRequestOptions, valid: bool| {
        let mut native = source.clone();
        native.system.clone_from(&opts.system);
        native.messages.clone_from(opts.messages.as_ref().unwrap());
        native.cache_control = opts.cache_control;
        assert_eq!(serialize_anthropic_messages_request(&native).is_ok(), valid);
        let config = InferenceConfig::new(&model, max_tok(source.max_tokens)).with_anthropic(opts);
        let mut sink = Vec::new();
        let result = serialize_request_to_writer(
            ApiProtocol::AnthropicMessages,
            &SerializationRequest::from_items(&[], &config),
            &mut sink,
        );
        assert_eq!(result.is_ok(), valid);
        if valid {
            let body: Value = serde_json::from_slice(&sink).unwrap();
            assert_eq!(
                body["system"],
                serde_json::to_value(&native.system).unwrap()
            );
            assert_eq!(
                body["messages"],
                serde_json::to_value(&native.messages).unwrap()
            );
        } else {
            assert!(sink.is_empty());
        }
    };
    // 沿用文档给出的两档 TTL，短断点之后不能再追加长断点。
    let Some(SystemPromptParam::Blocks(system)) = &source.system else {
        panic!("示例系统指令应有显式断点");
    };
    let long = system[0].cache_control;
    let short = source.cache_control;
    // 统一入口应先读工具，再读系统指令，最后才是用户文本。
    let tool = &expected["tools"][0];
    let name = ToolName::try_new(Arc::<str>::from(tool["name"].as_str().unwrap())).unwrap();
    let prompt = expected["messages"][0]["content"][0]["text"]
        .as_str()
        .unwrap();
    let items = [make_user(vec![PromptContent::Text(Text::new(
        prompt, short,
    ))])];
    for (tool_ttl, system_ttl, valid) in [
        (long.unwrap(), short.unwrap(), true),
        (short.unwrap(), long.unwrap(), false),
    ] {
        let defs =
            [
                ToolDefinition::new(&name, tool["description"].as_str(), &tool["input_schema"])
                    .with_cache_control(&tool_ttl),
            ];
        let sp = SystemPrompt::new(vec![
            SystemPromptSegment::new(
                PromptSegmentSource::try_new(Arc::<str>::from(name.as_str())).unwrap(),
                &*system[0].text,
            )
            .with_cache_control(system_ttl),
        ]);
        let cfg = InferenceConfig::new(&model, max_tok(source.max_tokens))
            .with_system(&sp)
            .with_tools(ToolsConfig::from_custom(&defs));
        let req = SerializationRequest::from_items(&items, &cfg);
        let mut writer = Vec::new();
        let result = serialize_request_to_writer(ApiProtocol::AnthropicMessages, &req, &mut writer);
        assert_eq!(result.is_ok(), valid);
        if valid {
            let wire: Value = serde_json::from_slice(&writer).unwrap();
            assert_eq!(wire["tools"][0]["cache_control"]["ttl"], "1h");
            assert_eq!(
                wire["system"][0]["cache_control"],
                expected["cache_control"]
            );
            assert_eq!(
                wire["messages"][0]["content"][0]["cache_control"],
                expected["cache_control"]
            );
        } else {
            assert!(writer.is_empty());
        }
    }
    let set_last = |opts: &mut AnthropicRequestOptions, control| {
        let MessageParam::User {
            content: MessageContent::Blocks(blocks),
        } = &mut opts.messages.as_mut().unwrap()[0]
        else {
            panic!("缺少用户内容")
        };
        let InputContentBlock::Text(text) = &mut blocks[0] else {
            panic!("缺少用户文本")
        };
        text.cache_control = control;
    };
    verify(&options, true);
    set_last(&mut options, Some(CacheControl::ephemeral()));
    verify(&options, true);
    options.cache_control = long;
    verify(&options, false);
    options.cache_control = None;
    let mut short_block = system[0].clone();
    short_block.cache_control = short;
    options.system = Some(SystemPromptParam::Blocks(vec![short_block]));
    set_last(&mut options, long);
    verify(&options, false);

    // 三个显式断点与一个自动断点合法，第五个断点必须拒绝。
    set_last(&mut options, None);
    options.cache_control = short;
    for count in [3, 4, 5] {
        options.system = Some(SystemPromptParam::Blocks(vec![system[0].clone(); count]));
        verify(&options, count == 3);
        options.cache_control = None;
        verify(&options, count <= 4);
        options.cache_control = short;
    }
    options.system = Some(SystemPromptParam::Blocks(vec![system[0].clone(); 3]));
    set_last(&mut options, short);
    verify(&options, false);
    options.cache_control = None;
    verify(&options, true);
}

#[test]
fn chat_recorded_web_search_and_stream_options() {
    let entries: Vec<Value> = serde_json::from_str(OSS_RECORDED_CHAT_CASSETTES).unwrap();
    // 从流式录制切到非流式时不发送 stream_options，搜索选项仍走顶层字段。
    let entry = recorded_chat(&entries, "web_search_options_low");
    let search: CreateChatCompletionRequest =
        serde_json::from_value(entry["request"].clone()).unwrap();
    let model = model_id(&search.model);
    // 沿用录制的提示缓存键，在文档规定的 64 字符边界两侧检查原生和统一入口。
    let cache = recorded_chat(&entries, "prompt_cache_explicit_write");
    let mut cached: CreateChatCompletionRequest =
        serde_json::from_value(cache["request"].clone()).unwrap();
    let key = cached.prompt_cache_key.take().unwrap();
    for len in [64, 65] {
        cached.prompt_cache_key = Some(key.chars().cycle().take(len).collect());
        assert_eq!(
            serialize_openai_chat_completions_request(&cached).is_ok(),
            len == 64
        );
    }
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
        let config = config.with_prompt_cache_key(cached.prompt_cache_key.as_deref().unwrap());
        assert!(
            serialize_request(
                ApiProtocol::OpenAiChatCompletions,
                &SerializationRequest::from_items(&[], &config),
            )
            .is_err()
        );
        options.web_search_options = search.web_search_options.clone();
    }
}

#[test]
fn chat_merges_equivalent_options_and_checks_selected_tool_names() {
    // 三份 HTTP 200 录制请求分别提供工具列表、单值停止序列和文本格式。
    let entries: Vec<Value> = serde_json::from_str(OSS_RECORDED_CHAT_CASSETTES).unwrap();
    let recorded = |name: &str| {
        let entry = entries
            .iter()
            .find(|e| e["name"] == name && e["status"] == 200)
            .unwrap();
        serde_json::from_value::<CreateChatCompletionRequest>(entry["request"].clone()).unwrap()
    };
    let mut request = recorded("allowed_tools_turn0");
    let tools = request.tools.take().unwrap();
    request.tools = Some(tools[1..].to_vec());
    assert!(serialize_openai_chat_completions_request(&request).is_err());
    let ChatCompletionTool::Function(first) = &tools[0] else {
        panic!("录制请求的首个工具应为函数");
    };
    let name = ToolName::try_new(Arc::<str>::from(first.function.name.as_str())).unwrap();
    let named = json!({"type":"function", "function":{"name":name.as_str()}});
    let choice = ToolChoice::Function { name };
    let options = ChatCompletionRequestOptions {
        messages: Some(request.messages),
        tools: Some(tools),
        tool_choice: Some(serde_json::from_value(named.clone()).unwrap()),
        stop: recorded("stop_string_param").stop,
        response_format: recorded("extra_params_seed_max_tokens_text_format").response_format,
        ..ChatCompletionRequestOptions::default()
    };
    let model = model_id(&request.model);
    let config = InferenceConfig::new(&model, max_tok(512))
        .with_tools(ToolsConfig::try_new(None, &[], Some(&choice), None).unwrap())
        .with_stop_sequences(StopSequences::try_from_strs(&["stop"]).unwrap())
        .with_output_format(&OutputFormat::Text)
        .with_openai_chat_completions(&options);
    let encode = |cfg: &InferenceConfig<'_>| {
        serialize_request(
            ApiProtocol::OpenAiChatCompletions,
            &SerializationRequest::from_items(&[], cfg),
        )
    };
    let body: Value = serde_json::from_slice(&encode(&config).unwrap()).unwrap();
    assert_eq!(body["tool_choice"], named);
    assert!(body.get("web_search_options").is_none());
    assert_eq!(body["tools"], serde_json::to_value(&options.tools).unwrap());
    assert_eq!(body["stop"], "stop");
    assert_eq!(body["response_format"], json!({"type":"text"}));
    assert!(encode(&config.with_output_format(&OutputFormat::JsonObject)).is_err());
    assert!(encode(&config.with_stop_sequences(StopSequences::Strs(&["</END>"]))).is_err());
    let required = ToolChoice::Required;
    let conflicting = ToolsConfig::try_new(None, &[], Some(&required), None).unwrap();
    assert!(encode(&config.with_tools(conflicting)).is_err());
    let mut missing = options.clone();
    missing.tools.as_mut().unwrap().remove(0);
    assert!(encode(&config.with_openai_chat_completions(&missing)).is_err());
    missing.tool_choice = None;
    assert!(encode(&config.with_openai_chat_completions(&missing)).is_err());

    // 原生 Chat 选项可以显式关闭工具。没有函数定义时仍须与直接请求保持一致。
    for (choice, parallel) in [("none", false), ("auto", true)] {
        let mut direct = recorded("moderation_unary_clean");
        direct.tool_choice = Some(serde_json::from_value(json!(choice)).unwrap());
        direct.parallel_tool_calls = Some(parallel);
        let expected: Value = serde_json::from_slice(&serialize_openai_chat_completions_request(&direct).unwrap()).unwrap();
        let options = ChatCompletionRequestOptions {
            messages: Some(direct.messages),
            tool_choice: direct.tool_choice,
            parallel_tool_calls: direct.parallel_tool_calls,
            ..Default::default()
        };
        let cfg = InferenceConfig::new(&model, max_tok(512)).with_openai_chat_completions(&options);
        let sent: Value = serde_json::from_slice(&encode(&cfg).unwrap()).unwrap();
        assert_eq!(sent.get("tool_choice"), expected.get("tool_choice"));
        assert_eq!(sent.get("parallel_tool_calls"), expected.get("parallel_tool_calls"));
        assert!(sent.get("tools").is_none());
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
        // 同一份录制逐字段走公共入口。只剥离由公共配置单独提供的模型、流模式和输出上限。
        let mut options = req.clone();
        let fields = options.as_object_mut().unwrap();
        fields.remove("model");
        fields.remove("stream");
        fields.remove("max_completion_tokens");
        let options: ChatCompletionRequestOptions = serde_json::from_value(options).unwrap();
        let model = model_id(&typed.model);
        let stream = typed.stream.unwrap_or(false);
        let config = InferenceConfig::new(&model, max_tok(512))
            .with_stream(stream)
            .with_openai_chat_completions(&options);
        let projected = serialize_request(
            ApiProtocol::OpenAiChatCompletions,
            &SerializationRequest::from_items(&[], &config),
        ).unwrap();
        let projected = validate_bytes(&v_chat, &projected, name);
        expected["stream"] = json!(stream);
        if typed.max_tokens.is_none() {
            expected["max_completion_tokens"] = json!(512);
        }
        assert_exact_json(&expected, &projected, name);
        verified += 1;
    }
    assert_eq!(verified, 19);
}

#[test]
fn official_doc_audit_regressions() {
    use aelita_types::context::CompactionPayload;
    use aelita_protocol::anthropic::types::input::{InputContentBlock, SystemPromptParam};
    use aelita_protocol::anthropic::types::request::{
        JsonOutputFormat, JsonOutputFormatType, OutputConfig,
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
            ToolExecOutput::File(File::new().with_file_data("data:text/plain,plain%20err%20doc", "err.txt")),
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
    assert_eq!(anth_out["messages"][0]["content"][2]["source"]["data"], "plain err doc");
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
    let tc_req = ToolChoice::Required;
    let tools_cfg = ToolsConfig::try_new(None, &[], Some(&tc_req), Some(false)).unwrap();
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
