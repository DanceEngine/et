#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

use std::fs;
use std::io::Error as IoError;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use aelita_protocol::anthropic::types::request::{
    ContextManagementConfig, ContextManagementEdit, CreateMessageRequest, ThreadParam,
};
use aelita_protocol::openai::responses::request::{
    BackgroundCompletionWindow, BackgroundOptions, CreateResponseRequest,
};
use aelita_protocol_serialization::{
    Context, InferenceConfig, MaxOutputTokens, ModelId, ReasoningConfig, ReasoningEffort,
    RequestMode, SerializationRequest,
};
use aelita_sampler::{
    ANTHROPIC_VERSION_2026_10_21, Annotation, AnthropicConfig, ApiProtocol, AuthScheme,
    CanonicalErrorKind, ClientConfig, ContentBlockType, CredentialSource, DecodeContext,
    DeltaEvent, Endpoint, EndpointUrl, HttpRequestSpec, LlmTarget, MaxRequestBytes,
    OpenAiChatConfig, OpenAiResponsesConfig, ProtocolDecodeContext, ProviderConfig, ProxyError,
    RequestConfig, RequestId, RequestOptions, ResponseMode, SamplerActor, SamplerActorConfig,
    SamplerRequest, SseError, SseStream, StopReason, StreamEvent, StreamOptions, TransportError,
    anthropic, create_client, openai_chat, openai_responses, parse_proxy, query_stream,
    query_unary,
};
use aelita_types::basic_types::ContentBlock;
use aelita_types::context::{ConversationItem, UserItem};
use aelita_types::id::{PromptId, Timestamp};
use aelita_types::prompt::Prompt;
use bytes::Bytes;
use futures::{StreamExt, TryStreamExt, stream};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio::time::timeout;

#[derive(Deserialize)]
struct RecordedCassette {
    name: String,
    status: u16,
    request: Value,
    response: Option<Value>,
    chunks: Option<Vec<Value>>,
}

fn load_recorded_cassettes() -> Vec<RecordedCassette> {
    let fixture_path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../aelita-protocol/tests/fixtures/openai_chat_recorded_cassettes.json");
    let raw = fs::read_to_string(&fixture_path)
        .unwrap_or_else(|err| panic!("failed to read fixture {}: {err}", fixture_path.display()));
    serde_json::from_str(&raw).expect("valid recorded cassette JSON")
}

fn find_cassette(name: &str) -> RecordedCassette {
    load_recorded_cassettes()
        .into_iter()
        .find(|c| c.name == name)
        .unwrap_or_else(|| panic!("recorded cassette `{name}` not found"))
}

struct CapturedRequest {
    request_line: String,
    headers_lower: Vec<(String, String)>,
    body: Vec<u8>,
}

async fn read_http_request(socket: &mut TcpStream) -> CapturedRequest {
    let mut raw = Vec::new();
    let mut buf = [0u8; 4096];
    let header_end = loop {
        let n = socket.read(&mut buf).await.unwrap();
        assert!(n > 0, "unexpected EOF while reading HTTP headers");
        raw.extend_from_slice(&buf[..n]);
        if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos;
        }
    };
    let header_text = String::from_utf8_lossy(&raw[..header_end]);
    let mut lines = header_text.lines();
    let request_line = lines.next().unwrap_or_default().to_owned();
    let mut headers_lower = Vec::new();
    let mut content_length = 0usize;
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            let lower = name.trim().to_ascii_lowercase();
            let val = value.trim().to_owned();
            if lower == "content-length" {
                content_length = val.parse().unwrap_or(0);
            }
            headers_lower.push((lower, val));
        }
    }
    let mut body = raw[(header_end + 4)..].to_vec();
    while body.len() < content_length {
        let n = socket.read(&mut buf).await.unwrap();
        assert!(n > 0, "unexpected EOF while reading HTTP body");
        body.extend_from_slice(&buf[..n]);
    }
    body.truncate(content_length);
    CapturedRequest {
        request_line,
        headers_lower,
        body,
    }
}

fn test_client() -> reqwest::Client {
    create_client(&ClientConfig {
        http1_only: true,
        timeout: Duration::from_secs(10),
        connect_timeout: Duration::from_secs(5),
        ..ClientConfig::default()
    })
    .unwrap()
}

fn test_decode(model: &str) -> DecodeContext {
    DecodeContext {
        model_id: ModelId::try_new(Arc::<str>::from(model)).unwrap(),
        reasoning_effort: ReasoningEffort::None,
    }
}

// 从仓内调研文档提取完整 HTTP 示例，和录制请求共用实际发送所用的公开构造入口。
fn documented_body(file: &str, path: &str) -> Value {
    let reference = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../Doc/References")
        .join(file);
    let doc = fs::read_to_string(&reference)
        .unwrap_or_else(|err| panic!("failed to read {}: {err}", reference.display()));
    let request = doc.split_once(&format!("POST {path} HTTP/1.1")).unwrap().1;
    let block = request.split_once("```").unwrap().0;
    let json = block.get(block.find('{').unwrap()..).unwrap();
    serde_json::from_str(json).unwrap()
}

fn request_json(request: &reqwest::Request) -> Value {
    serde_json::from_slice(request.body().unwrap().as_bytes().unwrap()).unwrap()
}

// 将调研请求中的用户输入通过实际会话和序列化入口发送给构建器。
fn documented_user(text: &Value) -> ConversationItem {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
    ConversationItem::User(UserItem::from_prompt(Prompt::user_text(
        PromptId::now_v7(),
        Timestamp::from(i64::try_from(now.as_millis()).unwrap()),
        text.as_str().unwrap(),
    )))
}

#[test]
fn outbound_chat_recordings_preserve_tools_and_select_transport() {
    let client = test_client();
    let provider = ProviderConfig {
        base_url: "https://api.openai.com/v1/",
        auth: aelita_sampler::Auth::None,
        extra_headers: None,
        timeout: None,
    };
    let recorded = find_cassette("deprecated_functions_and_function_call").request;
    let target = LlmTarget::for_protocol(
        ApiProtocol::OpenAiChatCompletions,
        RequestConfig {
            client: &client,
            provider: &provider,
            decode: test_decode(recorded["model"].as_str().unwrap()),
            stream_options: StreamOptions::enabled(),
        },
    );
    let (http, _) = target
        .build_request(ResponseMode::SseStream, &recorded)
        .unwrap();
    assert_eq!(http.method(), reqwest::Method::POST);
    assert_eq!(
        http.url().as_str(),
        "https://api.openai.com/v1/chat/completions"
    );
    assert_eq!(http.headers()["accept"], "text/event-stream");
    let mut sent = request_json(&http);
    assert_eq!(
        sent.as_object_mut().unwrap().remove("stream"),
        Some(Value::Bool(true))
    );
    assert_eq!(sent, recorded);

    // 保留单候选语义，去掉新模型拒绝的显式 n。非流式入口不能带 SSE 选项。
    let mut stream = find_cassette("annotations_stream").request;
    let (http, _) = target
        .build_request(ResponseMode::SseStream, &stream)
        .unwrap();
    assert_eq!(request_json(&http), stream);
    assert!(
        target
            .build_request(ResponseMode::UnaryBytes, &stream)
            .is_err()
    );
    stream["n"] = Value::from(1);
    stream["stream"] = Value::Bool(false);
    let (http, _) = target
        .build_request(ResponseMode::UnaryBytes, &stream)
        .unwrap();
    let sent = request_json(&http);
    assert!(sent.get("n").is_none() && sent.get("stream_options").is_none());
    assert_eq!(sent["messages"], stream["messages"]);
    stream["n"] = Value::from(2);
    assert!(
        target
            .build_request(ResponseMode::UnaryBytes, &stream)
            .is_err()
    );
}

