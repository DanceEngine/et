//! `aelita-agent-loop` 真实 HTTP + 真实 `SamplerActor` + 真实 `V1CompactionStrategy` + 真实 `DefaultToolRuntime`
//! + 真实 `HookChain` + 真实 `PermissionEngine` 全栈端到端集成测试（无 mock sampler）。

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::let_underscore_must_use
)]

use std::collections::VecDeque;
use std::sync::Arc;
use std::time::Duration;

use aelita_agent_loop::prompt_queue::{
    FollowUpMode, PromptPendingQueue, PromptQueueSender, QueueRecord, prompt_queue,
};
use aelita_agent_loop::{
    ActiveModelConfig, AgentLoopConfig, LoopControlCommand, LoopDeps, LoopEnd, LoopIo, LoopState,
    RequestPath, loop_control_channel, run_agent_loop,
};
use aelita_compaction::v1::{TailRetention, V1CompactionStrategy, V1Config};
use aelita_compaction::{CompactionState, ModelWindowSpec, NativeCompactionCapability};
use aelita_events::{
    CompactionTrigger, Event, PermissionActor, PermissionDecision, TurnInterruptReason,
    observation_channel,
};
use aelita_hooks::{HookChain, NoopAgentLoopHook, StopGuard};
use aelita_permission::{
    AnalyzerRegistry, PermissionAnswer, PermissionConfig, PermissionEngine, PermissionMode,
    PermissionRequest,
};
use aelita_sampler::{
    AuthScheme, CredentialSource, Endpoint, EndpointUrl as SamplerEndpointUrl, MaxAttempts,
    RateLimitMaxAttempts, RequestOptions, RetryPolicy, SamplerActor, SamplerActorConfig,
    SecretToken, TimeoutConfig,
};
use aelita_tool_executor::DefaultToolRuntime;
use aelita_tools::{
    JsonSchemaDynTool, NativeDeferredCapability, RawToolHandler, SchemaPrepareConfig, ServiceMap,
    ToolDescriptor, ToolKind, ToolModelProfile, ToolOutput, ToolRegistry, ToolRegistryBuilder,
    ToolSessionState,
};
use aelita_types::basic_types::Image;
use aelita_types::context::{Context, ConversationItem, UserItem};
use aelita_types::id::{
    ChannelCapacity, ContextWindow, EndpointUrl, MaxOutputTokens, ModelId, PromptId,
    PromptSegmentSource, SessionId, Timestamp, ToolName,
};
use aelita_types::prompt::{
    Delivery, Prompt, PromptContent, PromptSource, SystemPrompt, SystemPromptSegment, TrustLevel,
};
use aelita_types::protocol::{ApiProtocol, ReasoningEffort};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio::time::{sleep, timeout};
use tokio_util::sync::CancellationToken;

struct CapturedHttp {
    request_line: String,
    body: String,
}

async fn read_http_request(stream: &mut TcpStream) -> CapturedHttp {
    let mut raw = Vec::new();
    let mut buf = [0_u8; 4096];
    let header_end = loop {
        let n = stream.read(&mut buf).await.unwrap();
        assert!(n > 0, "unexpected EOF while reading HTTP request headers");
        raw.extend_from_slice(&buf[..n]);
        if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos;
        }
    };
    let header_text = String::from_utf8_lossy(&raw[..header_end]);
    let mut lines = header_text.lines();
    let request_line = lines.next().unwrap_or_default().to_owned();
    let mut content_len = 0_usize;
    for line in lines {
        if let Some((k, v)) = line.split_once(':')
            && k.trim().eq_ignore_ascii_case("content-length")
        {
            content_len = v.trim().parse().unwrap_or(0);
        }
    }
    let body_start = header_end + 4;
    while raw.len() < body_start + content_len {
        let n = stream.read(&mut buf).await.unwrap();
        if n == 0 {
            break;
        }
        raw.extend_from_slice(&buf[..n]);
    }
    let body = String::from_utf8_lossy(&raw[body_start..body_start + content_len]).into_owned();
    CapturedHttp { request_line, body }
}

async fn write_sse(stream: &mut TcpStream, sse_body: &str) {
    let resp = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{sse_body}",
        sse_body.len()
    );
    stream.write_all(resp.as_bytes()).await.unwrap();
    stream.shutdown().await.unwrap();
}

async fn write_json(stream: &mut TcpStream, status: &str, json_body: &str) {
    let resp = format!(
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{json_body}",
        json_body.len()
    );
    stream.write_all(resp.as_bytes()).await.unwrap();
    stream.shutdown().await.unwrap();
}

enum ScriptedReply {
    Sse(String),
    Json {
        status: &'static str,
        body: String,
    },
    /// 先写入 SSE 首段后等待取消或超时（用于模拟真实流中中断/抢占）。
    SseThenHold {
        prefix: String,
        hold_ms: u64,
    },
}

async fn spawn_http_script(
    replies: Vec<ScriptedReply>,
) -> (
    String,
    mpsc::UnboundedReceiver<CapturedHttp>,
    JoinHandle<()>,
) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let (cap_tx, cap_rx) = mpsc::unbounded_channel();
    let mut queue = VecDeque::from(replies);
    let handle = tokio::spawn(async move {
        while let Some(reply) = queue.pop_front() {
            let (mut stream, _) = listener.accept().await.unwrap();
            let req = read_http_request(&mut stream).await;
            let _ = cap_tx.send(req);
            match reply {
                ScriptedReply::Sse(body) => write_sse(&mut stream, &body).await,
                ScriptedReply::Json { status, body } => {
                    write_json(&mut stream, status, &body).await
                }
                ScriptedReply::SseThenHold { prefix, hold_ms } => {
                    let header = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n";
                    let chunk = format!("{:x}\r\n{prefix}\r\n", prefix.len());
                    let _ = stream.write_all(header.as_bytes()).await;
                    let _ = stream.write_all(chunk.as_bytes()).await;
                    let _ = stream.flush().await;
                    sleep(Duration::from_millis(hold_ms)).await;
                }
            }
        }
    });
    (addr, cap_rx, handle)
}

