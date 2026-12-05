#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::print_stdout,
    clippy::indexing_slicing
)]

use std::collections::BTreeMap;
use std::env;
use std::fmt::Write as _;
use std::sync::Arc;
use std::time::Duration;

use aelita_protocol_serialization::{
    ApiProtocol, Context, InferenceConfig, MaxOutputTokens, ModelId, ReasoningConfig,
    ReasoningEffort, SerializationRequest, SystemPrompt, ThinkingBudget, ToolChoice, ToolName,
    ToolSpec, ToolsConfig, serialize_request_bytes,
};
use aelita_sampler::{
    AuthScheme, CompletedResponse, CredentialSource, Endpoint, EndpointUrl, HttpRequestSpec,
    ProtocolDecodeContext, RequestOptions, ResponseDecode, ResponseMode, SamplerActor,
    SamplerActorConfig, SamplerEvent, SamplerMailAddr, SamplerRequest, SamplingChannel,
    SecretToken, StopReason, TimeoutConfig,
};
use aelita_types::anthropic::CacheControl;
use aelita_types::context::{ConversationItem, ReasoningItem, ToolResultItem, UserItem};
use aelita_types::id::{PromptId, PromptSegmentSource, Timestamp};
use aelita_types::prompt::{Prompt, SystemPromptSegment};
use bytes::Bytes;
use serde_json::{Value, json};
use tokio::sync::mpsc;
use tokio::time::timeout;

struct LiveConfig {
    base_url: String,
    api_key: String,
    model: ModelId,
}

impl LiveConfig {
    fn from_env() -> Self {
        let base_url = env::var("AELITA_LIVE_BASE_URL")
            .expect("set AELITA_LIVE_BASE_URL (e.g. http://127.0.0.1:8000)");
        let api_key = env::var("AELITA_LIVE_API_KEY").expect("set AELITA_LIVE_API_KEY");
        let model_raw = env::var("AELITA_LIVE_MODEL").expect("set AELITA_LIVE_MODEL");
        let model = ModelId::try_new(Arc::<str>::from(model_raw)).unwrap();
        Self {
            base_url,
            api_key,
            model,
        }
    }

    fn endpoint(&self, auth_scheme: AuthScheme) -> Arc<Endpoint> {
        let mut ep = Endpoint::new(
            EndpointUrl::try_new(self.base_url.clone()).unwrap(),
            auth_scheme,
            CredentialSource::Static(SecretToken::try_new(self.api_key.clone()).unwrap()),
        );
        ep.force_http1 = true;
        Arc::new(ep)
    }
}

fn protocol_route(protocol: ApiProtocol) -> (&'static str, AuthScheme, Vec<(String, String)>) {
    match protocol {
        ApiProtocol::OpenAiChatCompletions => ("/v1/chat/completions", AuthScheme::Bearer, vec![]),
        ApiProtocol::OpenAiResponses => ("/v1/responses", AuthScheme::Bearer, vec![]),
        ApiProtocol::AnthropicMessages => (
            "/v1/messages",
            AuthScheme::XApiKey,
            vec![("anthropic-version".to_owned(), "2023-06-01".to_owned())],
        ),
    }
}

fn user_item(text: &str) -> ConversationItem {
    ConversationItem::User(UserItem::from_prompt(Prompt::user_text(
        PromptId::now_v7(),
        Timestamp::from(1_700_000_000_000),
        text,
    )))
}

fn weather_tool() -> Vec<ToolSpec> {
    vec![ToolSpec {
        name: ToolName::try_new(Arc::<str>::from("get_weather")).unwrap(),
        description: Some(Arc::<str>::from(
            "Get current weather temperature in Celsius for a given city.",
        )),
        parameters: json!({
            "type": "object",
            "properties": {
                "city": {
                    "type": "string",
                    "description": "City name, e.g. Tokyo"
                }
            },
            "required": ["city"],
            "additionalProperties": false
        }),
    }]
}

struct TurnOutcome {
    serialized_body: Bytes,
    events: Vec<SamplerEvent>,
    completed: CompletedResponse,
}

struct TurnParams<'a> {
    protocol: ApiProtocol,
    context: &'a Context,
    system: Option<&'a SystemPrompt>,
    tools: Option<ToolsConfig<'a>>,
    stream: bool,
    max_tokens: u32,
    reasoning: Option<ReasoningConfig>,
}

