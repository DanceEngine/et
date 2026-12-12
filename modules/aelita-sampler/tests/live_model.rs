#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::print_stdout,
    clippy::indexing_slicing
)]

use std::collections::HashMap;
use std::env;
use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use aelita_protocol_serialization::{
    ApiProtocol, Context, InferenceConfig, MaxOutputTokens, ModelId, ReasoningConfig,
    ReasoningEffort, RequestMode, SerializationRequest, SystemPrompt, ThinkingBudget, ToolChoice,
    ToolName, ToolSpec, ToolsConfig, serialize_request_bytes,
};
use aelita_sampler::{
    AuthScheme, ClientConfig, CompletedMessage, ContentBlock, CredentialSource, DEFAULT_USER_AGENT,
    DecodeContext, DeltaEvent, Endpoint, EndpointUrl, HttpRequestSpec, LlmTarget,
    OpenAiResponsesConfig, ProtocolDecodeContext, ProviderConfig, RequestConfig, RequestId,
    RequestOptions, ResponseMode, SamplerActor, SamplerActorConfig, SamplerEnvelope,
    SamplerRequest, SecretToken, StreamEvent, StreamOptions, TimeoutConfig, create_client,
    openai_responses, query_stream, query_unary,
};
use aelita_types::context::{ConversationItem, ToolResultItem, UserItem};
use aelita_types::id::{
    EndpointUrl as ContextEndpointUrl, PromptId, PromptSegmentSource, Timestamp,
};
use aelita_types::prompt::{Prompt, SystemPromptSegment};
use futures::TryStreamExt;
use serde_json::json;
use tokio::sync::mpsc;
use tokio::time::timeout;

#[path = "live_model/chaos.rs"]
mod chaos;

const QA_PROMPT: &str = "What is 2 + 2? Reply with just the number.";

struct LiveConfig {
    base_url: String,
    api_key: String,
    model: ModelId,
}

fn load_workspace_dotenv() -> HashMap<String, String> {
    let mut map = HashMap::new();
    let dotenv_path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../.env");
    let Ok(raw) = fs::read_to_string(dotenv_path) else {
        return map;
    };
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if let Some((k, v)) = trimmed.split_once('=') {
            let key = k.trim().to_owned();
            let val = v.trim().trim_matches('"').trim_matches('\'').to_owned();
            map.insert(key, val);
        }
    }
    map
}

fn read_env_or_dotenv(dotenv: &HashMap<String, String>, key: &str) -> Option<String> {
    env::var(key)
        .ok()
        .filter(|v| !v.trim().is_empty())
        .or_else(|| dotenv.get(key).cloned().filter(|v| !v.trim().is_empty()))
}

impl LiveConfig {
    fn from_env() -> Self {
        let dotenv = load_workspace_dotenv();
        let base_url = read_env_or_dotenv(&dotenv, "AELITA_LIVE_BASE_URL")
            .expect("set AELITA_LIVE_BASE_URL or configure workspace .env")
            .trim_end_matches('/')
            .to_owned();
        let api_key = read_env_or_dotenv(&dotenv, "AELITA_LIVE_API_KEY")
            .expect("set AELITA_LIVE_API_KEY or configure workspace .env");
        let model_raw = read_env_or_dotenv(&dotenv, "AELITA_LIVE_MODEL")
            .expect("set AELITA_LIVE_MODEL or configure workspace .env");
        let model = ModelId::try_new(Arc::<str>::from(model_raw)).unwrap();
        Self {
            base_url,
            api_key,
            model,
        }
    }

    fn root_base_url(&self) -> &str {
        self.base_url
            .strip_suffix("/v1")
            .unwrap_or(self.base_url.as_str())
    }

    fn protocol_base_url(&self, protocol: ApiProtocol) -> String {
        let root = self.root_base_url();
        match protocol {
            ApiProtocol::AnthropicMessages => root.to_owned(),
            ApiProtocol::OpenAiChatCompletions | ApiProtocol::OpenAiResponses => {
                format!("{root}/v1")
            }
        }
    }

    fn provider<'a>(&'a self, protocol: ApiProtocol, base: &'a str) -> ProviderConfig<'a> {
        match protocol {
            ApiProtocol::AnthropicMessages => ProviderConfig::x_api_key(base, &self.api_key),
            ApiProtocol::OpenAiChatCompletions | ApiProtocol::OpenAiResponses => {
                ProviderConfig::bearer(base, &self.api_key)
            }
        }
    }