fn make_http_model(addr: &str, protocol: ApiProtocol, cw: u32) -> ActiveModelConfig {
    let (path, auth, headers) = match protocol {
        ApiProtocol::AnthropicMessages => (
            "/v1/messages",
            AuthScheme::XApiKey,
            vec![(Arc::from("anthropic-version"), Arc::from("2023-06-01"))],
        ),
        ApiProtocol::OpenAiResponses => ("/v1/responses", AuthScheme::Bearer, Vec::new()),
        ApiProtocol::OpenAiChatCompletions => {
            ("/v1/chat/completions", AuthScheme::Bearer, Vec::new())
        }
    };
    let mut ep = Endpoint::new(
        SamplerEndpointUrl::try_new(format!("http://{addr}")).unwrap(),
        auth,
        CredentialSource::Static(SecretToken::try_new("sk-http-test".to_owned()).unwrap()),
    );
    ep.force_http1 = true;

    let model_id = ModelId::try_new(Arc::<str>::from("test-http-model")).unwrap();
    let mut spec = ModelWindowSpec::new(
        model_id.clone(),
        protocol,
        EndpointUrl::try_new(Arc::<str>::from(format!("http://{addr}"))).unwrap(),
        ContextWindow::try_new(cw).unwrap(),
        MaxOutputTokens::try_new(4096).unwrap(),
    );
    spec.native_compaction = NativeCompactionCapability::None;

    let sampler_options = RequestOptions {
        retry_policy: Some(RetryPolicy {
            max_attempts: MaxAttempts::try_new(1).unwrap(),
            rate_limit_max_attempts: RateLimitMaxAttempts::try_new(1).unwrap(),
            rebuild_http1_on_first_transport_retry: false,
        }),
        timeouts: TimeoutConfig {
            connect_timeout: Duration::from_secs(5),
            idle_timeout: Duration::from_secs(10),
        },
        ..RequestOptions::default()
    };

    ActiveModelConfig {
        window_spec: spec,
        tool_profile: ToolModelProfile {
            protocol,
            model_id,
            context_window: u64::from(cw),
            supports_vision: true,
            supports_strict_schema: true,
            deferred_capability: NativeDeferredCapability::None,
        },
        endpoint: Arc::new(ep),
        request_path: RequestPath::try_new(path).unwrap(),
        extra_headers: headers,
        sampler_options,
        reasoning_effort: ReasoningEffort::None,
        reasoning_config: None,
        temperature: None,
        top_p: None,
        text_verbosity: None,
        service_tier: None,
        prompt_cache_key: None,
        store: None,
        user_id: None,
        container_id: None,
        hosted_tools: Vec::new(),
        output_format: None,
        stop_sequences: None,
    }
}

fn build_tool_registry(tools: Vec<(&str, ToolKind, bool, RawToolHandler)>) -> Arc<ToolRegistry> {
    let mut builder = ToolRegistryBuilder::new();
    for (name, kind, safe, handler) in tools {
        let desc = ToolDescriptor::core(
            ToolName::try_new(Arc::<str>::from(name)).unwrap(),
            format!("Tool {name}"),
            kind,
        );
        let dyn_tool = JsonSchemaDynTool::try_new(
            desc,
            json!({
                "type": "object",
                "properties": {
                    "x": { "type": "string" }
                },
                "required": ["x"],
                "additionalProperties": false
            }),
            SchemaPrepareConfig::default(),
            safe,
            handler,
        )
        .unwrap();
        builder.register_core_dyn(Arc::new(dyn_tool));
    }
    Arc::new(builder.build().unwrap())
}

fn bypass_permission() -> PermissionEngine {
    PermissionEngine::try_new(
        PermissionConfig {
            initial_mode: PermissionMode::Bypass,
            ..PermissionConfig::default()
        },
        [],
        AnalyzerRegistry::default(),
        None,
        None,
        None,
    )
    .unwrap()
}

fn default_permission() -> PermissionEngine {
    PermissionEngine::try_new(
        PermissionConfig::default(),
        [],
        AnalyzerRegistry::default(),
        None,
        None,
        None,
    )
    .unwrap()
}

fn push_user(ptx: &PromptQueueSender, text: &str) {
    ptx.send(QueueRecord::Push {
        prompt: Prompt {
            id: PromptId::now_v7(),
            source: PromptSource::User,
            delivery: Delivery::Steering,
            created_at: Timestamp::new(1_700_000_000_000),
            trust: TrustLevel::Human,
            content: vec![PromptContent::text(text)],
        },
        follow_up: FollowUpMode::Single,
    })
    .unwrap();
}

// ============================================================================
// H1: 三协议真实 HTTP SSE 全栈端到端（Anthropic Messages / OpenAI Responses / Chat Completions）
// ============================================================================