async fn run_turn(mail: &SamplerMailAddr, cfg: &LiveConfig, params: TurnParams<'_>) -> TurnOutcome {
    let TurnParams {
        protocol,
        context,
        system,
        tools,
        stream,
        max_tokens,
        reasoning,
    } = params;
    let max_out = MaxOutputTokens::try_new(max_tokens).unwrap();
    let mut inf = InferenceConfig::new(&cfg.model, max_out).with_stream(stream);
    if let Some(r) = reasoning {
        inf = inf.with_reasoning(r);
    }
    if let Some(sys) = system {
        inf = inf.with_system(sys);
    }
    if let Some(t) = tools {
        inf = inf.with_tools(t);
    }
    let ser_req = SerializationRequest::new(context, &inf);
    let body = serialize_request_bytes(protocol, &ser_req).unwrap_or_else(|err| {
        panic!("serialize_request_bytes({protocol:?}) failed: {err}");
    });
    if body.len() <= 2048 {
        println!(
            "[{protocol:?} stream={stream}] serialized request ({} bytes): {}",
            body.len(),
            String::from_utf8_lossy(&body)
        );
    } else {
        println!(
            "[{protocol:?} stream={stream}] serialized request ({} bytes, long prefix)",
            body.len()
        );
    }
    let serialized_body = body.clone();

    let (path, auth_scheme, headers) = protocol_route(protocol);
    let endpoint = cfg.endpoint(auth_scheme);
    let (tx, mut rx) = mpsc::channel(256);
    let options = RequestOptions {
        response_mode: if stream {
            ResponseMode::SseStream
        } else {
            ResponseMode::UnaryBytes
        },
        decode: ResponseDecode::Protocol(ProtocolDecodeContext {
            protocol,
            model_id: cfg.model.clone(),
            reasoning_effort: ReasoningEffort::None,
        }),
        timeouts: TimeoutConfig {
            connect_timeout: Duration::from_secs(10),
            idle_timeout: Duration::from_secs(120),
        },
        ..Default::default()
    };
    let req = SamplerRequest::with_options(
        aelita_sampler::RequestId::now_v7(),
        endpoint,
        HttpRequestSpec {
            path: path.to_owned(),
            headers,
            body,
        },
        tx,
        options,
    );
    mail.submit(req).await.unwrap();

    let mut events = Vec::new();
    let completed = timeout(Duration::from_secs(180), async {
        while let Some(ev) = rx.recv().await {
            match ev {
                SamplerEvent::Completed { response, .. } => return *response,
                SamplerEvent::Failed { error, .. } => {
                    panic!("[{protocol:?} stream={stream}] sampler failed: {error:?}");
                }
                other => events.push(other),
            }
        }
        panic!("[{protocol:?} stream={stream}] channel closed without terminal event");
    })
    .await
    .unwrap();

    let text_deltas: usize = events
        .iter()
        .filter(|e| {
            matches!(
                e,
                SamplerEvent::ChannelToken {
                    channel: SamplingChannel::Text,
                    ..
                }
            )
        })
        .count();
    let reasoning_deltas: usize = events
        .iter()
        .filter(|e| {
            matches!(
                e,
                SamplerEvent::ChannelToken {
                    channel: SamplingChannel::Reasoning,
                    ..
                }
            )
        })
        .count();
    let tool_deltas: usize = events
        .iter()
        .filter(|e| matches!(e, SamplerEvent::ToolCallDelta { .. }))
        .count();
    let reasoning_completed = events
        .iter()
        .filter(|e| matches!(e, SamplerEvent::ReasoningCompleted { .. }))
        .count();
    let final_thinking = completed.thinking_content();
    println!(
        "[{protocol:?} stream={stream}] OK stop={:?} ttft={:?}ms ttlb={}ms text_deltas={} reasoning_deltas={} reasoning_completed={} thinking_len={} tool_deltas={} usage={:?} text={:?} tools={:?}",
        completed.stop_reason,
        completed.metrics.time_to_first_token_ms.map(u64::from),
        u64::from(completed.metrics.time_to_last_byte_ms),
        text_deltas,
        reasoning_deltas,
        reasoning_completed,
        final_thinking.len(),
        tool_deltas,
        completed.usage,
        completed.text_content(),
        completed
            .tool_uses()
            .map(|t| (t.id.as_str(), t.name.as_str(), &t.input.0))
            .collect::<Vec<_>>()
    );

    assert_event_invariants(protocol, stream, &events, &completed);

    TurnOutcome {
        serialized_body,
        events,
        completed,
    }
}

fn event_label(ev: &SamplerEvent) -> &'static str {
    match ev {
        SamplerEvent::StreamStarted { .. } => "StreamStarted",
        SamplerEvent::ModelMetadata { .. } => "ModelMetadata",
        SamplerEvent::ResponseStarted { .. } => "ResponseStarted",
        SamplerEvent::FirstToken { .. } => "FirstToken",
        SamplerEvent::ChannelToken {
            channel: SamplingChannel::Text,
            ..
        } => "ChannelToken(Text)",
        SamplerEvent::ChannelToken {
            channel: SamplingChannel::Reasoning,
            ..
        } => "ChannelToken(Reasoning)",
        SamplerEvent::ChannelToken {
            channel: SamplingChannel::Narration,
            ..
        } => "ChannelToken(Narration)",
        SamplerEvent::ToolCallDelta { .. } => "ToolCallDelta",
        SamplerEvent::ToolCallCompleted { .. } => "ToolCallCompleted",
        SamplerEvent::BackendToolCallStarted { .. } => "BackendToolCallStarted",
        SamplerEvent::BackendToolCallCompleted { .. } => "BackendToolCallCompleted",
        SamplerEvent::ReasoningCompleted { .. } => "ReasoningCompleted",
        SamplerEvent::UsageReported { .. } => "UsageReported",
        SamplerEvent::Retrying { .. } => "Retrying",
        SamplerEvent::DoomLoopSignals { .. } => "DoomLoopSignals",
        SamplerEvent::Completed { .. } => "Completed",
        SamplerEvent::RawSse { .. } => "RawSse",
        SamplerEvent::RawBody { .. } => "RawBody",
        SamplerEvent::RawEnded { .. } => "RawEnded",
        SamplerEvent::Failed { .. } => "Failed",
    }
}