#[tokio::test]
async fn outbound_actor_checks_final_size_before_requesting_credentials() {
    let recorded = find_cassette("deprecated_functions_and_function_call").request;
    let bytes = serde_json::to_vec(&recorded).unwrap();
    let limit = bytes.len() as u64;
    let model = test_decode(recorded["model"].as_str().unwrap()).model_id;
    let mut options = RequestOptions::for_protocol(ProtocolDecodeContext::new(
        ApiProtocol::OpenAiChatCompletions,
        model,
        ReasoningEffort::None,
    ));
    options.max_request_bytes = Some(MaxRequestBytes::try_new(limit).unwrap());
    let (credentials, mut fetches) = mpsc::channel(1);
    let endpoint = Endpoint::new(
        EndpointUrl::try_new("https://api.openai.com/v1".to_owned()).unwrap(),
        AuthScheme::Bearer,
        CredentialSource::Dynamic(credentials),
    );
    let (tx, mut rx) = mpsc::channel(1);
    let request = SamplerRequest::with_options(
        RequestId::now_v7(),
        Arc::new(endpoint),
        HttpRequestSpec {
            path: "/chat/completions".to_owned(),
            headers: Vec::new(),
            body: bytes.into(),
        },
        tx,
        options,
    );
    let (mail, handle) = SamplerActor::spawn(SamplerActorConfig::default());
    mail.submit(request).await.unwrap();
    let failure = timeout(Duration::from_secs(5), rx.recv())
        .await
        .unwrap()
        .unwrap()
        .outcome
        .unwrap_err();
    mail.shutdown().await.unwrap();
    handle.await.unwrap();
    assert!(fetches.recv().await.is_none());
    let TransportError::RequestTooLarge {
        actual_bytes,
        max_bytes,
    } = failure.error
    else {
        panic!("unexpected error: {:?}", failure.error);
    };
    assert_eq!(max_bytes, limit);
    assert_eq!(actual_bytes, limit + br#","stream":true"#.len() as u64);
}

#[test]
fn outbound_messages_native_headers_version_and_prewarm() {
    let body = documented_body(
        "Anthropic/Anthropic_Messages_API调研_2026-12-11.md",
        "/v1/messages",
    );
    let mut native: CreateMessageRequest = serde_json::from_value(body).unwrap();
    let client = test_client();
    let provider = ProviderConfig {
        base_url: "https://api.anthropic.com/v1/",
        auth: aelita_sampler::Auth::None,
        extra_headers: Some(&[
            ("Anthropic-Beta", "task-budgets-2026-03-13"),
            (
                "anthropic-beta",
                "inline-tools-2026-09-15, task-budgets-2026-03-13",
            ),
        ]),
        timeout: None,
    };
    let target = LlmTarget::Anthropic(AnthropicConfig {
        request: RequestConfig {
            client: &client,
            provider: &provider,
            decode: test_decode(&native.model),
            stream_options: StreamOptions::disabled(),
        },
        api_version: ANTHROPIC_VERSION_2026_10_21,
        beta_features: Some(&["task-budgets-2026-03-13"]),
        user_agent: aelita_sampler::DEFAULT_USER_AGENT,
    });
    native.betas = Some(vec![
        "compact-2026-09-04".to_owned(),
        "prompt-caching-2024-07-31".to_owned(),
    ]);
    native.thread = Some(ThreadParam::Create);
    let (http, _) = target
        .build_request(ResponseMode::UnaryBytes, &native)
        .unwrap();
    assert_eq!(http.url().as_str(), "https://api.anthropic.com/v1/messages");
    assert_eq!(
        http.headers()["anthropic-version"],
        ANTHROPIC_VERSION_2026_10_21
    );
    assert_eq!(
        http.headers()["anthropic-beta"],
        "task-budgets-2026-03-13,inline-tools-2026-09-15,compact-2026-09-04,message-threads-2026-08-12"
    );
    let mut expected = serde_json::to_value(&native).unwrap();
    expected.as_object_mut().unwrap().remove("betas");
    assert_eq!(request_json(&http), expected);

    // 取录制请求中的实际温度值，核实新版在发送之前拒绝旧采样参数。
    let legacy = find_cassette("extra_params_seed_max_tokens_text_format").request;
    expected["temperature"] = legacy["temperature"].clone();
    assert!(
        target
            .build_request(ResponseMode::UnaryBytes, &expected)
            .is_err()
    );
    // 续轮使用调研文档中的响应 ID。上一轮的 system 和 tools 必须一起省略。
    native.thread = Some(ThreadParam::Continue {
        previous_message_id: "msg_01HCDu5LRGeP2o7s2xGmxyx8".to_owned(),
    });
    assert!(
        target
            .build_request(ResponseMode::UnaryBytes, &native)
            .is_err()
    );
    native.system = None;
    native.tools = None;
    native.tool_choice = None;
    let (http, _) = target
        .build_request(ResponseMode::UnaryBytes, &native)
        .unwrap();
    let mut continuation = request_json(&http);
    assert!(continuation.get("tools").is_none());
    continuation["tools"] = Value::Null;
    assert!(
        target
            .build_request(ResponseMode::UnaryBytes, &continuation)
            .is_err()
    );
    native.thread = None;
    native.max_tokens = 0;
    native.stream = None;
    let (http, _) = target
        .build_request(ResponseMode::UnaryBytes, &native)
        .unwrap();
    assert_eq!(request_json(&http)["max_tokens"], 0);
    assert!(
        target
            .build_request(ResponseMode::SseStream, &native)
            .is_err()
    );
}

#[test]
fn outbound_messages_separates_on_demand_and_threshold_compaction() {
    let body = documented_body(
        "Anthropic/Anthropic_Messages_API调研_2026-12-11.md",
        "/v1/messages",
    );
    let history = [documented_user(&body["messages"][0]["content"][0]["text"])];
    let native: CreateMessageRequest = serde_json::from_value(body).unwrap();
    let client = test_client();
    let provider = ProviderConfig {
        base_url: "https://api.anthropic.com",
        auth: aelita_sampler::Auth::None,
        extra_headers: None,
        timeout: None,
    };
    let protocol = ApiProtocol::AnthropicMessages;
    let model = ModelId::try_new(Arc::<str>::from(native.model)).unwrap();
    let config = InferenceConfig::new(&model, MaxOutputTokens::try_new(native.max_tokens).unwrap())
        .with_stream(false);
    let target = LlmTarget::for_protocol(
        protocol,
        RequestConfig {
            client: &client,
            provider: &provider,
            decode: DecodeContext {
                model_id: model.clone(),
                reasoning_effort: ReasoningEffort::None,
            },
            stream_options: StreamOptions::disabled(),
        },
    );
    let compact =
        SerializationRequest::from_items(&history, &config).with_mode(RequestMode::Compact);
    let (http, _) = target
        .build_request(ResponseMode::UnaryBytes, &compact.view(protocol))
        .unwrap();
    assert_eq!(http.headers()["anthropic-beta"], "compact-2026-09-04");
    let mut request: CreateMessageRequest = serde_json::from_value(request_json(&http)).unwrap();
    assert!(request.compaction.is_some());
    request.context_management = Some(ContextManagementConfig {
        edits: Some(vec![ContextManagementEdit::Compact20260112 {
            instructions: None,
            pause_after_compaction: Some(true),
            trigger: None,
        }]),
    });
    assert!(
        target
            .build_request(ResponseMode::UnaryBytes, &request)
            .is_err()
    );
    request.compaction = None;
    let (threshold, _) = target
        .build_request(ResponseMode::UnaryBytes, &request)
        .unwrap();
    assert_eq!(threshold.headers()["anthropic-beta"], "compact-2026-01-12");
}

#[test]
fn outbound_responses_keep_deployment_query_cache_and_replay_controls() {
    let body = documented_body(
        "openai/OpenAI_Responses_API调研_2026-12-11.md",
        "/v1/responses",
    );
    let client = test_client();
    let provider = ProviderConfig {
        base_url: "https://api.openai.com/v1?api-version=2025-04-01-preview",
        auth: aelita_sampler::Auth::None,
        extra_headers: None,
        timeout: None,
    };
    let target = LlmTarget::for_protocol(
        ApiProtocol::OpenAiResponses,
        RequestConfig {
            client: &client,
            provider: &provider,
            decode: test_decode(body["model"].as_str().unwrap()),
            stream_options: StreamOptions::enabled(),
        },
    );
    let (http, _) = target
        .build_request(ResponseMode::SseStream, &body)
        .unwrap();
    assert_eq!(http.url().path(), "/v1/responses");
    assert_eq!(http.url().query(), Some("api-version=2025-04-01-preview"));
    assert_eq!(request_json(&http), body);
    let mut native: CreateResponseRequest = serde_json::from_value(body.clone()).unwrap();
    native.background = Some(true);
    native.background_options = Some(BackgroundOptions {
        completion_window: Some(BackgroundCompletionWindow::Hours2),
        continuation_id: None,
    });
    assert!(
        target
            .build_request(ResponseMode::SseStream, &native)
            .is_err()
    );
    native.stream = Some(false);
    let (background, _) = target
        .build_request(ResponseMode::UnaryBytes, &native)
        .unwrap();
    assert_eq!(
        request_json(&background)["background_options"]["completion_window"],
        "2h"
    );
    native.background = Some(false);
    assert!(
        target
            .build_request(ResponseMode::UnaryBytes, &native)
            .is_err()
    );

    // 在正式序列化器生成的触发项之后追加下一轮输入，构建器应拒绝该顺序。
    let history = [documented_user(&body["input"][1]["content"][0]["text"])];
    let model = test_decode(native.model.as_deref().unwrap()).model_id;
    let limit = MaxOutputTokens::try_new(native.max_output_tokens.unwrap()).unwrap();
    let config = InferenceConfig::new(&model, limit).with_stream(true);
    let compact =
        SerializationRequest::from_items(&history, &config).with_mode(RequestMode::CompactTrigger);
    let (trigger, _) = target
        .build_request(
            ResponseMode::SseStream,
            &compact.view(ApiProtocol::OpenAiResponses),
        )
        .unwrap();
    let mut continued = request_json(&trigger);
    let input = continued["input"].as_array_mut().unwrap();
    assert_eq!(input.last().unwrap()["type"], "compaction_trigger");
    input.push(body["input"][1].clone());
    assert!(
        target
            .build_request(ResponseMode::SseStream, &continued)
            .is_err()
    );

    let mut mixed = body;
    mixed["stream_options"] = find_cassette("annotations_stream").request["stream_options"].take();
    assert!(
        target
            .build_request(ResponseMode::SseStream, &mixed)
            .is_err()
    );
}

async fn spawn_single_response_server(
    status_line: &'static str,
    extra_headers: &'static str,
    body_chunks: Vec<Vec<u8>>,
) -> (String, JoinHandle<CapturedRequest>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let req = read_http_request(&mut socket).await;
        let head = format!("HTTP/1.1 {status_line}\r\n{extra_headers}Connection: close\r\n\r\n");
        socket.write_all(head.as_bytes()).await.unwrap();
        for chunk in body_chunks {
            socket.write_all(&chunk).await.unwrap();
            socket.flush().await.unwrap();
        }
        socket.shutdown().await.unwrap();
        req
    });
    (format!("http://{addr}"), handle)
}

#[tokio::test]
async fn openai_chat_recorded_annotations_stream_and_delta_toggle() {
    let cassette = find_cassette("annotations_stream");
    let chunks = cassette.chunks.expect("streaming cassette chunks");
    let mut sse_chunks: Vec<Vec<u8>> = chunks
        .iter()
        .map(|chunk| format!("data: {}\n\n", serde_json::to_string(chunk).unwrap()).into_bytes())
        .collect();
    sse_chunks.push(b"data: [DONE]\n\n".to_vec());

    // 1. With emit_deltas = true
    let (base_url, server) = spawn_single_response_server(
        "200 OK",
        "Content-Type: text/event-stream\r\nX-Grok-Context-Window: 128000\r\nX-Models-Etag: etag-v1\r\n",
        sse_chunks.clone(),
    )
    .await;

    let client = test_client();
    let provider = ProviderConfig::bearer(&base_url, "sk-test-key");
    let stream = openai_chat::stream(
        OpenAiChatConfig {
            request: RequestConfig {
                client: &client,
                provider: &provider,
                decode: test_decode("gpt-5-search-api"),
                stream_options: StreamOptions::enabled(),
            },
            reasoning_deltas_cumulative: false,
            user_agent: "aelita-test/0.1",
        },
        &cassette.request,
    )
    .await
    .unwrap();

    let events: Vec<StreamEvent> = timeout(Duration::from_secs(5), stream.try_collect())
        .await
        .unwrap()
        .unwrap();
    let captured = server.await.unwrap();
    assert!(captured.request_line.starts_with("POST /chat/completions "));
    assert!(
        captured
            .headers_lower
            .iter()
            .any(|(k, v)| k == "authorization" && v == "Bearer sk-test-key")
    );

    assert!(matches!(
        events.first(),
        Some(StreamEvent::StreamStarted(_))
    ));
    assert!(matches!(events.last(), Some(StreamEvent::StreamEnded(_))));
    assert!(events.iter().any(|ev| match ev {
        StreamEvent::ModelMetadata(meta) => {
            meta.context_window == Some(128_000) && meta.models_etag.as_deref() == Some("etag-v1")
        }
        _ => false,
    }));
    assert!(events.iter().any(|ev| match ev {
        StreamEvent::ModelMetadata(meta) => {
            meta.model_id.as_ref().map(|m| m.as_str()) == Some("gpt-5-search-api-2025-10-14")
        }
        _ => false,
    }));
    assert_eq!(
        events
            .iter()
            .filter(|ev| matches!(ev, StreamEvent::FirstToken(_)))
            .count(),
        1
    );
    assert!(events.iter().any(|ev| matches!(
        ev,
        StreamEvent::Delta(DeltaEvent::AnnotationDelta(Annotation::UrlCitation(cit)))
            if cit.url.contains("github.com/pydantic/pydantic-ai")
    )));

    let mut completed_msg = None;
    for ev in &events {
        if let StreamEvent::Message(msg) = ev {
            completed_msg = Some(msg);
        }
    }
    let msg = completed_msg.expect("StreamEvent::Message must be emitted");
    assert!(msg.complete);
    assert_eq!(msg.stop_reason, Some(StopReason::EndTurn));
    let usage = msg.usage.expect("usage reported in trailing chunk");
    assert_eq!(usage.prompt_tokens, 16_545);
    assert_eq!(usage.completion_tokens, 84);
    assert_eq!(usage.total_tokens, 16_629);
    assert_eq!(msg.messages.len(), 1);
    assert!(
        msg.messages[0]
            .text_content()
            .contains("github.com/pydantic/pydantic-ai")
    );

    // 2. With emit_deltas = false -> zero DeltaEvent, lifecycle + FirstToken + Complete still emitted
    let (base_url2, server2) =
        spawn_single_response_server("200 OK", "Content-Type: text/event-stream\r\n", sse_chunks)
            .await;
    let provider2 = ProviderConfig::bearer(&base_url2, "sk-test-key");
    let stream2 = query_stream(
        LlmTarget::for_protocol(
            ApiProtocol::OpenAiChatCompletions,
            RequestConfig {
                client: &client,
                provider: &provider2,
                decode: test_decode("gpt-5-search-api"),
                stream_options: StreamOptions::disabled(),
            },
        ),
        &cassette.request,
    )
    .await
    .unwrap();
    let events2: Vec<StreamEvent> = timeout(Duration::from_secs(5), stream2.try_collect())
        .await
        .unwrap()
        .unwrap();
    let _ = server2.await.unwrap();

    assert!(
        !events2.iter().any(|ev| matches!(ev, StreamEvent::Delta(_))),
        "emit_deltas = false must suppress all DeltaEvent variants"
    );
    assert!(
        events2
            .iter()
            .any(|ev| matches!(ev, StreamEvent::StreamStarted(_)))
    );
    assert!(
        events2
            .iter()
            .any(|ev| matches!(ev, StreamEvent::FirstToken(_)))
    );
    assert!(
        events2
            .iter()
            .any(|ev| matches!(ev, StreamEvent::ContentBlock(_)))
    );
    assert!(
        events2
            .iter()
            .any(|ev| matches!(ev, StreamEvent::Message(_)))
    );
    assert!(
        events2
            .iter()
            .any(|ev| matches!(ev, StreamEvent::StreamEnded(_)))
    );
}