#[tokio::test]
async fn h01_three_protocols_real_http_sse_streaming_tool_loop() {
    let cases: &[(ApiProtocol, &str, &str)] = &[
        (
            ApiProtocol::AnthropicMessages,
            concat!(
                "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_h1\",\"type\":\"message\",\"role\":\"assistant\",\"model\":\"claude-test\",\"content\":[],\"stop_reason\":null,\"stop_sequence\":null,\"usage\":{\"input_tokens\":20,\"output_tokens\":1}}}\n\n",
                "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"tool_use\",\"id\":\"call_h1\",\"name\":\"lookup\",\"input\":{}}}\n\n",
                "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"x\\\":\\\"alpha\\\"}\"}}\n\n",
                "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
                "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"tool_use\",\"stop_sequence\":null},\"usage\":{\"output_tokens\":12}}\n\n",
                "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
            ),
            concat!(
                "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_h2\",\"type\":\"message\",\"role\":\"assistant\",\"model\":\"claude-test\",\"content\":[],\"stop_reason\":null,\"stop_sequence\":null,\"usage\":{\"input_tokens\":40,\"output_tokens\":1}}}\n\n",
                "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
                "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"done:VAL_alpha\"}}\n\n",
                "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
                "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\",\"stop_sequence\":null},\"usage\":{\"output_tokens\":8}}\n\n",
                "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
            ),
        ),
        (
            ApiProtocol::OpenAiResponses,
            concat!(
                "event: response.created\ndata: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_h1\",\"object\":\"response\",\"created_at\":1,\"status\":\"in_progress\",\"model\":\"gpt-test\",\"output\":[]}}\n\n",
                "event: response.output_item.added\ndata: {\"type\":\"response.output_item.added\",\"output_index\":0,\"item\":{\"type\":\"function_call\",\"id\":\"fc_1\",\"call_id\":\"call_h1\",\"name\":\"lookup\",\"arguments\":\"\"}}\n\n",
                "event: response.function_call_arguments.delta\ndata: {\"type\":\"response.function_call_arguments.delta\",\"item_id\":\"fc_1\",\"output_index\":0,\"delta\":\"{\\\"x\\\":\\\"alpha\\\"}\"}\n\n",
                "event: response.output_item.done\ndata: {\"type\":\"response.output_item.done\",\"output_index\":0,\"item\":{\"type\":\"function_call\",\"id\":\"fc_1\",\"call_id\":\"call_h1\",\"name\":\"lookup\",\"status\":\"completed\",\"arguments\":\"{\\\"x\\\":\\\"alpha\\\"}\"}}\n\n",
                "event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_h1\",\"object\":\"response\",\"created_at\":1,\"status\":\"completed\",\"model\":\"gpt-test\",\"output\":[{\"type\":\"function_call\",\"id\":\"fc_1\",\"call_id\":\"call_h1\",\"name\":\"lookup\",\"status\":\"completed\",\"arguments\":\"{\\\"x\\\":\\\"alpha\\\"}\"}],\"usage\":{\"input_tokens\":20,\"output_tokens\":12,\"total_tokens\":32}}}\n\n",
            ),
            concat!(
                "event: response.created\ndata: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_h2\",\"object\":\"response\",\"created_at\":2,\"status\":\"in_progress\",\"model\":\"gpt-test\",\"output\":[]}}\n\n",
                "event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"item_id\":\"msg_2\",\"output_index\":0,\"content_index\":0,\"delta\":\"done:VAL_alpha\"}\n\n",
                "event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_h2\",\"object\":\"response\",\"created_at\":2,\"status\":\"completed\",\"model\":\"gpt-test\",\"output\":[{\"type\":\"message\",\"id\":\"msg_2\",\"role\":\"assistant\",\"status\":\"completed\",\"content\":[{\"type\":\"output_text\",\"text\":\"done:VAL_alpha\"}]}],\"usage\":{\"input_tokens\":40,\"output_tokens\":8,\"total_tokens\":48}}}\n\n",
            ),
        ),
        (
            ApiProtocol::OpenAiChatCompletions,
            concat!(
                "data: {\"id\":\"cmpl_h1\",\"object\":\"chat.completion.chunk\",\"created\":1,\"model\":\"gpt-test\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"tool_calls\":[{\"index\":0,\"id\":\"call_h1\",\"type\":\"function\",\"function\":{\"name\":\"lookup\",\"arguments\":\"{\\\"x\\\":\\\"alpha\\\"}\"}}]},\"finish_reason\":null}]}\n\n",
                "data: {\"id\":\"cmpl_h1\",\"object\":\"chat.completion.chunk\",\"created\":1,\"model\":\"gpt-test\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"tool_calls\"}],\"usage\":{\"prompt_tokens\":20,\"completion_tokens\":12,\"total_tokens\":32}}\n\n",
                "data: [DONE]\n\n",
            ),
            concat!(
                "data: {\"id\":\"cmpl_h2\",\"object\":\"chat.completion.chunk\",\"created\":2,\"model\":\"gpt-test\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"done:VAL_alpha\"},\"finish_reason\":null}]}\n\n",
                "data: {\"id\":\"cmpl_h2\",\"object\":\"chat.completion.chunk\",\"created\":2,\"model\":\"gpt-test\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":40,\"completion_tokens\":8,\"total_tokens\":48}}\n\n",
                "data: [DONE]\n\n",
            ),
        ),
    ];

    for &(protocol, turn1_sse, turn2_sse) in cases {
        let (addr, mut cap_rx, server) = spawn_http_script(vec![
            ScriptedReply::Sse(turn1_sse.to_owned()),
            ScriptedReply::Sse(turn2_sse.to_owned()),
        ])
        .await;

        let (mail, actor_task) = SamplerActor::spawn(SamplerActorConfig::default());
        let reg = build_tool_registry(vec![(
            "lookup",
            ToolKind::Read,
            true,
            Arc::new(|input, _| {
                Box::pin(async move {
                    let x = input["x"].as_str().unwrap_or("");
                    Ok(ToolOutput::ok_text(format!("VAL_{x}")))
                })
            }),
        )]);
        let rt = DefaultToolRuntime::new();
        let comp = V1CompactionStrategy::new(V1Config::default(), mail.clone());
        let mut hooks = HookChain::new();
        let mut perm = bypass_permission();
        let (obs_tx, mut obs_rx) = observation_channel(ChannelCapacity::try_new(64).unwrap());
        let cancel = CancellationToken::new();
        let cfg = AgentLoopConfig::default();

        let sys_prompt = SystemPrompt::new(vec![SystemPromptSegment::new(
            PromptSegmentSource::try_new(Arc::<str>::from("core")).unwrap(),
            "You are a deterministic test agent.",
        )]);
        let mut ctx = Context::new();
        let (ptx, mut prx) = prompt_queue();
        push_user(&ptx, "lookup alpha");
        let mut pending = PromptPendingQueue::default();
        let (_ctrl_tx, mut ctrl_rx) = loop_control_channel();
        let mut model = make_http_model(&addr, protocol, 100_000);
        let mut tool_state = ToolSessionState::new(Arc::clone(&reg));
        let mut comp_state = CompactionState::default();
        let mut stop_guard = StopGuard::default();
        let mut loop_state = LoopState::default();

        let end = run_agent_loop(
            LoopDeps {
                session_id: SessionId::now_v7(),
                system_prompt: Some(&sys_prompt),
                sampler: &mail,
                tool_runtime: &rt,
                compaction: &comp,
                hooks: &mut hooks,
                permission: &mut perm,
                permission_tx: None,
                observation: Some(&obs_tx),
                services: Arc::new(ServiceMap::new()),
                cancel: &cancel,
                config: &cfg,
                reconstruction_provider: None,
            },
            LoopIo {
                context: &mut ctx,
                prompt_rx: &mut prx,
                pending_queue: &mut pending,
                control_rx: &mut ctrl_rx,
                active_model: &mut model,
                tool_state: &mut tool_state,
                compaction_state: &mut comp_state,
                stop_guard: &mut stop_guard,
                loop_state: &mut loop_state,
            },
        )
        .await
        .unwrap();

        drop(obs_tx);
        mail.shutdown().await.unwrap();
        actor_task.await.unwrap();
        server.await.unwrap();

        assert!(matches!(end, LoopEnd::Natural), "protocol={protocol:?}");
        assert_eq!(loop_state.turn_count, 2, "protocol={protocol:?}");
        assert!(
            loop_state.final_output_index.is_some(),
            "protocol={protocol:?}"
        );
        assert_eq!(
            loop_state.total_usage.prompt_tokens, 60,
            "protocol={protocol:?}"
        );
        assert_eq!(
            loop_state.total_usage.completion_tokens, 20,
            "protocol={protocol:?}"
        );

        let req1 = cap_rx.recv().await.unwrap();
        let req2 = cap_rx.recv().await.unwrap();
        let json1: Value = serde_json::from_str(&req1.body).unwrap();
        let json2: Value = serde_json::from_str(&req2.body).unwrap();
        assert_eq!(json1["stream"], Value::Bool(true), "protocol={protocol:?}");
        assert!(json1["tools"].as_array().is_some_and(|t| t.len() == 1));
        assert!(
            req2.body.contains("VAL_alpha"),
            "Turn 2 HTTP request must carry tool output VAL_alpha for {protocol:?}"
        );
        assert_eq!(json2["stream"], Value::Bool(true));

        let mut saw_tool_completed = false;
        let mut saw_loop_finished = false;
        while let Some(ev) = obs_rx.recv().await {
            match ev {
                Event::ToolCallCompleted { tool_name, .. } if tool_name.as_str() == "lookup" => {
                    saw_tool_completed = true;
                }
                Event::AgentLoopFinished { .. } => {
                    saw_loop_finished = true;
                }
                _ => {}
            }
        }
        assert!(saw_tool_completed, "protocol={protocol:?}");
        assert!(saw_loop_finished, "protocol={protocol:?}");
    }
}

