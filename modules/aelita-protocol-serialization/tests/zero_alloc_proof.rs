#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::str_to_string
)]

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use aelita_protocol::anthropic::types::content::{
    ContentBlock as MessagesContentBlock, TextBlock, ThinkingBlock,
};
use aelita_protocol::openai::completions::input::RefusalContentPart as RefusalContent;
use aelita_protocol::openai::responses::items::{
    AssistantPhase, ItemStatus, OutputItem, ReasoningItem as ResponsesReasoningItem,
    ReasoningTextContent, SummaryTextContent, WebSearchAction, WebSearchCallStatus,
    WebSearchToolCall,
};
use aelita_protocol_serialization::{
    ApiProtocol, CacheControlEphemeral as CacheControl, Context, HostedTool, InferenceConfig,
    JsonSchemaFormat, MaxOutputTokens, OutputFormat, ReasoningConfig, ReasoningEffort,
    ReasoningSummary, RequestMode, SchemaName, SerializationRequest, ServiceTier, StopSequences,
    Temperature, TextVerbosity, ToolChoice, ToolDefinition, ToolSpec, ToolsConfig, TopP,
    WebSocketFrame, WebSocketMetadata, serialize_request_into, serialize_request_to_writer,
};
use aelita_types::basic_types::{
    ContentBlock, File, Image, ImageDetail, ImageMediaType, ToolExecOutput, ToolInput, ToolUse,
};
use aelita_types::context::{
    AssistantItem, BackendToolCallItem, BackendToolKind, CompactionItem, ConversationItem,
    MessagesPauseHistory, ReasoningItem, ResponsesOutputHistory, SystemItem, ToolResultItem,
    UserItem,
};
use aelita_types::id::{
    CompactionSummaryText, ContainerId, ModelId, PromptId, PromptSegmentSource, ResponseId,
    Timestamp, ToolCallId, ToolName,
};
use aelita_types::prompt::{
    Delivery, Prompt, PromptContent, PromptSource, SystemPrompt, SystemPromptSegment, TrustLevel,
};
use serde_json::{Value, json};

struct CountingAllocator;

static TRACKING: AtomicBool = AtomicBool::new(false);
static ALLOC_COUNT: AtomicUsize = AtomicUsize::new(0);

// SAFETY: Delegates directly to `System` allocator and only increments a lock-free atomic counter.
unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        if TRACKING.load(Ordering::Relaxed) {
            ALLOC_COUNT.fetch_add(1, Ordering::Relaxed);
        }
        // SAFETY: Forwarding unchanged layout to the system allocator.
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: Forwarding unchanged pointer and layout to the system allocator.
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        if TRACKING.load(Ordering::Relaxed) {
            ALLOC_COUNT.fetch_add(1, Ordering::Relaxed);
        }
        // SAFETY: Forwarding unchanged arguments to the system allocator.
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static ALLOCATOR: CountingAllocator = CountingAllocator;

fn measure_allocs<F: FnOnce()>(f: F) -> usize {
    ALLOC_COUNT.store(0, Ordering::SeqCst);
    TRACKING.store(true, Ordering::SeqCst);
    f();
    TRACKING.store(false, Ordering::SeqCst);
    ALLOC_COUNT.load(Ordering::SeqCst)
}