#[tokio::test]
async fn openai_chat_recorded_unary_and_refusal_and_http_error() {
    let client = test_client();

    // 1. Unary tool call cassette (`allowed_tools_turn0`)
    let tools_cassette = find_cassette("allowed_tools_turn0");
    let tools_body = serde_json::to_vec(&tools_cassette.response.unwrap()).unwrap();
    let (base_url, server) = spawn_single_response_server(
        "200 OK",
        "Content-Type: application/json\r\n",
        vec![tools_body],
    )
    .await;
    let provider = ProviderConfig::bearer(&base_url, "sk-test");
    let unary = query_unary(
        LlmTarget::for_protocol(
            ApiProtocol::OpenAiChatCompletions,
            RequestConfig {
                client: &client,
                provider: &provider,
                decode: test_decode("gpt-5"),
                stream_options: StreamOptions::disabled(),
            },
        ),
        &tools_cassette.request,
    )
    .await
    .unwrap();
    let _ = server.await.unwrap();
    assert_eq!(unary.started.status.into_inner(), 200);
    assert_eq!(unary.message.stop_reason, Some(StopReason::ToolUse));
    assert_eq!(unary.message.messages.len(), 1);
    let tool_calls: Vec<_> = unary.message.messages[0].tool_uses().collect();
    assert_eq!(tool_calls.len(), 1);
    assert_eq!(tool_calls[0].name.as_str(), "get_weather");

    // 2. Streaming refusal cassette (`refusal_stream`)
    let refusal_cassette = find_cassette("refusal_stream");
    let mut refusal_sse: Vec<Vec<u8>> = refusal_cassette
        .chunks
        .unwrap()
        .iter()
        .map(|c| format!("data: {}\n\n", serde_json::to_string(c).unwrap()).into_bytes())
        .collect();
    refusal_sse.push(b"data: [DONE]\n\n".to_vec());
    let (refusal_url, refusal_server) =
        spawn_single_response_server("200 OK", "Content-Type: text/event-stream\r\n", refusal_sse)
            .await;
    let refusal_provider = ProviderConfig::bearer(&refusal_url, "sk-test");
    let refusal_req = json!({
        "model": "gpt-4o",
        "messages": [{"role": "user", "content": "refusal probe"}],
        "stream": true
    });
    let refusal_stream = openai_chat::stream(
        OpenAiChatConfig {
            request: RequestConfig {
                client: &client,
                provider: &refusal_provider,
                decode: test_decode("gpt-4o"),
                stream_options: StreamOptions::enabled(),
            },
            reasoning_deltas_cumulative: false,
            user_agent: "aelita-test/0.1",
        },
        &refusal_req,
    )
    .await
    .unwrap();
    let refusal_events: Vec<StreamEvent> = refusal_stream.try_collect().await.unwrap();
    let _ = refusal_server.await.unwrap();
    assert!(
        refusal_events
            .iter()
            .any(|ev| matches!(ev, StreamEvent::Delta(DeltaEvent::RefusalDelta(_))))
    );
    let refusal_msg = refusal_events
        .iter()
        .find_map(|ev| match ev {
            StreamEvent::Message(msg) => Some(msg),
            _ => None,
        })
        .unwrap();
    assert!(refusal_msg.messages[0].refusals().next().is_some());

    // 3. Recorded HTTP 400 rejection (`service_tier_ultrafast_rejected_400`)
    let err_cassette = find_cassette("service_tier_ultrafast_rejected_400");
    assert_eq!(err_cassette.status, 400);
    let err_body = serde_json::to_vec(&err_cassette.response.unwrap()).unwrap();
    let (err_url, err_server) = spawn_single_response_server(
        "400 Bad Request",
        "Content-Type: application/json\r\n",
        vec![err_body],
    )
    .await;
    let err_provider = ProviderConfig::bearer(&err_url, "sk-test");
    let err = openai_chat::complete(
        OpenAiChatConfig {
            request: RequestConfig {
                client: &client,
                provider: &err_provider,
                decode: test_decode("gpt-5"),
                stream_options: StreamOptions::disabled(),
            },
            reasoning_deltas_cumulative: false,
            user_agent: "aelita-test/0.1",
        },
        &err_cassette.request,
    )
    .await
    .unwrap_err();
    let _ = err_server.await.unwrap();
    assert!(matches!(
        err,
        TransportError::HttpStatus { status, .. } if status.into_inner() == 400
    ));
    assert_eq!(err.canonical_kind(), CanonicalErrorKind::BadRequest);
    assert!(!err.is_retryable());

    // 4. Reject multi-choice request `n = 2` before hitting network
    let bad_n_err = openai_chat::stream(
        OpenAiChatConfig {
            request: RequestConfig {
                client: &client,
                provider: &err_provider,
                decode: test_decode("gpt-5"),
                stream_options: StreamOptions::disabled(),
            },
            reasoning_deltas_cumulative: false,
            user_agent: "aelita-test/0.1",
        },
        &json!({"model": "gpt-5", "messages": [], "n": 2, "stream": true}),
    )
    .await
    .err()
    .expect("n = 2 must be rejected");
    assert!(matches!(bad_n_err, TransportError::InvalidRequest { .. }));
}

#[tokio::test]
async fn anthropic_real_stream_realtime_tool_call_and_effort_beta_and_unary() {
    let client = test_client();

    // Real Anthropic SSE frames (sourced from modules/aelita-protocol/tests/lossless_real_responses_tests.rs)
    let sse_frames = vec![
        concat!(
            "event: message_start\n",
            "data: {\"type\":\"message_start\",\"message\":{\"model\":\"claude-opus-4-8\",\"id\":\"msg_012foMGXNQ1eqhaq3QvA5dY6\",\"type\":\"message\",\"role\":\"assistant\",\"content\":[],\"stop_reason\":null,\"stop_sequence\":null,\"usage\":{\"input_tokens\":415,\"cache_creation_input_tokens\":0,\"cache_read_input_tokens\":0,\"output_tokens\":5}}}\n\n"
        )
        .as_bytes()
        .to_vec(),
        concat!(
            "event: content_block_start\n",
            "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"thinking\",\"thinking\":\"\",\"signature\":\"\"}}\n\n",
            "event: ping\n",
            "data: {\"type\":\"ping\"}\n\n",
            "event: content_block_delta\n",
            "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"thinking_delta\",\"thinking\":\"Step 1\"}}\n\n",
            "event: content_block_delta\n",
            "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"signature_delta\",\"signature\":\"sig123\"}}\n\n",
            "event: content_block_stop\n",
            "data: {\"type\":\"content_block_stop\",\"index\":0}\n\n"
        )
        .as_bytes()
        .to_vec(),
        concat!(
            "event: content_block_start\n",
            "data: {\"type\":\"content_block_start\",\"index\":1,\"content_block\":{\"type\":\"tool_use\",\"id\":\"toolu_011LF2VkWpAfJnTKJcmh1PNf\",\"name\":\"test_tool\",\"input\":{}}}\n\n",
            "event: content_block_delta\n",
            "data: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"value\\\": \\\"test\\\"}\"}}\n\n",
            "event: content_block_stop\n",
            "data: {\"type\":\"content_block_stop\",\"index\":1}\n\n"
        )
        .as_bytes()
        .to_vec(),
        concat!(
            "event: message_delta\n",
            "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"tool_use\",\"stop_sequence\":null},\"usage\":{\"input_tokens\":415,\"output_tokens\":76,\"output_tokens_details\":{\"thinking_tokens\":20}}}\n\n",
            "event: message_stop\n",
            "data: {\"type\":\"message_stop\"}\n\n"
        )
        .as_bytes()
        .to_vec(),
    ];

    let (base_url, server) =
        spawn_single_response_server("200 OK", "Content-Type: text/event-stream\r\n", sse_frames)
            .await;

    let provider = ProviderConfig::x_api_key(&base_url, "sk-ant-test");
    // Pass emit_deltas = false and verify real-time CompleteEvent::ToolCall STILL fires before Message!
    let stream = anthropic::stream(
        AnthropicConfig {
            request: RequestConfig {
                client: &client,
                provider: &provider,
                decode: test_decode("claude-opus-4-8"),
                stream_options: StreamOptions::disabled(),
            },
            api_version: "2023-06-01",
            beta_features: Some(&["interleaved-thinking-2025-05-14"]),
            user_agent: "aelita-test/0.1",
        },
        &json!({
            "model": "claude-opus-4-8",
            "max_tokens": 1024,
            "stream": true,
            "output_config": {"effort": "high"},
            "messages": [{"role": "user", "content": "run test_tool"}]
        }),
    )
    .await
    .unwrap();

    let events: Vec<StreamEvent> = stream.try_collect().await.unwrap();
    let captured = server.await.unwrap();
    assert!(captured.request_line.starts_with("POST /v1/messages "));
    assert!(
        captured
            .headers_lower
            .iter()
            .any(|(k, v)| k == "x-api-key" && v == "sk-ant-test")
    );
    assert!(captured.headers_lower.iter().any(|(k, v)| {
        k == "anthropic-beta"
            && v.contains("interleaved-thinking-2025-05-14")
            && v.contains("effort-2025-11-24")
    }));

    assert!(!events.iter().any(|ev| matches!(ev, StreamEvent::Delta(_))));
    let thinking_idx = events
        .iter()
        .position(|ev| {
            matches!(
                ev,
                StreamEvent::ContentBlock(cb)
                    if cb.index == 0
                        && matches!(&cb.block, ContentBlock::Thinking(t) if t.as_str() == "Step 1")
            )
        })
        .expect("real-time StreamEvent::ContentBlock(Thinking) must fire");
    let tool_idx = events
        .iter()
        .position(|ev| {
            matches!(
                ev,
                StreamEvent::ContentBlock(cb)
                    if cb.index == 1
                        && matches!(
                            &cb.block,
                            ContentBlock::ToolUse(tu)
                                if tu.id.as_str() == "toolu_011LF2VkWpAfJnTKJcmh1PNf"
                                    && tu.name.as_str() == "test_tool"
                                    && tu.input.as_value()["value"] == "test"
                        )
            )
        })
        .expect(
            "real-time StreamEvent::ContentBlock(ToolUse) must fire even with emit_deltas = false",
        );
    let msg_idx = events
        .iter()
        .position(|ev| matches!(ev, StreamEvent::Message(_)))
        .expect("StreamEvent::Message must fire");
    assert!(thinking_idx < tool_idx);
    assert!(
        tool_idx < msg_idx,
        "StreamEvent::ContentBlock must arrive before StreamEvent::Message"
    );

    let completed = match &events[msg_idx] {
        StreamEvent::Message(m) => m,
        other => panic!("expected StreamEvent::Message, got {other:?}"),
    };
    assert!(completed.complete);
    assert_eq!(completed.stop_reason, Some(StopReason::ToolUse));
    assert_eq!(
        completed.id.as_ref().map(|id| id.as_str()),
        Some("msg_012foMGXNQ1eqhaq3QvA5dY6")
    );
    let usage = completed.usage.unwrap();
    assert_eq!(usage.prompt_tokens, 415);
    assert_eq!(usage.completion_tokens, 76);
    assert_eq!(usage.reasoning_tokens, 20);
    assert!(completed.messages[0].content.iter().any(|b| matches!(
        b,
        ContentBlock::Thinking(t) if t.as_str() == "Step 1" && t.signature.as_deref() == Some("sig123")
    )));

    // Unary Anthropic response (real payload from lossless_real_responses_tests.rs)
    let unary_json = br#"{
      "model": "claude-opus-4-8",
      "id": "msg_012foMGXNQ1eqhaq3QvA5dY6",
      "type": "message",
      "role": "assistant",
      "content": [
        {
          "type": "text",
          "text": "I'll use the test_tool with the value \"test\" as requested, then provide a final response."
        },
        {
          "type": "tool_use",
          "id": "toolu_011LF2VkWpAfJnTKJcmh1PNf",
          "name": "test_tool",
          "input": {"value": "test"}
        }
      ],
      "stop_reason": "tool_use",
      "stop_sequence": null,
      "usage": {
        "input_tokens": 415,
        "cache_creation_input_tokens": 0,
        "cache_read_input_tokens": 0,
        "output_tokens": 76
      }
    }"#
    .to_vec();
    let (u_url, u_server) = spawn_single_response_server(
        "200 OK",
        "Content-Type: application/json\r\n",
        vec![unary_json],
    )
    .await;
    let u_provider = ProviderConfig::x_api_key(&u_url, "sk-ant-test");
    let unary = query_unary(
        LlmTarget::for_protocol(
            ApiProtocol::AnthropicMessages,
            RequestConfig {
                client: &client,
                provider: &u_provider,
                decode: test_decode("claude-opus-4-8"),
                stream_options: StreamOptions::disabled(),
            },
        ),
        &json!({"model": "claude-opus-4-8", "max_tokens": 256, "messages": []}),
    )
    .await
    .unwrap();
    let _ = u_server.await.unwrap();
    assert_eq!(unary.message.stop_reason, Some(StopReason::ToolUse));
    assert_eq!(unary.message.messages[0].tool_uses().count(), 1);
}