fn assert_event_invariants(
    protocol: ApiProtocol,
    stream: bool,
    events: &[SamplerEvent],
    completed: &CompletedResponse,
) {
    let seq: Vec<&'static str> = events.iter().map(event_label).collect();
    println!(
        "[{protocol:?} stream={stream}] event_seq ({}): {seq:?}",
        seq.len()
    );

    // 1. StreamStarted must be index 0 and occur exactly once.
    assert!(
        matches!(events.first(), Some(SamplerEvent::StreamStarted { .. })),
        "[{protocol:?} stream={stream}] first event must be StreamStarted, got {seq:?}"
    );
    let stream_started_count = events
        .iter()
        .filter(|e| matches!(e, SamplerEvent::StreamStarted { .. }))
        .count();
    assert_eq!(
        stream_started_count, 1,
        "[{protocol:?}] duplicate StreamStarted"
    );

    // 2. RequestId must be identical across all events.
    let req_id = events[0].request_id();
    for ev in events {
        assert_eq!(
            ev.request_id(),
            req_id,
            "[{protocol:?}] mismatched request_id"
        );
    }

    if !stream {
        // Unary mode must not emit SSE-only delta events.
        assert!(
            !events.iter().any(|e| matches!(
                e,
                SamplerEvent::FirstToken { .. }
                    | SamplerEvent::ChannelToken { .. }
                    | SamplerEvent::ToolCallDelta { .. }
            )),
            "[{protocol:?} unary] unexpected streaming delta events: {seq:?}"
        );
        return;
    }

    // 3. ResponseStarted must appear exactly once, after StreamStarted and before FirstToken / deltas.
    let resp_started_positions: Vec<usize> = events
        .iter()
        .enumerate()
        .filter_map(|(i, e)| matches!(e, SamplerEvent::ResponseStarted { .. }).then_some(i))
        .collect();
    assert_eq!(
        resp_started_positions.len(),
        1,
        "[{protocol:?}] expected exactly 1 ResponseStarted, got {seq:?}"
    );
    let resp_started_idx = resp_started_positions[0];
    assert!(resp_started_idx >= 1);

    // 4. FirstToken must appear at most once, strictly after ResponseStarted, and strictly before
    //    the first ChannelToken or ToolCallDelta.
    let first_token_positions: Vec<usize> = events
        .iter()
        .enumerate()
        .filter_map(|(i, e)| matches!(e, SamplerEvent::FirstToken { .. }).then_some(i))
        .collect();
    assert!(
        first_token_positions.len() <= 1,
        "[{protocol:?}] duplicate FirstToken: {seq:?}"
    );
    let first_delta_idx = events.iter().position(|e| {
        matches!(
            e,
            SamplerEvent::ChannelToken { .. } | SamplerEvent::ToolCallDelta { .. }
        )
    });
    if let Some(delta_idx) = first_delta_idx {
        assert_eq!(
            first_token_positions.len(),
            1,
            "[{protocol:?}] deltas emitted without FirstToken: {seq:?}"
        );
        let ft_idx = first_token_positions[0];
        assert!(
            resp_started_idx < ft_idx && ft_idx < delta_idx,
            "[{protocol:?}] invalid order: ResponseStarted@{resp_started_idx}, FirstToken@{ft_idx}, first_delta@{delta_idx} in {seq:?}"
        );
    }

    // 5. Reassemble streamed Text, Reasoning, and ToolCallDelta and verify chunk_index monotonicity.
    let mut streamed_text = String::new();
    let mut streamed_reasoning = String::new();
    let mut expected_chunk_index = 0u64;
    let mut streamed_tools: BTreeMap<u32, (Option<String>, Option<String>, String)> =
        BTreeMap::new();
    let mut reasoning_completed_texts: Vec<String> = Vec::new();
    let mut last_reasoning_delta_idx: Option<usize> = None;
    let mut first_reasoning_completed_idx: Option<usize> = None;
    let mut first_non_reasoning_output_idx: Option<usize> = None;

    for (idx, ev) in events.iter().enumerate() {
        match ev {
            SamplerEvent::ChannelToken {
                channel,
                text,
                chunk_index,
                ..
            } => {
                expected_chunk_index += 1;
                assert_eq!(
                    *chunk_index, expected_chunk_index,
                    "[{protocol:?}] non-monotonic chunk_index at event #{idx}"
                );
                match channel {
                    SamplingChannel::Text => {
                        if first_non_reasoning_output_idx.is_none() {
                            first_non_reasoning_output_idx = Some(idx);
                        }
                        streamed_text.push_str(text);
                    }
                    SamplingChannel::Reasoning => {
                        last_reasoning_delta_idx = Some(idx);
                        streamed_reasoning.push_str(text);
                    }
                    SamplingChannel::Narration => {}
                }
            }
            SamplerEvent::ToolCallDelta {
                tool_index,
                id,
                name,
                arguments_delta,
                ..
            } => {
                if first_non_reasoning_output_idx.is_none() {
                    first_non_reasoning_output_idx = Some(idx);
                }
                let entry = streamed_tools.entry(*tool_index).or_default();
                if let Some(id) = id {
                    entry.0 = Some(id.as_str().to_owned());
                }
                if let Some(name) = name {
                    entry.1 = Some(name.as_str().to_owned());
                }
                if let Some(delta) = arguments_delta {
                    entry.2.push_str(delta);
                }
            }
            SamplerEvent::ReasoningCompleted { reasoning, .. } => {
                if first_reasoning_completed_idx.is_none() {
                    first_reasoning_completed_idx = Some(idx);
                }
                reasoning_completed_texts.push(reasoning.text_content());
            }
            _ => {}
        }
    }

    if let (Some(last_r_delta), Some(first_r_done)) =
        (last_reasoning_delta_idx, first_reasoning_completed_idx)
    {
        assert!(
            last_r_delta < first_r_done,
            "[{protocol:?}] ReasoningCompleted@{first_r_done} appeared before last Reasoning delta@{last_r_delta}: {seq:?}"
        );
    }
    if let (Some(first_r_done), Some(first_out)) = (
        first_reasoning_completed_idx,
        first_non_reasoning_output_idx,
    ) {
        assert!(
            first_r_done < first_out,
            "[{protocol:?}] ReasoningCompleted@{first_r_done} must precede first Text/Tool delta@{first_out}: {seq:?}"
        );
    }

    // 6. Streamed text must match completed.text_content().
    // Note: omlx /v1/responses emits raw leading "\n\n" in output_text.delta while trimming it in
    // response.completed; sampler preserves wire bytes without mutating deltas.
    let final_text = completed.text_content();
    match protocol {
        ApiProtocol::OpenAiResponses => {
            assert!(
                streamed_text == final_text || streamed_text.trim_start() == final_text,
                "[{protocol:?}] streamed text ({streamed_text:?}) != completed.text_content() ({final_text:?})"
            );
        }
        ApiProtocol::AnthropicMessages | ApiProtocol::OpenAiChatCompletions => {
            assert_eq!(
                streamed_text, final_text,
                "[{protocol:?}] streamed text != completed.text_content()"
            );
        }
    }

    // 7. Streamed reasoning must match ReasoningCompleted and completed.thinking_content().
    let final_thinking = completed.thinking_content();
    let completed_reasoning_joined: String = reasoning_completed_texts.concat();
    println!(
        "[{protocol:?} stream=true] reasoning check: streamed_len={} completed_ev_len={} final_thinking_len={}",
        streamed_reasoning.len(),
        completed_reasoning_joined.len(),
        final_thinking.len()
    );
    assert_eq!(
        streamed_reasoning, final_thinking,
        "[{protocol:?}] streamed reasoning != completed.thinking_content()"
    );
    assert_eq!(
        completed_reasoning_joined, final_thinking,
        "[{protocol:?}] ReasoningCompleted text != completed.thinking_content()"
    );

    // 8. Streamed ToolCallDelta must match completed.tool_uses() in order, id, name, and JSON args.
    let final_tools: Vec<_> = completed.tool_uses().collect();
    assert_eq!(
        streamed_tools.len(),
        final_tools.len(),
        "[{protocol:?}] streamed tool count != final tool count"
    );
    for ((_, (s_id, s_name, s_args)), final_tool) in streamed_tools.into_iter().zip(final_tools) {
        assert_eq!(
            s_id.as_deref(),
            Some(final_tool.id.as_str()),
            "[{protocol:?}] streamed tool id mismatch"
        );
        assert_eq!(
            s_name.as_deref(),
            Some(final_tool.name.as_str()),
            "[{protocol:?}] streamed tool name mismatch"
        );
        let parsed_streamed: serde_json::Value =
            serde_json::from_str(&s_args).unwrap_or_else(|err| {
                panic!("[{protocol:?}] streamed tool args not valid JSON ({s_args:?}): {err}")
            });
        assert_eq!(
            parsed_streamed, final_tool.input.0,
            "[{protocol:?}] streamed tool args JSON != final ToolInput"
        );
    }
}