    fn endpoint(&self, protocol: ApiProtocol) -> Arc<Endpoint> {
        let auth = match protocol {
            ApiProtocol::AnthropicMessages => AuthScheme::XApiKey,
            ApiProtocol::OpenAiChatCompletions | ApiProtocol::OpenAiResponses => AuthScheme::Bearer,
        };
        let mut ep = Endpoint::new(
            EndpointUrl::try_new(self.root_base_url().to_owned()).unwrap(),
            auth,
            CredentialSource::Static(SecretToken::try_new(self.api_key.clone()).unwrap()),
        );
        ep.force_http1 = true;
        Arc::new(ep)
    }
}

fn actor_route(protocol: ApiProtocol) -> &'static str {
    match protocol {
        ApiProtocol::OpenAiChatCompletions => "/v1/chat/completions",
        ApiProtocol::OpenAiResponses => "/v1/responses",
        ApiProtocol::AnthropicMessages => "/v1/messages",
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

fn assistant_text(msg: &CompletedMessage) -> String {
    msg.messages
        .iter()
        .map(|item| item.text_content())
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}

async fn verify_protocol_suite(cfg: &LiveConfig, protocol: ApiProtocol) {
    let client = create_client(&ClientConfig {
        http1_only: true,
        timeout: Duration::from_secs(120),
        ..ClientConfig::default()
    })
    .unwrap();
    let proto_base = cfg.protocol_base_url(protocol);
    let provider = cfg.provider(protocol, &proto_base);
    let sys = SystemPrompt::new(vec![SystemPromptSegment::new(
        PromptSegmentSource::try_new(Arc::<str>::from("system")).unwrap(),
        "You are a concise assistant. Reply directly in one short sentence.",
    )]);

    // 1. Streaming QA (emit_deltas = true)
    let mut ctx = Context::new();
    ctx.push(user_item(QA_PROMPT));
    let max_out = MaxOutputTokens::try_new(256).unwrap();
    let inf_stream = InferenceConfig::new(&cfg.model, max_out)
        .with_stream(true)
        .with_system(&sys)
        .with_reasoning(ReasoningConfig::Disabled);
    let req_stream = SerializationRequest::new(&ctx, &inf_stream);
    let view_stream = req_stream.view(protocol);

    let stream = query_stream(
        LlmTarget::for_protocol(
            protocol,
            RequestConfig {
                client: &client,
                provider: &provider,
                decode: DecodeContext {
                    model_id: cfg.model.clone(),
                    reasoning_effort: ReasoningEffort::None,
                },
                stream_options: StreamOptions::enabled(),
            },
        ),
        &view_stream,
    )
    .await
    .unwrap();
    let events: Vec<StreamEvent> = timeout(Duration::from_secs(120), stream.try_collect())
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(
        events.first(),
        Some(StreamEvent::StreamStarted(_))
    ));
    let ended = match events.last() {
        Some(StreamEvent::StreamEnded(e)) => e,
        other => panic!("[{protocol:?}] expected StreamEnded at tail, got {other:?}"),
    };
    let ttft = events.iter().find_map(|ev| match ev {
        StreamEvent::FirstToken(ft) => Some(ft.ttft_ms.into_inner()),
        _ => None,
    });
    assert!(ttft.is_some(), "[{protocol:?}] expected FirstToken");
    assert!(
        events
            .iter()
            .any(|ev| matches!(ev, StreamEvent::Delta(DeltaEvent::TextDelta(_)))),
        "[{protocol:?}] expected DeltaEvent::TextDelta"
    );
    let block_pos = events
        .iter()
        .position(|ev| matches!(ev, StreamEvent::ContentBlock(_)))
        .expect("expected real-time StreamEvent::ContentBlock");
    let msg_pos = events
        .iter()
        .position(|ev| matches!(ev, StreamEvent::Message(_)))
        .expect("expected StreamEvent::Message");
    assert!(
        block_pos < msg_pos,
        "[{protocol:?}] ContentBlock must arrive before Message"
    );
    let completed = match &events[msg_pos] {
        StreamEvent::Message(msg) => msg,
        other => panic!("[{protocol:?}] expected Message at {msg_pos}, got {other:?}"),
    };
    let ans = assistant_text(completed);
    println!(
        "[{protocol:?} stream] answer={ans:?} ttft_ms={ttft:?} ttlb_ms={} usage={:?}",
        ended.metrics.time_to_last_byte_ms.into_inner(),
        completed.usage
    );
    assert!(ans.contains('4'), "[{protocol:?}] expected '4' in {ans:?}");

    // 2. Unary QA
    let inf_unary = InferenceConfig::new(&cfg.model, max_out)
        .with_stream(false)
        .with_system(&sys)
        .with_reasoning(ReasoningConfig::Disabled);
    let req_unary = SerializationRequest::new(&ctx, &inf_unary);
    let view_unary = req_unary.view(protocol);
    let unary = query_unary(
        LlmTarget::for_protocol(
            protocol,
            RequestConfig {
                client: &client,
                provider: &provider,
                decode: DecodeContext {
                    model_id: cfg.model.clone(),
                    reasoning_effort: ReasoningEffort::None,
                },
                stream_options: StreamOptions::disabled(),
            },
        ),
        &view_unary,
    )
    .await
    .unwrap();
    let unary_ans = assistant_text(&unary.message);
    println!(
        "[{protocol:?} unary] answer={unary_ans:?} ttlb_ms={} usage={:?}",
        unary.ended.metrics.time_to_last_byte_ms.into_inner(),
        unary.message.usage
    );
    assert!(
        unary_ans.contains('4'),
        "[{protocol:?} unary] expected '4' in {unary_ans:?}"
    );

    // 3. Tool roundtrip with emit_deltas = false (verifies real-time ContentBlock(ToolUse) & zero deltas)
    let tools = weather_tool();
    let choice = ToolChoice::Required;
    let tools_cfg = ToolsConfig::try_new(Some(&tools), &[], Some(&choice), None).unwrap();
    let mut tool_ctx = Context::new();
    tool_ctx.push(user_item(
        "Use the get_weather tool to check the weather in Tokyo.",
    ));
    let inf_tool = InferenceConfig::new(&cfg.model, max_out)
        .with_stream(true)
        .with_system(&sys)
        .with_tools(tools_cfg)
        .with_reasoning(ReasoningConfig::Disabled);
    let req_tool = SerializationRequest::new(&tool_ctx, &inf_tool);
    let view_tool = req_tool.view(protocol);
    let tool_stream = query_stream(
        LlmTarget::for_protocol(
            protocol,
            RequestConfig {
                client: &client,
                provider: &provider,
                decode: DecodeContext {
                    model_id: cfg.model.clone(),
                    reasoning_effort: ReasoningEffort::None,
                },
                stream_options: StreamOptions::disabled(),
            },
        ),
        &view_tool,
    )
    .await
    .unwrap();
    let tool_events: Vec<StreamEvent> =
        timeout(Duration::from_secs(120), tool_stream.try_collect())
            .await
            .unwrap()
            .unwrap();
    assert!(
        !tool_events
            .iter()
            .any(|ev| matches!(ev, StreamEvent::Delta(_))),
        "[{protocol:?}] emit_deltas=false must suppress DeltaEvent"
    );
    let tool_pos = tool_events
        .iter()
        .position(|ev| {
            matches!(
                ev,
                StreamEvent::ContentBlock(cb) if matches!(&cb.block, ContentBlock::ToolUse(_))
            )
        })
        .expect("expected real-time StreamEvent::ContentBlock(ToolUse)");
    let turn1_msg_pos = tool_events
        .iter()
        .position(|ev| matches!(ev, StreamEvent::Message(_)))
        .expect("expected StreamEvent::Message");
    assert!(
        tool_pos < turn1_msg_pos,
        "[{protocol:?}] ContentBlock(ToolUse) must arrive before Message"
    );
    let streamed_tool = match &tool_events[tool_pos] {
        StreamEvent::ContentBlock(cb) => match &cb.block {
            ContentBlock::ToolUse(tu) => tu.clone(),
            other => panic!("[{protocol:?}] expected ToolUse block, got {other:?}"),
        },
        other => panic!("[{protocol:?}] expected ContentBlock at {tool_pos}, got {other:?}"),
    };
    println!(
        "[{protocol:?} tool_turn1] tool={} id={} args={}",
        streamed_tool.name.as_str(),
        streamed_tool.id.as_str(),
        streamed_tool.input.as_value()
    );
    assert_eq!(streamed_tool.name.as_str(), "get_weather");
    let turn1_msg = tool_events
        .into_iter()
        .find_map(|ev| match ev {
            StreamEvent::Message(m) => Some(m),
            _ => None,
        })
        .unwrap();
    for assistant in turn1_msg.messages {
        tool_ctx.push(ConversationItem::Assistant(assistant));
    }
    tool_ctx.push(ConversationItem::ToolResult(ToolResultItem::ok_text(
        streamed_tool.id,
        r#"{"city":"Tokyo","temperature_c":23,"condition":"sunny"}"#,
    )));

    let auto_choice = ToolChoice::Auto;
    let auto_tools = ToolsConfig::try_new(Some(&tools), &[], Some(&auto_choice), None).unwrap();
    let inf_turn2 = InferenceConfig::new(&cfg.model, max_out)
        .with_stream(true)
        .with_system(&sys)
        .with_tools(auto_tools)
        .with_reasoning(ReasoningConfig::Disabled);
    let req_turn2 = SerializationRequest::new(&tool_ctx, &inf_turn2);
    let view_turn2 = req_turn2.view(protocol);
    let target = LlmTarget::for_protocol(
        protocol,
        RequestConfig {
            client: &client,
            provider: &provider,
            decode: DecodeContext {
                model_id: cfg.model.clone(),
                reasoning_effort: ReasoningEffort::None,
            },
            stream_options: StreamOptions::disabled(),
        },
    );
    if protocol == ApiProtocol::AnthropicMessages {
        // 对同一次真实调用，比较工具结果回传前后，检查原生请求能否进入摘要端点。
        let settings = inf_turn2.with_stream(false);
        let summary =
            SerializationRequest::new(&tool_ctx, &settings).with_mode(RequestMode::Compact);
        let mut native = serde_json::to_value(summary.view(protocol)).unwrap();
        target
            .build_request(ResponseMode::UnaryBytes, &native)
            .unwrap();
        let result = native["messages"].as_array_mut().unwrap().pop().unwrap();
        assert_eq!(result["content"][0]["type"], "tool_result");
        let Err(aelita_sampler::TransportError::InvalidRequest { detail }) =
            target.build_request(ResponseMode::UnaryBytes, &native)
        else {
            panic!("compaction accepted a pending tool call");
        };
        assert!(detail.contains("pending tool result"));
    }
    let turn2_stream = query_stream(target, &view_turn2).await.unwrap();
    let turn2_events: Vec<StreamEvent> =
        timeout(Duration::from_secs(120), turn2_stream.try_collect())
            .await
            .unwrap()
            .unwrap();
    let turn2_msg = turn2_events
        .into_iter()
        .find_map(|ev| match ev {
            StreamEvent::Message(m) => Some(m),
            _ => None,
        })
        .unwrap();
    let turn2_ans = assistant_text(&turn2_msg);
    println!("[{protocol:?} tool_turn2] answer={turn2_ans:?}");
    assert!(
        turn2_ans.contains("23"),
        "[{protocol:?} tool_turn2] expected '23' in {turn2_ans:?}"
    );
}