#[tokio::test]
async fn openai_responses_real_stream_and_realtime_tool_call_and_serialization_view() {
    let client = test_client();

    // Real OpenAI Responses SSE sequence (reasoning + function_call + text + completed)
    let sse_frames = vec![
        b"event: response.created\ndata: {\"response\":{\"id\":\"resp_reason_1\",\"object\":\"response\",\"created_at\":1723031666,\"model\":\"o3\",\"output\":[],\"output_text\":\"\",\"error\":null,\"incomplete_details\":null,\"instructions\":null,\"metadata\":{\"system_fingerprint\":\"fp_o3_real\"},\"parallel_tool_calls\":false,\"temperature\":null,\"tools\":[],\"top_p\":null,\"status\":\"in_progress\",\"usage\":{\"input_tokens\":0,\"input_tokens_details\":{\"cached_tokens\":0},\"output_tokens\":0,\"output_tokens_details\":{\"reasoning_tokens\":0},\"total_tokens\":0}},\"sequence_number\":0,\"type\":\"response.created\"}\n\n".to_vec(),
        b"event: response.output_item.added\ndata: {\"item\":{\"id\":\"r1\",\"type\":\"reasoning\",\"summary\":[],\"status\":\"in_progress\"},\"output_index\":0,\"sequence_number\":1,\"type\":\"response.output_item.added\"}\n\n".to_vec(),
        b"event: response.reasoning_text.delta\ndata: {\"content_index\":0,\"delta\":\"Chain: Step 1. \",\"item_id\":\"r1\",\"output_index\":0,\"sequence_number\":2,\"type\":\"response.reasoning_text.delta\"}\n\n".to_vec(),
        b"event: response.output_item.done\ndata: {\"item\":{\"id\":\"r1\",\"type\":\"reasoning\",\"summary\":[],\"status\":\"completed\",\"encrypted_content\":\"enc_blob_1\",\"content\":[{\"type\":\"reasoning_text\",\"text\":\"Chain: Step 1. Step 2.\"}]},\"output_index\":0,\"sequence_number\":3,\"type\":\"response.output_item.done\"}\n\n".to_vec(),
        b"event: response.output_item.added\ndata: {\"item\":{\"id\":\"fc_1\",\"type\":\"function_call\",\"call_id\":\"call_o3_1\",\"name\":\"lookup\",\"arguments\":\"\"},\"output_index\":1,\"sequence_number\":4,\"type\":\"response.output_item.added\"}\n\n".to_vec(),
        b"event: response.function_call_arguments.delta\ndata: {\"item_id\":\"fc_1\",\"output_index\":1,\"delta\":\"{\\\"q\\\":\\\"rust\\\"}\",\"sequence_number\":5,\"type\":\"response.function_call_arguments.delta\"}\n\n".to_vec(),
        b"event: response.output_item.done\ndata: {\"item\":{\"id\":\"fc_1\",\"type\":\"function_call\",\"call_id\":\"call_o3_1\",\"name\":\"lookup\",\"arguments\":\"{\\\"q\\\":\\\"rust\\\"}\",\"status\":\"completed\"},\"output_index\":1,\"sequence_number\":6,\"type\":\"response.output_item.done\"}\n\n".to_vec(),
        b"event: response.completed\ndata: {\"response\":{\"id\":\"resp_reason_1\",\"object\":\"response\",\"created_at\":1723031666,\"model\":\"o3\",\"output\":[{\"id\":\"r1\",\"type\":\"reasoning\",\"summary\":[],\"status\":\"completed\",\"content\":[{\"type\":\"reasoning_text\",\"text\":\"Chain: Step 1. Step 2.\"}]},{\"id\":\"fc_1\",\"type\":\"function_call\",\"call_id\":\"call_o3_1\",\"name\":\"lookup\",\"arguments\":\"{\\\"q\\\":\\\"rust\\\"}\",\"status\":\"completed\"}],\"output_text\":\"\",\"error\":null,\"incomplete_details\":null,\"instructions\":null,\"metadata\":{\"system_fingerprint\":\"fp_o3_real\"},\"parallel_tool_calls\":false,\"temperature\":null,\"tools\":[],\"top_p\":null,\"status\":\"completed\",\"usage\":{\"input_tokens\":100,\"input_tokens_details\":{\"cached_tokens\":20},\"output_tokens\":16,\"output_tokens_details\":{\"reasoning_tokens\":6},\"total_tokens\":116}},\"sequence_number\":7,\"type\":\"response.completed\"}\n\n".to_vec(),
    ];

    let (base_url, server) =
        spawn_single_response_server("200 OK", "Content-Type: text/event-stream\r\n", sse_frames)
            .await;

    // Directly serialize zero-copy ProtocolRequestView from frozen aelita-protocol-serialization!
    let mut ctx = Context::new();
    ctx.push(ConversationItem::User(UserItem::from_prompt(
        Prompt::user_text(
            PromptId::now_v7(),
            Timestamp::from(1_700_000_000_000),
            "Inspect rust docs.",
        ),
    )));
    let model = ModelId::try_new(Arc::<str>::from("o3")).unwrap();
    let max_out = MaxOutputTokens::try_new(512).unwrap();
    let inf = InferenceConfig::new(&model, max_out)
        .with_stream(true)
        .with_reasoning(ReasoningConfig::Disabled);
    let ser_req = SerializationRequest::new(&ctx, &inf);
    let view = ser_req.view(ApiProtocol::OpenAiResponses);

    let provider = ProviderConfig::bearer(&base_url, "sk-openai-test");
    let stream = query_stream(
        LlmTarget::OpenAiResponses(OpenAiResponsesConfig {
            request: RequestConfig {
                client: &client,
                provider: &provider,
                decode: test_decode("o3"),
                stream_options: StreamOptions::enabled(),
            },
            user_agent: "aelita-test/0.1",
        }),
        &view,
    )
    .await
    .unwrap();

    let events: Vec<StreamEvent> = stream.try_collect().await.unwrap();
    let captured = server.await.unwrap();
    assert!(captured.request_line.starts_with("POST /responses "));
    let sent_json: Value = serde_json::from_slice(&captured.body).unwrap();
    assert_eq!(sent_json["model"], "o3");
    assert_eq!(sent_json["stream"], true);

    assert!(events.iter().any(|ev| match ev {
        StreamEvent::ModelMetadata(meta) => {
            meta.model_fingerprint.as_ref().map(|fp| fp.as_str()) == Some("fp_o3_real")
        }
        _ => false,
    }));
    assert!(events.iter().any(|ev| matches!(
        ev,
        StreamEvent::Delta(DeltaEvent::ContentBlockStart(b))
            if b.content_type == ContentBlockType::Thinking
    )));

    let thinking_pos = events
        .iter()
        .position(|ev| {
            matches!(
                ev,
                StreamEvent::ContentBlock(cb) if matches!(&cb.block, ContentBlock::Thinking(_))
            )
        })
        .expect("real-time StreamEvent::ContentBlock(Thinking) on output_item.done");
    let tool_pos = events
        .iter()
        .position(|ev| {
            matches!(
                ev,
                StreamEvent::ContentBlock(cb)
                    if matches!(
                        &cb.block,
                        ContentBlock::ToolUse(tu)
                            if tu.id.as_str() == "call_o3_1" && tu.name.as_str() == "lookup"
                    )
            )
        })
        .expect("real-time StreamEvent::ContentBlock(ToolUse) on output_item.done");
    let msg_pos = events
        .iter()
        .position(|ev| matches!(ev, StreamEvent::Message(_)))
        .expect("StreamEvent::Message on response.completed");
    assert!(thinking_pos < tool_pos);
    assert!(tool_pos < msg_pos);

    let msg = match &events[msg_pos] {
        StreamEvent::Message(m) => m,
        other => panic!("expected StreamEvent::Message, got {other:?}"),
    };
    assert!(msg.complete);
    assert_eq!(msg.stop_reason, Some(StopReason::ToolUse));
    let usage = msg.usage.unwrap();
    assert_eq!(usage.prompt_tokens, 100);
    assert_eq!(usage.cached_prompt_tokens, 20);
    assert_eq!(usage.reasoning_tokens, 6);
    // Verify encrypted_content was backfilled from output_item.done into AssistantItem's Thinking!
    let has_encrypted_reasoning = msg.messages.iter().any(|item| {
        item.content.iter().any(|block| match block {
            ContentBlock::Thinking(t) => {
                t.responses
                    .as_ref()
                    .and_then(|r| r.encrypted_content.as_deref())
                    == Some("enc_blob_1")
            }
            _ => false,
        })
    });
    assert!(has_encrypted_reasoning);

    // Also verify OpenAI Responses unary complete via unified query_unary
    let unary_resp = br#"{
      "id": "resp_unary_1",
      "object": "response",
      "created_at": 1723031666,
      "model": "o3",
      "status": "completed",
      "metadata": {"system_fingerprint": "fp_o3_unary"},
      "output": [
        {
          "id": "msg_1",
          "type": "message",
          "role": "assistant",
          "status": "completed",
          "content": [
            {"type": "output_text", "text": "Unary response ok."}
          ]
        }
      ],
      "usage": {
        "input_tokens": 12,
        "output_tokens": 4,
        "total_tokens": 16
      }
    }"#
    .to_vec();
    let (u_url, u_server) = spawn_single_response_server(
        "200 OK",
        "Content-Type: application/json\r\n",
        vec![unary_resp],
    )
    .await;
    let u_provider = ProviderConfig::bearer(&u_url, "sk-openai-test");
    let unary = query_unary(
        LlmTarget::for_protocol(
            ApiProtocol::OpenAiResponses,
            RequestConfig {
                client: &client,
                provider: &u_provider,
                decode: test_decode("o3"),
                stream_options: StreamOptions::disabled(),
            },
        ),
        &json!({"model": "o3", "input": "ping", "stream": false}),
    )
    .await
    .unwrap();
    let _ = u_server.await.unwrap();
    assert_eq!(unary.message.stop_reason, Some(StopReason::EndTurn));
    assert_eq!(unary.message.messages.len(), 1);
    assert_eq!(
        unary.message.messages[0].text_content(),
        "Unary response ok."
    );
    assert_eq!(
        unary
            .metadata
            .as_ref()
            .and_then(|m| m.model_fingerprint.as_ref())
            .map(|fp| fp.as_str()),
        Some("fp_o3_unary")
    );
}