async fn verify_protocol_suite(mail: &SamplerMailAddr, cfg: &LiveConfig, protocol: ApiProtocol) {
    let sys = SystemPrompt::new(vec![SystemPromptSegment::new(
        PromptSegmentSource::try_new(Arc::<str>::from("system")).unwrap(),
        "You are a concise assistant. Reply directly in one short sentence.",
    )]);

    // 1. SSE Streaming simple QA.
    let mut ctx = Context::new();
    ctx.push(user_item("What is 2 + 2? Reply with just the number."));
    let sse = run_turn(
        mail,
        cfg,
        TurnParams {
            protocol,
            context: &ctx,
            system: Some(&sys),
            tools: None,
            stream: true,
            max_tokens: 512,
            reasoning: Some(ReasoningConfig::Disabled),
        },
    )
    .await;
    assert!(
        sse.events
            .iter()
            .any(|e| matches!(e, SamplerEvent::StreamStarted { .. })),
        "[{protocol:?}] missing StreamStarted"
    );
    assert!(
        sse.events
            .iter()
            .any(|e| matches!(e, SamplerEvent::ResponseStarted { .. })),
        "[{protocol:?}] missing ResponseStarted"
    );
    assert!(
        sse.events
            .iter()
            .any(|e| matches!(e, SamplerEvent::FirstToken { .. })),
        "[{protocol:?}] missing FirstToken"
    );
    assert!(
        !sse.completed.text_content().trim().is_empty(),
        "[{protocol:?}] SSE text_content must not be empty"
    );
    assert!(
        sse.completed.text_content().contains('4'),
        "[{protocol:?}] expected '4' in SSE reply, got {:?}",
        sse.completed.text_content()
    );
    assert_eq!(sse.completed.stop_reason, Some(StopReason::EndTurn));
    assert!(!sse.completed.items.is_empty());

    // 2. Unary (stream=false) simple QA.
    let unary = run_turn(
        mail,
        cfg,
        TurnParams {
            protocol,
            context: &ctx,
            system: Some(&sys),
            tools: None,
            stream: false,
            max_tokens: 512,
            reasoning: Some(ReasoningConfig::Disabled),
        },
    )
    .await;
    assert!(
        unary.completed.text_content().contains('4'),
        "[{protocol:?}] expected '4' in unary reply, got {:?}",
        unary.completed.text_content()
    );
    assert_eq!(unary.completed.stop_reason, Some(StopReason::EndTurn));

    // 3. Multi-turn Tool Calling roundtrip (Turn 1 -> ToolUse -> ToolResult -> Turn 2).
    let tools = weather_tool();
    let choice = ToolChoice::Required;
    let tools_cfg = ToolsConfig::try_new(Some(&tools), &[], Some(&choice), None).unwrap();

    let mut tool_ctx = Context::new();
    tool_ctx.push(user_item(
        "Use the get_weather tool to check the weather in Tokyo.",
    ));
    let turn1 = run_turn(
        mail,
        cfg,
        TurnParams {
            protocol,
            context: &tool_ctx,
            system: Some(&sys),
            tools: Some(tools_cfg),
            stream: true,
            max_tokens: 512,
            reasoning: Some(ReasoningConfig::Disabled),
        },
    )
    .await;
    let tool_calls: Vec<_> = turn1.completed.tool_uses().cloned().collect();
    assert!(
        !tool_calls.is_empty(),
        "[{protocol:?}] expected at least one ToolUse in turn 1, got items={:?}",
        turn1.completed.items
    );
    let call = &tool_calls[0];
    assert_eq!(call.name.as_str(), "get_weather");
    assert!(turn1.completed.has_tool_uses());

    // Move completed.items directly into Context with zero copy (verify inner buffer ptr identity).
    let pre_ptrs: Vec<usize> = turn1.completed.items.iter().map(item_buffer_ptr).collect();
    let idx_before = tool_ctx.len();
    tool_ctx.extend(turn1.completed.into_items());
    let post_ptrs: Vec<usize> = tool_ctx.conversations()[idx_before..]
        .iter()
        .map(item_buffer_ptr)
        .collect();
    assert_eq!(
        pre_ptrs, post_ptrs,
        "[{protocol:?}] moving completed.items into Context must be zero-copy"
    );
    tool_ctx.push(ConversationItem::ToolResult(ToolResultItem::ok_text(
        call.id.clone(),
        r#"{"city":"Tokyo","temperature_c":23,"condition":"sunny"}"#,
    )));

    let auto_choice = ToolChoice::Auto;
    let auto_tools_cfg = ToolsConfig::try_new(Some(&tools), &[], Some(&auto_choice), None).unwrap();
    let turn2 = run_turn(
        mail,
        cfg,
        TurnParams {
            protocol,
            context: &tool_ctx,
            system: Some(&sys),
            tools: Some(auto_tools_cfg),
            stream: true,
            max_tokens: 512,
            reasoning: Some(ReasoningConfig::Disabled),
        },
    )
    .await;
    let answer = turn2.completed.text_content();
    assert!(
        answer.contains("23"),
        "[{protocol:?}] expected turn 2 reply to mention 23, got {answer:?}"
    );
    assert_eq!(turn2.completed.stop_reason, Some(StopReason::EndTurn));
}