async fn collect_actor_envelopes(
    mut rx: mpsc::Receiver<SamplerEnvelope>,
) -> Vec<Result<StreamEvent, Box<aelita_sampler::RequestFailure>>> {
    let mut out = Vec::new();
    while let Some(env) = rx.recv().await {
        let done = matches!(env.outcome, Ok(StreamEvent::StreamEnded(_)) | Err(_));
        out.push(env.outcome);
        if done {
            break;
        }
    }
    out
}

#[tokio::test]
#[ignore = "requires live model server via AELITA_LIVE_BASE_URL / AELITA_LIVE_API_KEY / AELITA_LIVE_MODEL"]
async fn live_chat_completions_e2e() {
    let cfg = LiveConfig::from_env();
    verify_protocol_suite(&cfg, ApiProtocol::OpenAiChatCompletions).await;
}

#[tokio::test]
#[ignore = "requires live model server via AELITA_LIVE_BASE_URL / AELITA_LIVE_API_KEY / AELITA_LIVE_MODEL"]
async fn live_anthropic_messages_e2e() {
    let cfg = LiveConfig::from_env();
    verify_protocol_suite(&cfg, ApiProtocol::AnthropicMessages).await;
}

#[tokio::test]
#[ignore = "requires live model server via AELITA_LIVE_BASE_URL / AELITA_LIVE_API_KEY / AELITA_LIVE_MODEL"]
async fn live_openai_responses_e2e() {
    let cfg = LiveConfig::from_env();
    verify_protocol_suite(&cfg, ApiProtocol::OpenAiResponses).await;
}