// ============================================================================
// H2: 真实 HTTP 503 重试耗尽 -> 自动切换 UnaryBytes 非流式 HTTP 回退成功
// ============================================================================

#[tokio::test]
async fn h02_real_http_retry_exhaustion_falls_back_to_unary_bytes() {
    let unary_json = r#"{"id":"cmpl_u1","object":"chat.completion","created":1,"model":"gpt-test","choices":[{"index":0,"message":{"role":"assistant","content":"recovered via unary"},"finish_reason":"stop"}],"usage":{"prompt_tokens":15,"completion_tokens":5,"total_tokens":20}}"#;
    let (addr, mut cap_rx, server) = spawn_http_script(vec![
        ScriptedReply::Json {
            status: "503 Service Unavailable",
            body: r#"{"error":{"message":"overloaded","type":"overloaded_error"}}"#.to_owned(),
        },
        ScriptedReply::Json {
            status: "503 Service Unavailable",
            body: r#"{"error":{"message":"overloaded","type":"overloaded_error"}}"#.to_owned(),
        },
        ScriptedReply::Json {
            status: "200 OK",
            body: unary_json.to_owned(),
        },
    ])
    .await;

    let (mail, actor_task) = SamplerActor::spawn(SamplerActorConfig::default());
    let reg = build_tool_registry(Vec::new());
    let rt = DefaultToolRuntime::new();
    let comp = V1CompactionStrategy::new(V1Config::default(), mail.clone());
    let mut hooks = NoopAgentLoopHook;
    let mut perm = bypass_permission();
    let cancel = CancellationToken::new();
    let cfg = AgentLoopConfig {
        overloaded_max_retries: 1,
        retry_base_delay_ms: 1,
        enable_non_streaming_fallback: true,
        ..AgentLoopConfig::default()
    };

    let mut ctx = Context::new();
    let (ptx, mut prx) = prompt_queue();
    push_user(&ptx, "hello unary fallback");
    let mut pending = PromptPendingQueue::default();
    let (_ctrl_tx, mut ctrl_rx) = loop_control_channel();
    let mut model = make_http_model(&addr, ApiProtocol::OpenAiChatCompletions, 100_000);
    let mut tool_state = ToolSessionState::new(reg);
    let mut comp_state = CompactionState::default();
    let mut stop_guard = StopGuard::default();
    let mut loop_state = LoopState::default();

    let end = run_agent_loop(
        LoopDeps {
            session_id: SessionId::now_v7(),
            system_prompt: None,
            sampler: &mail,
            tool_runtime: &rt,
            compaction: &comp,
            hooks: &mut hooks,
            permission: &mut perm,
            permission_tx: None,
            observation: None,
            services: Arc::new(ServiceMap::new()),
            cancel: &cancel,
            config: &cfg,
            reconstruction_provider: None,
        },
        LoopIo {
            context: &mut ctx,
            prompt_rx: &mut prx,
            pending_queue: &mut pending,
            control_rx: &mut ctrl_rx,
            active_model: &mut model,
            tool_state: &mut tool_state,
            compaction_state: &mut comp_state,
            stop_guard: &mut stop_guard,
            loop_state: &mut loop_state,
        },
    )
    .await
    .unwrap();

    mail.shutdown().await.unwrap();
    actor_task.await.unwrap();
    server.await.unwrap();

    assert!(matches!(end, LoopEnd::Natural));
    let r1: Value = serde_json::from_str(&cap_rx.recv().await.unwrap().body).unwrap();
    let r2: Value = serde_json::from_str(&cap_rx.recv().await.unwrap().body).unwrap();
    let r3: Value = serde_json::from_str(&cap_rx.recv().await.unwrap().body).unwrap();
    assert_eq!(r1["stream"], Value::Bool(true));
    assert_eq!(r2["stream"], Value::Bool(true));
    assert_eq!(
        r3["stream"],
        Value::Bool(false),
        "fallback attempt must send stream=false over HTTP"
    );
    assert_eq!(ctx.last().unwrap().text_content(), "recovered via unary");
}