fn item_buffer_ptr(item: &ConversationItem) -> usize {
    match item {
        ConversationItem::Assistant(a) => a.content.as_ptr() as usize,
        ConversationItem::Reasoning(r) => match r {
            ReasoningItem::Text { text } => text.as_ptr() as usize,
            ReasoningItem::Anthropic(b) => b.thinking.as_ptr() as usize,
            ReasoningItem::AnthropicRedacted(b) => b.data.as_ptr() as usize,
            ReasoningItem::Responses(resp) => resp.summary.as_ptr() as usize,
        },
        ConversationItem::ResponsesOutput(h) => Arc::as_ptr(&h.output).cast::<()>() as usize,
        ConversationItem::MessagesPause(p) => Arc::as_ptr(&p.content).cast::<()>() as usize,
        other => panic!("unexpected ConversationItem variant from sampler: {other:?}"),
    }
}

#[tokio::test]
#[ignore = "requires live model server via AELITA_LIVE_BASE_URL / AELITA_LIVE_API_KEY / AELITA_LIVE_MODEL"]
async fn live_chat_completions_e2e() {
    let cfg = LiveConfig::from_env();
    let (mail, handle) = SamplerActor::spawn(SamplerActorConfig::default());
    verify_protocol_suite(&mail, &cfg, ApiProtocol::OpenAiChatCompletions).await;
    mail.shutdown().await.unwrap();
    handle.await.unwrap();
}

#[tokio::test]
#[ignore = "requires live model server via AELITA_LIVE_BASE_URL / AELITA_LIVE_API_KEY / AELITA_LIVE_MODEL"]
async fn live_anthropic_messages_e2e() {
    let cfg = LiveConfig::from_env();
    let (mail, handle) = SamplerActor::spawn(SamplerActorConfig::default());
    verify_protocol_suite(&mail, &cfg, ApiProtocol::AnthropicMessages).await;
    mail.shutdown().await.unwrap();
    handle.await.unwrap();
}

#[tokio::test]
#[ignore = "requires live model server via AELITA_LIVE_BASE_URL / AELITA_LIVE_API_KEY / AELITA_LIVE_MODEL"]
async fn live_openai_responses_e2e() {
    let cfg = LiveConfig::from_env();
    let (mail, handle) = SamplerActor::spawn(SamplerActorConfig::default());
    verify_protocol_suite(&mail, &cfg, ApiProtocol::OpenAiResponses).await;
    mail.shutdown().await.unwrap();
    handle.await.unwrap();
}