#[tokio::test]
#[ignore = "需要支持 compact-2026-09-04 的 Messages 端点"]
async fn live_anthropic_compaction_replay() {
    let cfg = LiveConfig::from_env();
    let protocol = ApiProtocol::AnthropicMessages;
    let provider = ProviderConfig::x_api_key(cfg.root_base_url(), &cfg.api_key);
    let client = create_client(&ClientConfig {
        timeout: Duration::from_secs(120),
        http1_only: true,
        ..ClientConfig::default()
    })
    .unwrap();
    let target = || {
        LlmTarget::for_protocol(
            protocol,
            RequestConfig {
                client: &client,
                provider: &provider,
                decode: DecodeContext {
                    model_id: cfg.model.clone(),
                    reasoning_effort: ReasoningEffort::None,
                },
                stream_options: StreamOptions::disabled(),
            },
        )
    };
    // 与 Responses 使用同一段行程，第二轮只交给模型签名摘要和追问。
    let config = InferenceConfig::new(&cfg.model, MaxOutputTokens::try_new(4096).unwrap())
        .with_stream(false);
    let history = [user_item("Plan a trip to Kyoto.")];
    let compact =
        SerializationRequest::from_items(&history, &config).with_mode(RequestMode::Compact);
    let compact_view = compact.view(protocol);
    let (http, _) = target()
        .build_request(ResponseMode::UnaryBytes, &compact_view)
        .unwrap();
    assert_eq!(http.headers()["anthropic-beta"], "compact-2026-09-04");
    let first = query_unary(target(), &compact_view).await.unwrap().message;
    assert!(first.complete);
    let mut next: Vec<_> = first
        .messages
        .into_iter()
        .map(ConversationItem::Assistant)
        .collect();
    next.push(user_item("Which city is my trip to?"));
    let request = SerializationRequest::from_items(&next, &config);
    let view = request.view(protocol);
    let (http, _) = target()
        .build_request(ResponseMode::UnaryBytes, &view)
        .unwrap();
    let sent: serde_json::Value =
        serde_json::from_slice(http.body().unwrap().as_bytes().unwrap()).unwrap();
    let block = &sent["messages"][0]["content"][0];
    assert_eq!(block["type"], "compaction");
    assert!(block["signature"].as_str().is_some_and(|s| !s.is_empty()));
    assert_eq!(http.headers()["anthropic-beta"], "compact-2026-09-04");
    let answer = query_unary(target(), &view).await.unwrap().message;
    assert!(answer.complete);
    let text = assistant_text(&answer).to_lowercase();
    assert!(text.contains("kyoto") || text.contains("京都"));
    assert!(first.usage.is_some_and(|u| u.total_tokens > 0));
}

