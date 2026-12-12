#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::str_to_string
)]

use std::io::ErrorKind;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;

use aelita_protocol::openai::completions::types::ChatCompletionMessageToolCall;
use aelita_protocol::openai::responses::types::{
    ReasoningConfig as WireReasoningConfig, ReasoningSummaryMode as WireReasoningSummaryMode,
    ResponseTextConfig as WireResponseTextConfig, ResponseTextFormat as WireResponseTextFormat,
    ServiceTier as WireServiceTier, ToolChoice as WireResponsesToolChoice,
};
use aelita_protocol::anthropic::types::content::{
    CompactionBlock as AnthropicCompactionBlock, ContentBlock as MessagesContentBlock,
    RedactedThinkingBlock, TextBlock, ThinkingBlock, ToolUseBlock,
};
use aelita_protocol::openai::completions::input::{
    AssistantAudioRef as AudioReference, RefusalContentPart as RefusalContent,
};
use aelita_protocol::openai::responses::compaction::{
    CompactItem, CompactMessageContent, CompactMessageRole,
};
use aelita_protocol::openai::responses::items::{
    AssistantPhase, AssistantRole, CodeInterpreterToolCall, CustomToolCall, ItemStatus, OutputItem,
    OutputMessageItem, ReasoningItem as ResponsesReasoningItem, ReasoningTextContent, ShellOutcome,
    ShellOutputChunk, ShellToolCallOutput, SummaryTextContent, WebSearchAction,
    WebSearchCallStatus, WebSearchToolCall,
};
use aelita_protocol_serialization::{
    ApiProtocol, CacheControlEphemeral as CacheControl, ConfigError, Context, HostedTool,
    InferenceConfig, JsonSchemaFormat, MaxOutputTokens, OutputFormat, ReasoningConfig,
    ReasoningEffort, ReasoningSummary, RequestMode, SchemaName, SerializationError,
    SerializationRequest, ServiceTier,
    StopSequences, Temperature, TextVerbosity, ThinkingBudget, ToolChoice, ToolDefSource,
    ToolDefinition, ToolSpec, ToolsConfig, TopP, WebSocketFrame, WebSocketMetadata,
    serialize_request, serialize_request_bytes, serialize_request_into,
    serialize_request_to_writer,
};
use aelita_types::basic_types::{
    Audio, ContentBlock, File, Image, ImageDetail, ImageMediaType, ImageSource, Thinking,
    ToolExecOutput, ToolInput, ToolUse, Video,
};
use aelita_types::context::{
    AssistantItem, BackendToolCallItem, BackendToolKind, CompactionItem, CompactionOrigin,
    ConversationItem, MessagesPauseHistory, NativeCompaction, ReasoningItem,
    ResponsesOutputHistory, SystemItem, ToolResultItem, UserItem,
};
use aelita_types::id::{
    CompactionSummaryText, ContainerId, EndpointUrl, FileId, MediaUrl, ModelId, PromptId,
    PromptSegmentSource, ResponseId, Timestamp, ToolCallId, ToolName,
};
use aelita_types::prompt::{
    Delivery, Prompt, PromptContent, PromptSource, SystemPrompt, SystemPromptSegment, TrustLevel,
};
use serde_json::{Value, json};