#[tokio::test]
#[ignore = "requires live model server via AELITA_LIVE_BASE_URL / AELITA_LIVE_API_KEY / AELITA_LIVE_MODEL"]
async fn live_thinking_and_cross_protocol_handoff() {
    let cfg = LiveConfig::from_env();
    let (mail, handle) = SamplerActor::spawn(SamplerActorConfig::default());
    let sys = SystemPrompt::new(vec![SystemPromptSegment::new(
        PromptSegmentSource::try_new(Arc::<str>::from("system")).unwrap(),
        "You are a precise math assistant. Keep final answers concise.",
    )]);

    // Turn 1: Anthropic Messages with thinking budget enabled.
    let mut ctx = Context::new();
    ctx.push(user_item(
        "Remember this secret code: ALPHA-739. What is 13 * 17?",
    ));
    let t1 = run_turn(
        &mail,
        &cfg,
        TurnParams {
            protocol: ApiProtocol::AnthropicMessages,
            context: &ctx,
            system: Some(&sys),
            tools: None,
            stream: true,
            max_tokens: 2048,
            reasoning: Some(ReasoningConfig::budget(
                ThinkingBudget::try_new(1024).unwrap(),
                None,
            )),
        },
    )
    .await;
    assert!(
        t1.completed.text_content().contains("221"),
        "expected 221 in Anthropic thinking turn, got {:?}",
        t1.completed.text_content()
    );
    let p1: Vec<usize> = t1.completed.items.iter().map(item_buffer_ptr).collect();
    let i1 = ctx.len();
    ctx.extend(t1.completed.into_items());
    assert_eq!(
        p1,
        ctx.conversations()[i1..]
            .iter()
            .map(item_buffer_ptr)
            .collect::<Vec<_>>()
    );

    // Turn 2: Switch same Context to OpenAI Chat Completions with reasoning enabled.
    ctx.push(user_item(
        "Add 100 to your previous answer and repeat the secret code.",
    ));
    let t2 = run_turn(
        &mail,
        &cfg,
        TurnParams {
            protocol: ApiProtocol::OpenAiChatCompletions,
            context: &ctx,
            system: Some(&sys),
            tools: None,
            stream: true,
            max_tokens: 2048,
            reasoning: Some(ReasoningConfig::from_effort(ReasoningEffort::Medium, None)),
        },
    )
    .await;
    let t2_text = t2.completed.text_content();
    assert!(
        t2_text.contains("321") && t2_text.contains("ALPHA-739"),
        "expected 321 and ALPHA-739 in ChatCompletions handoff turn, got {t2_text:?}"
    );
    let p2: Vec<usize> = t2.completed.items.iter().map(item_buffer_ptr).collect();
    let i2 = ctx.len();
    ctx.extend(t2.completed.into_items());
    assert_eq!(
        p2,
        ctx.conversations()[i2..]
            .iter()
            .map(item_buffer_ptr)
            .collect::<Vec<_>>()
    );

    // Turn 3: Switch same Context to OpenAI Responses with reasoning enabled.
    ctx.push(user_item(
        "Subtract 21 from 321 and confirm the secret code.",
    ));
    let t3 = run_turn(
        &mail,
        &cfg,
        TurnParams {
            protocol: ApiProtocol::OpenAiResponses,
            context: &ctx,
            system: Some(&sys),
            tools: None,
            stream: true,
            max_tokens: 2048,
            reasoning: Some(ReasoningConfig::from_effort(ReasoningEffort::Medium, None)),
        },
    )
    .await;
    let t3_text = t3.completed.text_content();
    assert!(
        t3_text.contains("300") && t3_text.contains("ALPHA-739"),
        "expected 300 and ALPHA-739 in Responses handoff turn, got {t3_text:?}"
    );
    let p3: Vec<usize> = t3.completed.items.iter().map(item_buffer_ptr).collect();
    let i3 = ctx.len();
    ctx.extend(t3.completed.into_items());
    assert_eq!(
        p3,
        ctx.conversations()[i3..]
            .iter()
            .map(item_buffer_ptr)
            .collect::<Vec<_>>()
    );

    // Turn 4: Switch ResponsesOutput back into Anthropic Messages (zero upper-layer conversion).
    ctx.push(user_item(
        "Divide your previous result (300) by 3 and repeat the secret code.",
    ));
    let t4 = run_turn(
        &mail,
        &cfg,
        TurnParams {
            protocol: ApiProtocol::AnthropicMessages,
            context: &ctx,
            system: Some(&sys),
            tools: None,
            stream: true,
            max_tokens: 1024,
            reasoning: Some(ReasoningConfig::Disabled),
        },
    )
    .await;
    let t4_text = t4.completed.text_content();
    assert!(
        t4_text.contains("100") && t4_text.contains("ALPHA-739"),
        "expected 100 and ALPHA-739 in Responses->Anthropic handoff turn, got {t4_text:?}"
    );

    mail.shutdown().await.unwrap();
    handle.await.unwrap();
}

fn build_long_cached_system_prompt(salt: &str, sections: usize) -> SystemPrompt {
    let mut text = format!(
        "Session salt: {salt}\n\
         You are a concise, accurate assistant. Follow instructions literally and keep replies brief.\n"
    );
    for i in 1..=sections {
        writeln!(
            text,
            "Section {i}: Aelita agent harness specification item {i} covers deterministic \
             serialization, bounded SSE framing, zero-copy context handoff, and multi-turn \
             prompt state consistency with identifier ID-{}.",
            i * 17 + 3
        )
        .unwrap();
    }
    SystemPrompt::new(vec![
        SystemPromptSegment::new(
            PromptSegmentSource::try_new(Arc::<str>::from("system")).unwrap(),
            text,
        )
        .with_cache_control(CacheControl::ephemeral()),
    ])
}

fn build_turn2_straddle_prompt() -> String {
    let mut text = String::from(
        "Here is additional context for this session (read silently and acknowledge):\n",
    );
    for i in 1..=16 {
        writeln!(
            text,
            "Appendix {i}: Multi-turn prefix cache stability requires byte-identical history \
             replay for prior user messages, assistant responses, thinking traces, and tool \
             invocations across consecutive sampling requests (ref APX-{}).",
            i * 29 + 7
        )
        .unwrap();
    }
    text.push_str("Remember fact B: LIMA-202. Reply only OK-2.");
    text
}