// ============================================================================
// H3: 真实 HTTP Chat Completions MaxTokens 截断工具 JSON -> 解码器单遍检出 MalformedToolCall -> 自愈收敛
// ============================================================================

#[tokio::test]
async fn h03_real_http_chat_completions_max_tokens_truncated_tool_recovery() {
    let trunc_sse = concat!(
        "data: {\"id\":\"cmpl_t1\",\"object\":\"chat.completion.chunk\",\"created\":1,\"model\":\"gpt-test\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"tool_calls\":[{\"index\":0,\"id\":\"call_cut\",\"type\":\"function\",\"function\":{\"name\":\"echo\",\"arguments\":\"{\\\"x\\\":\\\"unterminated\"}}]},\"finish_reason\":null}]}\n\n",
        "data: {\"id\":\"cmpl_t1\",\"object\":\"chat.completion.chunk\",\"created\":1,\"model\":\"gpt-test\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"length\"}],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":20,\"total_tokens\":30}}\n\n",
        "data: [DONE]\n\n",
    );
    let ok_sse = concat!(
        "data: {\"id\":\"cmpl_t2\",\"object\":\"chat.completion.chunk\",\"created\":2,\"model\":\"gpt-test\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"repaired cleanly\"},\"finish_reason\":null}]}\n\n",
        "data: {\"id\":\"cmpl_t2\",\"object\":\"chat.completion.chunk\",\"created\":2,\"model\":\"gpt-test\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":25,\"completion_tokens\":6,\"total_tokens\":31}}\n\n",
        "data: [DONE]\n\n",
    );

    let (addr, mut cap_rx, server) = spawn_http_script(vec![
        ScriptedReply::Sse(trunc_sse.to_owned()),
        ScriptedReply::Sse(ok_sse.to_owned()),
    ])
    .await;

    let (mail, actor_task) = SamplerActor::spawn(SamplerActorConfig::default());
    let reg = build_tool_registry(vec![(
        "echo",
        ToolKind::Read,
        true,
        Arc::new(|_, _| Box::pin(async { panic!("truncated tool must never execute") })),
    )]);
    let rt = DefaultToolRuntime::new();
    let comp = V1CompactionStrategy::new(V1Config::default(), mail.clone());
    let mut hooks = NoopAgentLoopHook;
    let mut perm = bypass_permission();
    let cancel = CancellationToken::new();
    let cfg = AgentLoopConfig::default();

    let mut ctx = Context::new();
    let (ptx, mut prx) = prompt_queue();
    push_user(&ptx, "call echo");
    let mut pending = PromptPendingQueue::default();
    let (_ctrl_tx, mut ctrl_rx) = loop_control_channel();
    let mut model = make_http_model(&addr, ApiProtocol::OpenAiChatCompletions, 100_000);
    let mut tool_state = ToolSessionState::new(reg);
    let mut comp_state = CompactionState::default();
    let mut stop_guard = StopGuard::default();
    let mut loop_state = LoopState::default();

    let end = run_agent_loop(
        LoopDeps {
            session_id: SessionId::now_v7(),
            system_prompt: None,
            sampler: &mail,
            tool_runtime: &rt,
            compaction: &comp,
            hooks: &mut hooks,
            permission: &mut perm,
            permission_tx: None,
            observation: None,
            services: Arc::new(ServiceMap::new()),
            cancel: &cancel,
            config: &cfg,
            reconstruction_provider: None,
        },
        LoopIo {
            context: &mut ctx,
            prompt_rx: &mut prx,
            pending_queue: &mut pending,
            control_rx: &mut ctrl_rx,
            active_model: &mut model,
            tool_state: &mut tool_state,
            compaction_state: &mut comp_state,
            stop_guard: &mut stop_guard,
            loop_state: &mut loop_state,
        },
    )
    .await
    .unwrap();

    mail.shutdown().await.unwrap();
    actor_task.await.unwrap();
    server.await.unwrap();

    assert!(matches!(end, LoopEnd::Natural));
    let _req1 = cap_rx.recv().await.unwrap();
    let req2 = cap_rx.recv().await.unwrap();
    assert!(
        req2.body.contains("max output token limit"),
        "Turn 2 must inject factual max_tokens tool-cut notice"
    );
    assert!(
        !ctx.conversations().iter().any(
            |item| matches!(item, ConversationItem::Assistant(a) if a.tool_uses().next().is_some())
        ),
        "truncated malformed ToolUse must never be written into Context"
    );
}