#[tokio::test]
async fn unexpected_eof_and_sse_framing_and_proxy_validation() {
    let client = test_client();

    // 1. Truncated OpenAI Responses SSE stream -> StreamError::UnexpectedEof
    let (eof_url, eof_server) = spawn_single_response_server(
        "200 OK",
        "Content-Type: text/event-stream\r\n",
        vec![
            b"data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_eof\",\"status\":\"in_progress\",\"output\":[]}}\n\n".to_vec(),
        ],
    )
    .await;
    let eof_provider = ProviderConfig::bearer(&eof_url, "sk-test");
    let mut eof_stream = openai_responses::stream(
        OpenAiResponsesConfig {
            request: RequestConfig {
                client: &client,
                provider: &eof_provider,
                decode: test_decode("o3"),
                stream_options: StreamOptions::disabled(),
            },
            user_agent: "aelita-test/0.1",
        },
        &json!({"model": "o3", "input": "hi", "stream": true}),
    )
    .await
    .unwrap();
    let mut saw_eof = false;
    while let Some(item) = eof_stream.next().await {
        if let Err(TransportError::IncompleteStream { detail, .. }) = item {
            assert!(detail.contains("openai-responses"));
            saw_eof = true;
            break;
        }
    }
    let _ = eof_server.await.unwrap();
    assert!(saw_eof, "truncated stream must surface IncompleteStream");

    // 2. SseStream BOM across chunks + CRLF + comments + multi-line data
    let chunks: Vec<Result<Bytes, IoError>> = vec![
        Ok(Bytes::from_static(&[0xEF, 0xBB])),
        Ok(Bytes::from_static(
            b"\xBF: keep-alive\r\nevent: message_delta\r\ndata: line1\r\ndata: line2\r\n\r\n",
        )),
    ];
    let sse = SseStream::new(stream::iter(chunks));
    let frames: Vec<_> = sse.try_collect().await.unwrap();
    assert_eq!(frames.len(), 1);
    assert_eq!(frames[0].event.as_deref(), Some("message_delta"));
    assert_eq!(frames[0].data_str().unwrap(), "line1\nline2");

    // 3. SseStream buffer overflow guard
    let oversized: Vec<Result<Bytes, IoError>> =
        vec![Ok(Bytes::from(vec![b'x'; aelita_sampler::MAX_BUFFER + 16]))];
    let mut overflow_sse = SseStream::new(stream::iter(oversized));
    let overflow_err = overflow_sse.next().await.unwrap().unwrap_err();
    assert!(matches!(overflow_err, SseError::BufferOverflow { .. }));

    // 4. Proxy URL validation
    assert!(matches!(parse_proxy("  "), Err(ProxyError::EmptyUrl)));
    assert!(matches!(
        parse_proxy("ftp://127.0.0.1:21"),
        Err(ProxyError::UnsupportedScheme(_))
    ));
    assert!(parse_proxy("http://127.0.0.1:8080").is_ok());
    assert!(parse_proxy("socks5h://127.0.0.1:1080").is_ok());
}