fn extract_prefix_parts(protocol: ApiProtocol, body: &[u8]) -> (Option<Value>, Vec<Value>) {
    let root: Value = serde_json::from_slice(body).unwrap();
    match protocol {
        ApiProtocol::OpenAiChatCompletions => (
            None,
            root.get("messages")
                .and_then(Value::as_array)
                .cloned()
                .expect("ChatCompletions payload must contain messages array"),
        ),
        ApiProtocol::AnthropicMessages => (
            root.get("system").cloned(),
            root.get("messages")
                .and_then(Value::as_array)
                .cloned()
                .expect("AnthropicMessages payload must contain messages array"),
        ),
        ApiProtocol::OpenAiResponses => (
            root.get("instructions").cloned(),
            root.get("input")
                .and_then(Value::as_array)
                .cloned()
                .expect("OpenAiResponses payload must contain input array"),
        ),
    }
}

async fn verify_consecutive_multiturn_kv_cache(
    mail: &SamplerMailAddr,
    cfg: &LiveConfig,
    protocol: ApiProtocol,
    reasoning: ReasoningConfig,
    label: &str,
) {
    // 80 sections (~3650 tokens) < 4096 block boundary, so Turn 2 (~4400 tokens) creates a
    // 4096-token KV block that straddles System + User1 + replayed Assistant1 + User2.
    // Turn 3 and Turn 4 can only hit cached_prompt_tokens >= 4096 if replaying Turn 1's
    // completed.into_items() inside Context keeps the serialized token prefix identical.
    let salt = format!("{label}-{}", PromptId::now_v7());
    let sys = build_long_cached_system_prompt(&salt, 80);
    let turn2_prompt = build_turn2_straddle_prompt();
    let prompts = [
        "Remember fact A: KILO-101. Reply only OK-1.",
        turn2_prompt.as_str(),
        "Remember fact C: MIKE-303. Reply only OK-3.",
        "Repeat all three remembered facts A, B, and C in one short line.",
    ];

    let mut ctx = Context::new();
    let mut prev_system: Option<Option<Value>> = None;
    let mut prev_history: Option<Vec<Value>> = None;
    let mut prev_prompt_tokens: u64 = 0;
    let mut turn1_ttft_ms: u64 = 0;
    let mut turn2_ttft_ms: u64 = 0;
    let mut turn2_cached: u64 = 0;
    let mut cached_progression: Vec<u64> = Vec::new();
    let mut ttft_progression: Vec<u64> = Vec::new();
    let mut last_answer = String::new();

    for (idx, prompt) in prompts.iter().enumerate() {
        let turn_num = idx + 1;
        ctx.push(user_item(prompt));
        let outcome = run_turn(
            mail,
            cfg,
            TurnParams {
                protocol,
                context: &ctx,
                system: Some(&sys),
                tools: None,
                stream: true,
                max_tokens: 2048,
                reasoning: Some(reasoning),
            },
        )
        .await;

        // 1. Verify serialized request prefix is strictly append-only (byte/JSON identical prefix).
        let (cur_system, cur_history) = extract_prefix_parts(protocol, &outcome.serialized_body);
        if let Some(ref ps) = prev_system {
            assert_eq!(
                ps, &cur_system,
                "[{label} turn={turn_num}] system/instructions prefix mutated across turns"
            );
        }
        if let Some(ref ph) = prev_history {
            assert!(
                cur_history.len() > ph.len(),
                "[{label} turn={turn_num}] history did not grow ({} vs {})",
                cur_history.len(),
                ph.len()
            );
            assert_eq!(
                &cur_history[..ph.len()],
                ph.as_slice(),
                "[{label} turn={turn_num}] serialized conversation prefix drifted (breaks KV cache)"
            );
        }
        prev_system = Some(cur_system);
        prev_history = Some(cur_history);

        // 2. Verify usage completeness, monotonicity, and KV-cache accounting.
        let usage = outcome
            .completed
            .usage
            .unwrap_or_else(|| panic!("[{label} turn={turn_num}] missing CompletedResponse.usage"));
        let last_usage_ev = outcome
            .events
            .iter()
            .rev()
            .find_map(|ev| match ev {
                SamplerEvent::UsageReported { usage, .. } => Some(*usage),
                _ => None,
            })
            .unwrap_or_else(|| panic!("[{label} turn={turn_num}] missing UsageReported event"));
        assert_eq!(
            usage, last_usage_ev,
            "[{label} turn={turn_num}] final UsageReported != CompletedResponse.usage"
        );
        assert!(
            usage.prompt_tokens > prev_prompt_tokens,
            "[{label} turn={turn_num}] prompt_tokens must strictly increase across turns ({prev_prompt_tokens} -> {})",
            usage.prompt_tokens
        );
        assert!(
            usage.completion_tokens > 0,
            "[{label} turn={turn_num}] completion_tokens must be > 0"
        );
        assert_eq!(
            usage.total_tokens,
            usage.prompt_tokens + usage.completion_tokens,
            "[{label} turn={turn_num}] total_tokens != prompt_tokens + completion_tokens ({usage:?})"
        );
        assert!(
            usage.cached_prompt_tokens <= usage.prompt_tokens,
            "[{label} turn={turn_num}] cached_prompt_tokens exceeds prompt_tokens ({usage:?})"
        );

        let ttft_ms = outcome
            .completed
            .metrics
            .time_to_first_token_ms
            .map_or(0, u64::from);
        let ttlb_ms = u64::from(outcome.completed.metrics.time_to_last_byte_ms);
        println!(
            "[{label} turn={turn_num}] ttft={ttft_ms}ms ttlb={ttlb_ms}ms prompt={} cached={} cache_create={} completion={} reasoning={} total={}",
            usage.prompt_tokens,
            usage.cached_prompt_tokens,
            usage.cache_creation_prompt_tokens,
            usage.completion_tokens,
            usage.reasoning_tokens,
            usage.total_tokens
        );

        cached_progression.push(usage.cached_prompt_tokens);
        ttft_progression.push(ttft_ms);
        if turn_num == 1 {
            turn1_ttft_ms = ttft_ms;
            assert!(
                usage.prompt_tokens > 2048 && usage.prompt_tokens < 4096,
                "[{label} turn=1] expected Turn 1 prompt_tokens in (2048, 4096), got {}",
                usage.prompt_tokens
            );
            assert_eq!(
                usage.cached_prompt_tokens, 0,
                "[{label} turn=1] cold salted prefix unexpectedly reported cached tokens: {usage:?}"
            );
            if protocol == ApiProtocol::AnthropicMessages {
                assert!(
                    usage.cache_creation_prompt_tokens > 2048,
                    "[{label} turn=1] expected Anthropic cache_creation_prompt_tokens > 2048, got {usage:?}"
                );
            }
        } else if turn_num == 2 {
            turn2_ttft_ms = ttft_ms;
            turn2_cached = usage.cached_prompt_tokens;
            assert!(
                usage.prompt_tokens > 4096,
                "[{label} turn=2] expected Turn 2 prompt_tokens > 4096 across history, got {}",
                usage.prompt_tokens
            );
            assert!(
                usage.cached_prompt_tokens >= 2048 && usage.cached_prompt_tokens < 4096,
                "[{label} turn=2] expected Block-1 KV cache hit in [2048, 4096), got {usage:?}"
            );
            assert!(
                ttft_ms < turn1_ttft_ms,
                "[{label} turn=2] expected Turn 2 TTFT ({ttft_ms}ms) < cold Turn 1 TTFT ({turn1_ttft_ms}ms)"
            );
        } else {
            assert!(
                usage.cached_prompt_tokens >= 4096 && usage.cached_prompt_tokens > turn2_cached,
                "[{label} turn={turn_num}] expected Block-2 KV cache hit >= 4096 (> Turn 2 cached={turn2_cached}) across replayed Turn 1 assistant history, got {usage:?}"
            );
            assert!(
                ttft_ms < turn2_ttft_ms,
                "[{label} turn={turn_num}] expected fully cached Turn {turn_num} TTFT ({ttft_ms}ms) < Turn 2 TTFT ({turn2_ttft_ms}ms)"
            );
        }
        prev_prompt_tokens = usage.prompt_tokens;

        // 3. Zero-copy move into Context for the next consecutive turn.
        last_answer = outcome.completed.text_content();
        let pre_ptrs: Vec<usize> = outcome
            .completed
            .items
            .iter()
            .map(item_buffer_ptr)
            .collect();
        let idx_before = ctx.len();
        ctx.extend(outcome.completed.into_items());
        let post_ptrs: Vec<usize> = ctx.conversations()[idx_before..]
            .iter()
            .map(item_buffer_ptr)
            .collect();
        assert_eq!(
            pre_ptrs, post_ptrs,
            "[{label} turn={turn_num}] moving completed.items into Context must be zero-copy"
        );
    }

    assert!(
        last_answer.contains("KILO-101")
            && last_answer.contains("LIMA-202")
            && last_answer.contains("MIKE-303"),
        "[{label}] Turn 4 failed to recall all 3 facts from consecutive Context, got {last_answer:?}"
    );
    println!(
        "[{label}] SUMMARY cached_progression={cached_progression:?} ttft_ms={ttft_progression:?}"
    );
}