// ============================================================================
// H4: 真实 HTTP 拒图剥离 + 真实 HTTP 400 溢出触发 V1CompactionStrategy 真实网络压缩与双轨记账
// ============================================================================

#[tokio::test]
async fn h04_real_http_image_strip_and_overflow_v1_compaction() {
    let summary_sse = concat!(
        "data: {\"id\":\"cmpl_sum\",\"object\":\"chat.completion.chunk\",\"created\":1,\"model\":\"gpt-test\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"<summary>\\n1. User Goal: verify full end-to-end image stripping and context length overflow recovery over real HTTP and SamplerActor.\\n2. Key Facts & Constraints: critical token secret=OMEGA-42 must be preserved verbatim across compaction boundaries.\\n3. Current Progress & Next Steps: prior four historical turns were compacted cleanly; resume the latest user prompt immediately.\\n</summary>\"},\"finish_reason\":null}]}\n\n",
        "data: {\"id\":\"cmpl_sum\",\"object\":\"chat.completion.chunk\",\"created\":1,\"model\":\"gpt-test\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":120,\"completion_tokens\":35,\"total_tokens\":155}}\n\n",
        "data: [DONE]\n\n",
    );
    let final_sse = concat!(
        "data: {\"id\":\"cmpl_ok\",\"object\":\"chat.completion.chunk\",\"created\":2,\"model\":\"gpt-test\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"OMEGA-42 confirmed\"},\"finish_reason\":null}]}\n\n",
        "data: {\"id\":\"cmpl_ok\",\"object\":\"chat.completion.chunk\",\"created\":2,\"model\":\"gpt-test\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":60,\"completion_tokens\":10,\"total_tokens\":70}}\n\n",
        "data: [DONE]\n\n",
    );

    let (addr, mut cap_rx, server) = spawn_http_script(vec![
        // Attempt 1: 拒图 400 -> 原地剥图
        ScriptedReply::Json {
            status: "400 Bad Request",
            body: r#"{"error":{"code":"invalid_image","message":"could not process image"}}"#.to_owned(),
        },
        // Attempt 2: 溢出 400 -> 触发真实 V1CompactionStrategy 发包压缩
        ScriptedReply::Json {
            status: "400 Bad Request",
            body: r#"{"error":{"code":"context_length_exceeded","message":"maximum context length exceeded"}}"#.to_owned(),
        },
        // Compaction HTTP call (SSE stream，与 V1CompactionStrategy 默认 stream=true 一致) -> 返回真实摘要
        ScriptedReply::Sse(summary_sse.to_owned()),
        // Attempt 3: 压缩后重发 -> SSE 成功收敛
        ScriptedReply::Sse(final_sse.to_owned()),
    ])
    .await;

    let (mail, actor_task) = SamplerActor::spawn(SamplerActorConfig::default());
    let reg = build_tool_registry(Vec::new());
    let rt = DefaultToolRuntime::new();
    let v1_cfg = V1Config {
        tail_retention: TailRetention::RecentTurns { max_tokens: 128 },
        ..V1Config::default()
    };
    let comp = V1CompactionStrategy::new(v1_cfg, mail.clone());
    let mut hooks = NoopAgentLoopHook;
    let mut perm = bypass_permission();
    let (obs_tx, mut obs_rx) = observation_channel(ChannelCapacity::try_new(64).unwrap());
    let cancel = CancellationToken::new();
    let cfg = AgentLoopConfig::default();

    let mut ctx = Context::new();
    // 预置多轮足够大的历史以确保 V1CompactionStrategy 能压缩掉 >=5% 体积
    for i in 0..4 {
        let padding = "history_detail_payload_OMEGA-42 ".repeat(80);
        ctx.push(ConversationItem::User(UserItem::from_prompt(
            Prompt::user_text(
                PromptId::now_v7(),
                Timestamp::new(1_700_000_000_000 + i),
                format!("turn {i}: {padding}"),
            ),
        )));
    }
    let (ptx, mut prx) = prompt_queue();
    ptx.send(QueueRecord::Push {
        prompt: Prompt {
            id: PromptId::now_v7(),
            source: PromptSource::User,
            delivery: Delivery::Steering,
            created_at: Timestamp::new(1_700_000_000_100),
            trust: TrustLevel::Human,
            content: vec![
                PromptContent::text("inspect this image"),
                PromptContent::Image(Image::base64_png("iVBORw0KGgo=", None)),
            ],
        },
        follow_up: FollowUpMode::Single,
    })
    .unwrap();

    let mut pending = PromptPendingQueue::default();
    let (_ctrl_tx, mut ctrl_rx) = loop_control_channel();
    let mut model = make_http_model(&addr, ApiProtocol::OpenAiChatCompletions, 100_000);
    let mut tool_state = ToolSessionState::new(reg);
    let mut comp_state = CompactionState::default();
    let mut stop_guard = StopGuard::default();
    let mut loop_state = LoopState::default();

    let end = timeout(
        Duration::from_secs(10),
        run_agent_loop(
            LoopDeps {
                session_id: SessionId::now_v7(),
                system_prompt: None,
                sampler: &mail,
                tool_runtime: &rt,
                compaction: &comp,
                hooks: &mut hooks,
                permission: &mut perm,
                permission_tx: None,
                observation: Some(&obs_tx),
                services: Arc::new(ServiceMap::new()),
                cancel: &cancel,
                config: &cfg,
                reconstruction_provider: None,
            },
            LoopIo {
                context: &mut ctx,
                prompt_rx: &mut prx,
                pending_queue: &mut pending,
                control_rx: &mut ctrl_rx,
                active_model: &mut model,
                tool_state: &mut tool_state,
                compaction_state: &mut comp_state,
                stop_guard: &mut stop_guard,
                loop_state: &mut loop_state,
            },
        ),
    )
    .await
    .unwrap_or_else(|_| {
        let mut seen = Vec::new();
        while let Ok(req) = cap_rx.try_recv() {
            seen.push((req.request_line, req.body.len()));
        }
        panic!("h04 run_agent_loop timed out! captured HTTP requests: {seen:?}");
    })
    .unwrap();

    drop(obs_tx);
    mail.shutdown().await.unwrap();
    actor_task.await.unwrap();
    server.await.unwrap();

    assert!(matches!(end, LoopEnd::Natural));
    assert!(loop_state.context_compacted);
    // 总用量 = 压缩用量(155) + 末次主采样(70) = 225，且主采样水位锚点仅受主采样影响
    assert_eq!(loop_state.total_usage.total_tokens, 225);

    let req1 = cap_rx.recv().await.unwrap();
    let req2 = cap_rx.recv().await.unwrap();
    let req_compact = cap_rx.recv().await.unwrap();
    let req3 = cap_rx.recv().await.unwrap();
    assert!(
        req1.body.contains("iVBORw0KGgo="),
        "Attempt 1 must include image"
    );
    assert!(
        !req2.body.contains("iVBORw0KGgo="),
        "Attempt 2 must have stripped image"
    );
    assert!(req_compact.request_line.contains("/v1/chat/completions"));
    assert!(
        req3.body.contains("OMEGA-42"),
        "Post-compaction retry must retain summary fact"
    );

    let mut saw_strip = false;
    let mut saw_compact = false;
    while let Some(ev) = obs_rx.recv().await {
        match ev {
            Event::ImageStripped {
                stripped_count: 1, ..
            } => saw_strip = true,
            Event::CompactionCompleted {
                before_tokens,
                after_tokens,
                ..
            } if after_tokens < before_tokens => saw_compact = true,
            _ => {}
        }
    }
    assert!(saw_strip);
    assert!(saw_compact);
}