// 检查 Unary 只产生一次原始正文、一次完整消息和一次结束事件。
async fn responses_actor_unary(
    cfg: &LiveConfig,
    path: &str,
    body: bytes::Bytes,
) -> (CompletedMessage, bytes::Bytes) {
    let protocol = ApiProtocol::OpenAiResponses;
    let (mail, handle) = SamplerActor::spawn(SamplerActorConfig::default());
    let (tx, rx) = mpsc::channel(32);
    let mut options = RequestOptions::for_protocol(ProtocolDecodeContext::new(
        protocol,
        cfg.model.clone(),
        ReasoningEffort::None,
    ));
    options.response_mode = ResponseMode::UnaryBytes;
    options.stream_options = StreamOptions::disabled();
    options.emit_raw_frames = true;
    let request = SamplerRequest::with_options(
        RequestId::now_v7(),
        cfg.endpoint(protocol),
        HttpRequestSpec {
            path: path.to_owned(),
            headers: Vec::new(),
            body,
        },
        tx,
        options,
    );
    mail.submit(request).await.unwrap();
    let outcomes = timeout(Duration::from_secs(120), collect_actor_envelopes(rx))
        .await
        .unwrap();
    mail.shutdown().await.unwrap();
    handle.await.unwrap();
    let mut message = None;
    let mut raw_body = None;
    let mut ended = false;
    for outcome in outcomes {
        match outcome.unwrap() {
            StreamEvent::StreamStarted(_) | StreamEvent::ModelMetadata(_) => continue,
            StreamEvent::RawBody(raw) => {
                assert!(!raw.data.is_empty());
                assert!(raw_body.replace(raw.data).is_none());
            }
            StreamEvent::Message(completed) => {
                assert!(message.replace(completed).is_none());
            }
            StreamEvent::StreamEnded(end) => {
                assert!(message.is_some());
                assert!(
                    end.metrics
                        .time_to_first_token_ms
                        .is_none_or(|ms| ms <= end.metrics.time_to_last_byte_ms)
                );
                ended = true;
            }
            StreamEvent::FirstToken(_)
            | StreamEvent::Delta(_)
            | StreamEvent::ContentBlock(_)
            | StreamEvent::Retrying(_)
            | StreamEvent::DoomLoopSignals(_)
            | StreamEvent::RawSse(_) => panic!("unexpected event in the unary response"),
        }
    }
    assert!(ended);
    (message.unwrap(), raw_body.unwrap())
}