#[tokio::test]
#[ignore = "requires live model server via AELITA_LIVE_BASE_URL / AELITA_LIVE_API_KEY / AELITA_LIVE_MODEL"]
async fn live_consecutive_multiturn_usage_and_kv_cache() {
    let cfg = LiveConfig::from_env();
    let (mail, handle) = SamplerActor::spawn(SamplerActorConfig::default());

    verify_consecutive_multiturn_kv_cache(
        &mail,
        &cfg,
        ApiProtocol::OpenAiChatCompletions,
        ReasoningConfig::Disabled,
        "ChatCompletions",
    )
    .await;

    verify_consecutive_multiturn_kv_cache(
        &mail,
        &cfg,
        ApiProtocol::AnthropicMessages,
        ReasoningConfig::Disabled,
        "AnthropicMessages",
    )
    .await;

    verify_consecutive_multiturn_kv_cache(
        &mail,
        &cfg,
        ApiProtocol::OpenAiResponses,
        ReasoningConfig::Disabled,
        "OpenAiResponses",
    )
    .await;

    verify_consecutive_multiturn_kv_cache(
        &mail,
        &cfg,
        ApiProtocol::AnthropicMessages,
        ReasoningConfig::budget(ThinkingBudget::try_new(1024).unwrap(), None),
        "AnthropicMessages+Thinking",
    )
    .await;

    verify_consecutive_multiturn_kv_cache(
        &mail,
        &cfg,
        ApiProtocol::OpenAiResponses,
        ReasoningConfig::from_effort(ReasoningEffort::Medium, None),
        "OpenAiResponses+Reasoning",
    )
    .await;

    mail.shutdown().await.unwrap();
    handle.await.unwrap();
}
