#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::str_to_string
)]

use std::hint::black_box;
use std::sync::Arc;

use aelita_protocol::anthropic::types::content::ThinkingBlock;
use aelita_protocol::openai::responses::items::{
    AssistantPhase, ItemStatus, ReasoningItem as ResponsesReasoningItem, SummaryTextContent,
};
use aelita_protocol_serialization::{
    ApiProtocol, CacheControlEphemeral as CacheControl, Context, HostedTool, InferenceConfig,
    JsonSchemaFormat, MaxOutputTokens, ModelId, OutputFormat, ReasoningConfig, ReasoningEffort,
    ReasoningSummary, RequestMode, SchemaName, SerializationRequest, ServiceTier, StopSequences,
    Temperature, TextVerbosity, ToolChoice, ToolName, ToolSpec, ToolsConfig, TopP, WebSocketFrame,
    WebSocketMetadata, serialize_request, serialize_request_into,
};
use aelita_types::basic_types::{
    ContentBlock, File, Image, ImageDetail, ImageMediaType, ToolExecOutput, ToolInput, ToolUse,
};
use aelita_types::context::{
    AssistantItem, ConversationItem, ReasoningItem, SystemItem, ToolResultItem, UserItem,
};
use aelita_types::id::{PromptId, PromptSegmentSource, ResponseId, Timestamp, ToolCallId};
use aelita_types::prompt::{
    Delivery, Prompt, PromptContent, PromptSource, SystemPrompt, SystemPromptSegment, TrustLevel,
};
use criterion::{BenchmarkId, Criterion, Throughput, criterion_group, criterion_main};
use serde_json::json;

fn make_user(parts: Vec<PromptContent>) -> ConversationItem {
    ConversationItem::User(UserItem::from_prompt(Prompt {
        id: PromptId::now_v7(),
        source: PromptSource::User,
        delivery: Delivery::Steering,
        created_at: Timestamp::new(1_765_000_000_000),
        trust: TrustLevel::Human,
        content: parts,
    }))
}

fn make_assistant(model: &ModelId, blocks: Vec<ContentBlock>) -> ConversationItem {
    ConversationItem::Assistant(
        AssistantItem::new(
            ResponseId::now_v7(),
            Timestamp::new(1_765_000_000_001),
            model.clone(),
            ReasoningEffort::High,
            blocks,
        )
        .with_phase(AssistantPhase::Commentary),
    )
}

fn make_system_prompt() -> SystemPrompt {
    SystemPrompt::new(vec![
        SystemPromptSegment::new(
            PromptSegmentSource::try_new(Arc::<str>::from("core")).unwrap(),
            "You are Aelita, a high-performance coding agent harness. Inspect files carefully, make minimal surgical edits, and verify every change with tests and compiler diagnostics.",
        )
        .with_cache_control(CacheControl::ephemeral()),
        SystemPromptSegment::new(
            PromptSegmentSource::try_new(Arc::<str>::from("rules")).unwrap(),
            "Never introduce unnecessary heap allocations on the request serialization hot path. Respect strict protocol schemas across Anthropic Messages, OpenAI Chat Completions, and OpenAI Responses.",
        ),
    ])
}

fn make_tools(count: usize) -> Vec<ToolSpec> {
    (0..count)
        .map(|idx| ToolSpec {
            name: ToolName::try_new(Arc::<str>::from(format!("tool_{idx}"))).unwrap(),
            description: Some(Arc::<str>::from(format!(
                "Execute workspace operation #{idx} with validated structured arguments."
            ))),
            parameters: json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "Workspace relative path" },
                    "content": { "type": "string", "description": "File body or patch content" },
                    "line_start": { "type": "integer" },
                    "line_end": { "type": "integer" }
                },
                "required": ["path"]
            }),
        })
        .collect()
}