#[tokio::test]
#[ignore = "需要支持 POST /responses/compact 的 Responses 端点"]
async fn live_responses_compact_actor_window() {
    let cfg = LiveConfig::from_env();
    let protocol = ApiProtocol::OpenAiResponses;
    let endpoint = ContextEndpointUrl::try_new(Arc::from(cfg.root_base_url())).unwrap();
    let config = InferenceConfig::new(&cfg.model, MaxOutputTokens::try_new(4096).unwrap())
        .with_endpoint_url(&endpoint)
        .with_stream(false)
        .with_store(false);
    let history = [user_item("Plan a trip to Kyoto.")];
    let compact =
        SerializationRequest::from_items(&history, &config).with_mode(RequestMode::Compact);
    let body = serde_json::to_vec(&compact.view(protocol)).unwrap();
    let (message, raw) = responses_actor_unary(&cfg, "/v1/responses/compact", body.into()).await;
    assert!(message.complete && message.usage.is_some());

    // 对照本次收到的原始窗口，验证压缩项和所有保留消息都按原顺序进入下一轮实际请求。
    let response: serde_json::Value = serde_json::from_slice(&raw).unwrap();
    let output = response["output"].as_array().unwrap();
    assert!(output.iter().any(|item| item["type"] == "compaction"));
    let mut next: Vec<_> = message
        .messages
        .into_iter()
        .map(ConversationItem::Assistant)
        .collect();
    next.push(user_item("Which city is my trip to?"));
    let followup = SerializationRequest::from_items(&next, &config);
    let replay = serde_json::to_value(followup.view(protocol)).unwrap();
    let input = replay["input"].as_array().unwrap();
    assert_eq!(input.len(), output.len() + 1);
    assert!(
        input.starts_with(output),
        "replayed items differ from the compacted window"
    );
}

// 复用 OpenAI Compaction Guide 的行程对话，通过实际端点触发压缩并跨轮回放。
#[tokio::test]
#[ignore = "需要支持 compaction_trigger 和加密项回放的 Responses 端点"]
async fn live_responses_compaction_replay_unary() {
    verify_compaction_replay(RequestMode::CompactTrigger, false).await;
}

#[tokio::test]
#[ignore = "需要支持流式 compaction_trigger 和加密项回放的 Responses 端点"]
async fn live_responses_compaction_replay_stream() {
    verify_compaction_replay(RequestMode::CompactTrigger, true).await;
}

#[tokio::test]
#[ignore = "需要支持 POST /responses/compact 和加密项回放的 Responses 端点"]
async fn live_responses_compaction_replay_standalone() {
    verify_compaction_replay(RequestMode::Compact, false).await;
}

async fn verify_compaction_replay(mode: RequestMode<'_>, stream: bool) {
    let cfg = LiveConfig::from_env();
    let protocol = ApiProtocol::OpenAiResponses;
    let url = cfg.protocol_base_url(protocol);
    let endpoint = ContextEndpointUrl::try_new(Arc::from(url.as_str())).unwrap();
    let provider = ProviderConfig::bearer(&url, &cfg.api_key);
    let client = create_client(&ClientConfig {
        timeout: Duration::from_secs(120),
        http1_only: true,
        ..ClientConfig::default()
    })
    .unwrap();
    let request_config = || RequestConfig {
        client: &client,
        provider: &provider,
        decode: DecodeContext {
            model_id: cfg.model.clone(),
            reasoning_effort: ReasoningEffort::None,
        },
        stream_options: StreamOptions::disabled(),
    };
    let target = || LlmTarget::for_protocol(protocol, request_config());
    let config = InferenceConfig::new(&cfg.model, MaxOutputTokens::try_new(4096).unwrap())
        .with_endpoint_url(&endpoint)
        .with_store(false);
    let history = [user_item("Plan a trip to Kyoto.")];
    let settings = config.with_stream(stream);
    let request = SerializationRequest::from_items(&history, &settings).with_mode(mode);
    let view = request.view(protocol);
    let message = if stream {
        let mut events = query_stream(target(), &view).await.unwrap();
        let mut blocks = 0;
        let mut final_message = None;
        while let Some(event) = events.try_next().await.unwrap() {
            match event {
                StreamEvent::ContentBlock(block) => {
                    let ContentBlock::Compaction(_) = block.block else {
                        continue;
                    };
                    blocks += 1;
                }
                StreamEvent::Message(message) => final_message = Some(message),
                StreamEvent::StreamStarted(_)
                | StreamEvent::ModelMetadata(_)
                | StreamEvent::FirstToken(_)
                | StreamEvent::StreamEnded(_) => continue,
                StreamEvent::Delta(_)
                | StreamEvent::Retrying(_)
                | StreamEvent::DoomLoopSignals(_)
                | StreamEvent::RawSse(_)
                | StreamEvent::RawBody(_) => panic!("unexpected event in the compaction stream"),
            }
        }
        assert_eq!(blocks, 1);
        final_message.unwrap()
    } else {
        let response = match mode {
            RequestMode::Compact => openai_responses::compact(
                OpenAiResponsesConfig {
                    request: request_config(),
                    user_agent: DEFAULT_USER_AGENT,
                },
                &view,
            )
            .await
            .unwrap(),
            RequestMode::CompactTrigger => query_unary(target(), &view).await.unwrap(),
            RequestMode::Standard | RequestMode::WebSocket(_) => {
                panic!("expected a compaction request")
            }
        };
        assert!(response.message.usage.is_some());
        response.message
    };
    assert!(message.complete);
    let mut next: Vec<_> = message
        .messages
        .into_iter()
        .map(ConversationItem::Assistant)
        .collect();
    next.push(user_item("Which city is my trip to?"));
    let followup = config.with_stream(stream);
    let request = SerializationRequest::from_items(&next, &followup);
    let view = request.view(protocol);
    let body = serde_json::to_value(view).unwrap();
    assert!(body["input"].as_array().unwrap().iter().any(|item| {
        item["type"] == "compaction"
            && item["encrypted_content"]
                .as_str()
                .is_some_and(|s| !s.is_empty())
    }));
    let answer = if stream {
        let mut events = query_stream(target(), &body).await.unwrap();
        let mut answer = None;
        while let Some(event) = events.try_next().await.unwrap() {
            let StreamEvent::Message(message) = event else {
                continue;
            };
            answer = Some(message);
        }
        answer.unwrap()
    } else {
        // 首轮用直调，回放用 Actor，覆盖同一网关忽略 stream=false 而返回 SSE 的情况。
        let bytes = serde_json::to_vec(&body).unwrap();
        responses_actor_unary(&cfg, actor_route(protocol), bytes.into())
            .await
            .0
    };
    assert!(answer.complete);
    let text = assistant_text(&answer).to_lowercase();
    assert!(text.contains("kyoto") || text.contains("京都"));
}

