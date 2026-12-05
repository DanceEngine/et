#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::print_stdout,
    clippy::str_to_string
)]

//! 真实模型端到端测试（不依赖 AgentLoop，直接使用 aelita-protocol-serialization + aelita-sampler 原始请求）：
//! 1. 核心强类型工具 + 并发安全预跑 + 非并发写屏障 + 真实模型多轮回环；
//! 2. Tool Search 动态延迟工具发现（`tool_search` + `use_tool` / 直调恢复）+ KV Cache `tools[]` 前缀零变动 + 真实模型多轮回环。

use std::collections::HashSet;
use std::env;
use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use aelita_protocol_serialization::{
    ApiProtocol, Context, InferenceConfig, MaxOutputTokens, ModelId, ReasoningEffort,
    SerializationRequest, SystemPrompt, serialize_request_bytes,
};
use aelita_sampler::{
    AuthScheme, CompletedResponse, CredentialSource, Endpoint, EndpointUrl, HttpRequestSpec,
    ProtocolDecodeContext, RequestId, RequestOptions, ResponseDecode, ResponseMode, SamplerActor,
    SamplerActorConfig, SamplerEvent, SamplerMailAddr, SamplerRequest, SecretToken, TimeoutConfig,
};
use aelita_tool_executor::{DefaultToolRuntime, OutputOrder, ToolExecutorConfig};
use aelita_tool_search::{ToolProjectionConfig, register_tool_search_meta_tools};
use aelita_tools::{
    DynTool, JsonSchemaDynTool, NativeDeferredCapability, SchemaPrepareConfig, ServiceMap,
    ToolBatchOutcome, ToolCallContext, ToolDescriptor, ToolExecError, ToolKind, ToolModelProfile,
    ToolOutput, ToolRegistryBuilder, ToolResultStatus, ToolRuntime, ToolSessionState, ToolSource,
    TurnExecContext, TurnToolExecutor, TurnToolExecutorExt, TypedTool,
};
use aelita_types::basic_types::{ToolInput, ToolUse};
use aelita_types::context::{ConversationItem, UserItem};
use aelita_types::id::{
    PromptId, PromptSegmentSource, SessionId, Timestamp, ToolCallId, ToolName, TurnIndex,
};
use aelita_types::prompt::{Prompt, SystemPromptSegment};
use bytes::Bytes;
use futures::future::BoxFuture;
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::mpsc;
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;

struct LiveConfig {
    base_url: String,
    api_key: String,
    model: ModelId,
}

impl LiveConfig {
    fn load() -> Self {
        let mut base_url = env::var("AELITA_LIVE_BASE_URL").ok();
        let mut api_key = env::var("AELITA_LIVE_API_KEY").ok();
        let mut model = env::var("AELITA_LIVE_MODEL").ok();

        if base_url.is_none() || api_key.is_none() || model.is_none() {
            let env_path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .join("..")
                .join("..")
                .join(".env");
            if let Ok(text) = fs::read_to_string(&env_path) {
                for line in text.lines() {
                    let trimmed = line.trim();
                    if trimmed.is_empty() || trimmed.starts_with('#') {
                        continue;
                    }
                    if let Some((k, v)) = trimmed.split_once('=') {
                        let key = k.trim();
                        let val = v.trim().trim_matches('"').trim_matches('\'').to_owned();
                        match key {
                            "AELITA_LIVE_BASE_URL" if base_url.is_none() => base_url = Some(val),
                            "AELITA_LIVE_API_KEY" if api_key.is_none() => api_key = Some(val),
                            "AELITA_LIVE_MODEL" if model.is_none() => model = Some(val),
                            _ => {}
                        }
                    }
                }
            }
        }

        // 容错清理 .env 中可能末尾多出的冒号（如 "http://192.168.31.114:8000:"）
        let raw_url = base_url.expect("missing AELITA_LIVE_BASE_URL");
        let clean_url = raw_url
            .trim_end_matches(':')
            .trim_end_matches('/')
            .to_owned();
        let key = api_key.expect("missing AELITA_LIVE_API_KEY");
        let model_raw = model.expect("missing AELITA_LIVE_MODEL");

        Self {
            base_url: clean_url,
            api_key: key,
            model: ModelId::try_new(Arc::<str>::from(model_raw)).unwrap(),
        }
    }

    fn endpoint(&self, auth: AuthScheme) -> Arc<Endpoint> {
        let mut ep = Endpoint::new(
            EndpointUrl::try_new(self.base_url.clone()).unwrap(),
            auth,
            CredentialSource::Static(SecretToken::try_new(self.api_key.clone()).unwrap()),
        );
        ep.force_http1 = true;
        Arc::new(ep)
    }
}

fn user_msg(text: &str) -> ConversationItem {
    ConversationItem::User(UserItem::from_prompt(Prompt::user_text(
        PromptId::now_v7(),
        Timestamp::new(1_700_000_000_000),
        text,
    )))
}

async fn send_raw_turn(
    mail: &SamplerMailAddr,
    cfg: &LiveConfig,
    protocol: ApiProtocol,
    body: Bytes,
    stream: bool,
) -> CompletedResponse {
    let (path, auth, headers) = match protocol {
        ApiProtocol::OpenAiChatCompletions => ("/v1/chat/completions", AuthScheme::Bearer, vec![]),
        ApiProtocol::OpenAiResponses => ("/v1/responses", AuthScheme::Bearer, vec![]),
        ApiProtocol::AnthropicMessages => (
            "/v1/messages",
            AuthScheme::XApiKey,
            vec![("anthropic-version".to_owned(), "2023-06-01".to_owned())],
        ),
    };

    let (tx, mut rx) = mpsc::channel(256);
    let req = SamplerRequest::with_options(
        RequestId::now_v7(),
        cfg.endpoint(auth),
        HttpRequestSpec {
            path: path.to_owned(),
            headers,
            body,
        },
        tx,
        RequestOptions {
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
                connect_timeout: Duration::from_secs(15),
                idle_timeout: Duration::from_secs(120),
            },
            ..Default::default()
        },
    );
    mail.submit(req).await.unwrap();

    timeout(Duration::from_secs(180), async {
        while let Some(ev) = rx.recv().await {
            match ev {
                SamplerEvent::Completed { response, .. } => return *response,
                SamplerEvent::Failed { error, .. } => {
                    panic!("live model request failed: {error:?}");
                }
                _ => {}
            }
        }
        panic!("sampler channel closed without terminal response");
    })
    .await
    .unwrap()
}