#[tokio::test]
async fn openai_chat_streaming_realtime_multi_tool_and_cumulative_reasoning() {
    let client = test_client();
    let sse_chunks = vec![
        b"data: {\"id\":\"chatcmpl-rt-1\",\"object\":\"chat.completion.chunk\",\"created\":1700000000,\"model\":\"deepseek-reasoner\",\"system_fingerprint\":\"fp_ds_1\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"reasoning_content\":\"Think A.\"},\"finish_reason\":null}]}\n\n".to_vec(),
        b"data: {\"id\":\"chatcmpl-rt-1\",\"object\":\"chat.completion.chunk\",\"created\":1700000000,\"model\":\"deepseek-reasoner\",\"choices\":[{\"index\":0,\"delta\":{\"reasoning_content\":\"Think A. Think B.\"},\"finish_reason\":null}]}\n\n".to_vec(),
        b"data: {\"id\":\"chatcmpl-rt-1\",\"object\":\"chat.completion.chunk\",\"created\":1700000000,\"model\":\"deepseek-reasoner\",\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_0\",\"type\":\"function\",\"function\":{\"name\":\"read_file\",\"arguments\":\"{\\\"path\\\":\\\"a.rs\\\"}\"}}]},\"finish_reason\":null}]}\n\n".to_vec(),
        b"data: {\"id\":\"chatcmpl-rt-1\",\"object\":\"chat.completion.chunk\",\"created\":1700000000,\"model\":\"deepseek-reasoner\",\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":1,\"id\":\"call_1\",\"type\":\"function\",\"function\":{\"name\":\"read_file\",\"arguments\":\"{\\\"path\\\":\\\"b.rs\\\"}\"}}]},\"finish_reason\":null}]}\n\n".to_vec(),
        b"data: {\"id\":\"chatcmpl-rt-1\",\"object\":\"chat.completion.chunk\",\"created\":1700000000,\"model\":\"deepseek-reasoner\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n".to_vec(),
        b"data: [DONE]\n\n".to_vec(),
    ];

    let (base_url, server) =
        spawn_single_response_server("200 OK", "Content-Type: text/event-stream\r\n", sse_chunks)
            .await;
    let provider = ProviderConfig::bearer(&base_url, "sk-ds");
    let stream = openai_chat::stream(
        OpenAiChatConfig {
            request: RequestConfig {
                client: &client,
                provider: &provider,
                decode: test_decode("deepseek-reasoner"),
                stream_options: StreamOptions::enabled(),
            },
            reasoning_deltas_cumulative: true,
            user_agent: "aelita-test/0.1",
        },
        &json!({"model": "deepseek-reasoner", "messages": [], "stream": true}),
    )
    .await
    .unwrap();

    let events: Vec<StreamEvent> = stream.try_collect().await.unwrap();
    let _ = server.await.unwrap();

    let thinking_deltas: Vec<&str> = events
        .iter()
        .filter_map(|ev| match ev {
            StreamEvent::Delta(DeltaEvent::ThinkingDelta(t)) => Some(t.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(thinking_deltas, vec!["Think A.", " Think B."]);

    let thinking_pos = events
        .iter()
        .position(|ev| {
            matches!(
                ev,
                StreamEvent::ContentBlock(cb)
                    if matches!(&cb.block, ContentBlock::Thinking(t) if t.as_str() == "Think A. Think B.")
            )
        })
        .expect("thinking block must fire on switch to tool_calls");
    let tool0_pos = events
        .iter()
        .position(|ev| {
            matches!(
                ev,
                StreamEvent::ContentBlock(cb)
                    if matches!(&cb.block, ContentBlock::ToolUse(tu) if tu.id.as_str() == "call_0")
            )
        })
        .expect("tool 0 must fire on index advance");
    let tool1_delta_pos = events
        .iter()
        .position(|ev| {
            matches!(
                ev,
                StreamEvent::Delta(DeltaEvent::ToolInputJsonDelta(d)) if d.index == 1
            )
        })
        .expect("tool 1 delta must follow");
    let tool1_pos = events
        .iter()
        .position(|ev| {
            matches!(
                ev,
                StreamEvent::ContentBlock(cb)
                    if matches!(&cb.block, ContentBlock::ToolUse(tu) if tu.id.as_str() == "call_1")
            )
        })
        .expect("tool 1 must fire on finish_reason");
    let msg_pos = events
        .iter()
        .position(|ev| matches!(ev, StreamEvent::Message(_)))
        .expect("StreamEvent::Message must fire");
    assert!(thinking_pos < tool0_pos);
    assert!(tool0_pos < tool1_delta_pos);
    assert!(tool1_delta_pos < tool1_pos);
    assert!(tool1_pos < msg_pos);

    let msg = match &events[msg_pos] {
        StreamEvent::Message(m) => m,
        other => panic!("expected StreamEvent::Message, got {other:?}"),
    };
    assert_eq!(msg.stop_reason, Some(StopReason::ToolUse));
    assert_eq!(msg.messages[0].tool_uses().count(), 2);
    assert!(msg.messages[0].content.iter().any(|b| matches!(
        b,
        ContentBlock::Thinking(t) if t.as_str() == "Think A. Think B."
    )));
}

async fn spawn_gated_sse_server(
    stages: Vec<(Vec<u8>, Option<oneshot::Receiver<()>>)>,
) -> (String, JoinHandle<CapturedRequest>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let req = read_http_request(&mut socket).await;
        let head =
            b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n";
        socket.write_all(head).await.unwrap();
        socket.flush().await.unwrap();
        for (chunk, gate) in stages {
            socket.write_all(&chunk).await.unwrap();
            socket.flush().await.unwrap();
            if let Some(rx) = gate {
                drop(rx.await);
            }
        }
        socket.shutdown().await.unwrap();
        req
    });
    (format!("http://{addr}"), handle)
}

async fn pull_until_content_block<S>(stream: &mut S) -> aelita_sampler::StreamContentBlock
where
    S: futures::Stream<Item = Result<StreamEvent, TransportError>> + Unpin,
{
    timeout(Duration::from_secs(3), async {
        while let Some(item) = stream.next().await {
            match item.unwrap() {
                StreamEvent::ContentBlock(cb) => return cb,
                StreamEvent::Message(_) | StreamEvent::StreamEnded(_) => {
                    panic!("received terminal event before expected mid-stream ContentBlock");
                }
                _ => {}
            }
        }
        panic!("stream ended before expected mid-stream ContentBlock");
    })
    .await
    .expect("timed out waiting for mid-stream ContentBlock while server stream is open")
}

#[tokio::test]
async fn midstream_content_blocks_arrive_before_server_closes_stream_across_all_three_protocols() {
    let client = test_client();

    // 1. Anthropic: Thinking & ToolUse blocks arrive while TCP server is paused mid-stream
    let (ant_tx1, ant_rx1) = oneshot::channel();
    let (ant_tx2, ant_rx2) = oneshot::channel();
    let (ant_url, ant_server) = spawn_gated_sse_server(vec![
        (
            concat!(
                "event: message_start\n",
                "data: {\"type\":\"message_start\",\"message\":{\"model\":\"claude-opus-4-8\",\"id\":\"msg_gate\",\"type\":\"message\",\"role\":\"assistant\",\"content\":[],\"stop_reason\":null,\"stop_sequence\":null,\"usage\":{\"input_tokens\":10,\"output_tokens\":1}}}\n\n",
                "event: content_block_start\n",
                "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"thinking\",\"thinking\":\"\",\"signature\":\"\"}}\n\n",
                "event: content_block_delta\n",
                "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"thinking_delta\",\"thinking\":\"Planning\"}}\n\n",
                "event: content_block_delta\n",
                "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"signature_delta\",\"signature\":\"sig_live\"}}\n\n",
                "event: content_block_stop\n",
                "data: {\"type\":\"content_block_stop\",\"index\":0}\n\n"
            )
            .as_bytes()
            .to_vec(),
            Some(ant_rx1),
        ),
        (
            concat!(
                "event: content_block_start\n",
                "data: {\"type\":\"content_block_start\",\"index\":1,\"content_block\":{\"type\":\"tool_use\",\"id\":\"toolu_live\",\"name\":\"read_file\",\"input\":{}}}\n\n",
                "event: content_block_delta\n",
                "data: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"path\\\":\\\"lib.rs\\\"}\"}}\n\n",
                "event: content_block_stop\n",
                "data: {\"type\":\"content_block_stop\",\"index\":1}\n\n"
            )
            .as_bytes()
            .to_vec(),
            Some(ant_rx2),
        ),
        (
            concat!(
                "event: message_delta\n",
                "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"tool_use\",\"stop_sequence\":null},\"usage\":{\"output_tokens\":12}}\n\n",
                "event: message_stop\n",
                "data: {\"type\":\"message_stop\"}\n\n"
            )
            .as_bytes()
            .to_vec(),
            None,
        ),
    ])
    .await;

    let ant_provider = ProviderConfig::x_api_key(&ant_url, "sk-ant");
    let mut ant_stream = query_stream(
        LlmTarget::for_protocol(
            ApiProtocol::AnthropicMessages,
            RequestConfig {
                client: &client,
                provider: &ant_provider,
                decode: test_decode("claude-opus-4-8"),
                stream_options: StreamOptions::disabled(),
            },
        ),
        &json!({"model": "claude-opus-4-8", "max_tokens": 128, "stream": true, "messages": []}),
    )
    .await
    .unwrap();

    let cb0 = pull_until_content_block(&mut ant_stream).await;
    assert_eq!(cb0.index, 0);
    assert!(matches!(cb0.block, ContentBlock::Thinking(t) if t.as_str() == "Planning"));
    // Server is still paused on ant_rx1; release stage 2 now.
    ant_tx1.send(()).unwrap();

    let cb1 = pull_until_content_block(&mut ant_stream).await;
    assert_eq!(cb1.index, 1);
    assert!(matches!(cb1.block, ContentBlock::ToolUse(tu) if tu.id.as_str() == "toolu_live"));
    // Server is still paused on ant_rx2; release terminal stage now.
    ant_tx2.send(()).unwrap();

    let ant_tail: Vec<StreamEvent> = timeout(Duration::from_secs(3), ant_stream.try_collect())
        .await
        .unwrap()
        .unwrap();
    let _ = ant_server.await.unwrap();
    assert!(
        ant_tail
            .iter()
            .any(|ev| matches!(ev, StreamEvent::Message(_)))
    );
    assert!(matches!(ant_tail.last(), Some(StreamEvent::StreamEnded(_))));

    // 2. OpenAI Responses: Reasoning & FunctionCall blocks arrive while TCP server is paused mid-stream
    let (resp_tx1, resp_rx1) = oneshot::channel();
    let (resp_tx2, resp_rx2) = oneshot::channel();
    let (resp_url, resp_server) = spawn_gated_sse_server(vec![
        (
            concat!(
                "event: response.created\n",
                "data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_live\",\"status\":\"in_progress\",\"model\":\"o3\",\"output\":[]}}\n\n",
                "event: response.output_item.done\n",
                "data: {\"type\":\"response.output_item.done\",\"output_index\":0,\"item\":{\"id\":\"rs_live\",\"type\":\"reasoning\",\"status\":\"completed\",\"summary\":[],\"content\":[{\"type\":\"reasoning_text\",\"text\":\"Deep thought\"}]}}\n\n"
            )
            .as_bytes()
            .to_vec(),
            Some(resp_rx1),
        ),
        (
            concat!(
                "event: response.output_item.done\n",
                "data: {\"type\":\"response.output_item.done\",\"output_index\":1,\"item\":{\"id\":\"fc_live\",\"type\":\"function_call\",\"call_id\":\"call_resp_live\",\"name\":\"search\",\"arguments\":\"{\\\"q\\\":\\\"tcp\\\"}\",\"status\":\"completed\"}}\n\n"
            )
            .as_bytes()
            .to_vec(),
            Some(resp_rx2),
        ),
        (
            concat!(
                "event: response.completed\n",
                "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_live\",\"status\":\"completed\",\"model\":\"o3\",\"output\":[{\"id\":\"rs_live\",\"type\":\"reasoning\",\"status\":\"completed\",\"summary\":[],\"content\":[{\"type\":\"reasoning_text\",\"text\":\"Deep thought\"}]},{\"id\":\"fc_live\",\"type\":\"function_call\",\"call_id\":\"call_resp_live\",\"name\":\"search\",\"arguments\":\"{\\\"q\\\":\\\"tcp\\\"}\",\"status\":\"completed\"}]}}\n\n"
            )
            .as_bytes()
            .to_vec(),
            None,
        ),
    ])
    .await;

    let resp_provider = ProviderConfig::bearer(&resp_url, "sk-openai");
    let mut resp_stream = query_stream(
        LlmTarget::for_protocol(
            ApiProtocol::OpenAiResponses,
            RequestConfig {
                client: &client,
                provider: &resp_provider,
                decode: test_decode("o3"),
                stream_options: StreamOptions::disabled(),
            },
        ),
        &json!({"model": "o3", "input": "hi", "stream": true}),
    )
    .await
    .unwrap();

    let rcb0 = pull_until_content_block(&mut resp_stream).await;
    assert!(matches!(rcb0.block, ContentBlock::Thinking(t) if t.as_str() == "Deep thought"));
    resp_tx1.send(()).unwrap();

    let rcb1 = pull_until_content_block(&mut resp_stream).await;
    assert!(matches!(rcb1.block, ContentBlock::ToolUse(tu) if tu.id.as_str() == "call_resp_live"));
    resp_tx2.send(()).unwrap();

    let resp_tail: Vec<StreamEvent> = timeout(Duration::from_secs(3), resp_stream.try_collect())
        .await
        .unwrap()
        .unwrap();
    let _ = resp_server.await.unwrap();
    assert!(
        resp_tail
            .iter()
            .any(|ev| matches!(ev, StreamEvent::Message(_)))
    );
    assert!(matches!(
        resp_tail.last(),
        Some(StreamEvent::StreamEnded(_))
    ));

    // 3. OpenAI Chat: Thinking, Text, Tool 0, and Tool 1 all arrive before trailing usage / [DONE]
    let (chat_tx1, chat_rx1) = oneshot::channel();
    let (chat_tx2, chat_rx2) = oneshot::channel();
    let (chat_tx3, chat_rx3) = oneshot::channel();
    let (chat_url, chat_server) = spawn_gated_sse_server(vec![
        (
            concat!(
                "data: {\"id\":\"chatcmpl-live\",\"object\":\"chat.completion.chunk\",\"created\":1,\"model\":\"deepseek-reasoner\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"reasoning_content\":\"Step A\"},\"finish_reason\":null}]}\n\n",
                "data: {\"id\":\"chatcmpl-live\",\"object\":\"chat.completion.chunk\",\"created\":1,\"model\":\"deepseek-reasoner\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"Running tools\"},\"finish_reason\":null}]}\n\n"
            )
            .as_bytes()
            .to_vec(),
            Some(chat_rx1),
        ),
        (
            concat!(
                "data: {\"id\":\"chatcmpl-live\",\"object\":\"chat.completion.chunk\",\"created\":1,\"model\":\"deepseek-reasoner\",\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_live_0\",\"type\":\"function\",\"function\":{\"name\":\"tool_a\",\"arguments\":\"{\\\"x\\\":1}\"}}]},\"finish_reason\":null}]}\n\n",
                "data: {\"id\":\"chatcmpl-live\",\"object\":\"chat.completion.chunk\",\"created\":1,\"model\":\"deepseek-reasoner\",\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":1,\"id\":\"call_live_1\",\"type\":\"function\",\"function\":{\"name\":\"tool_b\",\"arguments\":\"{\\\"y\\\":2}\"}}]},\"finish_reason\":null}]}\n\n"
            )
            .as_bytes()
            .to_vec(),
            Some(chat_rx2),
        ),
        (
            b"data: {\"id\":\"chatcmpl-live\",\"object\":\"chat.completion.chunk\",\"created\":1,\"model\":\"deepseek-reasoner\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n"
                .to_vec(),
            Some(chat_rx3),
        ),
        (
            concat!(
                "data: {\"id\":\"chatcmpl-live\",\"object\":\"chat.completion.chunk\",\"created\":1,\"model\":\"deepseek-reasoner\",\"choices\":[],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":20,\"total_tokens\":30}}\n\n",
                "data: [DONE]\n\n"
            )
            .as_bytes()
            .to_vec(),
            None,
        ),
    ])
    .await;

    let chat_provider = ProviderConfig::bearer(&chat_url, "sk-ds");
    let mut chat_stream = query_stream(
        LlmTarget::for_protocol(
            ApiProtocol::OpenAiChatCompletions,
            RequestConfig {
                client: &client,
                provider: &chat_provider,
                decode: test_decode("deepseek-reasoner"),
                stream_options: StreamOptions::disabled(),
            },
        ),
        &json!({"model": "deepseek-reasoner", "messages": [], "stream": true}),
    )
    .await
    .unwrap();

    // Thinking flushed as soon as text chunk arrives — server still paused on chat_rx1
    let ccb0 = pull_until_content_block(&mut chat_stream).await;
    assert!(matches!(ccb0.block, ContentBlock::Thinking(t) if t.as_str() == "Step A"));
    chat_tx1.send(()).unwrap();

    // Text flushed on tool_calls[0], Tool 0 flushed on tool_calls[1] — server still paused on chat_rx2
    let ccb1 = pull_until_content_block(&mut chat_stream).await;
    assert!(matches!(ccb1.block, ContentBlock::Text(t) if t.as_str() == "Running tools"));
    let ccb2 = pull_until_content_block(&mut chat_stream).await;
    assert!(matches!(ccb2.block, ContentBlock::ToolUse(tu) if tu.id.as_str() == "call_live_0"));
    chat_tx2.send(()).unwrap();

    // Tool 1 flushed on finish_reason BEFORE trailing usage / [DONE] — server still paused on chat_rx3
    let ccb3 = pull_until_content_block(&mut chat_stream).await;
    assert!(matches!(ccb3.block, ContentBlock::ToolUse(tu) if tu.id.as_str() == "call_live_1"));
    chat_tx3.send(()).unwrap();

    let chat_tail: Vec<StreamEvent> = timeout(Duration::from_secs(3), chat_stream.try_collect())
        .await
        .unwrap()
        .unwrap();
    let _ = chat_server.await.unwrap();
    assert!(
        chat_tail
            .iter()
            .any(|ev| matches!(ev, StreamEvent::Message(_)))
    );
    assert!(matches!(
        chat_tail.last(),
        Some(StreamEvent::StreamEnded(_))
    ));
}

#[tokio::test]
async fn openai_chat_sse_interleaved_tools_custom_input_and_empty_choices_null_usage() {
    let client = test_client();

    let sse_chunks = vec![
        // Azure-style initial empty choices frame before any content
        b"data: {\"id\":\"chatcmpl-edge-1\",\"object\":\"chat.completion.chunk\",\"created\":1,\"model\":\"gpt-5\",\"choices\":[],\"usage\":null}\n\n".to_vec(),
        // Interleaved parallel tool calls: index 0 starts with split name + empty arguments ""
        b"data: {\"id\":\"chatcmpl-edge-1\",\"object\":\"chat.completion.chunk\",\"created\":1,\"model\":\"gpt-5\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"tool_calls\":[{\"index\":0,\"id\":\"call_inter_0\",\"type\":\"function\",\"function\":{\"name\":\"get_\",\"arguments\":\"\"}}]},\"finish_reason\":null}]}\n\n".to_vec(),
        // index 1 arrives before index 0 gets any arguments — index 0 must NOT prematurely flush as {}!
        b"data: {\"id\":\"chatcmpl-edge-1\",\"object\":\"chat.completion.chunk\",\"created\":1,\"model\":\"gpt-5\",\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":1,\"id\":\"call_inter_1\",\"type\":\"function\",\"function\":{\"name\":\"lookup\",\"arguments\":\"{\\\"q\\\":\\\"hi\\\"}\"}}]},\"finish_reason\":null}]}\n\n".to_vec(),
        // Gateway echoes id + full name on index 1 and sends split name + split args on index 0
        b"data: {\"id\":\"chatcmpl-edge-1\",\"object\":\"chat.completion.chunk\",\"created\":1,\"model\":\"gpt-5\",\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":1,\"id\":\"call_inter_1\",\"type\":\"function\",\"function\":{\"name\":\"lookup\",\"arguments\":\"\"}}]},\"finish_reason\":null}]}\n\n".to_vec(),
        b"data: {\"id\":\"chatcmpl-edge-1\",\"object\":\"chat.completion.chunk\",\"created\":1,\"model\":\"gpt-5\",\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_inter_0\",\"type\":\"function\",\"function\":{\"name\":\"weather\",\"arguments\":\"{\\\"city\\\":\"}}]},\"finish_reason\":null}]}\n\n".to_vec(),
        b"data: {\"id\":\"chatcmpl-edge-1\",\"object\":\"chat.completion.chunk\",\"created\":1,\"model\":\"gpt-5\",\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"name\":\"get_weather\",\"arguments\":\"\\\"Tokyo\\\"}\"}}]},\"finish_reason\":null}]}\n\n".to_vec(),
        // index 2: custom tool with free-text SQL grammar (not JSON!)
        b"data: {\"id\":\"chatcmpl-edge-1\",\"object\":\"chat.completion.chunk\",\"created\":1,\"model\":\"gpt-5\",\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":2,\"id\":\"call_custom_2\",\"type\":\"custom\",\"custom\":{\"name\":\"sql_exec\",\"input\":\"SELECT * FROM users\"}}]},\"finish_reason\":null}]}\n\n".to_vec(),
        b"data: {\"id\":\"chatcmpl-edge-1\",\"object\":\"chat.completion.chunk\",\"created\":1,\"model\":\"gpt-5\",\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":2,\"type\":\"custom\",\"custom\":{\"name\":\"sql_exec\",\"input\":\" WHERE id = 1\"}}]},\"finish_reason\":null}]}\n\n".to_vec(),
        // finish_reason frame without usage
        b"data: {\"id\":\"chatcmpl-edge-1\",\"object\":\"chat.completion.chunk\",\"created\":1,\"model\":\"gpt-5\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n".to_vec(),
        // Intermediate empty-choices metadata/filter frame with usage: null — must NOT terminate stream early!
        b"data: {\"id\":\"chatcmpl-edge-1\",\"object\":\"chat.completion.chunk\",\"created\":1,\"model\":\"gpt-5\",\"choices\":[],\"usage\":null}\n\n".to_vec(),
        // Actual trailing usage frame
        b"data: {\"id\":\"chatcmpl-edge-1\",\"object\":\"chat.completion.chunk\",\"created\":1,\"model\":\"gpt-5\",\"choices\":[],\"usage\":{\"prompt_tokens\":42,\"completion_tokens\":18,\"total_tokens\":60}}\n\n".to_vec(),
        b"data: [DONE]\n\n".to_vec(),
    ];

    let (base_url, server) =
        spawn_single_response_server("200 OK", "Content-Type: text/event-stream\r\n", sse_chunks)
            .await;
    let provider = ProviderConfig::bearer(&base_url, "sk-edge");
    let stream = openai_chat::stream(
        OpenAiChatConfig {
            request: RequestConfig {
                client: &client,
                provider: &provider,
                decode: test_decode("gpt-5"),
                stream_options: StreamOptions::enabled(),
            },
            reasoning_deltas_cumulative: false,
            user_agent: "aelita-test/0.1",
        },
        &json!({"model": "gpt-5", "messages": [], "stream": true}),
    )
    .await
    .unwrap();

    let events: Vec<StreamEvent> = stream.try_collect().await.unwrap();
    let _ = server.await.unwrap();

    let msg = events
        .iter()
        .find_map(|ev| match ev {
            StreamEvent::Message(m) => Some(m),
            _ => None,
        })
        .expect("StreamEvent::Message must be emitted");
    assert!(msg.complete);
    assert_eq!(msg.stop_reason, Some(StopReason::ToolUse));
    let usage = msg
        .usage
        .expect("trailing usage must survive intermediate choices:[] usage:null frame");
    assert_eq!(usage.prompt_tokens, 42);
    assert_eq!(usage.completion_tokens, 18);
    assert_eq!(usage.total_tokens, 60);

    let tools: Vec<_> = msg.messages[0].tool_uses().collect();
    assert_eq!(tools.len(), 3);
    let t0 = tools
        .iter()
        .find(|t| t.id.as_str() == "call_inter_0")
        .expect("interleaved tool 0 present");
    assert_eq!(t0.name.as_str(), "get_weather");
    assert_eq!(t0.input.as_value()["city"], "Tokyo");

    let t1 = tools
        .iter()
        .find(|t| t.id.as_str() == "call_inter_1")
        .expect("tool 1 present");
    assert_eq!(t1.name.as_str(), "lookup");
    assert_eq!(t1.input.as_value()["q"], "hi");

    let t2 = tools
        .iter()
        .find(|t| t.id.as_str() == "call_custom_2")
        .expect("custom tool 2 present");
    assert_eq!(t2.name.as_str(), "sql_exec");
    assert_eq!(
        t2.input.as_value()["input"],
        "SELECT * FROM users WHERE id = 1"
    );
    assert_eq!(
        t2.raw_arguments.as_deref(),
        Some("SELECT * FROM users WHERE id = 1")
    );

    // Unary custom tool call with free-text grammar input
    let unary_json = br#"{
      "id": "chatcmpl-custom-unary",
      "object": "chat.completion",
      "created": 1,
      "model": "gpt-5",
      "choices": [{
        "index": 0,
        "message": {
          "role": "assistant",
          "content": null,
          "tool_calls": [{
            "id": "call_custom_unary",
            "type": "custom",
            "custom": {
              "name": "sql_exec",
              "input": "SELECT count(*) FROM logs;"
            }
          }]
        },
        "finish_reason": "tool_calls"
      }],
      "usage": {"prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15}
    }"#
    .to_vec();
    let (u_url, u_server) = spawn_single_response_server(
        "200 OK",
        "Content-Type: application/json\r\n",
        vec![unary_json],
    )
    .await;
    let u_provider = ProviderConfig::bearer(&u_url, "sk-edge");
    let unary = openai_chat::complete(
        OpenAiChatConfig {
            request: RequestConfig {
                client: &client,
                provider: &u_provider,
                decode: test_decode("gpt-5"),
                stream_options: StreamOptions::disabled(),
            },
            reasoning_deltas_cumulative: false,
            user_agent: "aelita-test/0.1",
        },
        &json!({"model": "gpt-5", "messages": [], "stream": false}),
    )
    .await
    .unwrap();
    let _ = u_server.await.unwrap();
    let u_tool = unary.message.messages[0].tool_uses().next().unwrap();
    assert_eq!(u_tool.name.as_str(), "sql_exec");
    assert_eq!(
        u_tool.input.as_value()["input"],
        "SELECT count(*) FROM logs;"
    );
    assert_eq!(
        u_tool.raw_arguments.as_deref(),
        Some("SELECT count(*) FROM logs;")
    );
}

#[tokio::test]
async fn anthropic_sse_forward_compat_unknown_block_empty_thinking_signature_and_version_header() {
    let client = test_client();

    let sse_frames = vec![
        // Ping before message_start is valid per Anthropic SSE spec
        b"event: ping\ndata: {\"type\":\"ping\"}\n\n".to_vec(),
        concat!(
            "event: message_start\n",
            "data: {\"type\":\"message_start\",\"message\":{\"model\":\"claude-opus-4-7\",\"id\":\"msg_fc_1\",\"type\":\"message\",\"role\":\"assistant\",\"content\":[],\"stop_reason\":null,\"stop_sequence\":null,\"usage\":{\"input_tokens\":100,\"cache_creation_input_tokens\":20,\"cache_read_input_tokens\":30,\"output_tokens\":1}}}\n\n",
            // Empty thinking text with signature only (Opus 4.7 summarized/omitted thinking)
            "event: content_block_start\n",
            "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"thinking\",\"thinking\":\"\",\"signature\":\"\"}}\n\n",
            "event: content_block_delta\n",
            "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"signature_delta\",\"signature\":\"sig_only_42\"}}\n\n",
            "event: content_block_stop\n",
            "data: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
            // Unknown future block type receiving known delta types must NOT abort stream
            "event: content_block_start\n",
            "data: {\"type\":\"content_block_start\",\"index\":1,\"content_block\":{\"type\":\"future_widget_2027\",\"id\":\"fw_1\"}}\n\n",
            "event: content_block_delta\n",
            "data: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"text_delta\",\"text\":\"ignored future text\"}}\n\n",
            "event: content_block_delta\n",
            "data: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"a\\\":1}\"}}\n\n",
            "event: content_block_stop\n",
            "data: {\"type\":\"content_block_stop\",\"index\":1}\n\n",
            // Standard text block after unknown block
            "event: content_block_start\n",
            "data: {\"type\":\"content_block_start\",\"index\":2,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
            "event: content_block_delta\n",
            "data: {\"type\":\"content_block_delta\",\"index\":2,\"delta\":{\"type\":\"text_delta\",\"text\":\"All good.\"}}\n\n",
            "event: content_block_stop\n",
            "data: {\"type\":\"content_block_stop\",\"index\":2}\n\n",
            "event: message_delta\n",
            "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\",\"stop_sequence\":null},\"usage\":{\"output_tokens\":9}}\n\n",
            "event: message_stop\n",
            "data: {\"type\":\"message_stop\"}\n\n"
        )
        .as_bytes()
        .to_vec(),
    ];

    let (base_url, server) =
        spawn_single_response_server("200 OK", "Content-Type: text/event-stream\r\n", sse_frames)
            .await;
    let provider = ProviderConfig::bearer(&base_url, "oauth-ant-token");
    let stream = anthropic::stream(
        AnthropicConfig {
            request: RequestConfig {
                client: &client,
                provider: &provider,
                decode: test_decode("claude-opus-4-7"),
                stream_options: StreamOptions::enabled(),
            },
            api_version: ANTHROPIC_VERSION_2026_10_21,
            beta_features: None,
            user_agent: "aelita-test/0.1",
        },
        &json!({
            "model": "claude-opus-4-7",
            "max_tokens": 256,
            "stream": true,
            "messages": [{"role": "user", "content": "hi"}]
        }),
    )
    .await
    .unwrap();

    let events: Vec<StreamEvent> = stream.try_collect().await.unwrap();
    let captured = server.await.unwrap();
    assert!(
        captured
            .headers_lower
            .iter()
            .any(|(k, v)| k == "anthropic-version" && v == "2026-10-21")
    );
    assert!(
        captured
            .headers_lower
            .iter()
            .any(|(k, v)| k == "authorization" && v == "Bearer oauth-ant-token")
    );

    let msg = events
        .iter()
        .find_map(|ev| match ev {
            StreamEvent::Message(m) => Some(m),
            _ => None,
        })
        .expect("StreamEvent::Message must be emitted");
    assert!(msg.complete);
    assert_eq!(msg.stop_reason, Some(StopReason::EndTurn));
    // Total input tokens = input_tokens (100) + cache_creation (20) + cache_read (30) = 150
    let usage = msg.usage.unwrap();
    assert_eq!(usage.prompt_tokens, 150);
    assert_eq!(usage.cache_creation_prompt_tokens, 20);
    assert_eq!(usage.cached_prompt_tokens, 30);
    assert_eq!(usage.completion_tokens, 9);

    assert_eq!(msg.messages[0].text_content(), "All good.");
    assert!(msg.messages[0].content.iter().any(|b| matches!(
        b,
        ContentBlock::Thinking(t) if t.as_str().is_empty() && t.signature.as_deref() == Some("sig_only_42")
    )));
    // Unknown future block must NOT be stored into replayable native messages_content
    let native = msg.messages[0].messages_content.as_deref().unwrap();
    assert_eq!(native.len(), 2);
}

#[tokio::test]
async fn openai_responses_sse_custom_tool_call_refusal_stop_reason_and_error_codes() {
    let client = test_client();

    // 1. custom_tool_call SSE stream with non-JSON grammar payload
    let patch_input = "*** Begin Patch\n+hello\n*** End Patch";
    let custom_sse = vec![
        b"event: response.created\ndata: {\"type\":\"response.created\",\"sequence_number\":0,\"response\":{\"id\":\"resp_ctc_1\",\"status\":\"in_progress\",\"model\":\"gpt-5\",\"output\":[]}}\n\n".to_vec(),
        b"event: response.output_item.added\ndata: {\"type\":\"response.output_item.added\",\"sequence_number\":1,\"output_index\":0,\"item\":{\"id\":\"ctc_1\",\"type\":\"custom_tool_call\",\"call_id\":\"call_patch_1\",\"name\":\"apply_patch\",\"input\":\"\"}}\n\n".to_vec(),
        b"event: response.custom_tool_call_input.delta\ndata: {\"type\":\"response.custom_tool_call_input.delta\",\"sequence_number\":2,\"item_id\":\"ctc_1\",\"output_index\":0,\"delta\":\"*** Begin Patch\\n\"}\n\n".to_vec(),
        b"event: response.custom_tool_call_input.delta\ndata: {\"type\":\"response.custom_tool_call_input.delta\",\"sequence_number\":3,\"item_id\":\"ctc_1\",\"output_index\":0,\"delta\":\"+hello\\n*** End Patch\"}\n\n".to_vec(),
        b"event: response.custom_tool_call_input.done\ndata: {\"type\":\"response.custom_tool_call_input.done\",\"sequence_number\":4,\"item_id\":\"ctc_1\",\"output_index\":0,\"input\":\"*** Begin Patch\\n+hello\\n*** End Patch\"}\n\n".to_vec(),
        b"event: response.output_item.done\ndata: {\"type\":\"response.output_item.done\",\"sequence_number\":5,\"output_index\":0,\"item\":{\"id\":\"ctc_1\",\"type\":\"custom_tool_call\",\"call_id\":\"call_patch_1\",\"name\":\"apply_patch\",\"input\":\"*** Begin Patch\\n+hello\\n*** End Patch\"}}\n\n".to_vec(),
        b"event: response.completed\ndata: {\"type\":\"response.completed\",\"sequence_number\":6,\"response\":{\"id\":\"resp_ctc_1\",\"status\":\"completed\",\"model\":\"gpt-5\",\"output\":[{\"id\":\"ctc_1\",\"type\":\"custom_tool_call\",\"call_id\":\"call_patch_1\",\"name\":\"apply_patch\",\"input\":\"*** Begin Patch\\n+hello\\n*** End Patch\"}],\"usage\":{\"input_tokens\":50,\"output_tokens\":12,\"total_tokens\":62}}}\n\n".to_vec(),
    ];

    let (base_url, server) =
        spawn_single_response_server("200 OK", "Content-Type: text/event-stream\r\n", custom_sse)
            .await;
    let provider = ProviderConfig::bearer(&base_url, "sk-openai");
    let stream = openai_responses::stream(
        OpenAiResponsesConfig {
            request: RequestConfig {
                client: &client,
                provider: &provider,
                decode: test_decode("gpt-5"),
                stream_options: StreamOptions::enabled(),
            },
            user_agent: "aelita-test/0.1",
        },
        &json!({"model": "gpt-5", "input": "patch it", "stream": true}),
    )
    .await
    .unwrap();

    let events: Vec<StreamEvent> = stream.try_collect().await.unwrap();
    let _ = server.await.unwrap();

    let input_deltas: String = events
        .iter()
        .filter_map(|ev| match ev {
            StreamEvent::Delta(DeltaEvent::ToolInputJsonDelta(d))
                if d.call_id.as_deref() == Some("call_patch_1")
                    && d.name.as_deref() == Some("apply_patch") =>
            {
                Some(d.delta.as_str())
            }
            _ => None,
        })
        .collect();
    assert_eq!(input_deltas, patch_input);

    let tool_block_pos = events
        .iter()
        .position(|ev| {
            matches!(
                ev,
                StreamEvent::ContentBlock(cb)
                    if matches!(
                        &cb.block,
                        ContentBlock::ToolUse(tu)
                            if tu.id.as_str() == "call_patch_1"
                                && tu.name.as_str() == "apply_patch"
                                && tu.input.as_value()["input"] == patch_input
                                && tu.raw_arguments.as_deref() == Some(patch_input)
                    )
            )
        })
        .expect("custom_tool_call must emit mid-stream ContentBlock::ToolUse on output_item.done");
    let msg_pos = events
        .iter()
        .position(|ev| matches!(ev, StreamEvent::Message(_)))
        .unwrap();
    assert!(tool_block_pos < msg_pos);
    let msg = match &events[msg_pos] {
        StreamEvent::Message(m) => m,
        other => panic!("expected Message, got {other:?}"),
    };
    assert_eq!(msg.stop_reason, Some(StopReason::ToolUse));
    let tool = msg.messages[0].tool_uses().next().unwrap();
    assert_eq!(tool.raw_arguments.as_deref(), Some(patch_input));

    // 2. Refusal-only response.completed maps to StopReason::Refusal
    let refusal_sse = vec![
        b"event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_ref_1\",\"status\":\"completed\",\"model\":\"gpt-5\",\"output\":[{\"id\":\"msg_r\",\"type\":\"message\",\"role\":\"assistant\",\"status\":\"completed\",\"content\":[{\"type\":\"refusal\",\"refusal\":\"Cannot comply.\"}]}]}}\n\n".to_vec(),
    ];
    let (r_url, r_server) =
        spawn_single_response_server("200 OK", "Content-Type: text/event-stream\r\n", refusal_sse)
            .await;
    let r_provider = ProviderConfig::bearer(&r_url, "sk-openai");
    let r_stream = openai_responses::stream(
        OpenAiResponsesConfig {
            request: RequestConfig {
                client: &client,
                provider: &r_provider,
                decode: test_decode("gpt-5"),
                stream_options: StreamOptions::disabled(),
            },
            user_agent: "aelita-test/0.1",
        },
        &json!({"model": "gpt-5", "input": "refuse", "stream": true}),
    )
    .await
    .unwrap();
    let r_events: Vec<StreamEvent> = r_stream.try_collect().await.unwrap();
    let _ = r_server.await.unwrap();
    let r_msg = r_events
        .iter()
        .find_map(|ev| match ev {
            StreamEvent::Message(m) => Some(m),
            _ => None,
        })
        .unwrap();
    assert_eq!(r_msg.stop_reason, Some(StopReason::Refusal));

    // 3. response.failed with vector_store_timeout (retryable ServerError) & bio_policy (non-retryable ContentPolicy)
    for (code, expect_retryable, expect_kind) in [
        (
            "vector_store_timeout",
            true,
            CanonicalErrorKind::ServerError,
        ),
        ("bio_policy", false, CanonicalErrorKind::ContentPolicy),
    ] {
        let failed_sse = vec![
            format!(
                "event: response.failed\ndata: {{\"type\":\"response.failed\",\"response\":{{\"id\":\"resp_err\",\"status\":\"failed\",\"model\":\"gpt-5\",\"output\":[],\"error\":{{\"code\":\"{code}\",\"message\":\"failed: {code}\"}}}}}}\n\n"
            )
            .into_bytes(),
        ];
        let (e_url, e_server) = spawn_single_response_server(
            "200 OK",
            "Content-Type: text/event-stream\r\n",
            failed_sse,
        )
        .await;
        let e_provider = ProviderConfig::bearer(&e_url, "sk-openai");
        let e_stream = openai_responses::stream(
            OpenAiResponsesConfig {
                request: RequestConfig {
                    client: &client,
                    provider: &e_provider,
                    decode: test_decode("gpt-5"),
                    stream_options: StreamOptions::disabled(),
                },
                user_agent: "aelita-test/0.1",
            },
            &json!({"model": "gpt-5", "input": "err", "stream": true}),
        )
        .await
        .unwrap();
        let err = e_stream.try_collect::<Vec<_>>().await.unwrap_err();
        let _ = e_server.await.unwrap();
        assert_eq!(err.is_retryable(), expect_retryable, "code={code}");
        assert_eq!(err.canonical_kind(), expect_kind, "code={code}");
    }
}