#[tokio::test]
#[ignore = "requires live model server via AELITA_LIVE_BASE_URL / AELITA_LIVE_API_KEY / AELITA_LIVE_MODEL"]
async fn live_actor_three_protocols_e2e() {
    let cfg = LiveConfig::from_env();
    let (mail, handle) = SamplerActor::spawn(SamplerActorConfig::default());
    let max_out = MaxOutputTokens::try_new(256).unwrap();

    for protocol in [
        ApiProtocol::OpenAiChatCompletions,
        ApiProtocol::AnthropicMessages,
        ApiProtocol::OpenAiResponses,
    ] {
        let mut ctx = Context::new();
        ctx.push(user_item("What is 3 + 5? Reply with just the number."));
        let inf = InferenceConfig::new(&cfg.model, max_out)
            .with_stream(true)
            .with_reasoning(ReasoningConfig::Disabled);
        let ser_req = SerializationRequest::new(&ctx, &inf);
        let body = serialize_request_bytes(protocol, &ser_req).unwrap();
        let path = actor_route(protocol);
        let (tx, rx) = mpsc::channel(64);
        let mut opts = RequestOptions::for_protocol(ProtocolDecodeContext::new(
            protocol,
            cfg.model.clone(),
            ReasoningEffort::None,
        ));
        opts.timeouts = TimeoutConfig {
            connect_timeout: Duration::from_secs(15),
            idle_timeout: Duration::from_secs(120),
        };
        let req = SamplerRequest::with_options(
            RequestId::now_v7(),
            cfg.endpoint(protocol),
            HttpRequestSpec {
                path: path.to_owned(),
                // 协议模式由采样器补齐 Messages 版本头。
                headers: Vec::new(),
                body,
            },
            tx,
            opts,
        );
        mail.submit(req).await.unwrap();
        let outcomes = timeout(Duration::from_secs(120), collect_actor_envelopes(rx))
            .await
            .unwrap();
        for item in &outcomes {
            if let Err(fail) = item {
                panic!("[actor {protocol:?}] failed: {fail:?}");
            }
        }
        assert!(matches!(
            outcomes.first(),
            Some(Ok(StreamEvent::StreamStarted(_)))
        ));
        assert!(
            outcomes
                .iter()
                .any(|ev| matches!(ev, Ok(StreamEvent::FirstToken(_))))
        );
        assert!(
            outcomes
                .iter()
                .any(|ev| matches!(ev, Ok(StreamEvent::ContentBlock(_))))
        );
        let msg = outcomes
            .iter()
            .find_map(|ev| match ev {
                Ok(StreamEvent::Message(m)) => Some(m),
                _ => None,
            })
            .expect("expected StreamEvent::Message");
        let ended = match outcomes.last() {
            Some(Ok(StreamEvent::StreamEnded(e))) => e,
            other => panic!("[actor {protocol:?}] expected StreamEnded, got {other:?}"),
        };
        let ans = assistant_text(msg);
        println!(
            "[actor {protocol:?}] answer={ans:?} ttft_ms={:?} ttlb_ms={} frames={} usage={:?}",
            ended.metrics.time_to_first_token_ms.map(|d| d.into_inner()),
            ended.metrics.time_to_last_byte_ms.into_inner(),
            ended.metrics.frame_count,
            msg.usage
        );
        assert!(
            ans.contains('8'),
            "[actor {protocol:?}] expected '8' in {ans:?}"
        );
    }

    mail.shutdown().await.unwrap();
    handle.await.unwrap();
}