// ============================================================================
// H5: 真实 HTTP 流中审批挂起 + Preempt 强行抢占（真断连 + 撤回审批 + 1:1 抢救 + 优先消费抢占 Prompt）
// ============================================================================

#[tokio::test]
async fn h05_real_http_mid_stream_preempt_with_human_approval_and_salvage() {
    let prefix_sse = concat!(
        "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_p1\",\"type\":\"message\",\"role\":\"assistant\",\"model\":\"claude-test\",\"content\":[],\"stop_reason\":null,\"stop_sequence\":null,\"usage\":{\"input_tokens\":10,\"output_tokens\":1}}}\n\n",
        "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"tool_use\",\"id\":\"call_r\",\"name\":\"fast_read\",\"input\":{}}}\n\n",
        "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"x\\\":\\\"ok\\\"}\"}}\n\n",
        "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
        "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":1,\"content_block\":{\"type\":\"tool_use\",\"id\":\"call_w\",\"name\":\"danger_write\",\"input\":{}}}\n\n",
        "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"x\\\":\\\"rm\\\"}\"}}\n\n",
        "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":1}\n\n",
    );
    let preempt_reply = concat!(
        "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_p2\",\"type\":\"message\",\"role\":\"assistant\",\"model\":\"claude-test\",\"content\":[],\"stop_reason\":null,\"stop_sequence\":null,\"usage\":{\"input_tokens\":30,\"output_tokens\":1}}}\n\n",
        "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
        "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"handled urgent preempt\"}}\n\n",
        "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
        "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\",\"stop_sequence\":null},\"usage\":{\"output_tokens\":5}}\n\n",
        "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
    );

    let (addr, mut cap_rx, server) = spawn_http_script(vec![
        ScriptedReply::SseThenHold {
            prefix: prefix_sse.to_owned(),
            hold_ms: 4_000,
        },
        ScriptedReply::Sse(preempt_reply.to_owned()),
    ])
    .await;

    let (mail, actor_task) = SamplerActor::spawn(SamplerActorConfig::default());
    let reg = build_tool_registry(vec![
        (
            "fast_read",
            ToolKind::Read,
            true,
            Arc::new(|_, _| Box::pin(async { Ok(ToolOutput::ok_text("READ_RESULT")) })),
        ),
        (
            "danger_write",
            ToolKind::Write,
            false,
            Arc::new(|_, _| Box::pin(async { Ok(ToolOutput::ok_text("SHOULD_NOT_RUN")) })),
        ),
    ]);
    let rt = DefaultToolRuntime::new();
    let comp = V1CompactionStrategy::new(V1Config::default(), mail.clone());
    let mut hooks = NoopAgentLoopHook;
    let mut perm = default_permission();
    let (perm_tx, mut perm_rx) = mpsc::channel::<PermissionRequest>(4);
    let (obs_tx, mut obs_rx) = observation_channel(ChannelCapacity::try_new(64).unwrap());
    let (ctrl_tx, mut ctrl_rx) = loop_control_channel();
    let (ptx, mut prx) = prompt_queue();
    let cancel = CancellationToken::new();

    push_user(&ptx, "run read and write");
    let urgent_id = PromptId::now_v7();
    let ptx_preempt = ptx.clone();
    let ctrl_preempt = ctrl_tx.clone();
    let (asked_tx, asked_rx) = oneshot::channel::<()>();

    let approver = tokio::spawn(async move {
        let req = perm_rx.recv().await.unwrap();
        assert_eq!(req.tool_name.as_str(), "danger_write");
        let _ = asked_tx.send(());
        // 等待 fast_read 落地后发起强行抢占（不放行 danger_write）
        sleep(Duration::from_millis(40)).await;
        ptx_preempt
            .send(QueueRecord::Push {
                prompt: Prompt {
                    id: urgent_id,
                    source: PromptSource::User,
                    delivery: Delivery::FollowUp,
                    created_at: Timestamp::new(1_700_000_000_500),
                    trust: TrustLevel::Human,
                    content: vec![PromptContent::text("URGENT_PREEMPT_NOW")],
                },
                follow_up: FollowUpMode::Single,
            })
            .unwrap();
        let _ = ctrl_preempt.send(LoopControlCommand::Preempt {
            prompt_id: urgent_id,
        });
        drop(req);
    });

    let mut ctx = Context::new();
    let mut pending = PromptPendingQueue::default();
    let mut model = make_http_model(&addr, ApiProtocol::AnthropicMessages, 100_000);
    let mut tool_state = ToolSessionState::new(reg);
    let mut comp_state = CompactionState::default();
    let mut stop_guard = StopGuard::default();
    let mut loop_state = LoopState::default();
    let cfg = AgentLoopConfig::default();

    let end = run_agent_loop(
        LoopDeps {
            session_id: SessionId::now_v7(),
            system_prompt: None,
            sampler: &mail,
            tool_runtime: &rt,
            compaction: &comp,
            hooks: &mut hooks,
            permission: &mut perm,
            permission_tx: Some(&perm_tx),
            observation: Some(&obs_tx),
            services: Arc::new(ServiceMap::new()),
            cancel: &cancel,
            config: &cfg,
            reconstruction_provider: None,
        },
        LoopIo {
            context: &mut ctx,
            prompt_rx: &mut prx,
            pending_queue: &mut pending,
            control_rx: &mut ctrl_rx,
            active_model: &mut model,
            tool_state: &mut tool_state,
            compaction_state: &mut comp_state,
            stop_guard: &mut stop_guard,
            loop_state: &mut loop_state,
        },
    )
    .await
    .unwrap();

    asked_rx.await.unwrap();
    approver.await.unwrap();
    drop(obs_tx);
    mail.shutdown().await.unwrap();
    actor_task.await.unwrap();
    server.abort();

    assert!(matches!(end, LoopEnd::Natural));
    let _req1 = cap_rx.recv().await.unwrap();
    let req2 = cap_rx.recv().await.unwrap();
    assert!(
        req2.body.contains("READ_RESULT"),
        "salvaged read result must be sent in Turn 2"
    );
    assert!(
        req2.body.contains("URGENT_PREEMPT_NOW"),
        "preempted prompt must be claimed in Turn 2"
    );
    assert!(!req2.body.contains("SHOULD_NOT_RUN"));

    let mut saw_withdrawn = false;
    let mut saw_interrupted = false;
    while let Some(ev) = obs_rx.recv().await {
        match ev {
            Event::ToolApprovalWithdrawn { tool_call_id, .. }
                if tool_call_id.as_str() == "call_w" =>
            {
                saw_withdrawn = true;
            }
            Event::TurnInterrupted {
                reason: TurnInterruptReason::UserAbort,
                ..
            } => {
                saw_interrupted = true;
            }
            Event::ToolPermissionDecided {
                actor: PermissionActor::User,
                decision: PermissionDecision::AllowOnce,
                ..
            } => panic!("preempted write must not be approved"),
            _ => {}
        }
    }
    assert!(saw_withdrawn);
    assert!(saw_interrupted);
    let _ = (PermissionAnswer::Cancel, CompactionTrigger::Manual);
}