fn parse_bytes(bytes: &[u8]) -> Value {
    serde_json::from_slice(bytes).unwrap()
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

fn make_tool_spec(name: &str, desc: Option<&str>, params: Value) -> ToolSpec {
    ToolSpec {
        name: ToolName::try_new(Arc::<str>::from(name)).unwrap(),
        description: desc.map(Arc::<str>::from),
        parameters: params,
    }
}

fn make_user_item(parts: Vec<PromptContent>) -> ConversationItem {
    ConversationItem::User(UserItem::from_prompt(Prompt {
        id: PromptId::now_v7(),
        source: PromptSource::User,
        delivery: Delivery::Steering,
        created_at: Timestamp::new(1_765_000_000_000),
        trust: TrustLevel::Human,
        content: parts,
    }))
}

fn make_assistant(content: Vec<ContentBlock>) -> AssistantItem {
    AssistantItem::new(
        ResponseId::now_v7(),
        Timestamp::new(1_765_000_000_001),
        ModelId::try_new(Arc::<str>::from("test-model")).unwrap(),
        ReasoningEffort::Medium,
        content,
    )
}

#[test]
fn unified_protocol_switch_requires_only_protocol_enum() {
    let sp = SystemPrompt::new(vec![
        SystemPromptSegment::new(
            PromptSegmentSource::try_new(Arc::<str>::from("base")).unwrap(),
            "You are Aelita.",
        )
        .with_cache_control(CacheControl::ephemeral()),
    ]);

    let call_id = ToolCallId::try_new(Arc::<str>::from("call_1")).unwrap();
    let tool_name = ToolName::try_new(Arc::<str>::from("read_file")).unwrap();

    let mut ctx = Context::new();
    ctx.push(make_user_item(vec![
        PromptContent::text("Read Cargo.toml"),
        PromptContent::Image(Image::base64_png("QUFB", None).with_detail(ImageDetail::High)),
    ]));
    ctx.push(ConversationItem::Assistant(
        make_assistant(vec![
            ContentBlock::text("Reading file now.", None),
            ContentBlock::ToolUse(
                ToolUse::new(
                    call_id.clone(),
                    tool_name,
                    ToolInput::new(json!({"path": "Cargo.toml"})),
                )
                .with_raw_arguments(r#"{"path":"Cargo.toml"}"#),
            ),
        ])
        .with_phase(AssistantPhase::Commentary),
    ));
    ctx.push(ConversationItem::ToolResult(ToolResultItem::with_outputs(
        call_id,
        vec![
            ToolExecOutput::text("[package]\nname = \"demo\"", None),
            ToolExecOutput::base64_image("iVBORw0KGgo=", ImageMediaType::Png, None),
        ],
        false,
    )));

    let tools = vec![make_tool_spec(
        "read_file",
        Some("Read a file from disk"),
        json!({"type": "object", "properties": {"path": {"type": "string"}}}),
    )];
    let tool_choice = ToolChoice::Auto;
    let schema = json!({
        "type": "object",
        "properties": {"ok": {"type": "boolean"}},
        "required": ["ok"],
        "additionalProperties": false
    });
    let output_format = OutputFormat::JsonSchema(JsonSchemaFormat {
        name: schema_name("result_schema"),
        description: Some("Structured output"),
        schema: &schema,
        strict: true,
    });
    let stops = StopSequences::try_from_strs(&["END"]).unwrap();
    let model = model_id("unified-model");
    let tools_cfg =
        ToolsConfig::try_new(Some(&tools), &[], Some(&tool_choice), Some(true)).unwrap();

    let config = InferenceConfig::new(&model, max_tok(8192))
        .with_stream(true)
        .with_system(&sp)
        .with_tools(tools_cfg)
        .with_temperature(temp(0.2))
        .with_top_p(top_p(0.9))
        .with_stop_sequences(stops)
        .with_output_format(&output_format)
        .with_service_tier(ServiceTier::Fast)
        .with_store(false)
        .with_user_id("user-42");

    let req = SerializationRequest::new(&ctx, &config);

    // 1. Anthropic Messages
    let anth = parse_bytes(&serialize_request(ApiProtocol::AnthropicMessages, &req).unwrap());
    assert_eq!(anth["model"], "unified-model");
    assert_eq!(anth["max_tokens"], 8192);
    assert_eq!(anth["stream"], true);
    assert_eq!(anth["speed"], "fast");
    assert!(anth.get("store").is_none());
    assert_eq!(anth["system"][0]["type"], "text");
    assert_eq!(anth["system"][0]["text"], "You are Aelita.");
    assert_eq!(anth["system"][0]["cache_control"]["type"], "ephemeral");
    assert_eq!(anth["tools"][0]["name"], "read_file");
    assert!(anth["tools"][0]["input_schema"].is_object());
    assert_eq!(anth["tool_choice"]["type"], "auto");
    assert_eq!(anth["messages"][0]["role"], "user");
    assert_eq!(
        anth["messages"][0]["content"][1]["source"]["type"],
        "base64"
    );
    assert_eq!(anth["messages"][1]["role"], "assistant");
    assert_eq!(anth["messages"][1]["content"][1]["type"], "tool_use");
    assert_eq!(anth["messages"][2]["role"], "user");
    assert_eq!(anth["messages"][2]["content"][0]["type"], "tool_result");
    assert_eq!(
        anth["messages"][2]["content"][0]["content"][1]["type"],
        "image"
    );
    assert_eq!(anth["metadata"]["user_id"], "user-42");
    assert_eq!(
        anth["output_config"]["format"],
        json!({
            "type": "json_schema",
            "schema": schema
        })
    );
    assert_eq!(anth["stop_sequences"], json!(["END"]));
    // Independently deserialize serialized Anthropic assistant blocks with aelita-types wire model
    let anth_assistant_blocks: Vec<MessagesContentBlock> =
        serde_json::from_value(anth["messages"][1]["content"].clone()).unwrap();
    assert_eq!(anth_assistant_blocks.len(), 2);

    // 2. OpenAI Chat Completions
    let chat = parse_bytes(&serialize_request(ApiProtocol::OpenAiChatCompletions, &req).unwrap());
    assert_eq!(chat["model"], "unified-model");
    assert_eq!(chat["max_completion_tokens"], 8192);
    assert!(chat.get("max_tokens").is_none());
    assert_eq!(chat["service_tier"], "fast");
    assert_eq!(chat["store"], false);
    assert_eq!(chat["stream"], true);
    assert_eq!(chat["stream_options"]["include_usage"], true);
    assert_eq!(chat["messages"][0]["role"], "system");
    assert_eq!(chat["messages"][0]["content"][0]["prompt_cache_breakpoint"], json!({"mode":"explicit"}));
    assert_eq!(chat["messages"][1]["role"], "user");
    assert_eq!(
        chat["messages"][1]["content"][1]["image_url"]["url"],
        "data:image/png;base64,QUFB"
    );
    assert_eq!(
        chat["messages"][1]["content"][1]["image_url"]["detail"],
        "high"
    );
    assert_eq!(chat["messages"][2]["role"], "assistant");
    let chat_tool_calls: Vec<ChatCompletionMessageToolCall> =
        serde_json::from_value(chat["messages"][2]["tool_calls"].clone()).unwrap();
    assert_eq!(chat_tool_calls.len(), 1);
    assert_eq!(
        chat["messages"][2]["tool_calls"][0]["function"]["arguments"],
        r#"{"path":"Cargo.toml"}"#
    );
    assert_eq!(chat["messages"][3]["role"], "tool");
    assert_eq!(chat["messages"][3]["tool_call_id"], "call_1");
    assert_eq!(chat["messages"][3]["content"], "[package]\nname = \"demo\"");
    // ToolResult image automatically extracted into follow-up user message for Chat Completions
    assert_eq!(chat["messages"][4]["role"], "user");
    assert_eq!(
        chat["messages"][4]["content"][0]["image_url"]["url"],
        "data:image/png;base64,iVBORw0KGgo="
    );
    assert_eq!(chat["tools"][0]["type"], "function");
    assert_eq!(chat["tools"][0]["function"]["name"], "read_file");
    assert_eq!(chat["tool_choice"], "auto");
    assert_eq!(
        chat["response_format"],
        json!({
            "type": "json_schema",
            "json_schema": {
                "name": "result_schema",
                "description": "Structured output",
                "schema": schema,
                "strict": true
            }
        })
    );
    assert_eq!(chat["stop"], json!(["END"]));
    assert_eq!(chat["user"], "user-42");

    // 3. OpenAI Responses — independently cross-deserialized with aelita-protocol wire types
    let resp = parse_bytes(&serialize_request(ApiProtocol::OpenAiResponses, &req).unwrap());
    assert_eq!(resp["model"], "unified-model");
    assert_eq!(resp["max_output_tokens"], 8192);
    assert_eq!(resp["service_tier"], "fast");
    assert_eq!(resp["store"], false);
    assert!(resp.get("instructions").is_none());
    assert_eq!(resp["input"][0]["role"], "developer");
    assert_eq!(
        resp["input"][0]["content"],
        json!([{"type":"input_text","text":"You are Aelita.","prompt_cache_breakpoint":{"mode":"explicit"}}])
    );
    assert_eq!(resp["tools"][0]["type"], "function");
    assert_eq!(resp["tools"][0]["name"], "read_file");
    assert_eq!(resp["tools"][0]["strict"], false);
    let wire_tc: WireResponsesToolChoice =
        serde_json::from_value(resp["tool_choice"].clone()).unwrap();
    assert_eq!(serde_json::to_value(&wire_tc).unwrap(), json!("auto"));
    let history = &resp["input"].as_array().unwrap()[1..];
    assert_eq!(history.len(), 4);
    assert_eq!(history[0]["type"], "message");
    assert_eq!(history[0]["role"], "user");
    assert_eq!(history[0]["content"][0]["type"], "input_text");
    assert_eq!(
        history[0]["content"][1]["image_url"],
        "data:image/png;base64,QUFB"
    );
    assert_eq!(history[1]["type"], "message");
    assert_eq!(history[1]["role"], "assistant");
    assert_eq!(history[1]["phase"], "commentary");
    assert_eq!(history[2]["type"], "function_call");
    assert_eq!(history[2]["call_id"], "call_1");
    assert_eq!(history[3]["type"], "function_call_output");
    assert_eq!(
        history[3]["output"][0]["text"],
        "[package]\nname = \"demo\""
    );
    assert_eq!(
        history[3]["output"][1]["image_url"],
        "data:image/png;base64,iVBORw0KGgo="
    );
    let wire_text: WireResponseTextConfig = serde_json::from_value(resp["text"].clone()).unwrap();
    assert_eq!(
        wire_text.format,
        Some(WireResponseTextFormat::JsonSchema {
            name: "result_schema".to_owned(),
            schema: serde_json::from_value(schema.clone()).unwrap(),
            description: Some("Structured output".to_owned()),
            strict: Some(true),
        })
    );
    assert_eq!(resp["user"], "user-42");
}

#[test]
fn anthropic_user_three_pass_ordering_seams_and_error_image_extraction() {
    use std::fmt::Write;

    // 用调研原文覆盖分块边界处的中文、换行、引号。工具结果必须收到还原后的整段 UTF-8。
    let survey = include_str!(
        "../../../Doc/References/Anthropic/Anthropic_Messages_API调研_2026-12-11.md"
    );
    let excerpt: String = survey.chars().take(1024).collect();
    let mut url = String::from("data:text/plain;charset=utf-8,");
    for byte in excerpt.bytes() {
        write!(&mut url, "%{byte:02X}").unwrap();
    }
    let call_ok = ToolCallId::try_new(Arc::<str>::from("call_ok")).unwrap();
    let call_err = ToolCallId::try_new(Arc::<str>::from("call_err")).unwrap();

    let mut ctx = Context::new();
    // User text BEFORE tool results and AFTER tool results, plus failed tool result with screenshot.
    ctx.push(make_user_item(vec![
        PromptContent::text("line 1"),
        PromptContent::text("line 2"),
    ]));
    ctx.push(ConversationItem::ToolResult(ToolResultItem::with_outputs(
        call_ok,
        vec![
            ToolExecOutput::text("ok output", None),
            ToolExecOutput::base64_image("T0s=", ImageMediaType::Png, None),
            ToolExecOutput::File(File::new().with_file_data(url, "messages.txt")),
        ],
        false,
    )));
    ctx.push(ConversationItem::ToolResult(ToolResultItem::with_outputs(
        call_err,
        vec![ToolExecOutput::base64_image(
            "RVJS",
            ImageMediaType::Jpeg,
            None,
        )],
        true,
    )));
    ctx.push(make_user_item(vec![PromptContent::text("line 3")]));

    let model = model_id("claude-sonnet-4-5");
    let config = InferenceConfig::new(&model, max_tok(4096));
    let req = SerializationRequest::new(&ctx, &config);
    let out = parse_bytes(&serialize_request(ApiProtocol::AnthropicMessages, &req).unwrap());
    let mut writer = Vec::new();
    serialize_request_to_writer(ApiProtocol::AnthropicMessages, &req, &mut writer).unwrap();
    assert_eq!(out, parse_bytes(&writer));

    // All adjacent User + ToolResult items merge into a single Anthropic user message.
    assert_eq!(out["messages"].as_array().unwrap().len(), 1);
    let content = out["messages"][0]["content"].as_array().unwrap();
    // Pass 1: both tool_results first
    assert_eq!(content[0]["type"], "tool_result");
    assert_eq!(content[0]["tool_use_id"], "call_ok");
    assert_eq!(content[0]["content"][1]["type"], "image");
    assert_eq!(content[0]["content"][2]["type"], "document");
    assert_eq!(content[0]["content"][2]["source"]["data"], excerpt);
    assert_eq!(content[1]["type"], "tool_result");
    assert_eq!(content[1]["tool_use_id"], "call_err");
    assert_eq!(content[1]["is_error"], true);
    assert!(content[1].get("content").is_none());
    // Pass 2: user texts with seam `\n` between adjacent text blocks (including across items!)
    assert_eq!(content[2]["type"], "text");
    assert_eq!(content[2]["text"], "line 1\n");
    assert_eq!(content[3]["type"], "text");
    assert_eq!(content[3]["text"], "line 2\n");
    assert_eq!(content[4]["type"], "text");
    assert_eq!(content[4]["text"], "line 3");
    // Pass 3: image from failed tool result extracted at end
    assert_eq!(content[5]["type"], "image");
    assert_eq!(content[5]["source"]["media_type"], "image/jpeg");
    assert_eq!(content[5]["source"]["data"], "RVJS");
}

#[test]
fn anthropic_thinking_modes_budgets_and_validation() {
    let mut ctx = Context::new();
    ctx.push(make_user_item(vec![PromptContent::text("Think hard")]));
    let tools = vec![make_tool_spec("ping", None, json!({"type": "object"}))];

    let opus = model_id("claude-opus-4-6");
    let sonnet = model_id("claude-sonnet-4-6");

    // 1. Adaptive thinking + effort + display from unified ReasoningEffort + ReasoningSummary
    let config = InferenceConfig::new(&opus, max_tok(16384))
        .with_reasoning(ReasoningConfig::from_effort(
            ReasoningEffort::High,
            Some(ReasoningSummary::Detailed),
        ))
        .with_temperature(temp(0.7));
    let req = SerializationRequest::new(&ctx, &config);
    let out = parse_bytes(&serialize_request(ApiProtocol::AnthropicMessages, &req).unwrap());
    assert_eq!(out["thinking"]["type"], "adaptive");
    assert_eq!(out["thinking"]["display"], "summarized");
    assert_eq!(out["output_config"]["effort"], "high");
    assert!(out.get("temperature").is_none());

    // 2. ReasoningSummary::None maps to display: "omitted"
    let cfg_omit = InferenceConfig::new(&opus, max_tok(16384)).with_reasoning(
        ReasoningConfig::from_effort(ReasoningEffort::Medium, Some(ReasoningSummary::None)),
    );
    let out_omit = parse_bytes(
        &serialize_request(
            ApiProtocol::AnthropicMessages,
            &SerializationRequest::new(&ctx, &cfg_omit),
        )
        .unwrap(),
    );
    assert_eq!(out_omit["thinking"]["type"], "adaptive");
    assert_eq!(out_omit["thinking"]["display"], "omitted");
    assert_eq!(out_omit["output_config"]["effort"], "medium");

    // 3. Manual budget thinking with forced tool_choice -> rejected
    let tc_req = ToolChoice::Required;
    let forced_tools = ToolsConfig::try_new(Some(&tools), &[], Some(&tc_req), None).unwrap();
    let config_forced = InferenceConfig::new(&sonnet, max_tok(16384))
        .with_tools(forced_tools)
        .with_reasoning(ReasoningConfig::budget(budget(4096), None));
    assert!(
        serialize_request(
            ApiProtocol::AnthropicMessages,
            &SerializationRequest::new(&ctx, &config_forced),
        )
        .is_err()
    );

    // 4. Budget bounds: < 1024 rejected at type boundary; >= max_tokens rejected at serialization; valid -> enabled
    assert!(ThinkingBudget::try_new(512).is_err());
    let config_too_high = InferenceConfig::new(&sonnet, max_tok(4096))
        .with_reasoning(ReasoningConfig::budget(budget(4096), None));
    assert!(
        serialize_request(
            ApiProtocol::AnthropicMessages,
            &SerializationRequest::new(&ctx, &config_too_high),
        )
        .is_err()
    );
    let config_ok_budget = InferenceConfig::new(&sonnet, max_tok(8192))
        .with_reasoning(ReasoningConfig::budget(budget(2048), None));
    let out_budget = parse_bytes(
        &serialize_request(
            ApiProtocol::AnthropicMessages,
            &SerializationRequest::new(&ctx, &config_ok_budget),
        )
        .unwrap(),
    );
    assert_eq!(out_budget["thinking"]["type"], "enabled");
    assert_eq!(out_budget["thinking"]["budget_tokens"], 2048);

    // 5. ReasoningConfig::Disabled explicitly disables thinking
    let config_off = InferenceConfig::new(&sonnet, max_tok(8192))
        .with_reasoning(ReasoningConfig::from_effort(ReasoningEffort::None, None));
    let out_off = parse_bytes(
        &serialize_request(
            ApiProtocol::AnthropicMessages,
            &SerializationRequest::new(&ctx, &config_off),
        )
        .unwrap(),
    );
    assert_eq!(out_off["thinking"]["type"], "disabled");
    assert!(out_off.get("output_config").is_none());

    // 6. Compact mode on Anthropic
    let req_compact = SerializationRequest::new(&ctx, &config_off).with_mode(RequestMode::Compact);
    let out_compact =
        parse_bytes(&serialize_request(ApiProtocol::AnthropicMessages, &req_compact).unwrap());
    assert_eq!(out_compact["compaction"]["type"], "summarize");
}

#[test]
fn anthropic_deduplicates_reasoning_covered_by_messages_content_and_pause_container() {
    let mut ctx = Context::new();
    ctx.push(make_user_item(vec![PromptContent::text("Go")]));
    ctx.push(ConversationItem::Reasoning(ReasoningItem::from_anthropic(
        ThinkingBlock::new("step 1", Some("sig_1".to_owned())),
    )));
    ctx.push(ConversationItem::Assistant(
        make_assistant(vec![ContentBlock::text("answer", None)]).with_messages_content(vec![
            MessagesContentBlock::Thinking(ThinkingBlock::new("step 1", Some("sig_1".to_owned()))),
            MessagesContentBlock::Text(TextBlock {
                text: "answer".to_owned(),
                citations: None,
                cache_control: None,
            }),
        ]),
    ));
    ctx.push(ConversationItem::MessagesPause(MessagesPauseHistory::new(
        vec![MessagesContentBlock::Text(TextBlock {
            text: "paused".to_owned(),
            citations: None,
            cache_control: None,
        })],
        Some(ContainerId::try_new("cntr_99".to_owned()).unwrap()),
    )));

    let opus = model_id("claude-opus-4-6");
    let config = InferenceConfig::new(&opus, max_tok(4096));
    let req = SerializationRequest::new(&ctx, &config);
    let out = parse_bytes(&serialize_request(ApiProtocol::AnthropicMessages, &req).unwrap());

    assert_eq!(out["container"], "cntr_99");
    let assistant_blocks = out["messages"][1]["content"].as_array().unwrap();
    // Should contain exactly 1 thinking block (not 2!), 1 "answer", and 1 "paused".
    let thinking_count = assistant_blocks
        .iter()
        .filter(|b| b["type"] == "thinking")
        .count();
    assert_eq!(thinking_count, 1);
    assert_eq!(assistant_blocks.len(), 3);
}

#[test]
fn chat_completions_developer_role_tool_media_extraction_and_standard_fields() {
    let call_1 = ToolCallId::try_new(Arc::<str>::from("call_1")).unwrap();
    let call_2 = ToolCallId::try_new(Arc::<str>::from("call_2")).unwrap();
    let tool_name = ToolName::try_new(Arc::<str>::from("search")).unwrap();

    let mut ctx = Context::new();
    ctx.push(ConversationItem::System(SystemItem::primary("Sys prompt")));
    ctx.push(make_user_item(vec![PromptContent::text("Hello")]));
    ctx.push(ConversationItem::Assistant(
        make_assistant(vec![
            ContentBlock::text("part 1", None),
            ContentBlock::text("part 2", None),
            ContentBlock::Refusal(RefusalContent {
                refusal: "refused once".to_owned(),
            }),
            ContentBlock::ToolUse(ToolUse::new(
                call_1.clone(),
                tool_name.clone(),
                ToolInput::new(json!({"q": "rust"})),
            )),
            ContentBlock::ToolUse(ToolUse::new(
                call_2.clone(),
                tool_name,
                ToolInput::new(json!({"q": "pdf"})),
            )),
        ])
        .with_audio(AudioReference {
            id: "aud_123".to_owned(),
        }),
    ));
    // Two consecutive tool results containing both image & file outputs:
    // Chat must emit both `role: "tool"` messages first, then a single follow-up `role: "user"` with both media parts.
    ctx.push(ConversationItem::ToolResult(ToolResultItem::with_outputs(
        call_1,
        vec![
            ToolExecOutput::text("first result", None),
            ToolExecOutput::base64_image("QUFB", ImageMediaType::Png, None),
        ],
        false,
    )));
    ctx.push(ConversationItem::ToolResult(ToolResultItem::with_outputs(
        call_2,
        vec![
            ToolExecOutput::text("second result", None),
            ToolExecOutput::File(
                File::new().with_file_data("data:application/pdf;base64,JVBERi0=", "doc.pdf"),
            ),
        ],
        false,
    )));

    // 1. With active reasoning_effort -> automatic `developer` role + `reasoning_effort` + `max_completion_tokens`
    let gpt5 = model_id("gpt-5.4");
    let cfg_reasoning = InferenceConfig::new(&gpt5, max_tok(2048))
        .with_reasoning(ReasoningConfig::from_effort(ReasoningEffort::High, None))
        .with_text_verbosity(TextVerbosity::Low)
        .with_prompt_cache_key("ck_chat")
        .with_store(false);
    let out = parse_bytes(
        &serialize_request(
            ApiProtocol::OpenAiChatCompletions,
            &SerializationRequest::new(&ctx, &cfg_reasoning),
        )
        .unwrap(),
    );
    assert_eq!(out["max_completion_tokens"], 2048);
    assert!(out.get("max_tokens").is_none());
    assert_eq!(out["reasoning_effort"], "high");
    assert_eq!(out["verbosity"], "low");
    assert_eq!(out["prompt_cache_key"], "ck_chat");
    assert_eq!(out["store"], false);
    assert_eq!(out["messages"][0]["role"], "developer");
    assert_eq!(out["messages"][2]["role"], "assistant");
    assert_eq!(out["messages"][2]["content"], "part 1\npart 2");
    assert_eq!(out["messages"][2]["refusal"], "refused once");
    assert_eq!(out["messages"][2]["audio"]["id"], "aud_123");
    assert_eq!(out["messages"][3]["role"], "tool");
    assert_eq!(out["messages"][3]["tool_call_id"], "call_1");
    assert_eq!(out["messages"][3]["content"], "first result");
    assert_eq!(out["messages"][4]["role"], "tool");
    assert_eq!(out["messages"][4]["tool_call_id"], "call_2");
    assert_eq!(out["messages"][4]["content"], "second result");
    assert_eq!(out["messages"][5]["role"], "user");
    assert_eq!(
        out["messages"][5]["content"][0]["image_url"]["url"],
        "data:image/png;base64,QUFB"
    );
    assert_eq!(out["messages"][5]["content"][1]["type"], "file");
    assert_eq!(
        out["messages"][5]["content"][1]["file"]["filename"],
        "doc.pdf"
    );

    // 2. Without reasoning_effort -> `system` role
    let gpt4o = model_id("gpt-4o");
    let cfg_plain = InferenceConfig::new(&gpt4o, max_tok(2048));
    let out_plain = parse_bytes(
        &serialize_request(
            ApiProtocol::OpenAiChatCompletions,
            &SerializationRequest::new(&ctx, &cfg_plain),
        )
        .unwrap(),
    );
    assert_eq!(out_plain["messages"][0]["role"], "system");
}

#[test]
fn responses_modes_compact_trigger_websocket_and_native_replay() {
    let mut ctx = Context::new();
    ctx.push(ConversationItem::System(SystemItem::primary(
        "System rules",
    )));
    ctx.push(make_user_item(vec![
        PromptContent::text("Analyze media"),
        PromptContent::Audio(Audio::new("QUFB", "wav")),
        PromptContent::Video(Video::new(
            MediaUrl::try_new(Arc::<str>::from("https://example.com/v.mp4")).unwrap(),
        )),
        PromptContent::File(
            File::new()
                .with_file_id(FileId::try_new(Arc::<str>::from("file_1")).unwrap())
                .with_detail("high"),
        ),
    ]));
    ctx.push(ConversationItem::Reasoning(ReasoningItem::from_responses(
        ResponsesReasoningItem {
            id: "rs_1".to_owned(),
            summary: vec![SummaryTextContent::new("plan")],
            content: vec![ReasoningTextContent::new("detail")],
            encrypted_content: Some("enc_blob".to_owned()),
            status: Some(ItemStatus::Completed),
        },
    )));
    ctx.push(ConversationItem::BackendToolCall(BackendToolCallItem::new(
        BackendToolKind::WebSearch(WebSearchToolCall {
            id: "ws_1".to_owned(),
            status: Some(WebSearchCallStatus::Completed),
            action: Some(WebSearchAction::Search {
                query: Some("zero copy rust".to_owned()),
                queries: Vec::new(),
                sources: Vec::new(),
            }),
            results: None,
        }),
    )));
    ctx.push(ConversationItem::ResponsesOutput(
        ResponsesOutputHistory::new(
            vec![
                OutputItem::Reasoning(ResponsesReasoningItem {
                    id: "rs_2".to_owned(),
                    summary: vec![SummaryTextContent::new("step 2")],
                    content: Vec::new(),
                    encrypted_content: Some("enc_2".to_owned()),
                    status: Some(ItemStatus::Completed),
                }),
                OutputItem::Message(OutputMessageItem {
                    id: "msg_1".to_owned(),
                    phase: Some(AssistantPhase::FinalAnswer),
                    role: Some(AssistantRole::Assistant),
                    content: Vec::new(),
                    status: Some(ItemStatus::Completed),
                }),
            ],
            vec![ConversationItem::Assistant(make_assistant(vec![
                ContentBlock::text("projected fallback text", None),
            ]))],
        ),
    ));

    let hosted = [HostedTool::WebSearch, HostedTool::CodeExecution];
    let gpt5 = model_id("gpt-5.4");
    let config = InferenceConfig::new(&gpt5, max_tok(4096))
        .with_tools(ToolsConfig::from_hosted(&hosted))
        .with_reasoning(ReasoningConfig::from_effort(
            ReasoningEffort::Xhigh,
            Some(ReasoningSummary::Detailed),
        ))
        .with_text_verbosity(TextVerbosity::High)
        .with_service_tier(ServiceTier::Standard)
        .with_store(false)
        .with_prompt_cache_key("cache-key-1");

    // 1. Standard Responses
    let req = SerializationRequest::new(&ctx, &config);
    let out_resp = parse_bytes(&serialize_request(ApiProtocol::OpenAiResponses, &req).unwrap());
    assert_eq!(out_resp["store"], false);
    assert_eq!(out_resp["stream"], true);
    assert_eq!(out_resp["max_output_tokens"], 4096);
    assert_eq!(out_resp["service_tier"], "default");
    assert_eq!(out_resp["prompt_cache_key"], "cache-key-1");
    assert_eq!(out_resp["include"], json!(["reasoning.encrypted_content"]));
    assert_eq!(out_resp["reasoning"]["effort"], "xhigh");
    assert_eq!(out_resp["reasoning"]["summary"], "detailed");
    assert_eq!(out_resp["text"]["verbosity"], "high");
    assert_eq!(out_resp["tools"][0]["type"], "web_search");
    assert_eq!(out_resp["tools"][1]["type"], "code_interpreter");
    // 两种来源的原生推理项都应保留服务端给出的状态。
    assert_eq!(out_resp["input"][1]["type"], "reasoning");
    assert_eq!(out_resp["input"][1]["status"], "completed");
    assert_eq!(out_resp["input"][2]["type"], "web_search_call");
    assert_eq!(out_resp["input"][3]["type"], "reasoning");
    assert_eq!(out_resp["input"][3]["status"], "completed");

    // 本轮关闭推理仍须带回前一轮的推理项及其加密内容。
    let disabled = config.with_reasoning(ReasoningConfig::Disabled);
    let next = SerializationRequest::new(&ctx, &disabled);
    let body = parse_bytes(&serialize_request(ApiProtocol::OpenAiResponses, &next).unwrap());
    assert_eq!(body["reasoning"]["effort"], "none");
    assert_eq!(body["input"], out_resp["input"]);
    assert_eq!(body["include"], out_resp["include"]);

    // 2. Compact mode -> includes model / input / instructions / prompt_cache_key / service_tier
    let req_compact = req.with_mode(RequestMode::Compact);
    let out_compact =
        parse_bytes(&serialize_request(ApiProtocol::OpenAiResponses, &req_compact).unwrap());
    let obj = out_compact.as_object().unwrap();
    assert_eq!(obj.len(), 5);
    assert!(obj.contains_key("model"));
    assert!(obj.contains_key("input"));
    assert!(obj.contains_key("instructions"));
    assert_eq!(obj["prompt_cache_key"], "cache-key-1");
    assert_eq!(obj["service_tier"], "default");

    // 3. CompactTrigger mode -> appends compaction_trigger item
    let req_trigger = req.with_mode(RequestMode::CompactTrigger);
    let out_trigger =
        parse_bytes(&serialize_request(ApiProtocol::OpenAiResponses, &req_trigger).unwrap());
    let input_arr = out_trigger["input"].as_array().unwrap();
    assert_eq!(input_arr.last().unwrap()["type"], "compaction_trigger");

    // 4. WebSocket incremental frame
    let delta = [make_user_item(vec![PromptContent::text(
        "Incremental follow-up",
    )])];
    let req_ws = req.with_mode(RequestMode::WebSocket(WebSocketFrame {
        delta_items: &delta,
        previous_response_id: Some("resp_prev"),
        metadata: Some(WebSocketMetadata {
            session_id: "sess_1",
            thread_id: "thread_1",
            turn_state: Some("ts_abc"),
        }),
        generate: None,
        stream_id: None,
    }));
    let out_ws = parse_bytes(&serialize_request(ApiProtocol::OpenAiResponses, &req_ws).unwrap());
    assert_eq!(out_ws["type"], "response.create");
    assert_eq!(out_ws["previous_response_id"], "resp_prev");
    assert_eq!(out_ws["metadata"]["x-codex-turn-state"], "ts_abc");
    assert!(out_ws.get("stream").is_none());
    assert_eq!(out_ws["input"].as_array().unwrap().len(), 1);
    assert_eq!(
        out_ws["input"][0]["content"][0]["text"],
        "Incremental follow-up"
    );

    // 5. Cross-protocol projection: same Context serialized to Anthropic uses ResponsesOutput.items & BackendToolSummary!
    let out_anth = parse_bytes(&serialize_request(ApiProtocol::AnthropicMessages, &req).unwrap());
    let assistant_blocks = out_anth["messages"][1]["content"].as_array().unwrap();
    assert_eq!(
        assistant_blocks[0]["text"],
        "[backend web_search] search: zero copy rust"
    );
    assert_eq!(assistant_blocks[1]["text"], "projected fallback text");
}

#[test]
fn compaction_cross_protocol_fallback_and_rejection_and_buffer_rollback() {
    let origin = CompactionOrigin::new(
        ApiProtocol::OpenAiResponses,
        EndpointUrl::try_new(Arc::<str>::from("https://api.openai.com/v1")).unwrap(),
        ModelId::try_new(Arc::<str>::from("gpt-5.4")).unwrap(),
    );
    let native_resp = NativeCompaction::responses(
        origin,
        vec![
            CompactItem::Compaction {
                id: Some("cmp_1".to_owned()),
                encrypted_content: "enc_cmp".to_owned(),
            },
            CompactItem::Message {
                id: None,
                role: CompactMessageRole::User,
                content: CompactMessageContent::Text("kept".to_owned()),
                status: None,
                phase: None,
            },
        ],
    );

    // Case A: Native with fallback summary -> native on Responses, summary on Anthropic & Chat!
    let mut ctx_with_fallback = Context::new();
    ctx_with_fallback.push(ConversationItem::Compaction(
        CompactionItem::native_with_summary(
            native_resp.clone(),
            CompactionSummaryText::try_new(Arc::<str>::from("Prior summary text")).unwrap(),
            None,
            None,
        ),
    ));
    let m = model_id("m");
    let ep_openai = endpoint_url("https://api.openai.com/v1");
    let config = InferenceConfig::new(&m, max_tok(2048)).with_endpoint_url(&ep_openai);
    let req = SerializationRequest::new(&ctx_with_fallback, &config);

    let out_resp = parse_bytes(&serialize_request(ApiProtocol::OpenAiResponses, &req).unwrap());
    assert_eq!(out_resp["input"][0]["type"], "compaction");
    assert_eq!(out_resp["input"][0]["encrypted_content"], "enc_cmp");
    assert_eq!(out_resp["input"][1]["type"], "message");

    let out_anth = parse_bytes(&serialize_request(ApiProtocol::AnthropicMessages, &req).unwrap());
    assert_eq!(out_anth["messages"][0]["role"], "user");
    assert_eq!(
        out_anth["messages"][0]["content"][0]["text"],
        "Prior summary text"
    );

    let out_chat =
        parse_bytes(&serialize_request(ApiProtocol::OpenAiChatCompletions, &req).unwrap());
    assert_eq!(out_chat["messages"][0]["role"], "system");
    assert_eq!(
        out_chat["messages"][0]["content"][0]["text"],
        "Prior summary text"
    );

    // Case B: Native WITHOUT fallback summary -> succeeds on matching Responses, errors on Anthropic & Chat!
    let mut ctx_native_only = Context::new();
    ctx_native_only.push(ConversationItem::Compaction(CompactionItem::native(
        native_resp,
        None,
        None,
    )));
    let req_only = SerializationRequest::new(&ctx_native_only, &config);
    assert!(serialize_request(ApiProtocol::OpenAiResponses, &req_only).is_ok());
    assert!(serialize_request(ApiProtocol::AnthropicMessages, &req_only).is_err());
    assert!(serialize_request(ApiProtocol::OpenAiChatCompletions, &req_only).is_err());

    // Endpoint mismatch -> also rejected when no fallback summary
    let ep_other = endpoint_url("https://other.proxy.local/v1");
    let config_other_ep = InferenceConfig::new(&m, max_tok(2048)).with_endpoint_url(&ep_other);
    let req_other = SerializationRequest::new(&ctx_native_only, &config_other_ep);
    assert!(serialize_request(ApiProtocol::OpenAiResponses, &req_other).is_err());

    // Verify serialize_request_into rolls back buffer and serialize_request_to_writer writes 0 bytes on upfront error!
    let mut buf = b"prefix:".to_vec();
    assert!(serialize_request_into(ApiProtocol::AnthropicMessages, &req_only, &mut buf).is_err());
    assert_eq!(buf, b"prefix:");

    for (proto, req_err) in [
        (ApiProtocol::AnthropicMessages, &req_only),
        (ApiProtocol::OpenAiChatCompletions, &req_only),
        (ApiProtocol::OpenAiResponses, &req_other),
    ] {
        let mut sink = Vec::new();
        assert!(serialize_request_to_writer(proto, req_err, &mut sink).is_err());
        assert!(
            sink.is_empty(),
            "{proto:?} wrote partial JSON before failing validation"
        );
    }
}

#[test]
fn custom_tool_def_source_and_writer_and_bytes_helpers() {
    #[derive(Debug)]
    struct DynamicTools {
        name: ToolName,
        schema: Value,
        cache: CacheControl,
    }

    impl ToolDefSource for DynamicTools {
        fn tool_len(&self) -> usize {
            1
        }

        fn tool_at(&self, _index: usize) -> ToolDefinition<'_> {
            ToolDefinition::new(&self.name, Some("Fetched lazily"), &self.schema)
                .with_cache_control(&self.cache)
                .with_strict(true)
        }
    }

    let dyn_tools = DynamicTools {
        name: ToolName::try_new(Arc::<str>::from("dynamic_tool")).unwrap(),
        schema: json!({"type": "object", "properties": {}, "required": [], "additionalProperties": false}),
        cache: CacheControl::ephemeral(),
    };

    let mut ctx = Context::new();
    ctx.push(make_user_item(vec![PromptContent::text("run")]));
    ctx.push(ConversationItem::BackendToolCall(BackendToolCallItem::new(
        BackendToolKind::CodeInterpreter(CodeInterpreterToolCall {
            id: "ci_1".to_owned(),
            code: Some("print(1 + 1)".to_owned()),
            container_id: Some("cntr_1".to_owned()),
            outputs: None,
            status: None,
        }),
    )));
    ctx.push(ConversationItem::BackendToolCall(BackendToolCallItem::new(
        BackendToolKind::from_custom_tool_call(CustomToolCall {
            id: Some("ct_1".to_owned()),
            call_id: "call_ct".to_owned(),
            input: "q=rust".to_owned(),
            name: "x_keyword_search".to_owned(),
            is_async: None,
            caller: None,
            namespace: None,
        }),
    )));

    let m = model_id("m");
    let config =
        InferenceConfig::new(&m, max_tok(1024)).with_tools(ToolsConfig::from_custom(&dyn_tools));
    let req = SerializationRequest::new(&ctx, &config);

    let bytes = serialize_request_bytes(ApiProtocol::AnthropicMessages, &req).unwrap();
    let anth = parse_bytes(&bytes);
    assert_eq!(anth["tools"][0]["name"], "dynamic_tool");
    assert_eq!(anth["tools"][0]["cache_control"]["type"], "ephemeral");

    let mut writer_buf = Vec::new();
    serialize_request_to_writer(ApiProtocol::OpenAiResponses, &req, &mut writer_buf).unwrap();
    let resp = parse_bytes(&writer_buf);
    assert_eq!(resp["tools"][0]["strict"], true);
    assert_eq!(resp["input"][1]["type"], "code_interpreter_call");
    assert_eq!(resp["input"][2]["type"], "custom_tool_call");
}

#[test]
fn invalid_raw_arguments_fall_back_to_structured_input_and_anthropic_compaction_replay() {
    let call_id = ToolCallId::try_new(Arc::<str>::from("call_bad")).unwrap();
    let tool_name = ToolName::try_new(Arc::<str>::from("edit")).unwrap();

    let mut ctx = Context::new();
    ctx.push(make_user_item(vec![PromptContent::text("edit")]));
    ctx.push(ConversationItem::Assistant(make_assistant(vec![
        ContentBlock::ToolUse(
            ToolUse::new(
                call_id.clone(),
                tool_name,
                ToolInput::new(json!({"line": 10, "text": "hello \"world\""})),
            )
            .with_raw_arguments("{broken json"),
        ),
    ])));
    ctx.push(ConversationItem::Compaction(CompactionItem::native(
        NativeCompaction::anthropic(
            CompactionOrigin::new(
                ApiProtocol::AnthropicMessages,
                EndpointUrl::try_new(Arc::<str>::from("https://api.anthropic.com")).unwrap(),
                ModelId::try_new(Arc::<str>::from("claude-opus-4-6")).unwrap(),
            ),
            AnthropicCompactionBlock::signed("compact body", "sig_xyz"),
        ),
        None,
        None,
    )));
    ctx.push(ConversationItem::Reasoning(
        ReasoningItem::from_anthropic_redacted(RedactedThinkingBlock::new("opaque_redacted")),
    ));
    ctx.push(ConversationItem::MessagesPause(MessagesPauseHistory::new(
        vec![MessagesContentBlock::ToolUse(ToolUseBlock {
            id: "tu_pause".to_owned(),
            name: "bash".to_owned(),
            input: serde_json::from_value(json!({"cmd": "ls"})).unwrap(),
            partial_json: String::new(),
            caller: None,
            toolset_name: None,
            cache_control: None,
        })],
        None,
    )));

    let opus = model_id("claude-opus-4-6");
    let ep_anth = endpoint_url("https://api.anthropic.com");
    let config = InferenceConfig::new(&opus, max_tok(4096)).with_endpoint_url(&ep_anth);
    // 按需摘要覆盖之前的消息。不能把签名块直接拼在旧历史后，也不能带着未完成的工具调用压缩。
    let misplaced = SerializationRequest::new(&ctx, &config);
    let err = serialize_request(ApiProtocol::AnthropicMessages, &misplaced).unwrap_err();
    assert!(err.to_string().contains("first and only"));
    let pending = SerializationRequest::from_items(&ctx.conversations()[..2], &config)
        .with_mode(RequestMode::Compact);
    let err = serialize_request(ApiProtocol::AnthropicMessages, &pending).unwrap_err();
    assert!(err.to_string().contains("pending tool result"));
    let req = SerializationRequest::from_items(&ctx.conversations()[2..], &config);
    let anth = parse_bytes(&serialize_request(ApiProtocol::AnthropicMessages, &req).unwrap());
    let assistant_blocks = anth["messages"][0]["content"].as_array().unwrap();
    assert_eq!(assistant_blocks[0]["type"], "compaction");
    assert!(
        assistant_blocks
            .iter()
            .any(|b| b["type"] == "compaction" && b["signature"] == "sig_xyz")
    );
    assert!(
        assistant_blocks
            .iter()
            .any(|b| b["type"] == "redacted_thinking" && b["data"] == "opaque_redacted")
    );

    // Verify broken raw_arguments falls back cleanly to input JSON string on OpenAI
    let mut ctx_openai = Context::new();
    ctx_openai.push(ctx.conversations()[0].clone());
    ctx_openai.push(ctx.conversations()[1].clone());
    // Chat 生成请求必须包含本轮调用的回执。
    ctx_openai.push(ConversationItem::ToolResult(ToolResultItem::with_outputs(
        call_id,
        Vec::new(),
        false,
    )));
    let req_openai = SerializationRequest::new(&ctx_openai, &config);
    let chat =
        parse_bytes(&serialize_request(ApiProtocol::OpenAiChatCompletions, &req_openai).unwrap());
    let args_str = chat["messages"][1]["tool_calls"][0]["function"]["arguments"]
        .as_str()
        .unwrap();
    let parsed_args: Value = serde_json::from_str(args_str).unwrap();
    assert_eq!(parsed_args["line"], 10);
    assert_eq!(parsed_args["text"], "hello \"world\"");
}

#[test]
fn chat_completions_hoists_tool_images_and_skips_unsupported_file_id_images() {
    let entries: Vec<Value> = serde_json::from_str(include_str!(
        "../../aelita-protocol/tests/fixtures/openai_chat_recorded_cassettes.json"
    ))
    .unwrap();
    let sample = entries
        .iter()
        .find(|e| e["name"] == "allowed_tools_turn0")
        .unwrap();
    let call = &sample["response"]["choices"][0]["message"]["tool_calls"][0];
    let call_id = ToolCallId::try_new(Arc::<str>::from(call["id"].as_str().unwrap())).unwrap();
    let name =
        ToolName::try_new(Arc::<str>::from(call["function"]["name"].as_str().unwrap())).unwrap();
    let arguments = serde_json::from_str(call["function"]["arguments"].as_str().unwrap()).unwrap();
    let mut ctx_tool_img = Context::new();
    ctx_tool_img.push(make_user_item(vec![PromptContent::text(
        sample["request"]["messages"][0]["content"]
            .as_str()
            .unwrap(),
    )]));
    ctx_tool_img.push(ConversationItem::Assistant(make_assistant(vec![
        ContentBlock::ToolUse(ToolUse::new(
            call_id.clone(),
            name,
            ToolInput::new(arguments),
        )),
    ])));
    ctx_tool_img.push(ConversationItem::ToolResult(ToolResultItem::with_outputs(
        call_id,
        vec![ToolExecOutput::base64_image(
            "QUFB",
            ImageMediaType::Png,
            None,
        )],
        false,
    )));
    let gpt4o = model_id("gpt-4o");
    let config = InferenceConfig::new(&gpt4o, max_tok(1024));
    let req = SerializationRequest::new(&ctx_tool_img, &config);
    // 截断一侧时拒绝不完整的 Chat 请求，完整历史必须保留图片和调用关联。
    for incomplete in [
        &ctx_tool_img.conversations()[..2],
        &ctx_tool_img.conversations()[2..],
    ] {
        assert!(
            serialize_request(
                ApiProtocol::OpenAiChatCompletions,
                &SerializationRequest::from_items(incomplete, &config),
            )
            .is_err()
        );
    }
    let out_chat =
        parse_bytes(&serialize_request(ApiProtocol::OpenAiChatCompletions, &req).unwrap());
    assert_eq!(out_chat["messages"][2]["role"], "tool");
    assert_eq!(out_chat["messages"][2]["tool_call_id"], call["id"]);
    assert_eq!(out_chat["messages"][3]["role"], "user");
    assert_eq!(
        out_chat["messages"][3]["content"][0]["image_url"]["url"],
        "data:image/png;base64,QUFB"
    );
    assert!(serialize_request(ApiProtocol::OpenAiResponses, &req).is_ok());
    assert!(serialize_request(ApiProtocol::AnthropicMessages, &req).is_ok());

    let image = PromptContent::Image(Image::new(
        ImageSource::file_id(FileId::try_new(Arc::<str>::from("file_img_1")).unwrap()),
        None,
    ));
    let mut ctx_fid = Context::new();
    ctx_fid.push(make_user_item(vec![image.clone()]));
    let req_fid = SerializationRequest::new(&ctx_fid, &config);
    assert!(serialize_request(ApiProtocol::OpenAiChatCompletions, &req_fid).is_err());
    let out_resp = parse_bytes(&serialize_request(ApiProtocol::OpenAiResponses, &req_fid).unwrap());
    assert_eq!(out_resp["input"][0]["content"][0]["file_id"], "file_img_1");
    let out_anth =
        parse_bytes(&serialize_request(ApiProtocol::AnthropicMessages, &req_fid).unwrap());
    assert_eq!(
        out_anth["messages"][0]["content"][0]["source"]["file_id"],
        "file_img_1"
    );

    // 同一个附件随文本发送时，只省略 Chat 无法表示的附件。
    let items = [make_user_item(vec![
        image,
        PromptContent::text("Check attached docs"),
    ])];
    let mixed = SerializationRequest::from_items(&items, &config);
    let chat = parse_bytes(&serialize_request(ApiProtocol::OpenAiChatCompletions, &mixed).unwrap());
    assert_eq!(
        chat["messages"][0]["content"],
        json!([{"type": "text", "text": "Check attached docs"}])
    );
}

#[test]
fn documents_stop_variants_service_tiers_and_empty_turn_skipping() {
    let mut ctx = Context::new();
    ctx.push(make_user_item(vec![
        PromptContent::text("Check attached docs"),
        PromptContent::File(
            File::new().with_file_data("data:text/plain,Hello plain doc", "notes.txt"),
        ),
        PromptContent::File(
            File::new().with_file_data("data:application/pdf;base64,JVBERi0=", "report.pdf"),
        ),
        PromptContent::File(File::new().with_file_url(
            MediaUrl::try_new(Arc::<str>::from("https://example.com/a.pdf")).unwrap(),
        )),
        // RFC 2397 的同一份文本分别使用百分号和 Base64 编码。
        PromptContent::File(File::new().with_file_data("data:,A%20brief%20note", "note.txt")),
        PromptContent::File(File::new().with_file_data(
            "data:text/plain;charset=UTF-8;base64,QSBicmllZiBub3Rl", "note.txt",
        )),
    ]));
    // Empty assistant turn (only whitespace text) must be skipped on Anthropic & Chat
    ctx.push(ConversationItem::Assistant(make_assistant(vec![
        ContentBlock::text("   ", None),
    ])));

    let stops_vec = vec!["END_A".to_owned(), "END_B".to_owned()];
    let gpt5 = model_id("gpt-5.4");
    let cfg_chat = InferenceConfig::new(&gpt5, max_tok(2048))
        .with_stop_sequences(StopSequences::try_from_strings(&stops_vec).unwrap())
        .with_service_tier(ServiceTier::Priority)
        .with_reasoning(ReasoningConfig::from_effort(ReasoningEffort::Medium, None));
    let req_chat = SerializationRequest::new(&ctx, &cfg_chat);

    // Direct ProtocolRequestView serialization + empty assistant skipped
    let out_chat: Value =
        serde_json::to_value(req_chat.view(ApiProtocol::OpenAiChatCompletions)).unwrap();
    assert_eq!(out_chat["service_tier"], "priority");
    assert_eq!(out_chat["reasoning_effort"], "medium");
    assert_eq!(out_chat["stop"], json!(["END_A", "END_B"]));
    assert_eq!(out_chat["messages"].as_array().unwrap().len(), 1);

    // Anthropic document blocks from data URI & URL, plus empty assistant turn skipped
    let stops_arcs = vec![Arc::<str>::from("STOP_ARC")];
    let sonnet = model_id("claude-sonnet-4-6");
    let cfg_anth = InferenceConfig::new(&sonnet, max_tok(2048))
        .with_stop_sequences(StopSequences::try_from_arcs(&stops_arcs).unwrap())
        .with_service_tier(ServiceTier::Standard);
    let out_anth = parse_bytes(
        &serialize_request(
            ApiProtocol::AnthropicMessages,
            &SerializationRequest::new(&ctx, &cfg_anth),
        )
        .unwrap(),
    );
    assert_eq!(out_anth["service_tier"], "standard_only");
    assert_eq!(out_anth["messages"].as_array().unwrap().len(), 1);
    assert_eq!(out_anth["messages"][0]["content"][1]["type"], "document");
    assert_eq!(
        out_anth["messages"][0]["content"][1]["source"]["type"],
        "text"
    );
    assert_eq!(
        out_anth["messages"][0]["content"][1]["source"]["media_type"],
        "text/plain"
    );
    assert_eq!(
        out_anth["messages"][0]["content"][1]["source"]["data"],
        "Hello plain doc"
    );
    assert_eq!(
        out_anth["messages"][0]["content"][2]["source"]["type"],
        "base64"
    );
    assert_eq!(
        out_anth["messages"][0]["content"][2]["source"]["media_type"],
        "application/pdf"
    );
    assert_eq!(
        out_anth["messages"][0]["content"][2]["source"]["data"],
        "JVBERi0="
    );
    assert_eq!(
        out_anth["messages"][0]["content"][3]["source"]["type"],
        "url"
    );
    assert_eq!(out_anth["stop_sequences"], json!(["STOP_ARC"]));
    let content = out_anth["messages"][0]["content"].as_array().unwrap();
    assert_eq!(content.len(), 6);
    for part in &content[4..] {
        assert_eq!(part["title"], "note.txt");
        assert_eq!(part["source"], json!({
            "type": "text", "media_type": "text/plain", "data": "A brief note"
        }));
    }
    // 官方引用示例和 RFC 原文带换行分别覆盖一个和两个填充符。
    // 仅以 data: 开头的流式记录仍是普通文件。无效附件不能影响相邻正文。
    let question = "What color is the grass and sky?";
    let url = "data:text/plain;base64,V2hhdCBjb2xvciBpcyB0aGUgZ3Jhc3MgYW5kIHNreT8%3D";
    let files = [make_user_item(vec![
        PromptContent::text("Check attached docs"),
        PromptContent::File(File::new().with_file_data(url, "question.txt")),
        PromptContent::File(File::new().with_file_data(
            url.replace("%3D", "%FF"),
            "invalid.txt",
        )),
        PromptContent::File(File::new().with_file_data("data:,%FF", "invalid-utf8.txt")),
        PromptContent::File(File::new().with_file_data(
            "data:;base64,QSBicmllZiBub3RlCg==",
            "note.txt",
        )),
        PromptContent::File(File::new().with_file_data("data: [DONE]", "stream.txt")),
        PromptContent::File(File::new().with_file_data("data:,Claude%204.7+", "model.txt")),
        PromptContent::File(File::new().with_file_data("data:,Claude%204.7%2B", "model.txt")),
    ])];
    let req = SerializationRequest::from_items(&files, &cfg_anth);
    let out = parse_bytes(&serialize_request(ApiProtocol::AnthropicMessages, &req).unwrap());
    let parts = out["messages"][0]["content"].as_array().unwrap();
    assert_eq!(parts.len(), 6);
    assert_eq!(parts[0]["text"], "Check attached docs");
    assert_eq!(parts[1]["source"]["data"], question);
    assert_eq!(parts[2]["source"]["data"], "A brief note\n");
    assert_eq!(parts[3]["source"]["data"], "data: [DONE]");
    assert_eq!(parts[4]["source"]["data"], "Claude 4.7+");
    assert_eq!(parts[5], parts[4]);
}

#[test]
fn structured_output_json_schema_validation_and_protocol_wire_cross_check() {
    let mut ctx = Context::new();
    ctx.push(make_user_item(vec![PromptContent::text(
        "Extract user profile as JSON",
    )]));

    // 1. Valid strict schema compatible with ALL three official APIs -> serialized verbatim, zero mutation.
    let valid_strict_schema = json!({
        "type": "object",
        "properties": {
            "name": { "type": "string", "description": "Full name" },
            "email": { "type": "string", "format": "email" },
            "age": { "type": ["integer", "null"] },
            "address": {
                "anyOf": [
                    {
                        "type": "object",
                        "properties": { "city": { "type": "string" } },
                        "required": ["city"],
                        "additionalProperties": false
                    },
                    { "type": "null" }
                ]
            }
        },
        "required": ["name", "email", "age", "address"],
        "additionalProperties": false
    });

    let m = model_id("m");
    let fmt = OutputFormat::json_schema(schema_name("user_profile"), &valid_strict_schema);
    let cfg = InferenceConfig::new(&m, max_tok(4096))
        .with_output_format(&fmt)
        .with_reasoning(ReasoningConfig::from_effort(
            ReasoningEffort::High,
            Some(ReasoningSummary::Detailed),
        ))
        .with_service_tier(ServiceTier::Priority);
    let req = SerializationRequest::new(&ctx, &cfg);

    // Chat Completions: exact official response_format + verbatim schema
    let chat = parse_bytes(&serialize_request(ApiProtocol::OpenAiChatCompletions, &req).unwrap());
    assert_eq!(
        chat["response_format"],
        json!({
            "type": "json_schema",
            "json_schema": {
                "name": "user_profile",
                "schema": valid_strict_schema,
                "strict": true
            }
        })
    );
    let chat_tier: WireServiceTier = serde_json::from_value(chat["service_tier"].clone()).unwrap();
    assert_eq!(chat_tier, WireServiceTier::Priority);

    // Responses: independently deserialize text, reasoning, service_tier via aelita-protocol
    let resp = parse_bytes(&serialize_request(ApiProtocol::OpenAiResponses, &req).unwrap());
    let wire_text: WireResponseTextConfig = serde_json::from_value(resp["text"].clone()).unwrap();
    assert_eq!(
        wire_text.format,
        Some(WireResponseTextFormat::JsonSchema {
            name: "user_profile".to_owned(),
            schema: serde_json::from_value(valid_strict_schema.clone()).unwrap(),
            description: None,
            strict: Some(true),
        })
    );
    let wire_reasoning: WireReasoningConfig =
        serde_json::from_value(resp["reasoning"].clone()).unwrap();
    assert_eq!(
        wire_reasoning.summary,
        Some(WireReasoningSummaryMode::Detailed)
    );

    // Anthropic: exact official output_config.format + verbatim schema
    let anth = parse_bytes(&serialize_request(ApiProtocol::AnthropicMessages, &req).unwrap());
    assert_eq!(
        anth["output_config"]["format"],
        json!({
            "type": "json_schema",
            "schema": valid_strict_schema
        })
    );

    // 2. Anthropic supports optional properties + default + pattern + minItems: 1 (must NOT be rejected or mutated)
    let anthropic_optional_schema = json!({
        "type": "object",
        "properties": {
            "name": { "type": "string", "pattern": "^[A-Z].*" },
            "nickname": { "type": "string", "default": "anon" },
            "tags": { "type": "array", "items": { "type": "string" }, "minItems": 1 }
        },
        "required": ["name"],
        "additionalProperties": false
    });
    let fmt_anth = OutputFormat::json_schema(schema_name("anth_opt"), &anthropic_optional_schema);
    let cfg_anth = InferenceConfig::new(&m, max_tok(4096)).with_output_format(&fmt_anth);
    let req_anth = SerializationRequest::new(&ctx, &cfg_anth);
    let out_anth =
        parse_bytes(&serialize_request(ApiProtocol::AnthropicMessages, &req_anth).unwrap());
    assert_eq!(
        out_anth["output_config"]["format"]["schema"],
        anthropic_optional_schema
    );
    // OpenAI strict: true MUST reject the same schema because `nickname`/`tags` are missing from `required`
    assert!(serialize_request(ApiProtocol::OpenAiChatCompletions, &req_anth).is_err());
    assert!(serialize_request(ApiProtocol::OpenAiResponses, &req_anth).is_err());
    // OpenAI strict: false accepts it verbatim
    let fmt_loose = OutputFormat::JsonSchema(JsonSchemaFormat {
        name: schema_name("anth_opt"),
        description: None,
        schema: &anthropic_optional_schema,
        strict: false,
    });
    let cfg_loose = InferenceConfig::new(&m, max_tok(4096)).with_output_format(&fmt_loose);
    let out_loose = parse_bytes(
        &serialize_request(
            ApiProtocol::OpenAiResponses,
            &SerializationRequest::new(&ctx, &cfg_loose),
        )
        .unwrap(),
    );
    assert_eq!(
        out_loose["text"]["format"]["schema"],
        anthropic_optional_schema
    );

    // 3. Missing additionalProperties: false MUST be rejected by all three in strict mode
    let missing_ap = json!({
        "type": "object",
        "properties": { "a": { "type": "string" } },
        "required": ["a"]
    });
    let fmt_missing_ap = OutputFormat::json_schema(schema_name("missing_ap"), &missing_ap);
    let cfg_missing_ap =
        InferenceConfig::new(&m, max_tok(4096)).with_output_format(&fmt_missing_ap);
    let req_missing_ap = SerializationRequest::new(&ctx, &cfg_missing_ap);
    assert!(serialize_request(ApiProtocol::AnthropicMessages, &req_missing_ap).is_err());
    assert!(serialize_request(ApiProtocol::OpenAiChatCompletions, &req_missing_ap).is_err());
    assert!(serialize_request(ApiProtocol::OpenAiResponses, &req_missing_ap).is_err());

    // 4. Anthropic rejects unsupported keywords (`minimum`, `maxLength`, `minItems: 2`, `oneOf`)
    let anthropic_unsupported = json!({
        "type": "object",
        "properties": { "age": { "type": "integer", "minimum": 0 } },
        "required": ["age"],
        "additionalProperties": false
    });
    let fmt_min = OutputFormat::json_schema(schema_name("with_min"), &anthropic_unsupported);
    let cfg_min = InferenceConfig::new(&m, max_tok(4096)).with_output_format(&fmt_min);
    let req_min = SerializationRequest::new(&ctx, &cfg_min);
    assert!(serialize_request(ApiProtocol::AnthropicMessages, &req_min).is_err());
    // OpenAI strict accepts `minimum` verbatim
    assert!(serialize_request(ApiProtocol::OpenAiResponses, &req_min).is_ok());

    // 5. OpenAI strict rejects `oneOf` and `$ref` sibling keywords
    let with_one_of = json!({
        "type": "object",
        "properties": { "x": { "oneOf": [{"type": "string"}, {"type": "integer"}] } },
        "required": ["x"],
        "additionalProperties": false
    });
    let fmt_one_of = OutputFormat::json_schema(schema_name("one_of"), &with_one_of);
    let cfg_one_of = InferenceConfig::new(&m, max_tok(4096)).with_output_format(&fmt_one_of);
    let req_one_of = SerializationRequest::new(&ctx, &cfg_one_of);
    assert!(serialize_request(ApiProtocol::OpenAiChatCompletions, &req_one_of).is_err());
    assert!(serialize_request(ApiProtocol::OpenAiResponses, &req_one_of).is_err());
    assert!(serialize_request(ApiProtocol::AnthropicMessages, &req_one_of).is_err());

    let with_ref_sibling = json!({
        "type": "object",
        "properties": { "t": { "$ref": "#/$defs/T", "description": "forbidden sibling" } },
        "required": ["t"],
        "additionalProperties": false,
        "$defs": { "T": { "type": "string" } }
    });
    let fmt_ref = OutputFormat::json_schema(schema_name("ref_sib"), &with_ref_sibling);
    let cfg_ref = InferenceConfig::new(&m, max_tok(4096)).with_output_format(&fmt_ref);
    assert!(
        serialize_request(
            ApiProtocol::OpenAiResponses,
            &SerializationRequest::new(&ctx, &cfg_ref),
        )
        .is_err()
    );

    // 6. 无 Schema 的 JSON 对象模式只影响支持该模式的 OpenAI 请求。
    let fmt_obj = OutputFormat::JsonObject;
    let cfg_obj = InferenceConfig::new(&m, max_tok(4096)).with_output_format(&fmt_obj);
    let req_obj = SerializationRequest::new(&ctx, &cfg_obj);
    let out_resp_obj =
        parse_bytes(&serialize_request(ApiProtocol::OpenAiResponses, &req_obj).unwrap());
    let wire_obj: WireResponseTextConfig =
        serde_json::from_value(out_resp_obj["text"].clone()).unwrap();
    assert_eq!(wire_obj.format, Some(WireResponseTextFormat::JsonObject));
    assert!(serialize_request(ApiProtocol::OpenAiChatCompletions, &req_obj).is_ok());
    let base = InferenceConfig::new(&m, max_tok(4096));
    assert_eq!(
        serialize_request(ApiProtocol::AnthropicMessages, &req_obj).unwrap(),
        serialize_request(
            ApiProtocol::AnthropicMessages,
            &SerializationRequest::new(&ctx, &base)
        )
        .unwrap(),
    );

    // 7. Invalid schema name rejected at type boundary; non-object root rejected at serialization
    assert_eq!(
        SchemaName::try_new("invalid name!"),
        Err(ConfigError::InvalidSchemaName)
    );
    assert_eq!(SchemaName::try_new(""), Err(ConfigError::InvalidSchemaName));

    let non_obj_schema = json!({"type": "array", "items": {"type": "string"}});
    let bad_root = OutputFormat::json_schema(schema_name("arr"), &non_obj_schema);
    let cfg_bad_root = InferenceConfig::new(&m, max_tok(4096)).with_output_format(&bad_root);
    assert!(
        serialize_request(
            ApiProtocol::AnthropicMessages,
            &SerializationRequest::new(&ctx, &cfg_bad_root),
        )
        .is_err()
    );
    assert!(
        serialize_request(
            ApiProtocol::OpenAiResponses,
            &SerializationRequest::new(&ctx, &cfg_bad_root),
        )
        .is_err()
    );
}

#[test]
fn raw_json_strict_schema_validation_parity_and_edge_cases() {
    let mut ctx = Context::new();
    ctx.push(make_user_item(vec![PromptContent::text("run tool")]));
    let m = model_id("m");
    let tname = ToolName::try_new(Arc::<str>::from("fn_raw")).unwrap();

    let run = |raw: &str, strict: bool, proto: ApiProtocol| {
        let defs = [ToolDefinition::from_raw_schema(&tname, None, raw).with_strict(strict)];
        let tools_cfg = ToolsConfig::from_custom(&defs);
        let cfg = InferenceConfig::new(&m, max_tok(4096)).with_tools(tools_cfg);
        serialize_request(proto, &SerializationRequest::new(&ctx, &cfg))
    };

    // 1. Valid 40-property schema with escaped key `\u0061` matching `"a"` in required
    let mut big_ok = String::from(r#"{"type":"object","properties":{"\u0061":{"type":"string"}"#);
    let mut big_req = String::from(r#""required":["a""#);
    for i in 1..40usize {
        big_ok.push_str(&format!(r#","p{i}":{{"type":"string"}}"#));
        big_req.push_str(&format!(r#","p{i}""#));
    }
    big_ok.push_str("},");
    big_ok.push_str(&big_req);
    big_ok.push_str(r#"],"additionalProperties":false}"#);
    for proto in [
        ApiProtocol::OpenAiResponses,
        ApiProtocol::OpenAiChatCompletions,
        ApiProtocol::AnthropicMessages,
    ] {
        let bytes = run(&big_ok, true, proto).unwrap();
        let val = parse_bytes(&bytes);
        assert!(val["tools"].as_array().unwrap().len() == 1);
    }

    // 2. Large 40-property schema missing 1 required key -> rejected by OpenAI strict, accepted by Anthropic
    let mut big_missing = String::from(r#"{"type":"object","properties":{"p0":{"type":"string"}"#);
    let mut req_39 = String::from(r#""required":["p0""#);
    for i in 1..40usize {
        big_missing.push_str(&format!(r#","p{i}":{{"type":"string"}}"#));
        if i != 39 {
            req_39.push_str(&format!(r#","p{i}""#));
        }
    }
    big_missing.push_str("},");
    big_missing.push_str(&req_39);
    big_missing.push_str(r#"],"additionalProperties":false}"#);
    assert!(run(&big_missing, true, ApiProtocol::OpenAiResponses).is_err());
    assert!(run(&big_missing, true, ApiProtocol::OpenAiChatCompletions).is_err());
    assert!(run(&big_missing, true, ApiProtocol::AnthropicMessages).is_ok());

    // 3. Missing additionalProperties:false, $ref sibling, oneOf, Anthropic forbidden keywords & bad format
    let missing_ap = r#"{"type":"object","properties":{"x":{"type":"string"}},"required":["x"]}"#;
    let ref_sib = r##"{"type":"object","properties":{"x":{"$ref":"#/$defs/T","description":"no"}},"required":["x"],"additionalProperties":false,"$defs":{"T":{"type":"string"}}}"##;
    let one_of = r#"{"type":"object","properties":{"x":{"oneOf":[{"type":"string"}]}},"required":["x"],"additionalProperties":false}"#;
    let anth_min = r#"{"type":"object","properties":{"n":{"type":"integer","minimum":0}},"required":["n"],"additionalProperties":false}"#;
    let anth_min_items = r#"{"type":"object","properties":{"xs":{"type":"array","items":{"type":"string"},"minItems":2}},"required":["xs"],"additionalProperties":false}"#;
    let anth_fmt = r#"{"type":"object","properties":{"s":{"type":"string","format":"custom_fmt"}},"required":["s"],"additionalProperties":false}"#;
    for proto in [
        ApiProtocol::OpenAiResponses,
        ApiProtocol::OpenAiChatCompletions,
        ApiProtocol::AnthropicMessages,
    ] {
        assert!(run(missing_ap, true, proto).is_err());
        assert!(run(one_of, true, proto).is_err());
    }
    assert!(run(ref_sib, true, ApiProtocol::OpenAiResponses).is_err());
    assert!(run(anth_min, true, ApiProtocol::AnthropicMessages).is_err());
    assert!(run(anth_min, true, ApiProtocol::OpenAiResponses).is_ok());
    assert!(run(anth_min_items, true, ApiProtocol::AnthropicMessages).is_err());
    assert!(run(anth_fmt, true, ApiProtocol::AnthropicMessages).is_err());

    // 4. Malformed JSON, lone UTF-16 surrogates, and depth 129 rejected in both strict and non-strict modes
    let deep_129 = format!("{}{}", "[".repeat(129), "]".repeat(129));
    for bad in [
        "",
        "{broken",
        r#"{"type":"object","additionalProperties":false} trailing"#,
        r#"{"type":"object","description":"\uD800","additionalProperties":false}"#,
        r#"{"type":"object","description":"\uDFFF","additionalProperties":false}"#,
        r#"{"type":"object","description":"\uD800\u0041","additionalProperties":false}"#,
        deep_129.as_str(),
    ] {
        assert!(
            run(bad, true, ApiProtocol::OpenAiResponses).is_err(),
            "strict accepted {bad}"
        );
        assert!(
            run(bad, false, ApiProtocol::OpenAiResponses).is_err(),
            "loose accepted {bad}"
        );
    }
}

#[test]
fn fast_json_escape_simd_boundaries_and_surrogate_rfc8259_parity() {
    let m = model_id("gpt-5.4");
    let cfg = InferenceConfig::new(&m, max_tok(1024));
    let mut tricky: String = ('\x00'..='\x7F').collect();
    tricky.push_str("中文🚀emoji\"quotes\"\\slash\\");
    let dense = "fn a() { let s = \"hello\\nworld\"; }\n".repeat(16);

    for len in [
        0usize, 1, 15, 16, 17, 31, 32, 33, 39, 40, 41, 63, 64, 65, 71, 72, 73, 127, 128, 129, 257,
    ] {
        let clean = "A".repeat(len);
        let tail = format!("{clean}\n");
        let mid = format!("{}\"{}", "B".repeat(len / 2), "C".repeat(len - len / 2));
        for sample in [&tricky, &dense, &clean, &tail, &mid] {
            let mut ctx = Context::new();
            ctx.push(make_user_item(vec![PromptContent::text(sample.as_str())]));
            let req = SerializationRequest::new(&ctx, &cfg);
            let fast = serialize_request(ApiProtocol::OpenAiResponses, &req).unwrap();
            let reference = serde_json::to_vec(&req.view(ApiProtocol::OpenAiResponses)).unwrap();
            assert_eq!(fast, reference, "SIMD/escape drift at len={len}");
        }
    }

    // 用真实协议文档和请求定义覆盖跨块 UTF-8、连续引号和换行。
    // 分别覆盖重新扩容、少一个字节和容量恰好够用的缓冲区，核对前缀及全部正文。
    let mut ctx = Context::new();
    for document in [
        include_str!("../Doc/序列化契约.md"),
        include_str!("official_schemas/openai_chat_completions.schema.json"),
    ] {
        ctx.push(make_user_item(vec![PromptContent::text(document)]));
    }
    let req = SerializationRequest::new(&ctx, &cfg);
    for protocol in [
        ApiProtocol::OpenAiResponses,
        ApiProtocol::OpenAiChatCompletions,
        ApiProtocol::AnthropicMessages,
    ] {
        let expected = serde_json::to_vec(&req.view(protocol)).unwrap();
        // 使用标准库的定长切片作为输出流，写到正文中途耗尽容量时应返回原始 I/O 错误。
        let mut stream = vec![0; expected.len()];
        let short = expected.len() / 2;
        let SerializationError::Json(error) =
            serialize_request_to_writer(protocol, &req, &mut stream[..short]).unwrap_err();
        assert_eq!(error.io_error_kind(), Some(ErrorKind::WriteZero));
        assert_eq!(stream[..short], expected[..short]);
        serialize_request_to_writer(protocol, &req, stream.as_mut_slice()).unwrap();
        assert_eq!(stream, expected);
        for spare in [0, expected.len() - 1, expected.len()] {
            let mut buffer = Vec::with_capacity(expected.len() + spare);
            buffer.extend_from_slice(&expected);
            serialize_request_into(protocol, &req, &mut buffer).unwrap();
            let (prefix, appended) = buffer.split_at(expected.len());
            assert_eq!(prefix, expected);
            assert_eq!(appended, expected);
        }
    }

    // Surrogate pair handling on raw_arguments: valid pair passes verbatim, lone surrogate falls back
    let call_ok = ToolCallId::try_new(Arc::<str>::from("call_surr_ok")).unwrap();
    let call_bad = ToolCallId::try_new(Arc::<str>::from("call_surr_bad")).unwrap();
    let tname = ToolName::try_new(Arc::<str>::from("echo")).unwrap();
    let mut ctx = Context::new();
    ctx.push(make_user_item(vec![PromptContent::text("go")]));
    ctx.push(ConversationItem::Assistant(make_assistant(vec![
        ContentBlock::ToolUse(
            ToolUse::new(
                call_ok.clone(),
                tname.clone(),
                ToolInput::new(json!({"fallback": true})),
            )
            .with_raw_arguments(r#"{"emoji":"\uD83D\uDE00"}"#),
        ),
        ContentBlock::ToolUse(
            ToolUse::new(
                call_bad.clone(),
                tname,
                ToolInput::new(json!({"fallback": true})),
            )
            .with_raw_arguments(r#"{"bad":"\uD800"}"#),
        ),
    ])));
    // 两次调用以相反次序完成，关联只依赖 ID。
    for id in [call_bad, call_ok] {
        ctx.push(ConversationItem::ToolResult(ToolResultItem::with_outputs(
            id,
            Vec::new(),
            false,
        )));
    }
    let req = SerializationRequest::new(&ctx, &cfg);
    let out = parse_bytes(&serialize_request(ApiProtocol::OpenAiChatCompletions, &req).unwrap());
    let tcs = out["messages"][1]["tool_calls"].as_array().unwrap();
    assert_eq!(
        tcs[0]["function"]["arguments"],
        r#"{"emoji":"\uD83D\uDE00"}"#
    );
    assert_eq!(tcs[1]["function"]["arguments"], r#"{"fallback":true}"#);
}

#[derive(Debug)]
struct PanickingTools;

impl ToolDefSource for PanickingTools {
    fn tool_len(&self) -> usize {
        1
    }
    fn tool_at(&self, _index: usize) -> ToolDefinition<'_> {
        panic!("simulated tool source panic")
    }
}

#[test]
fn serialize_request_into_rolls_back_buffer_on_panic_unwind() {
    let mut ctx = Context::new();
    ctx.push(make_user_item(vec![PromptContent::text("hello")]));
    let m = model_id("gpt-5.4");
    let panicking = PanickingTools;
    let tools_cfg = ToolsConfig::from_custom(&panicking);
    let cfg = InferenceConfig::new(&m, max_tok(1024)).with_tools(tools_cfg);
    let req = SerializationRequest::new(&ctx, &cfg);

    let mut buf = b"PREFIX:".to_vec();
    let res = catch_unwind(AssertUnwindSafe(|| {
        drop(serialize_request_into(
            ApiProtocol::OpenAiResponses,
            &req,
            &mut buf,
        ));
    }));
    assert!(res.is_err());
    assert_eq!(buf.as_slice(), b"PREFIX:");
}

#[test]
fn shell_output_chunk_strips_created_by_on_replay() {
    let mut ctx = Context::new();
    ctx.push(ConversationItem::ResponsesOutput(
        ResponsesOutputHistory::new(
            vec![OutputItem::ShellCallOutput(ShellToolCallOutput {
                id: "sco_strip".to_owned(),
                call_id: "call_strip".to_owned(),
                max_output_length: None,
                output: vec![ShellOutputChunk {
                    outcome: ShellOutcome::Exit { exit_code: 0 },
                    stderr: String::new(),
                    stdout: "ok\n".to_owned(),
                    created_by: Some("chunk_server_field".to_owned()),
                }],
                status: Some(ItemStatus::Completed),
                caller: None,
                created_by: Some("outer_server_field".to_owned()),
            })],
            Vec::new(),
        ),
    ));
    let m = model_id("gpt-5.4");
    let cfg = InferenceConfig::new(&m, max_tok(1024));
    let out = parse_bytes(
        &serialize_request(
            ApiProtocol::OpenAiResponses,
            &SerializationRequest::new(&ctx, &cfg),
        )
        .unwrap(),
    );
    let sco = &out["input"][0];
    assert_eq!(sco["type"], "shell_call_output");
    assert!(sco.get("created_by").is_none());
    assert!(sco["output"][0].get("created_by").is_none());
    assert_eq!(sco["output"][0]["stdout"], "ok\n");
}

#[test]
fn anthropic_never_emits_empty_messages_and_handles_consecutive_reasoning() {
    let m = model_id("claude-opus-4-6");
    let cfg = InferenceConfig::new(&m, max_tok(4096));

    // 1. Blank reasoning + blank messages_content must fail instead of emitting `"messages": []`
    let mut ctx_empty = Context::new();
    ctx_empty.push(ConversationItem::Reasoning(ReasoningItem::from_anthropic(
        ThinkingBlock::new("   ", None),
    )));
    ctx_empty.push(ConversationItem::Assistant(
        make_assistant(Vec::new()).with_messages_content(vec![
            MessagesContentBlock::Thinking(ThinkingBlock::new("   ", None)),
            MessagesContentBlock::Text(TextBlock {
                text: "   ".to_owned(),
                citations: None,
                cache_control: None,
            }),
        ]),
    ));
    assert!(
        serialize_request(
            ApiProtocol::AnthropicMessages,
            &SerializationRequest::new(&ctx_empty, &cfg),
        )
        .is_err()
    );

    // 2. Valid preceding reasoning is NOT falsely covered by an unsendable messages_content thinking block
    let mut ctx_uncovered = Context::new();
    ctx_uncovered.push(ConversationItem::Reasoning(ReasoningItem::from_anthropic(
        ThinkingBlock::new("real thought", Some("sig_real".to_owned())),
    )));
    ctx_uncovered.push(ConversationItem::Assistant(
        make_assistant(Vec::new()).with_messages_content(vec![MessagesContentBlock::Thinking(
            ThinkingBlock::new("   ", None),
        )]),
    ));
    let out_uncovered = parse_bytes(
        &serialize_request(
            ApiProtocol::AnthropicMessages,
            &SerializationRequest::new(&ctx_uncovered, &cfg),
        )
        .unwrap(),
    );
    assert_eq!(out_uncovered["messages"].as_array().unwrap().len(), 1);
    assert_eq!(
        out_uncovered["messages"][0]["content"][0]["type"],
        "thinking"
    );
    assert_eq!(
        out_uncovered["messages"][0]["content"][0]["thinking"],
        "real thought"
    );

    // 3. Consecutive reasoning items covered by following messages_content are deduplicated cleanly
    let mut ctx_covered = Context::new();
    ctx_covered.push(make_user_item(vec![PromptContent::text("q")]));
    ctx_covered.push(ConversationItem::Reasoning(ReasoningItem::from_anthropic(
        ThinkingBlock::new("r1", Some("s1".to_owned())),
    )));
    ctx_covered.push(ConversationItem::Reasoning(ReasoningItem::from_anthropic(
        ThinkingBlock::new("r2", Some("s2".to_owned())),
    )));
    ctx_covered.push(ConversationItem::Assistant(
        make_assistant(Vec::new()).with_messages_content(vec![
            MessagesContentBlock::Thinking(ThinkingBlock::new("r1", Some("s1".to_owned()))),
            MessagesContentBlock::Text(TextBlock {
                text: "final".to_owned(),
                citations: None,
                cache_control: None,
            }),
        ]),
    ));
    let out_covered = parse_bytes(
        &serialize_request(
            ApiProtocol::AnthropicMessages,
            &SerializationRequest::new(&ctx_covered, &cfg),
        )
        .unwrap(),
    );
    let content = out_covered["messages"][1]["content"].as_array().unwrap();
    assert_eq!(content.len(), 2);
    assert_eq!(content[0]["thinking"], "r1");
    assert_eq!(content[1]["text"], "final");
}

#[test]
fn empty_tools_omit_tool_choice_and_messages_content_fallback_and_instructions_blanks() {
    let mut ctx = Context::new();
    ctx.push(ConversationItem::System(SystemItem::primary("   ")));
    ctx.push(ConversationItem::System(SystemItem::primary("SYS_C")));
    ctx.push(make_user_item(vec![PromptContent::text("hi")]));
    // Assistant whose generic content has ONLY non-sendable Anthropic thinking, while messages_content has text
    ctx.push(ConversationItem::Assistant(
        make_assistant(vec![ContentBlock::Thinking(Thinking::from_anthropic(
            "anth_thought",
            Some("sig_1"),
        ))])
        .with_messages_content(vec![MessagesContentBlock::Text(TextBlock {
            text: "fallback_text".to_owned(),
            citations: None,
            cache_control: None,
        })]),
    ));

    let sp = SystemPrompt::new(vec![
        SystemPromptSegment::new(
            PromptSegmentSource::try_new(Arc::<str>::from("a")).unwrap(),
            "SYS_A",
        ),
        SystemPromptSegment::new(
            PromptSegmentSource::try_new(Arc::<str>::from("blank")).unwrap(),
            "   ",
        ),
        SystemPromptSegment::new(
            PromptSegmentSource::try_new(Arc::<str>::from("b")).unwrap(),
            "SYS_B",
        ),
    ]);
    let m = model_id("gpt-5.4");
    let choice = ToolChoice::Auto;
    let empty_tools = ToolsConfig::try_new(None, &[], Some(&choice), Some(false)).unwrap();
    let cfg = InferenceConfig::new(&m, max_tok(1024))
        .with_system(&sp)
        .with_tools(empty_tools);
    let req = SerializationRequest::new(&ctx, &cfg);

    // 1. All 3 protocols omit tools, tool_choice, and parallel_tool_calls when tools is empty
    for proto in [
        ApiProtocol::OpenAiResponses,
        ApiProtocol::OpenAiChatCompletions,
        ApiProtocol::AnthropicMessages,
    ] {
        let out = parse_bytes(&serialize_request(proto, &req).unwrap());
        assert!(out.get("tools").is_none(), "{proto:?} emitted tools");
        assert!(
            out.get("tool_choice").is_none(),
            "{proto:?} emitted tool_choice"
        );
        assert!(
            out.get("parallel_tool_calls").is_none(),
            "{proto:?} emitted parallel_tool_calls"
        );
    }

    // 2. Responses instructions skip blank segments/items without empty gaps, and assistant falls back to messages_content
    let resp = parse_bytes(&serialize_request(ApiProtocol::OpenAiResponses, &req).unwrap());
    assert_eq!(resp["instructions"], "SYS_A\n\nSYS_B\n\nSYS_C");
    assert_eq!(resp["input"][1]["role"], "assistant");
    assert_eq!(resp["input"][1]["content"], "fallback_text");

    // 3. Chat Completions also falls back to messages_content when generic content has zero chat-sendable blocks
    let chat = parse_bytes(&serialize_request(ApiProtocol::OpenAiChatCompletions, &req).unwrap());
    let assistant_msg = chat["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|msg| msg["role"] == "assistant")
        .unwrap();
    assert_eq!(assistant_msg["content"], "fallback_text");
}