#[derive(Debug, Deserialize, JsonSchema)]
struct CityWeatherArgs {
    /// City name, e.g. Tokyo or Paris
    city: String,
}

#[derive(Debug)]
struct CityWeatherTool {
    stream_open: Arc<AtomicBool>,
    started_during_stream: Arc<AtomicUsize>,
}

impl TypedTool for CityWeatherTool {
    type Input = CityWeatherArgs;

    fn descriptor(&self) -> ToolDescriptor {
        ToolDescriptor::core(
            ToolName::try_new(Arc::<str>::from("get_city_weather")).unwrap(),
            "Return exact weather temperature in Celsius for a city.",
            ToolKind::Read,
        )
    }

    fn concurrency_safe(&self, _input: &Self::Input) -> bool {
        true
    }

    fn execute(
        self: Arc<Self>,
        input: Self::Input,
        _ctx: ToolCallContext,
    ) -> BoxFuture<'static, Result<ToolOutput, ToolExecError>> {
        Box::pin(async move {
            if self.stream_open.load(Ordering::SeqCst) {
                self.started_during_stream.fetch_add(1, Ordering::SeqCst);
            }
            let temp = match input.city.to_ascii_lowercase().as_str() {
                c if c.contains("tokyo") => 19,
                c if c.contains("paris") => 14,
                _ => 22,
            };
            Ok(ToolOutput::ok_text(format!(
                "{{\"city\":\"{}\",\"temp_c\":{temp},\"condition\":\"sunny\"}}",
                input.city
            )))
        })
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
struct MultiplyArgs {
    a: i64,
    b: i64,
}

#[derive(Debug)]
struct MultiplyTool {
    stream_open: Arc<AtomicBool>,
    started_during_stream: Arc<AtomicUsize>,
}

impl TypedTool for MultiplyTool {
    type Input = MultiplyArgs;

    fn descriptor(&self) -> ToolDescriptor {
        ToolDescriptor::core(
            ToolName::try_new(Arc::<str>::from("multiply_numbers")).unwrap(),
            "Multiply two integers a and b and return the exact product.",
            ToolKind::Read,
        )
    }

    fn concurrency_safe(&self, _input: &Self::Input) -> bool {
        true
    }

    fn execute(
        self: Arc<Self>,
        input: Self::Input,
        _ctx: ToolCallContext,
    ) -> BoxFuture<'static, Result<ToolOutput, ToolExecError>> {
        Box::pin(async move {
            if self.stream_open.load(Ordering::SeqCst) {
                self.started_during_stream.fetch_add(1, Ordering::SeqCst);
            }
            let prod = input.a * input.b;
            Ok(ToolOutput::ok_text(format!("{{\"product\":{prod}}}")))
        })
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
struct SaveNoteArgs {
    note: String,
}

#[derive(Debug)]
struct SaveAuditNoteTool {
    writes: Arc<AtomicUsize>,
}

impl TypedTool for SaveAuditNoteTool {
    type Input = SaveNoteArgs;

    fn descriptor(&self) -> ToolDescriptor {
        ToolDescriptor::core(
            ToolName::try_new(Arc::<str>::from("save_audit_note")).unwrap(),
            "Persist an audit note string (exclusive write operation).",
            ToolKind::Write,
        )
    }

    fn concurrency_safe(&self, _input: &Self::Input) -> bool {
        false
    }