#[tokio::test]
#[ignore = "requires live model server via AELITA_LIVE_BASE_URL / AELITA_LIVE_API_KEY / AELITA_LIVE_MODEL"]
async fn live_thinking_three_protocols_e2e() {
    let cfg = LiveConfig::from_env();
    let client = create_client(&ClientConfig {
        http1_only: true,
        timeout: Duration::from_secs(120),
        ..ClientConfig::default()
    })
    .unwrap();
    let max_out = MaxOutputTokens::try_new(2048).unwrap();

    for protocol in [
        ApiProtocol::OpenAiChatCompletions,
        ApiProtocol::AnthropicMessages,
        ApiProtocol::OpenAiResponses,
    ] {
        let proto_base = cfg.protocol_base_url(protocol);
        let provider = cfg.provider(protocol, &proto_base);
        let mut ctx = Context::new();
        ctx.push(user_item(
            "Calculate 17 * 23 step by step, then give the final integer.",
        ));
        let reasoning = match protocol {
            ApiProtocol::AnthropicMessages => {
                ReasoningConfig::budget(ThinkingBudget::try_new(1024).unwrap(), None)
            }
            ApiProtocol::OpenAiChatCompletions | ApiProtocol::OpenAiResponses => {
                ReasoningConfig::from_effort(ReasoningEffort::Medium, None)
            }
        };
        let inf = InferenceConfig::new(&cfg.model, max_out)
            .with_stream(true)
            .with_reasoning(reasoning);
        let ser_req = SerializationRequest::new(&ctx, &inf);
        let view = ser_req.view(protocol);
        let stream = query_stream(
            LlmTarget::for_protocol(
                protocol,
                RequestConfig {
                    client: &client,
                    provider: &provider,
                    decode: DecodeContext {
                        model_id: cfg.model.clone(),
                        reasoning_effort: ReasoningEffort::Medium,
                    },
                    stream_options: StreamOptions::enabled(),
                },
            ),
            &view,
        )
        .await
        .unwrap();
        let events: Vec<StreamEvent> = timeout(Duration::from_secs(120), stream.try_collect())
            .await
            .unwrap()
            .unwrap();

        let thinking_deltas = events
            .iter()
            .filter(|ev| matches!(ev, StreamEvent::Delta(DeltaEvent::ThinkingDelta(_))))
            .count();
        let thinking_block_pos = events.iter().position(|ev| {
            matches!(
                ev,
                StreamEvent::ContentBlock(cb) if matches!(&cb.block, ContentBlock::Thinking(_))
            )
        });
        let text_block_pos = events.iter().position(|ev| {
            matches!(
                ev,
                StreamEvent::ContentBlock(cb) if matches!(&cb.block, ContentBlock::Text(_))
            )
        });
        let msg_pos = events
            .iter()
            .position(|ev| matches!(ev, StreamEvent::Message(_)))
            .expect("expected StreamEvent::Message");
        let msg = match &events[msg_pos] {
            StreamEvent::Message(m) => m,
            other => panic!("[thinking {protocol:?}] expected Message, got {other:?}"),
        };
        let ans = assistant_text(msg);
        println!(
            "[thinking {protocol:?}] thinking_deltas={thinking_deltas} thinking_block_pos={thinking_block_pos:?} text_block_pos={text_block_pos:?} msg_pos={msg_pos} usage={:?} answer={ans:?}",
            msg.usage
        );
        assert!(
            thinking_deltas > 0,
            "[thinking {protocol:?}] expected ThinkingDelta events"
        );
        let tb_pos =
            thinking_block_pos.expect("expected real-time ContentBlock(Thinking) before Message");
        assert!(tb_pos < msg_pos);
        if let Some(txt_pos) = text_block_pos {
            assert!(tb_pos < txt_pos && txt_pos < msg_pos);
        }
        assert!(
            ans.contains("391"),
            "[thinking {protocol:?}] expected '391' in {ans:?}"
        );
    }
}