fn build_small_turn_context(model: &ModelId) -> Context {
    let mut ctx = Context::new();
    ctx.push(ConversationItem::System(SystemItem::primary(
        "Workspace root: /repo/aelita",
    )));
    ctx.push(make_user(vec![PromptContent::text(
        "Inspect src/lib.rs and optimize request serialization throughput.",
    )]));
    let call_1 = ToolCallId::try_new(Arc::<str>::from("call_small_1")).unwrap();
    let tool_read = ToolName::try_new(Arc::<str>::from("tool_0")).unwrap();
    ctx.push(make_assistant(
        model,
        vec![
            ContentBlock::text("Reading src/lib.rs to inspect current hot path.", None),
            ContentBlock::ToolUse(
                ToolUse::new(
                    call_1.clone(),
                    tool_read,
                    ToolInput::new(json!({"path": "src/lib.rs", "line_start": 1, "line_end": 120})),
                )
                .with_raw_arguments(r#"{"path":"src/lib.rs","line_start":1,"line_end":120}"#),
            ),
        ],
    ));
    ctx.push(ConversationItem::ToolResult(ToolResultItem::ok_text(
        call_1,
        "pub fn serialize_request(protocol: ApiProtocol, req: &SerializationRequest<'_>) -> Result<Vec<u8>, SerializationError> {\n    // ...\n}\n",
    )));
    ctx
}

fn build_agent_100_turns_context(model: &ModelId) -> Context {
    let mut ctx = Context::new();
    ctx.push(ConversationItem::System(SystemItem::primary(
        "Active workspace: G:/BACK/code/agent/aelita. Zero-copy performance mode.",
    )));

    let sample_code = "fn process_chunk(input: &[u8], out: &mut Vec<u8>) -> usize {\n    let mut count = 0usize;\n    for &b in input {\n        if b == b'\"' || b == b'\\\\' || b < 0x20 {\n            count += 1;\n        }\n    }\n    out.extend_from_slice(input);\n    count\n}\n".repeat(12);

    let tool_read = ToolName::try_new(Arc::<str>::from("tool_0")).unwrap();
    let tool_edit = ToolName::try_new(Arc::<str>::from("tool_1")).unwrap();

    for turn in 0..50usize {
        ctx.push(make_user(vec![PromptContent::text(format!(
            "Turn {turn}: inspect module_{turn}.rs, verify invariants, and patch the serializer hot loop."
        ))]));
        ctx.push(ConversationItem::Reasoning(ReasoningItem::from_anthropic(
            ThinkingBlock::new(
                format!("Analyzing turn {turn}: checking escape loops, multi-pass scans, and buffer pre-sizing."),
                Some(format!("sig_turn_{turn}")),
            ),
        )));
        ctx.push(ConversationItem::Reasoning(ReasoningItem::from_responses(
            ResponsesReasoningItem {
                id: format!("rs_turn_{turn}"),
                summary: vec![SummaryTextContent::new(format!("Turn {turn} analysis"))],
                content: Vec::new(),
                encrypted_content: Some(format!("enc_blob_turn_{turn}_payload_0123456789abcdef")),
                status: Some(ItemStatus::Completed),
            },
        )));

        let call_r = ToolCallId::try_new(Arc::<str>::from(format!("call_r_{turn}"))).unwrap();
        let call_e = ToolCallId::try_new(Arc::<str>::from(format!("call_e_{turn}"))).unwrap();
        let raw_read = format!(r#"{{"path":"src/mod_{turn}.rs","line_start":1,"line_end":200}}"#);

        ctx.push(make_assistant(
            model,
            vec![
                ContentBlock::text(
                    format!("Inspecting src/mod_{turn}.rs and preparing targeted patch."),
                    None,
                ),
                ContentBlock::ToolUse(
                    ToolUse::new(
                        call_r.clone(),
                        tool_read.clone(),
                        ToolInput::new(json!({"path": format!("src/mod_{turn}.rs"), "line_start": 1, "line_end": 200})),
                    )
                    .with_raw_arguments(raw_read),
                ),
                ContentBlock::ToolUse(ToolUse::new(
                    call_e.clone(),
                    tool_edit.clone(),
                    // No raw_arguments -> exercises JsonArgumentsView!
                    ToolInput::new(json!({
                        "path": format!("src/mod_{turn}.rs"),
                        "content": format!("// patch {turn}\nfn fast_{turn}(x: u64) -> u64 {{ x.wrapping_mul(31) }}\n"),
                        "line_start": 40,
                        "line_end": 55
                    })),
                )),
            ],
        ));
        ctx.push(ConversationItem::ToolResult(ToolResultItem::ok_text(
            call_r,
            sample_code.clone(),
        )));
        ctx.push(ConversationItem::ToolResult(ToolResultItem::ok_text(
            call_e,
            format!("Applied patch to src/mod_{turn}.rs (+2/-2 lines)."),
        )));
    }
    ctx
}

fn build_multimodal_context() -> Context {
    let mut ctx = Context::new();
    let img_b64 = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==".repeat(8000);
    let pdf_b64 = format!(
        "data:application/pdf;base64,{}",
        "JVBERi0xLjQKJeLjz9M=".repeat(20000)
    );
    ctx.push(make_user(vec![
        PromptContent::text(
            "Compare the 5 screenshots and inspect the attached PDF specification.",
        ),
        PromptContent::Image(
            Image::base64_png(img_b64.clone(), None).with_detail(ImageDetail::High),
        ),
        PromptContent::Image(
            Image::base64_png(img_b64.clone(), None).with_detail(ImageDetail::High),
        ),
        PromptContent::Image(
            Image::base64_png(img_b64.clone(), None).with_detail(ImageDetail::High),
        ),
        PromptContent::Image(
            Image::base64_png(img_b64.clone(), None).with_detail(ImageDetail::High),
        ),
        PromptContent::Image(Image::base64_png(img_b64, None).with_detail(ImageDetail::High)),
        PromptContent::File(File::new().with_file_data(pdf_b64, "spec.pdf")),
    ]));
    let call_1 = ToolCallId::try_new(Arc::<str>::from("call_mm_1")).unwrap();
    ctx.push(ConversationItem::ToolResult(ToolResultItem::with_outputs(
        call_1,
        vec![
            ToolExecOutput::text("Screenshot captured.", None),
            ToolExecOutput::base64_image("QUFBQkJCQ0ND".repeat(10000), ImageMediaType::Png, None),
        ],
        false,
    )));
    ctx
}

fn bench_serialization(c: &mut Criterion) {
    let model = ModelId::try_new(Arc::<str>::from("claude-opus-4-6")).unwrap();
    let sp = make_system_prompt();
    let tools_small = make_tools(4);
    let tools_large = make_tools(20);
    let hosted = [HostedTool::WebSearch, HostedTool::CodeExecution];
    let tool_choice = ToolChoice::Auto;
    let schema = json!({
        "type": "object",
        "properties": {
            "summary": { "type": "string" },
            "files_touched": { "type": "array", "items": { "type": "string" } }
        },
        "required": ["summary", "files_touched"],
        "additionalProperties": false
    });
    let output_format = OutputFormat::JsonSchema(JsonSchemaFormat {
        name: SchemaName::try_new("turn_summary").unwrap(),
        description: Some("Structured agent turn summary"),
        schema: &schema,
        strict: true,
    });
    let stops = StopSequences::try_from_strs(&["</END>"]).unwrap();

    let protocols = [
        ("anthropic", ApiProtocol::AnthropicMessages),
        ("openai_chat", ApiProtocol::OpenAiChatCompletions),
        ("openai_responses", ApiProtocol::OpenAiResponses),
    ];

    // 1. Small turn (fixed overhead / latency)
    {
        let ctx = build_small_turn_context(&model);
        let tools_cfg =
            ToolsConfig::try_new(Some(&tools_small), &hosted, Some(&tool_choice), Some(true))
                .unwrap();
        let cfg = InferenceConfig::new(&model, MaxOutputTokens::try_new(8192).unwrap())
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
            .with_store(false);
        let req = SerializationRequest::new(&ctx, &cfg);

        let mut group = c.benchmark_group("small_turn_into");
        let mut buf = Vec::with_capacity(64 * 1024);
        for (name, proto) in protocols {
            buf.clear();
            serialize_request_into(proto, &req, &mut buf).unwrap();
            group.throughput(Throughput::Bytes(buf.len() as u64));
            group.bench_with_input(BenchmarkId::new(name, buf.len()), &proto, |b, &proto| {
                b.iter(|| {
                    buf.clear();
                    serialize_request_into(black_box(proto), black_box(&req), &mut buf).unwrap();
                    black_box(buf.len())
                });
            });
        }
        group.finish();
    }

    // 2. 100-turn agentic coding session (reused buffer + fresh Vec)
    {
        let ctx = build_agent_100_turns_context(&model);
        let tools_cfg =
            ToolsConfig::try_new(Some(&tools_large), &hosted, Some(&tool_choice), Some(true))
                .unwrap();
        let cfg = InferenceConfig::new(&model, MaxOutputTokens::try_new(16384).unwrap())
            .with_system(&sp)
            .with_tools(tools_cfg)
            .with_reasoning(ReasoningConfig::from_effort(
                ReasoningEffort::High,
                Some(ReasoningSummary::Detailed),
            ))
            .with_store(false);
        let req = SerializationRequest::new(&ctx, &cfg);

        let mut group = c.benchmark_group("agent_100_turns_into");
        let mut buf = Vec::with_capacity(2 * 1024 * 1024);
        for (name, proto) in protocols {
            buf.clear();
            serialize_request_into(proto, &req, &mut buf).unwrap();
            group.throughput(Throughput::Bytes(buf.len() as u64));
            group.bench_with_input(BenchmarkId::new(name, buf.len()), &proto, |b, &proto| {
                b.iter(|| {
                    buf.clear();
                    serialize_request_into(black_box(proto), black_box(&req), &mut buf).unwrap();
                    black_box(buf.len())
                });
            });
        }
        group.finish();

        let mut group_fresh = c.benchmark_group("agent_100_turns_fresh_vec");
        for (name, proto) in protocols {
            let probe = serialize_request(proto, &req).unwrap();
            group_fresh.throughput(Throughput::Bytes(probe.len() as u64));
            group_fresh.bench_with_input(
                BenchmarkId::new(name, probe.len()),
                &proto,
                |b, &proto| {
                    b.iter(|| {
                        let out = serialize_request(black_box(proto), black_box(&req)).unwrap();
                        black_box(out.len())
                    });
                },
            );
        }
        group_fresh.finish();
    }

    // 3. Large multimodal (~4MB base64 screenshots + PDF)
    {
        let ctx = build_multimodal_context();
        let cfg =
            InferenceConfig::new(&model, MaxOutputTokens::try_new(4096).unwrap()).with_system(&sp);
        let req = SerializationRequest::new(&ctx, &cfg);

        let mut group = c.benchmark_group("large_multimodal_into");
        let mut buf = Vec::with_capacity(8 * 1024 * 1024);
        for (name, proto) in protocols {
            buf.clear();
            serialize_request_into(proto, &req, &mut buf).unwrap();
            group.throughput(Throughput::Bytes(buf.len() as u64));
            group.bench_with_input(BenchmarkId::new(name, buf.len()), &proto, |b, &proto| {
                b.iter(|| {
                    buf.clear();
                    serialize_request_into(black_box(proto), black_box(&req), &mut buf).unwrap();
                    black_box(buf.len())
                });
            });
        }
        group.finish();
    }

    // 4. OpenAI Responses WebSocket delta frame
    {
        let ctx = build_small_turn_context(&model);
        let delta = &ctx.conversations()[1..2];
        let cfg = InferenceConfig::new(&model, MaxOutputTokens::try_new(4096).unwrap())
            .with_system(&sp)
            .with_store(false);
        let req = SerializationRequest::new(&ctx, &cfg).with_mode(RequestMode::WebSocket(
            WebSocketFrame {
                delta_items: delta,
                previous_response_id: Some("resp_prev_999"),
                metadata: Some(WebSocketMetadata {
                    session_id: "sess_1",
                    thread_id: "thread_1",
                    turn_state: Some("ts_999"),
                }),
                generate: None,
                stream_id: Some("main"),
            },
        ));
        let mut group = c.benchmark_group("responses_ws_delta_into");
        let mut buf = Vec::with_capacity(8192);
        serialize_request_into(ApiProtocol::OpenAiResponses, &req, &mut buf).unwrap();
        group.throughput(Throughput::Bytes(buf.len() as u64));
        group.bench_with_input(BenchmarkId::new("ws_delta", buf.len()), &req, |b, req| {
            b.iter(|| {
                buf.clear();
                serialize_request_into(ApiProtocol::OpenAiResponses, black_box(req), &mut buf)
                    .unwrap();
                black_box(buf.len())
            });
        });
        group.finish();
    }
}

criterion_group!(benches, bench_serialization);
criterion_main!(benches);