#[test]
fn zero_heap_allocations_across_all_three_protocols_and_variants() {
    let sp = SystemPrompt::new(vec![
        SystemPromptSegment::new(
            PromptSegmentSource::try_new(Arc::<str>::from("core")).unwrap(),
            "You are Aelita.",
        )
        .with_cache_control(CacheControl::ephemeral()),
        SystemPromptSegment::new(
            PromptSegmentSource::try_new(Arc::<str>::from("rules")).unwrap(),
            "Be concise.",
        ),
    ]);

    let call_1 = ToolCallId::try_new(Arc::<str>::from("call_1")).unwrap();
    let call_2 = ToolCallId::try_new(Arc::<str>::from("call_2")).unwrap();
    let tool_read = ToolName::try_new(Arc::<str>::from("read_file")).unwrap();
    let tool_write = ToolName::try_new(Arc::<str>::from("write_file")).unwrap();

    let mut ctx = Context::new();
    ctx.push(ConversationItem::System(SystemItem::primary(
        "Session system prompt.",
    )));
    ctx.push(ConversationItem::Compaction(CompactionItem::summary(
        CompactionSummaryText::try_new(Arc::<str>::from("Earlier turns summary.")).unwrap(),
        None,
        None,
    )));
    ctx.push(ConversationItem::User(UserItem::from_prompt(Prompt {
        id: PromptId::now_v7(),
        source: PromptSource::User,
        delivery: Delivery::Steering,
        created_at: Timestamp::new(1_765_000_000_000),
        trust: TrustLevel::Human,
        content: vec![
            PromptContent::text("Paragraph one."),
            PromptContent::text("Paragraph two."),
            PromptContent::Image(
                Image::base64_png("QUFBQkJCQ0ND", None).with_detail(ImageDetail::Low),
            ),
        ],
    })));
    ctx.push(ConversationItem::Reasoning(ReasoningItem::from_anthropic(
        ThinkingBlock::new("first reasoning segment", Some("sig_abc".to_owned())),
    )));
    ctx.push(ConversationItem::Reasoning(ReasoningItem::from_responses(
        ResponsesReasoningItem {
            id: "rs_native_1".to_owned(),
            summary: vec![SummaryTextContent::new("summary line")],
            content: vec![ReasoningTextContent::new("detail line")],
            encrypted_content: Some("enc_payload_xyz".to_owned()),
            status: Some(ItemStatus::Completed),
        },
    )));
    ctx.push(ConversationItem::Assistant(
        AssistantItem::new(
            ResponseId::now_v7(),
            Timestamp::new(1_765_000_000_001),
            ModelId::try_new(Arc::<str>::from("model-a")).unwrap(),
            ReasoningEffort::High,
            vec![
                ContentBlock::text("Assistant part 1", None),
                ContentBlock::text("Assistant part 2", None),
                ContentBlock::Refusal(RefusalContent {
                    refusal: "minor refusal".to_owned(),
                }),
                ContentBlock::ToolUse(
                    ToolUse::new(
                        call_1.clone(),
                        tool_read,
                        ToolInput::new(
                            json!({"path": "src/lib.rs", "note": "quoted \"text\"\nline2"}),
                        ),
                    )
                    // Escaped string inside raw_arguments: must still validate with 0 allocs!
                    .with_raw_arguments(r#"{"path":"src/lib.rs","note":"quoted \"text\"\nline2"}"#),
                ),
                ContentBlock::ToolUse(ToolUse::new(
                    call_2.clone(),
                    tool_write,
                    // No raw_arguments: must serialize via JsonArgumentsView with 0 allocs!
                    ToolInput::new(json!({"path": "out.txt", "body": "line1\n\"line2\""})),
                )),
            ],
        )
        .with_phase(AssistantPhase::Commentary),
    ));
    ctx.push(ConversationItem::ToolResult(ToolResultItem::ok_text(
        call_1,
        "fn main() {}",
    )));
    ctx.push(ConversationItem::ToolResult(ToolResultItem::with_outputs(
        call_2,
        vec![
            ToolExecOutput::text("ok line 1", None),
            ToolExecOutput::text("ok line 2", None),
            ToolExecOutput::base64_image("QUFB", ImageMediaType::Png, None),
            ToolExecOutput::File(
                File::new().with_file_data("data:text/plain;base64,QSBicmllZiBub3Rl", "note.txt"),
            ),
            ToolExecOutput::File(
                File::new().with_file_data("data:application/pdf;base64,JVBERi0=", "doc.pdf"),
            ),
        ],
        false,
    )));
    ctx.push(ConversationItem::BackendToolCall(BackendToolCallItem::new(
        BackendToolKind::WebSearch(WebSearchToolCall {
            id: "ws_zero".to_owned(),
            status: Some(WebSearchCallStatus::Completed),
            action: Some(WebSearchAction::Search {
                query: Some("zero alloc serde".to_owned()),
                queries: Vec::new(),
                sources: Vec::new(),
            }),
            results: None,
        }),
    )));
    ctx.push(ConversationItem::ResponsesOutput(
        ResponsesOutputHistory::new(
            vec![OutputItem::Reasoning(ResponsesReasoningItem {
                id: "rs_out_2".to_owned(),
                summary: vec![SummaryTextContent::new("replay summary")],
                content: Vec::new(),
                encrypted_content: Some("enc_2".to_owned()),
                status: Some(ItemStatus::Completed),
            })],
            vec![ConversationItem::Assistant(AssistantItem::new(
                ResponseId::now_v7(),
                Timestamp::new(1_765_000_000_002),
                ModelId::try_new(Arc::<str>::from("model-a")).unwrap(),
                ReasoningEffort::High,
                vec![ContentBlock::text("projected text", None)],
            ))],
        ),
    ));
    ctx.push(ConversationItem::MessagesPause(MessagesPauseHistory::new(
        vec![MessagesContentBlock::Text(TextBlock {
            text: "paused chunk".to_owned(),
            citations: None,
            cache_control: None,
        })],
        Some(ContainerId::try_new("cntr_zero".to_owned()).unwrap()),
    )));

    let tools = vec![ToolSpec {
        name: ToolName::try_new(Arc::<str>::from("read_file")).unwrap(),
        description: Some(Arc::<str>::from("Read file contents")),
        parameters: json!({"type": "object", "properties": {"path": {"type": "string"}}}),
    }];
    let hosted = [HostedTool::WebSearch, HostedTool::CodeExecution];
    let tool_choice = ToolChoice::Auto;
    let schema = json!({
        "type": "object",
        "properties": {
            "answer": { "type": "string", "description": "Primary answer" },
            "score": { "type": ["integer", "null"] },
            "meta": {
                "type": "object",
                "properties": { "tag": { "type": "string" } },
                "required": ["tag"],
                "additionalProperties": false
            },
            "alt": {
                "anyOf": [
                    { "type": "string" },
                    { "type": "boolean" }
                ]
            }
        },
        "required": ["answer", "score", "meta", "alt"],
        "additionalProperties": false
    });
    let output_format = OutputFormat::JsonSchema(JsonSchemaFormat {
        name: SchemaName::try_new("ans").unwrap(),
        description: Some("Answer schema"),
        schema: &schema,
        strict: true,
    });
    let stops = StopSequences::try_from_strs(&["STOP_1", "STOP_2"]).unwrap();
    let model = ModelId::try_new(Arc::<str>::from("test-model")).unwrap();
    let tools_cfg =
        ToolsConfig::try_new(Some(&tools), &hosted, Some(&tool_choice), Some(false)).unwrap();

    let config = InferenceConfig::new(&model, MaxOutputTokens::try_new(16384).unwrap())
        .with_stream(true)
        .with_system(&sp)
        .with_tools(tools_cfg)
        .with_temperature(Temperature::try_new(0.2).unwrap())
        .with_top_p(TopP::try_new(0.95).unwrap())
        .with_stop_sequences(stops)
        .with_reasoning(ReasoningConfig::from_effort(
            ReasoningEffort::High,
            Some(ReasoningSummary::Detailed),
        ))
        .with_output_format(&output_format)
        .with_text_verbosity(TextVerbosity::Medium)
        .with_service_tier(ServiceTier::Fast)
        .with_prompt_cache_key("cache-zero")
        .with_store(false)
        .with_user_id("user-zero");

    let req = SerializationRequest::new(&ctx, &config);
    let mut buf = Vec::with_capacity(64 * 1024);

    // 1. Anthropic Messages (Standard)
    buf.clear();
    let allocs_anth = measure_allocs(|| {
        serialize_request_into(ApiProtocol::AnthropicMessages, &req, &mut buf).unwrap();
    });
    assert_eq!(
        allocs_anth, 0,
        "Anthropic Messages allocated during serialization"
    );
    assert_eq!(
        buf,
        serde_json::to_vec(&req.view(ApiProtocol::AnthropicMessages)).unwrap(),
        "FastJsonSerializer drifted from serde_json on Anthropic Standard"
    );

    // 2. Anthropic Messages (Compact)
    let req_anth_compact = req.with_mode(RequestMode::Compact);
    buf.clear();
    let allocs_anth_compact = measure_allocs(|| {
        serialize_request_into(ApiProtocol::AnthropicMessages, &req_anth_compact, &mut buf)
            .unwrap();
    });
    assert_eq!(
        allocs_anth_compact, 0,
        "Anthropic Messages Compact allocated during serialization"
    );
    assert_eq!(
        buf,
        serde_json::to_vec(&req_anth_compact.view(ApiProtocol::AnthropicMessages)).unwrap(),
        "FastJsonSerializer drifted from serde_json on Anthropic Compact"
    );

    // 3. OpenAI Chat Completions (including 2-pass ToolResult image+file extraction)
    buf.clear();
    let allocs_chat = measure_allocs(|| {
        serialize_request_into(ApiProtocol::OpenAiChatCompletions, &req, &mut buf).unwrap();
    });
    assert_eq!(
        allocs_chat, 0,
        "OpenAI Chat Completions allocated during serialization"
    );
    assert_eq!(
        buf,
        serde_json::to_vec(&req.view(ApiProtocol::OpenAiChatCompletions)).unwrap(),
        "FastJsonSerializer drifted from serde_json on OpenAI Chat Completions"
    );
    let parsed_chat: Value = serde_json::from_slice(&buf).unwrap();
    let msgs = parsed_chat["messages"].as_array().unwrap();
    assert!(msgs.iter().any(|m| {
        m["role"] == "user"
            && m["content"]
                .as_array()
                .is_some_and(|parts| parts.iter().any(|p| p["type"] == "image_url"))
    }));

    // 4. OpenAI Responses (Standard)
    buf.clear();
    let allocs_resp = measure_allocs(|| {
        serialize_request_into(ApiProtocol::OpenAiResponses, &req, &mut buf).unwrap();
    });
    assert_eq!(
        allocs_resp, 0,
        "OpenAI Responses allocated during serialization"
    );
    assert_eq!(
        buf,
        serde_json::to_vec(&req.view(ApiProtocol::OpenAiResponses)).unwrap(),
        "FastJsonSerializer drifted from serde_json on OpenAI Responses Standard"
    );

    // 5. OpenAI Responses (Compact)
    let req_compact = req.with_mode(RequestMode::Compact);
    buf.clear();
    let allocs_compact = measure_allocs(|| {
        serialize_request_into(ApiProtocol::OpenAiResponses, &req_compact, &mut buf).unwrap();
    });
    assert_eq!(allocs_compact, 0, "OpenAI Responses Compact allocated");
    assert_eq!(
        buf,
        serde_json::to_vec(&req_compact.view(ApiProtocol::OpenAiResponses)).unwrap(),
        "FastJsonSerializer drifted from serde_json on OpenAI Responses Compact"
    );

    // 6. OpenAI Responses (CompactTrigger)
    let req_trigger = req.with_mode(RequestMode::CompactTrigger);
    buf.clear();
    let allocs_trigger = measure_allocs(|| {
        serialize_request_into(ApiProtocol::OpenAiResponses, &req_trigger, &mut buf).unwrap();
    });
    assert_eq!(
        allocs_trigger, 0,
        "OpenAI Responses CompactTrigger allocated"
    );
    assert_eq!(
        buf,
        serde_json::to_vec(&req_trigger.view(ApiProtocol::OpenAiResponses)).unwrap(),
        "FastJsonSerializer drifted from serde_json on OpenAI Responses CompactTrigger"
    );

    // 7. OpenAI Responses (WebSocket incremental)
    let delta = &ctx.conversations()[2..3];
    let req_ws = req.with_mode(RequestMode::WebSocket(WebSocketFrame {
        delta_items: delta,
        previous_response_id: Some("resp_prev_0"),
        metadata: Some(WebSocketMetadata {
            session_id: "s0",
            thread_id: "t0",
            turn_state: Some("ts0"),
        }),
        generate: Some(true),
        stream_id: Some("main"),
    }));
    buf.clear();
    let allocs_ws = measure_allocs(|| {
        serialize_request_into(ApiProtocol::OpenAiResponses, &req_ws, &mut buf).unwrap();
    });
    assert_eq!(allocs_ws, 0, "OpenAI Responses WebSocket allocated");
    assert_eq!(
        buf,
        serde_json::to_vec(&req_ws.view(ApiProtocol::OpenAiResponses)).unwrap(),
        "FastJsonSerializer drifted from serde_json on OpenAI Responses WebSocket"
    );

    // 8. RawJson strict: true (40-property nested schema -> 0 heap allocations across all 3 protocols)
    let mut raw_schema = String::from(r#"{"type":"object","properties":{"#);
    let mut req_fields = String::from(r#""required":["#);
    for i in 0..40usize {
        if i != 0 {
            raw_schema.push(',');
            req_fields.push(',');
        }
        let part = if i == 0 {
            r#""p0":{"type":"object","properties":{"k":{"type":"string"}},"required":["k"],"additionalProperties":false}"#.to_owned()
        } else if i == 1 {
            r#""p1":{"anyOf":[{"type":"string"},{"type":"null"}]}"#.to_owned()
        } else {
            format!(r#""p{i}":{{"type":"string"}}"#)
        };
        raw_schema.push_str(&part);
        req_fields.push_str(&format!(r#""p{i}""#));
    }
    raw_schema.push_str("},");
    raw_schema.push_str(&req_fields);
    raw_schema.push_str(r#"],"additionalProperties":false,"$defs":{"Tag":{"type":"string"}}}"#);

    let raw_tool_name = ToolName::try_new(Arc::<str>::from("strict_raw_tool")).unwrap();
    let raw_tools = [
        ToolDefinition::from_raw_schema(&raw_tool_name, Some("Strict raw tool"), &raw_schema)
            .with_strict(true),
        ToolDefinition::from_raw_schema(&raw_tool_name, None, &raw_schema).with_strict(true),
    ];
    let raw_tools_cfg = ToolsConfig::from_custom(&raw_tools);
    let raw_cfg = InferenceConfig::new(&model, MaxOutputTokens::try_new(4096).unwrap())
        .with_tools(raw_tools_cfg);
    let req_raw = SerializationRequest::new(&ctx, &raw_cfg);

    for proto in [
        ApiProtocol::OpenAiResponses,
        ApiProtocol::OpenAiChatCompletions,
        ApiProtocol::AnthropicMessages,
    ] {
        buf.clear();
        let allocs = measure_allocs(|| {
            serialize_request_into(proto, &req_raw, &mut buf).unwrap();
        });
        assert_eq!(allocs, 0, "RawJson strict:true allocated on {proto:?}");
        assert_eq!(
            buf,
            serde_json::to_vec(&req_raw.view(proto)).unwrap(),
            "FastJsonSerializer drifted on RawJson strict:true for {proto:?}"
        );

        // 外部流只有恰好容纳正文的空间，编码期间不能分配中间请求体。
        let mut stream = vec![0; buf.len()];
        let allocs = measure_allocs(|| {
            serialize_request_to_writer(proto, &req_raw, stream.as_mut_slice()).unwrap();
        });
        assert_eq!(allocs, 0, "{proto:?} 写入外部流时产生了堆分配");
        assert_eq!(stream, buf);
    }
}