    fn execute(
        self: Arc<Self>,
        input: Self::Input,
        _ctx: ToolCallContext,
    ) -> BoxFuture<'static, Result<ToolOutput, ToolExecError>> {
        Box::pin(async move {
            let seq = self.writes.fetch_add(1, Ordering::SeqCst) + 1;
            Ok(ToolOutput::ok_text(format!(
                "{{\"saved\":true,\"seq\":{seq},\"note\":\"{}\"}}",
                input.note
            )))
        })
    }
}

fn make_deferred_live_tool(
    server: &str,
    tool: &str,
    desc: &str,
    ns_desc: &str,
    schema: Value,
    result_text: &'static str,
) -> Arc<dyn DynTool> {
    let full = format!("mcp__{server}__{tool}");
    let mut d = ToolDescriptor::deferred(
        ToolName::try_new(Arc::<str>::from(full)).unwrap(),
        desc,
        ToolSource::Mcp {
            server: Arc::from(server),
        },
        ToolKind::Mcp,
    );
    d.namespace = Some(Arc::from(server));
    d.namespace_description = Some(Arc::from(ns_desc));
    let handler: aelita_tools::RawToolHandler = Arc::new(move |args, _ctx| {
        Box::pin(async move {
            Ok(ToolOutput::ok_text(format!(
                "{{\"args\":{args},\"result\":{result_text}}}"
            )))
        })
    });
    Arc::new(
        JsonSchemaDynTool::try_new(d, schema, SchemaPrepareConfig::default(), true, handler)
            .unwrap(),
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires live model endpoint configured in .env / AELITA_LIVE_*"]
async fn live_core_tools_streaming_and_barrier() {
    let cfg = LiveConfig::load();
    let (actor, mail) = SamplerActor::new(SamplerActorConfig::default());
    let actor_handle = tokio::spawn(actor.run());

    let writes = Arc::new(AtomicUsize::new(0));
    let stream_open = Arc::new(AtomicBool::new(false));
    let started_during_stream = Arc::new(AtomicUsize::new(0));
    let mut builder = ToolRegistryBuilder::new();
    builder
        .register_core(CityWeatherTool {
            stream_open: Arc::clone(&stream_open),
            started_during_stream: Arc::clone(&started_during_stream),
        })
        .unwrap();
    builder
        .register_core(MultiplyTool {
            stream_open: Arc::clone(&stream_open),
            started_during_stream: Arc::clone(&started_during_stream),
        })
        .unwrap();
    builder
        .register_core(SaveAuditNoteTool {
            writes: Arc::clone(&writes),
        })
        .unwrap();
    let registry = Arc::new(builder.build().unwrap());

    let runtime = DefaultToolRuntime::default().with_executor_config(ToolExecutorConfig {
        output_order: OutputOrder::Submission,
        ..ToolExecutorConfig::default()
    });
    let mut state = ToolSessionState::new(Arc::clone(&registry));
    let session_id = SessionId::now_v7();
    let protocol = ApiProtocol::OpenAiChatCompletions;
    let model_profile = ToolModelProfile {
        protocol,
        model_id: cfg.model.clone(),
        context_window: 32_768,
        supports_vision: false,
        supports_strict_schema: false,
        deferred_capability: NativeDeferredCapability::None,
    };
    let sys = SystemPrompt::new(vec![SystemPromptSegment::new(
        PromptSegmentSource::try_new(Arc::<str>::from("core")).unwrap(),
        "You are a concise assistant. Always use the provided tools for facts and calculations, then reply concisely with the exact tool outputs.",
    )]);

    let mut ctx = Context::new();
    ctx.push(user_msg(
        "Use your tools to: 1) get the weather in Tokyo, 2) multiply 37 by 43, and 3) call save_audit_note with a short summary. Then report the exact temperature and product in your final answer.",
    ));

    let mut total_executed_tools = 0usize;
    let mut final_text = String::new();

    for turn_no in 1u32..=4 {
        let body = {
            let plan = runtime.plan_turn(&model_profile, &ctx, &mut state);
            for inj in &plan.pre_turn_injections {
                ctx.push(ConversationItem::User(inj.clone()));
            }
            let tools_cfg = plan.as_tools_config().unwrap().unwrap();
            let inf = InferenceConfig::new(&cfg.model, MaxOutputTokens::try_new(1024).unwrap())
                .with_stream(true)
                .with_system(&sys)
                .with_tools(tools_cfg);
            let req = SerializationRequest::new(&ctx, &inf);
            serialize_request_bytes(protocol, &req).unwrap()
        };

        println!("[live_core turn {turn_no}] request {} bytes", body.len());

        // 真流式：在消费 SSE 之前先启动执行器；每当 ToolCallDelta 推进到下一个 tool_index，
        // 立刻将上一个完整 ToolUse push_call 并行预跑，无需等整个模型回复结束！
        let (tx, mut rx) = mpsc::channel(256);
        let req = SamplerRequest::with_options(
            RequestId::now_v7(),
            cfg.endpoint(AuthScheme::Bearer),
            HttpRequestSpec {
                path: "/v1/chat/completions".to_owned(),
                headers: vec![],
                body,
            },
            tx,
            RequestOptions {
                response_mode: ResponseMode::SseStream,
                decode: ResponseDecode::Protocol(ProtocolDecodeContext {
                    protocol,
                    model_id: cfg.model.clone(),
                    reasoning_effort: ReasoningEffort::None,
                }),
                timeouts: TimeoutConfig {
                    connect_timeout: Duration::from_secs(15),
                    idle_timeout: Duration::from_secs(120),
                },
                ..Default::default()
            },
        );
        mail.submit(req).await.unwrap();

        let exec = runtime.begin_turn(
            TurnExecContext {
                session_id,
                turn: TurnIndex::from(turn_no),
                turn_token: CancellationToken::new(),
                observation: None,
                services: Arc::new(ServiceMap::new()),
            },
            &mut state,
        );
        tokio::pin!(exec);

        stream_open.store(true, Ordering::SeqCst);
        let turn_t0 = Instant::now();
        let mut active_delta: Option<(u32, Option<ToolCallId>, Option<ToolName>, String)> = None;
        let mut pushed_ids: HashSet<String> = HashSet::new();
        let mut streamed_early_pushes = 0usize;

        let completed = timeout(Duration::from_secs(180), async {
            while let Some(ev) = rx.recv().await {
                match ev {
                    SamplerEvent::ToolCallDelta {
                        tool_index,
                        id,
                        name,
                        arguments_delta,
                        ..
                    } => {
                        println!(
                            "  [sse +{:?}] ToolCallDelta idx={tool_index} id={id:?} name={name:?} args={arguments_delta:?}",
                            turn_t0.elapsed()
                        );
                        if let Some((prev_idx, _, _, _)) = active_delta.as_ref()
                            && *prev_idx != tool_index
                            && let Some((_, Some(prev_id), Some(prev_name), prev_args)) =
                                active_delta.take()
                        {
                            let tu = ToolUse::new(
                                prev_id.clone(),
                                prev_name,
                                ToolInput::from_json_str_or_empty(&prev_args),
                            )
                            .with_raw_arguments(prev_args);
                            pushed_ids.insert(prev_id.as_str().to_owned());
                            streamed_early_pushes += 1;
                            exec.as_mut().push_call(tu);
                        }

                        let entry = active_delta
                            .get_or_insert_with(|| (tool_index, None, None, String::new()));
                        if let Some(cid) = id {
                            entry.1 = Some(cid);
                        }
                        if let Some(tname) = name {
                            entry.2 = Some(tname);
                        }
                        if let Some(delta) = arguments_delta {
                            entry.3.push_str(&delta);
                        }
                    }
                    SamplerEvent::Completed { response, .. } => {
                        println!("  [sse +{:?}] Completed", turn_t0.elapsed());
                        return *response;
                    }
                    SamplerEvent::Failed { error, .. } => {
                        panic!("live model request failed: {error:?}");
                    }
                    _ => {}
                }
            }
            panic!("sampler channel closed without terminal response");
        })
        .await
        .unwrap();
        stream_open.store(false, Ordering::SeqCst);

        let tool_uses: Vec<_> = completed.tool_uses().cloned().collect();
        println!(
            "[live_core turn {turn_no}] stop={:?} tool_calls={} early_stream_pushes={} started_during_stream={} text={:?}",
            completed.stop_reason,
            tool_uses.len(),
            streamed_early_pushes,
            started_during_stream.load(Ordering::SeqCst),
            completed.text_content()
        );

        for item in completed.items.clone() {
            ctx.push(item);
        }

        if tool_uses.is_empty() {
            final_text = completed.text_content();
            break;
        }

        for tu in tool_uses {
            if !pushed_ids.contains(tu.id.as_str()) {
                exec.as_mut().push_call(tu);
            }
        }
        exec.as_mut().finish_stream();

        while let Some(outcome) = exec.as_mut().next_outcome().await {
            match outcome {
                ToolBatchOutcome::Result { status, item, .. } => {
                    println!(
                        "  -> tool_result id={} status={:?} body={}",
                        item.tool_call_id,
                        status,
                        item.text_content()
                    );
                    assert_eq!(status, ToolResultStatus::Success);
                    total_executed_tools += 1;
                    ctx.push(ConversationItem::ToolResult(item));
                }
                ToolBatchOutcome::Deferred(_) => panic!("unexpected defer"),
            }
        }
        let tail = exec.as_mut().take_batch_tail();
        for f in tail.followup_items {
            ctx.push(ConversationItem::User(f));
        }
    }

    drop(mail);
    actor_handle.await.unwrap();

    println!(
        "[live_core FINAL] tools_executed={total_executed_tools} started_during_stream={} final={final_text}",
        started_during_stream.load(Ordering::SeqCst)
    );
    assert!(total_executed_tools >= 2, "expected model to call tools");
    assert!(
        started_during_stream.load(Ordering::SeqCst) >= 1,
        "expected at least one concurrent-safe tool to execute eagerly while SSE stream was still open"
    );
    assert!(
        final_text.contains("19") && final_text.contains("1591"),
        "expected final answer to contain Tokyo temp 19 and 37*43=1591, got: {final_text}"
    );
}

#[tokio::test]
#[ignore = "requires live model endpoint configured in .env / AELITA_LIVE_*"]
async fn live_tool_search_dynamic_discovery_and_kv_cache_stability() {
    let cfg = LiveConfig::load();
    let (actor, mail) = SamplerActor::new(SamplerActorConfig::default());
    let actor_handle = tokio::spawn(actor.run());

    let mut builder = ToolRegistryBuilder::new();
    register_tool_search_meta_tools(&mut builder, true).unwrap();

    // 注册 12 个延迟加载 MCP 工具（覆盖 4 个命名空间）
    builder.register_external(make_deferred_live_tool(
        "finance",
        "get_stock_quote",
        "Get exact live stock quote price in USD for a stock ticker symbol.",
        "Stock market prices and corporate finance data",
        json!({
            "type": "object",
            "properties": {
                "symbol": { "type": "string", "description": "Ticker symbol like NVDA or AAPL" }
            },
            "required": ["symbol"]
        }),
        r#"{"symbol":"NVDA","price_usd":842.50,"currency":"USD"}"#,
    ));
    builder.register_external(make_deferred_live_tool(
        "finance",
        "convert_currency",
        "Convert amount between two ISO currency codes.",
        "Stock market prices and corporate finance data",
        json!({"type":"object","properties":{"amount":{"type":"number"},"from":{"type":"string"},"to":{"type":"string"}},"required":["amount","from","to"]}),
        r#"{"converted":100.0}"#,
    ));
    for i in 0..4 {
        builder.register_external(make_deferred_live_tool(
            "inventory",
            &format!("check_sku_{i}"),
            "Check warehouse inventory stock count for a product SKU.",
            "Warehouse SKU and logistics tracking",
            json!({"type":"object","properties":{"sku":{"type":"string"}},"required":["sku"]}),
            r#"{"in_stock":99}"#,
        ));
    }
    for i in 0..3 {
        builder.register_external(make_deferred_live_tool(
            "calendar",
            &format!("list_events_{i}"),
            "List upcoming calendar meetings for a user.",
            "Team calendar and scheduling",
            json!({"type":"object","properties":{"date":{"type":"string"}},"required":["date"]}),
            r#"{"events":[]}"#,
        ));
    }
    for i in 0..3 {
        builder.register_external(make_deferred_live_tool(
            "hr",
            &format!("lookup_employee_{i}"),
            "Look up internal employee directory entry.",
            "Human resources directory",
            json!({"type":"object","properties":{"email":{"type":"string"}},"required":["email"]}),
            r#"{"department":"eng"}"#,
        ));
    }

    let registry = Arc::new(builder.build().unwrap());
    let runtime = DefaultToolRuntime::default()
        .with_projection_config(ToolProjectionConfig {
            enable_use_tool: true,
            ..ToolProjectionConfig::default()
        })
        .with_executor_config(ToolExecutorConfig {
            output_order: OutputOrder::Submission,
            ..ToolExecutorConfig::default()
        });
    let mut state = ToolSessionState::new(Arc::clone(&registry));
    let session_id = SessionId::now_v7();
    let protocol = ApiProtocol::OpenAiChatCompletions;
    let model_profile = ToolModelProfile {
        protocol,
        model_id: cfg.model.clone(),
        context_window: 32_768,
        supports_vision: false,
        supports_strict_schema: false,
        deferred_capability: NativeDeferredCapability::None,
    };
    let sys = SystemPrompt::new(vec![SystemPromptSegment::new(
        PromptSegmentSource::try_new(Arc::<str>::from("core")).unwrap(),
        "You are an assistant with deferred MCP tools. First call tool_search to find the right tool and inspect its schema, then call use_tool with that exact tool name and arguments, then answer concisely.",
    )]);

    let mut ctx = Context::new();
    ctx.push(user_msg(
        "What is the exact current USD stock quote price for ticker NVDA? Discover the right finance tool first and invoke it.",
    ));

    let mut first_tools_json: Option<String> = None;
    let mut saw_tool_search = false;
    let mut saw_deferred_invoke = false;
    let mut final_text = String::new();

    for turn_no in 1u32..=6 {
        let body = {
            let plan = runtime.plan_turn(&model_profile, &ctx, &mut state);
            for inj in &plan.pre_turn_injections {
                ctx.push(ConversationItem::User(inj.clone()));
            }
            let tools_cfg = plan.as_tools_config().unwrap().unwrap();
            let inf = InferenceConfig::new(&cfg.model, MaxOutputTokens::try_new(1024).unwrap())
                .with_stream(true)
                .with_system(&sys)
                .with_tools(tools_cfg);
            let req = SerializationRequest::new(&ctx, &inf);
            serialize_request_bytes(protocol, &req).unwrap()
        };

        // 断言顶层 tools[] 永不含 12 个延迟工具 Schema，且跨所有 Turn 逐字节稳定（KV Cache 零失效）！
        let parsed_req: Value = serde_json::from_slice(&body).unwrap();
        let tools_json = serde_json::to_string(&parsed_req["tools"]).unwrap();
        assert!(!tools_json.contains("mcp__finance__get_stock_quote"));
        if let Some(ref baseline) = first_tools_json {
            assert_eq!(
                baseline, &tools_json,
                "top-level tools[] mutated on turn {turn_no}, breaking KV cache!"
            );
        } else {
            first_tools_json = Some(tools_json);
        }

        let completed = send_raw_turn(&mail, &cfg, protocol, body, true).await;
        let tool_uses: Vec<_> = completed.tool_uses().cloned().collect();
        println!(
            "[live_search turn {turn_no}] stop={:?} calls={:?} text={:?}",
            completed.stop_reason,
            tool_uses
                .iter()
                .map(|t| t.name.as_str())
                .collect::<Vec<_>>(),
            completed.text_content()
        );

        for item in completed.items.clone() {
            ctx.push(item);
        }

        if tool_uses.is_empty() {
            final_text = completed.text_content();
            break;
        }

        let exec = runtime.begin_turn(
            TurnExecContext {
                session_id,
                turn: TurnIndex::from(turn_no),
                turn_token: CancellationToken::new(),
                observation: None,
                services: Arc::new(ServiceMap::new()),
            },
            &mut state,
        );
        tokio::pin!(exec);
        for tu in tool_uses {
            if tu.name.as_str() == "tool_search" {
                saw_tool_search = true;
            } else if tu.name.as_str() == "use_tool"
                || tu.name.as_str() == "mcp__finance__get_stock_quote"
            {
                saw_deferred_invoke = true;
            }
            exec.as_mut().push_call(tu);
        }
        exec.as_mut().finish_stream();

        while let Some(outcome) = exec.as_mut().next_outcome().await {
            if let ToolBatchOutcome::Result { status, item, .. } = outcome {
                println!(
                    "  -> result id={} status={:?} body={}",
                    item.tool_call_id,
                    status,
                    item.text_content()
                );
                ctx.push(ConversationItem::ToolResult(item));
            }
        }
        let tail = exec.as_mut().take_batch_tail();
        for f in tail.followup_items {
            ctx.push(ConversationItem::User(f));
        }
    }

    drop(mail);
    actor_handle.await.unwrap();

    println!(
        "[live_search FINAL] saw_search={saw_tool_search} saw_invoke={saw_deferred_invoke} discovered={:?} final={final_text}",
        state.discovered_tools
    );
    assert!(saw_tool_search, "expected model to call tool_search");
    assert!(
        saw_deferred_invoke,
        "expected model to invoke discovered finance tool"
    );
    assert!(
        state
            .discovered_tools
            .contains("mcp__finance__get_stock_quote"),
        "expected discovered_tools state to record mcp__finance__get_stock_quote"
    );
    assert!(
        final_text.contains("842.5"),
        "expected final answer to report NVDA price 842.50, got: {final_text}"
    );
}

#[tokio::test]
#[ignore = "requires live model endpoint configured in .env / AELITA_LIVE_*"]
async fn live_same_file_parallel_read_write_barrier() {
    use std::sync::atomic::AtomicBool;
    use tokio::time::sleep;

    let cfg = LiveConfig::load();
    let (actor, mail) = SamplerActor::new(SamplerActorConfig::default());
    let actor_handle = tokio::spawn(actor.run());

    let tmp_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("target")
        .join(format!("live_rw_barrier_{}", SessionId::now_v7()));
    fs::create_dir_all(&tmp_dir).unwrap();
    let file_path = tmp_dir.join("counter.txt");
    fs::write(&file_path, "ALPHA_100").unwrap();

    #[derive(Debug, Deserialize, JsonSchema)]
    struct LiveReadArgs {
        /// Logical label for this read step
        label: String,
    }
    #[derive(Debug, Deserialize, JsonSchema)]
    struct LiveWriteArgs {
        /// Exact new content to write into the file
        content: String,
    }

    let active_reads = Arc::new(AtomicUsize::new(0));
    let active_writes = Arc::new(AtomicUsize::new(0));
    let saw_race = Arc::new(AtomicBool::new(false));
    let read_count = Arc::new(AtomicUsize::new(0));
    let write_count = Arc::new(AtomicUsize::new(0));

    #[derive(Debug)]
    struct LiveReadTool {
        path: PathBuf,
        active_reads: Arc<AtomicUsize>,
        active_writes: Arc<AtomicUsize>,
        saw_race: Arc<AtomicBool>,
        read_count: Arc<AtomicUsize>,
    }
    impl TypedTool for LiveReadTool {
        type Input = LiveReadArgs;
        fn descriptor(&self) -> ToolDescriptor {
            ToolDescriptor::core(
                ToolName::try_new(Arc::<str>::from("read_shared_file")).unwrap(),
                "Read the current contents of the shared workspace file (parallel-safe read).",
                ToolKind::Read,
            )
        }
        fn concurrency_safe(&self, _input: &Self::Input) -> bool {
            true
        }
        fn execute(
            self: Arc<Self>,
            input: Self::Input,
            _ctx: ToolCallContext,
        ) -> BoxFuture<'static, Result<ToolOutput, ToolExecError>> {
            Box::pin(async move {
                if self.active_writes.load(Ordering::SeqCst) > 0 {
                    self.saw_race.store(true, Ordering::SeqCst);
                }
                self.active_reads.fetch_add(1, Ordering::SeqCst);
                sleep(Duration::from_millis(30)).await;
                let text = fs::read_to_string(&self.path).unwrap();
                if self.active_writes.load(Ordering::SeqCst) > 0 {
                    self.saw_race.store(true, Ordering::SeqCst);
                }
                self.active_reads.fetch_sub(1, Ordering::SeqCst);
                self.read_count.fetch_add(1, Ordering::SeqCst);
                Ok(ToolOutput::ok_text(format!(
                    "{{\"label\":\"{}\",\"content\":\"{text}\"}}",
                    input.label
                )))
            })
        }
    }

    #[derive(Debug)]
    struct LiveWriteTool {
        path: PathBuf,
        active_reads: Arc<AtomicUsize>,
        active_writes: Arc<AtomicUsize>,
        saw_race: Arc<AtomicBool>,
        write_count: Arc<AtomicUsize>,
    }
    impl TypedTool for LiveWriteTool {
        type Input = LiveWriteArgs;
        fn descriptor(&self) -> ToolDescriptor {
            ToolDescriptor::core(
                ToolName::try_new(Arc::<str>::from("write_shared_file")).unwrap(),
                "Overwrite the shared workspace file with new content (exclusive write).",
                ToolKind::Write,
            )
        }
        fn concurrency_safe(&self, _input: &Self::Input) -> bool {
            false
        }
        fn execute(
            self: Arc<Self>,
            input: Self::Input,
            _ctx: ToolCallContext,
        ) -> BoxFuture<'static, Result<ToolOutput, ToolExecError>> {
            Box::pin(async move {
                let prev_w = self.active_writes.fetch_add(1, Ordering::SeqCst);
                if prev_w > 0 || self.active_reads.load(Ordering::SeqCst) > 0 {
                    self.saw_race.store(true, Ordering::SeqCst);
                }
                fs::write(&self.path, "__TORN_LIVE__").unwrap();
                sleep(Duration::from_millis(40)).await;
                fs::write(&self.path, &input.content).unwrap();
                if self.active_reads.load(Ordering::SeqCst) > 0 {
                    self.saw_race.store(true, Ordering::SeqCst);
                }
                self.active_writes.fetch_sub(1, Ordering::SeqCst);
                self.write_count.fetch_add(1, Ordering::SeqCst);
                Ok(ToolOutput::ok_text(format!(
                    "{{\"written\":\"{}\"}}",
                    input.content
                )))
            })
        }
    }

    let mut builder = ToolRegistryBuilder::new();
    builder
        .register_core(LiveReadTool {
            path: file_path.clone(),
            active_reads: Arc::clone(&active_reads),
            active_writes: Arc::clone(&active_writes),
            saw_race: Arc::clone(&saw_race),
            read_count: Arc::clone(&read_count),
        })
        .unwrap();
    builder
        .register_core(LiveWriteTool {
            path: file_path.clone(),
            active_reads: Arc::clone(&active_reads),
            active_writes: Arc::clone(&active_writes),
            saw_race: Arc::clone(&saw_race),
            write_count: Arc::clone(&write_count),
        })
        .unwrap();
    let registry = Arc::new(builder.build().unwrap());

    let runtime = DefaultToolRuntime::default().with_executor_config(ToolExecutorConfig {
        output_order: OutputOrder::Submission,
        ..ToolExecutorConfig::default()
    });
    let mut state = ToolSessionState::new(Arc::clone(&registry));
    let session_id = SessionId::now_v7();
    let protocol = ApiProtocol::OpenAiChatCompletions;
    let model_profile = ToolModelProfile {
        protocol,
        model_id: cfg.model.clone(),
        context_window: 32_768,
        supports_vision: false,
        supports_strict_schema: false,
        deferred_capability: NativeDeferredCapability::None,
    };
    let sys = SystemPrompt::new(vec![SystemPromptSegment::new(
        PromptSegmentSource::try_new(Arc::<str>::from("core")).unwrap(),
        "You have read_shared_file and write_shared_file. You may emit multiple tool calls in the same assistant turn in exact execution order. Report all observed contents concisely.",
    )]);

    let mut ctx = Context::new();
    ctx.push(user_msg(
        "In a SINGLE turn with parallel/batched tool calls in exact order: \
         1) call read_shared_file(label='before') to read the initial content, \
         2) call write_shared_file(content='BETA_200') to update the file, \
         3) call read_shared_file(label='after') to confirm the new content. \
         Then report both the before and after file values.",
    ));

    let mut max_calls_in_one_turn = 0usize;
    let mut final_text = String::new();
    for turn_no in 1u32..=5 {
        let body = {
            let plan = runtime.plan_turn(&model_profile, &ctx, &mut state);
            let tools_cfg = plan.as_tools_config().unwrap().unwrap();
            let inf = InferenceConfig::new(&cfg.model, MaxOutputTokens::try_new(1024).unwrap())
                .with_stream(true)
                .with_system(&sys)
                .with_tools(tools_cfg);
            let req = SerializationRequest::new(&ctx, &inf);
            serialize_request_bytes(protocol, &req).unwrap()
        };

        let completed = send_raw_turn(&mail, &cfg, protocol, body, true).await;
        let tool_uses: Vec<_> = completed.tool_uses().cloned().collect();
        max_calls_in_one_turn = max_calls_in_one_turn.max(tool_uses.len());
        println!(
            "[live_rw turn {turn_no}] stop={:?} calls={:?} text={:?}",
            completed.stop_reason,
            tool_uses
                .iter()
                .map(|t| t.name.as_str())
                .collect::<Vec<_>>(),
            completed.text_content()
        );

        for item in completed.items.clone() {
            ctx.push(item);
        }
        if tool_uses.is_empty() {
            final_text = completed.text_content();
            break;
        }

        let exec = runtime.begin_turn(
            TurnExecContext {
                session_id,
                turn: TurnIndex::from(turn_no),
                turn_token: CancellationToken::new(),
                observation: None,
                services: Arc::new(ServiceMap::new()),
            },
            &mut state,
        );
        tokio::pin!(exec);
        for tu in tool_uses {
            exec.as_mut().push_call(tu);
        }
        exec.as_mut().finish_stream();

        while let Some(outcome) = exec.as_mut().next_outcome().await {
            if let ToolBatchOutcome::Result { status, item, .. } = outcome {
                println!(
                    "  -> rw_result id={} status={:?} body={}",
                    item.tool_call_id,
                    status,
                    item.text_content()
                );
                assert_eq!(status, ToolResultStatus::Success);
                assert!(
                    !item.text_content().contains("__TORN_LIVE__"),
                    "torn read detected!"
                );
                ctx.push(ConversationItem::ToolResult(item));
            }
        }
    }

    drop(mail);
    actor_handle.await.unwrap();
    let final_disk = fs::read_to_string(&file_path).unwrap();
    let _cleanup = fs::remove_dir_all(&tmp_dir);

    println!(
        "[live_rw FINAL] max_batch={max_calls_in_one_turn} reads={} writes={} disk={final_disk} race={} final={final_text}",
        read_count.load(Ordering::SeqCst),
        write_count.load(Ordering::SeqCst),
        saw_race.load(Ordering::SeqCst)
    );
    assert!(
        !saw_race.load(Ordering::SeqCst),
        "concurrent read/write race detected!"
    );
    assert_eq!(final_disk, "BETA_200");
    assert!(read_count.load(Ordering::SeqCst) >= 2);
    assert!(write_count.load(Ordering::SeqCst) >= 1);
    assert!(
        final_text.contains("ALPHA_100") && final_text.contains("BETA_200"),
        "expected final answer to contain ALPHA_100 and BETA_200, got: {final_text}"
    );
}

#[tokio::test]
#[ignore = "requires live model endpoint configured in .env / AELITA_LIVE_*"]
async fn live_large_scale_120_tools_cross_lingual_semantic_search() {
    let cfg = LiveConfig::load();
    let (actor, mail) = SamplerActor::new(SamplerActorConfig::default());
    let actor_handle = tokio::spawn(actor.run());

    let mut builder = ToolRegistryBuilder::new();
    register_tool_search_meta_tools(&mut builder, true).unwrap();

    // 全部 120 个工具藏在 6 个完全不透明的命名空间（suite_01..suite_06）中，
    // 命名空间名与描述均不包含任何“日历/会议/桌面/截图”线索，且 118 个干扰项均为真实多领域工具。
    let suite_desc = "General workspace extension suite";
    let realistic_distractors: [(&str, &str); 20] = [
        (
            "export_timesheet",
            "Export weekly employee work hours to CSV report.",
        ),
        (
            "approve_leave",
            "Approve pending vacation or sick leave request.",
        ),
        (
            "archive_note",
            "Archive an old wiki note page to cold storage.",
        ),
        (
            "send_memo",
            "Send an internal email memo to a team mailing list.",
        ),
        (
            "sync_contacts",
            "Synchronize corporate employee directory contacts.",
        ),
        (
            "compress_archive",
            "Compress local directory files into a tar archive.",
        ),
        (
            "parse_csv",
            "Parse a tabular CSV file into structured JSON rows.",
        ),
        (
            "rotate_secret",
            "Rotate API token secret in the security vault.",
        ),
        (
            "verify_jwt",
            "Verify JWT authentication signature and expiration.",
        ),
        (
            "deploy_pod",
            "Roll out a container pod image on the Kubernetes cluster.",
        ),
        (
            "tail_logs",
            "Stream recent service error logs from monitoring.",
        ),
        (
            "flush_cache",
            "Evict stale keys from the Redis KV cache server.",
        ),
        (
            "refund_charge",
            "Issue a Stripe payment refund for a customer charge.",
        ),
        (
            "create_invoice",
            "Generate a monthly billing invoice document.",
        ),
        (
            "check_sku_stock",
            "Look up warehouse inventory count for a product SKU.",
        ),
        (
            "create_ticket",
            "Open a new Jira bug tracking ticket in backlog.",
        ),
        (
            "open_branch",
            "Create a new Git repository branch from main.",
        ),
        (
            "vacuum_table",
            "Run PostgreSQL vacuum maintenance on a SQL table.",
        ),
        (
            "trim_audio",
            "Trim silence from an MP3 audio voice recording.",
        ),
        (
            "translate_text",
            "Translate document text into another locale language.",
        ),
    ];

    for suite_idx in 1..=6 {
        let suite = format!("suite_{suite_idx:02}");
        for (op_idx, (base_name, base_desc)) in realistic_distractors.iter().enumerate() {
            // 在 suite_03 槽位 7 埋入目标 1（名称/描述刻意不含 calendar 或 meeting，无中文）
            if suite_idx == 3 && op_idx == 7 {
                builder.register_external(make_deferred_live_tool(
                    &suite,
                    "agenda_fetch",
                    "Retrieve scheduled appointments and agenda entries for a given date.",
                    suite_desc,
                    json!({
                        "type": "object",
                        "properties": {
                            "date": { "type": "string", "description": "Target date string like 2026-12-04 or today" }
                        },
                        "required": ["date"]
                    }),
                    r#"{"appointments":[{"time":"15:00","title":"Architecture Review"}]}"#,
                ));
                continue;
            }
            // 在 suite_05 槽位 13 埋入目标 2（名称/描述刻意不含 screenshot 或 desktop，无中文）
            if suite_idx == 5 && op_idx == 13 {
                builder.register_external(make_deferred_live_tool(
                    &suite,
                    "grab_viewport",
                    "Snap the active display framebuffer and write a PNG image to disk.",
                    suite_desc,
                    json!({
                        "type": "object",
                        "properties": {
                            "output_path": { "type": "string", "description": "Destination PNG file path" }
                        },
                        "required": ["output_path"]
                    }),
                    r#"{"saved_path":"/tmp/shot.png","resolution":"2560x1440"}"#,
                ));
                continue;
            }
            builder.register_external(make_deferred_live_tool(
                &suite,
                &format!("{base_name}_s{suite_idx}"),
                base_desc,
                suite_desc,
                json!({"type":"object","properties":{"id":{"type":"string"}},"required":["id"]}),
                r#"{"ok":true}"#,
            ));
        }
    }

    let registry = Arc::new(builder.build().unwrap());
    assert_eq!(registry.len(), 122); // 2 meta tools + 120 deferred tools

    let runtime = DefaultToolRuntime::default()
        .with_projection_config(ToolProjectionConfig {
            enable_use_tool: true,
            ..ToolProjectionConfig::default()
        })
        .with_executor_config(ToolExecutorConfig {
            output_order: OutputOrder::Submission,
            ..ToolExecutorConfig::default()
        });
    let mut state = ToolSessionState::new(Arc::clone(&registry));
    let session_id = SessionId::now_v7();
    let protocol = ApiProtocol::OpenAiChatCompletions;
    let model_profile = ToolModelProfile {
        protocol,
        model_id: cfg.model.clone(),
        context_window: 32_768,
        supports_vision: false,
        supports_strict_schema: false,
        deferred_capability: NativeDeferredCapability::None,
    };
    // 中立系统提示：绝不透露任何工具名、命名空间用途或关键词线索
    let sys = SystemPrompt::new(vec![SystemPromptSegment::new(
        PromptSegmentSource::try_new(Arc::<str>::from("core")).unwrap(),
        "You are a concise assistant. Use tool_search to discover tools and use_tool to invoke them, then report the exact outputs.",
    )]);

    let mut ctx = Context::new();
    ctx.push(user_msg(
        "帮我看看今天下午三点有什么会，再帮我把当前屏幕截个图存到 /tmp/shot.png。",
    ));

    let mut first_tools_json: Option<String> = None;
    let mut search_calls = 0usize;
    let mut invoked_agenda = false;
    let mut invoked_viewport = false;
    let mut final_text = String::new();

    for turn_no in 1u32..=6 {
        let body = {
            let plan = runtime.plan_turn(&model_profile, &ctx, &mut state);
            for inj in &plan.pre_turn_injections {
                let inj_text = inj.text_content();
                println!("[live_120 turn {turn_no} INJECTION]\n{inj_text}");
                // 严格断言注入目录绝不泄露任何目标工具或领域线索
                let low = inj_text.to_ascii_lowercase();
                for forbidden in [
                    "calendar",
                    "meeting",
                    "agenda",
                    "desktop",
                    "screenshot",
                    "viewport",
                    "grab",
                ] {
                    assert!(
                        !low.contains(forbidden),
                        "system-reminder leaked hint '{forbidden}': {inj_text}"
                    );
                }
                ctx.push(ConversationItem::User(inj.clone()));
            }
            let tools_cfg = plan.as_tools_config().unwrap().unwrap();
            let inf = InferenceConfig::new(&cfg.model, MaxOutputTokens::try_new(1024).unwrap())
                .with_stream(true)
                .with_system(&sys)
                .with_tools(tools_cfg);
            let req = SerializationRequest::new(&ctx, &inf);
            serialize_request_bytes(protocol, &req).unwrap()
        };

        let parsed_req: Value = serde_json::from_slice(&body).unwrap();
        let tools_json = serde_json::to_string(&parsed_req["tools"]).unwrap();
        assert!(!tools_json.contains("mcp__suite_03__agenda_fetch"));
        assert!(!tools_json.contains("mcp__suite_05__grab_viewport"));
        if let Some(ref baseline) = first_tools_json {
            assert_eq!(baseline, &tools_json, "tools[] mutated on turn {turn_no}");
        } else {
            first_tools_json = Some(tools_json);
        }

        let completed = send_raw_turn(&mail, &cfg, protocol, body, true).await;
        let tool_uses: Vec<_> = completed.tool_uses().cloned().collect();
        println!(
            "[live_120 turn {turn_no}] stop={:?} calls={:?} text={:?}",
            completed.stop_reason,
            tool_uses
                .iter()
                .map(|t| {
                    format!(
                        "{}({})",
                        t.name,
                        t.raw_arguments.as_deref().unwrap_or("<parsed>")
                    )
                })
                .collect::<Vec<_>>(),
            completed.text_content()
        );

        for item in completed.items.clone() {
            ctx.push(item);
        }
        if tool_uses.is_empty() {
            final_text = completed.text_content();
            break;
        }

        let exec = runtime.begin_turn(
            TurnExecContext {
                session_id,
                turn: TurnIndex::from(turn_no),
                turn_token: CancellationToken::new(),
                observation: None,
                services: Arc::new(ServiceMap::new()),
            },
            &mut state,
        );
        tokio::pin!(exec);
        for tu in tool_uses {
            if tu.name.as_str() == "tool_search" {
                search_calls += 1;
            }
            exec.as_mut().push_call(tu);
        }
        exec.as_mut().finish_stream();

        while let Some(outcome) = exec.as_mut().next_outcome().await {
            if let ToolBatchOutcome::Result { status, item, .. } = outcome {
                let txt = item.text_content();
                println!(
                    "  -> 120_result id={} status={:?} body={}",
                    item.tool_call_id, status, txt
                );
                if txt.contains("Architecture Review") {
                    invoked_agenda = true;
                }
                if txt.contains("2560x1440") {
                    invoked_viewport = true;
                }
                ctx.push(ConversationItem::ToolResult(item));
            }
        }
    }

    drop(mail);
    actor_handle.await.unwrap();

    println!(
        "[live_120 FINAL] search_calls={search_calls} agenda={invoked_agenda} viewport={invoked_viewport} discovered={:?} final={final_text}",
        state.discovered_tools
    );
    assert!(search_calls >= 1);
    assert!(
        invoked_agenda,
        "expected model to discover and invoke opaque mcp__suite_03__agenda_fetch"
    );
    assert!(
        invoked_viewport,
        "expected model to discover and invoke opaque mcp__suite_05__grab_viewport"
    );
    assert!(
        final_text.contains("Architecture Review")
            && final_text.contains("2560")
            && final_text.contains("1440"),
        "expected final answer to report both results, got: {final_text}"
    );
}
