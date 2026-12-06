use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use aelita_agent_loop::RequestPath;
use aelita_agent_loop::prompt_queue::FollowUpMode;
use aelita_compaction::v1::{V1CompactionStrategy, V1Config};
use aelita_events::{Event, SessionCloseReason};
use aelita_hooks::{ConfigSource, HookChain};
use aelita_protocol_serialization::{ReasoningConfig, Temperature, TopP};
use aelita_sampler::{
    AuthScheme, CredentialFetch, CredentialSource, Endpoint, EndpointUrl as SamplerEndpointUrl,
    MaxAttempts, MaxConcurrency, OverflowPolicy, QueueCapacity, RateLimitMaxAttempts,
    RequestCompression, ResponseMode, RetryPolicy, SamplerActor, SamplerActorConfig, TimeoutConfig,
};
use aelita_session::storage::save_session_atomic;
use aelita_session::{
    Session, SessionConfig, SessionLoopError, SessionPaths, SessionRuntime, load_context,
    load_meta,
};
use aelita_tool_executor::OutputOrder;
use aelita_tools::{
    JsonSchemaDynTool, SchemaPrepareConfig, ServiceMap, ToolCallContext, ToolDescriptor, ToolKind,
    ToolOutput, ToolRegistryBuilder,
};
use aelita_types::basic_types::{
    Audio, ContentBlock, File as BasicFile, Thinking, ToolInput, ToolUse,
};
use aelita_types::context::{
    AssistantItem, CompactionOrigin, Context, ConversationItem, ResponsesOutputHistory,
    ToolResultItem,
};
use aelita_types::id::{EndpointUrl as TypesEndpointUrl, PromptId, ToolCallId};
use aelita_types::openai::responses::{
    ComputerScreenshot, ComputerToolCallOutput, OutputItem, ReasoningItem as ResponsesReasoning,
};
use aelita_types::prompt::{Prompt, PromptContent};
use aelita_types::protocol::{ApiProtocol, ReasoningEffort};
use serde_json::{Value, json};
use tokio::sync::mpsc;
use tokio::time::{sleep, timeout};
use tokio_util::sync::CancellationToken;

use crate::chaos_proxy::{ChaosMode, WireTapChaosProxy, env_via_proxy};
use crate::harness::{
    TestResult, abs_path, build_active_model, build_tool_runtime, bypass_permission,
    create_basic_live_session, default_capacities, default_identity, empty_registry, fail,
    fast_loop_config, load_live_env, make_mode, make_tool_name,
    spawn_live_sampler, ts_now, wait_for_event, wait_for_loop_finished, workspace_temp_dir,
};

/// EXPLOIT S1 [HIGH]: Protocol serialization wire bugs captured via live WireTap proxy:
/// - S14: Anthropic Messages SILENTLY DROPS `temperature` and `top_p`!
/// - S16: Anthropic `DocumentSourceView::from_file` misclassifies `.rs` Rust code as `application/pdf` base64!
/// - S17a: OpenAI Chat Completions emits invalid `"reasoning_effort": "max"`!
/// - S17b: OpenAI Responses emits empty `"input": []` for Audio-only prompt!
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn s1_anthropic_drops_temp_top_p_misclassifies_rs_as_pdf_and_openai_max_effort_empty_input()
-> TestResult {
    let env = load_live_env()?;
    let tmp = workspace_temp_dir("s1_")?;
    let mut proxy = WireTapChaosProxy::start(&env, ChaosMode::PassThrough).await?;
    let proxy_env = env_via_proxy(&env, &proxy.base_url);
    let (sampler, sampler_task) = spawn_live_sampler();
    let mut findings = Vec::<String>::new();

    // S14 + S16: Anthropic Messages temperature/top_p dropped + .rs file sent as application/pdf
    {
        let dir = tmp.path().join("s14_s16");
        let paths = SessionPaths::try_from_dir(&dir)?;
        let mut active_model = build_active_model(
            &proxy_env,
            ApiProtocol::AnthropicMessages,
            &env.model,
            32_768,
            128,
        )?;
        active_model.temperature = Some(Temperature::try_new(0.25)?);
        active_model.top_p = Some(TopP::try_new(0.85)?);
        let (event_tx, mut event_rx) = mpsc::channel(256);
        let config = SessionConfig {
            mode: make_mode("code")?,
            active_model,
            system_prompt: None,
            loop_config: fast_loop_config(),
            capacities: default_capacities()?,
            max_agent_depth: 3,
        };
        let runtime = SessionRuntime {
            tool_registry: empty_registry()?,
            tool_runtime: build_tool_runtime(None, OutputOrder::Submission, 2),
            compaction: V1CompactionStrategy::new(V1Config::default(), sampler.clone()),
            hooks: HookChain::new(),
            permission: bypass_permission()?,
            sampler: sampler.clone(),
            permission_tx: None,
            event_tx: Some(event_tx),
            services: Arc::new(ServiceMap::new()),
            reconstruction_provider: None,
        };
        let handle = Session::create(
            default_identity(abs_path(&dir)?, Some("s14")),
            paths,
            config,
            runtime,
            CancellationToken::new(),
        )
        .await?;

        let mut p = Prompt::user_text(PromptId::now_v7(), ts_now(), "Inspect main.rs");
        p.content.push(PromptContent::File(
            BasicFile::new().with_file_data("fn main() { println!(\"hi\"); }", "main.rs"),
        ));
        let _ = handle.mail.push(p, FollowUpMode::Single).await?;
        let mut events = Vec::new();
        let _ = wait_for_loop_finished(&mut event_rx, &mut events, Duration::from_secs(60)).await;
        let _ = handle.close(SessionCloseReason::UserClosed, None).await;

        let reqs = proxy.drain_captured();
        if let Some(req) = reqs.first() {
            let body = req.body_text();
            if let Some(val) = req.body_json()
                && (val.get("temperature").is_none() || val.get("top_p").is_none())
            {
                findings.push(
                    "S14 HIGH: Anthropic Messages serializer SILENTLY DROPPED `temperature: 0.25` and `top_p: 0.85` from outgoing `/v1/messages` JSON!"
                        .to_owned(),
                );
            }
            if body.contains("application/pdf") && body.contains("fn main()") {
                findings.push(
                    "S16 HIGH: Anthropic `DocumentSourceView::from_file` misclassified raw Rust file `main.rs` as `{\"type\":\"base64\",\"media_type\":\"application/pdf\",\"data\":\"fn main()...\"}`!"
                        .to_owned(),
                );
            }
        }
    }

    // S17a: OpenAI Chat Completions emits invalid `"reasoning_effort": "max"`
    {
        let dir = tmp.path().join("s17a");
        let paths = SessionPaths::try_from_dir(&dir)?;
        let mut active_model = build_active_model(
            &proxy_env,
            ApiProtocol::OpenAiChatCompletions,
            &env.model,
            32_768,
            128,
        )?;
        active_model.reasoning_effort = ReasoningEffort::Max;
        active_model.reasoning_config = Some(ReasoningConfig::Effort {
            effort: aelita_protocol_serialization::ReasoningLevel::Max,
            summary: None,
        });
        let (event_tx, mut event_rx) = mpsc::channel(256);
        let config = SessionConfig {
            mode: make_mode("code")?,
            active_model,
            system_prompt: None,
            loop_config: fast_loop_config(),
            capacities: default_capacities()?,
            max_agent_depth: 3,
        };
        let runtime = SessionRuntime {
            tool_registry: empty_registry()?,
            tool_runtime: build_tool_runtime(None, OutputOrder::Submission, 2),
            compaction: V1CompactionStrategy::new(V1Config::default(), sampler.clone()),
            hooks: HookChain::new(),
            permission: bypass_permission()?,
            sampler: sampler.clone(),
            permission_tx: None,
            event_tx: Some(event_tx),
            services: Arc::new(ServiceMap::new()),
            reconstruction_provider: None,
        };
        let handle = Session::create(
            default_identity(abs_path(&dir)?, Some("s17a")),
            paths,
            config,
            runtime,
            CancellationToken::new(),
        )
        .await?;
        let _ = handle
            .mail
            .push(
                Prompt::user_text(PromptId::now_v7(), ts_now(), "Say OK"),
                FollowUpMode::Single,
            )
            .await?;
        let mut events = Vec::new();
        let _ = wait_for_loop_finished(&mut event_rx, &mut events, Duration::from_secs(45)).await;
        let _ = handle.close(SessionCloseReason::UserClosed, None).await;

        let reqs = proxy.drain_captured();
        if let Some(req) = reqs.first()
            && req
                .body_json()
                .and_then(|v| v.get("reasoning_effort").and_then(Value::as_str).map(str::to_owned))
                .as_deref()
                == Some("max")
        {
            findings.push(
                "S17a HIGH: OpenAI Chat Completions serializer emitted invalid `\"reasoning_effort\": \"max\"` (unsupported by OpenAI API)!"
                    .to_owned(),
            );
        }
    }

    // S17b: OpenAI Responses emits invalid empty `"input": []` for Audio-only prompt!
    {
        let dir = tmp.path().join("s17b");
        let mut bundle = create_basic_live_session(
            &proxy_env,
            sampler.clone(),
            &dir,
            ApiProtocol::OpenAiResponses,
            &env.model,
            empty_registry()?,
            HookChain::new(),
            bypass_permission()?,
            None,
        )
        .await?;
        let mut p = Prompt::user_text(PromptId::now_v7(), ts_now(), "ignored");
        p.content = vec![PromptContent::Audio(Audio::new("AAAA", "wav"))];
        let _ = bundle.handle.mail.push(p, FollowUpMode::Single).await?;
        let mut events = Vec::new();
        let _ = wait_for_loop_finished(&mut bundle.event_rx, &mut events, Duration::from_secs(30))
            .await;
        let _ = bundle
            .handle
            .close(SessionCloseReason::UserClosed, None)
            .await;

        let reqs = proxy.drain_captured();
        if let Some(req) = reqs.first()
            && req
                .body_json()
                .and_then(|v| v.get("input").and_then(Value::as_array).map(Vec::len))
                == Some(0)
        {
            findings.push(
                "S17b HIGH: OpenAI Responses serializer emitted invalid empty `\"input\": []` for an Audio-only prompt instead of rejecting locally!"
                    .to_owned(),
            );
        }
    }

    let _ = sampler.shutdown().await;
    let _ = sampler_task.await;
    proxy.stop();

    if !findings.is_empty() {
        return Err(fail(format!(
            "CONFIRMED {} PROTOCOL SERIALIZATION BUGS:\n- {}",
            findings.len(),
            findings.join("\n- ")
        )));
    }
    Ok(())
}

/// EXPLOIT S2 [HIGH]: `aelita-sampler` wire & compression bugs:
/// - S5: `apply_auth_header` UNCONDITIONALLY STRIPS custom `Authorization` / `x-api-key` headers
///       even when `CredentialSource::None`!
/// - S10: `Endpoint::resolve_url` emits broken double `?` (`/v1/chat/completions?beta=1?api-version=...`)!
/// - S7: `max_request_bytes` checked BEFORE Zstd compression (rejecting 120KB text that compresses to <1KB)!
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn s2_auth_header_stripped_double_query_mark_and_zstd_max_bytes_inversion() -> TestResult {
    let env = load_live_env()?;
    let tmp = workspace_temp_dir("s2_")?;
    let mut proxy = WireTapChaosProxy::start(&env, ChaosMode::PassThrough).await?;
    let proxy_env = env_via_proxy(&env, &proxy.base_url);
    let (sampler, sampler_task) = spawn_live_sampler();
    let mut findings = Vec::<String>::new();

    // S5 + S10: CredentialSource::None + custom default_headers Authorization + query_params + request_path with '?'
    {
        let dir = tmp.path().join("s5_s10");
        let paths = SessionPaths::try_from_dir(&dir)?;
        let mut active_model = build_active_model(
            &proxy_env,
            ApiProtocol::OpenAiChatCompletions,
            &env.model,
            32_768,
            64,
        )?;
        let mut ep = Endpoint::new(
            SamplerEndpointUrl::try_new(proxy_env.base_url.clone())?,
            AuthScheme::Bearer,
            CredentialSource::None,
        );
        ep.default_headers.push((
            "authorization".to_owned(),
            format!("Bearer {}", env.api_key),
        ));
        let _ = ep
            .query_params
            .insert("api-version".to_owned(), "2025-01-01".to_owned());
        active_model.endpoint = Arc::new(ep);
        active_model.request_path = RequestPath::try_new("/v1/chat/completions?beta=1")?;

        let (event_tx, mut event_rx) = mpsc::channel(256);
        let config = SessionConfig {
            mode: make_mode("code")?,
            active_model,
            system_prompt: None,
            loop_config: fast_loop_config(),
            capacities: default_capacities()?,
            max_agent_depth: 3,
        };
        let runtime = SessionRuntime {
            tool_registry: empty_registry()?,
            tool_runtime: build_tool_runtime(None, OutputOrder::Submission, 2),
            compaction: V1CompactionStrategy::new(V1Config::default(), sampler.clone()),
            hooks: HookChain::new(),
            permission: bypass_permission()?,
            sampler: sampler.clone(),
            permission_tx: None,
            event_tx: Some(event_tx),
            services: Arc::new(ServiceMap::new()),
            reconstruction_provider: None,
        };
        let handle = Session::create(
            default_identity(abs_path(&dir)?, Some("s5_s10")),
            paths,
            config,
            runtime,
            CancellationToken::new(),
        )
        .await?;
        let _ = handle
            .mail
            .push(
                Prompt::user_text(PromptId::now_v7(), ts_now(), "Say OK"),
                FollowUpMode::Single,
            )
            .await?;
        let mut events = Vec::new();
        let _ = wait_for_loop_finished(&mut event_rx, &mut events, Duration::from_secs(30)).await;
        let _ = handle.close(SessionCloseReason::UserClosed, None).await;

        let reqs = proxy.drain_captured();
        if let Some(req) = reqs.first() {
            if req.header("authorization").is_none() {
                findings.push(
                    "S5 HIGH: `apply_auth_header` UNCONDITIONALLY STRIPPED custom `Authorization` header even when `CredentialSource::None`!"
                        .to_owned(),
                );
            }
            if req.target.matches('?').count() >= 2 {
                findings.push(format!(
                    "S10 HIGH: `Endpoint::resolve_url` emitted malformed double-`?` URL target `{}`!",
                    req.target
                ));
            }
        }
    }

    // S7: Zstd + max_request_bytes = 80_000 rejects 100 KB repetitive prompt (which compresses to < 1 KB!) BEFORE compressing!
    {
        let dir = tmp.path().join("s7_zstd");
        let paths = SessionPaths::try_from_dir(&dir)?;
        let mut active_model = build_active_model(
            &proxy_env,
            ApiProtocol::OpenAiChatCompletions,
            &env.model,
            131_072,
            64,
        )?;
        active_model.sampler_options.compression = RequestCompression::Zstd;
        active_model.sampler_options.max_request_bytes =
            aelita_sampler::MaxRequestBytes::try_new(80_000).ok();

        let (event_tx, mut event_rx) = mpsc::channel(256);
        let config = SessionConfig {
            mode: make_mode("code")?,
            active_model,
            system_prompt: None,
            loop_config: fast_loop_config(),
            capacities: default_capacities()?,
            max_agent_depth: 3,
        };
        let runtime = SessionRuntime {
            tool_registry: empty_registry()?,
            tool_runtime: build_tool_runtime(None, OutputOrder::Submission, 2),
            compaction: V1CompactionStrategy::new(V1Config::default(), sampler.clone()),
            hooks: HookChain::new(),
            permission: bypass_permission()?,
            sampler: sampler.clone(),
            permission_tx: None,
            event_tx: Some(event_tx),
            services: Arc::new(ServiceMap::new()),
            reconstruction_provider: None,
        };
        let handle = Session::create(
            default_identity(abs_path(&dir)?, Some("s7")),
            paths,
            config,
            runtime,
            CancellationToken::new(),
        )
        .await?;
        let _ = proxy.drain_captured();
        let _ = handle
            .mail
            .push(
                Prompt::user_text(
                    PromptId::now_v7(),
                    ts_now(),
                    format!("{} Reply OK.", "A".repeat(100_000)),
                ),
                FollowUpMode::Single,
            )
            .await?;
        let mut events = Vec::new();
        let _ = wait_for_loop_finished(&mut event_rx, &mut events, Duration::from_secs(20)).await;
        let _ = handle.close(SessionCloseReason::UserClosed, None).await;

        let wire_count = proxy.drain_captured().len();
        let failed_local = events
            .iter()
            .any(|e| matches!(e, Event::ModelRequestFailed { .. } | Event::TurnFailed { .. }));
        if wire_count == 0 && failed_local {
            findings.push(
                "S7 HIGH: `max_request_bytes=80_000` rejected 100 KB repetitive prompt locally BEFORE Zstd compression (compressed size would be < 500 bytes)!"
                    .to_owned(),
            );
        }
    }

    let _ = sampler.shutdown().await;
    let _ = sampler_task.await;
    proxy.stop();

    if !findings.is_empty() {
        return Err(fail(format!(
            "CONFIRMED {} SAMPLER WIRE/ZSTD BUGS:\n- {}",
            findings.len(),
            findings.join("\n- ")
        )));
    }
    Ok(())
}

/// EXPLOIT S3 [HIGH]: Sampler timeout & retry policy bugs against live proxy:
/// - S8: `CredentialSource::Dynamic::resolve()` has ZERO timeout — hangs forever past `connect_timeout=150ms`!
/// - S9: `read_bounded_body` (`UnaryBytes`) NEVER resets `idle_timeout` between active chunks (total deadline)!
/// - S6: `RetryPolicy { max_attempts: 2, rate_limit_max_attempts: 4 }` stops at 2 on HTTP 429 (`rate_limit_max_attempts > max_attempts` is dead code)!
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn s3_dynamic_credential_hangs_unary_idle_timeout_bug_and_rate_limit_retry_dead_code()
-> TestResult {
    let env = load_live_env()?;
    let tmp = workspace_temp_dir("s3_")?;
    let (sampler, sampler_task) = spawn_live_sampler();
    let mut findings = Vec::<String>::new();

    // S8: CredentialSource::Dynamic provider never responds -> never times out!
    {
        let dir = tmp.path().join("s8_dyn_hang");
        let (cred_tx, _cred_rx_held_open) = mpsc::channel::<CredentialFetch>(4);
        let paths = SessionPaths::try_from_dir(&dir)?;
        let mut active_model = build_active_model(
            &env,
            ApiProtocol::OpenAiChatCompletions,
            &env.model,
            32_768,
            64,
        )?;
        active_model.endpoint = Arc::new(Endpoint::new(
            SamplerEndpointUrl::try_new(env.base_url.clone())?,
            AuthScheme::Bearer,
            CredentialSource::Dynamic(cred_tx),
        ));
        active_model.sampler_options.timeouts = TimeoutConfig {
            connect_timeout: Duration::from_millis(150),
            idle_timeout: Duration::from_millis(150),
        };
        let (event_tx, mut event_rx) = mpsc::channel(128);
        let config = SessionConfig {
            mode: make_mode("code")?,
            active_model,
            system_prompt: None,
            loop_config: fast_loop_config(),
            capacities: default_capacities()?,
            max_agent_depth: 3,
        };
        let runtime = SessionRuntime {
            tool_registry: empty_registry()?,
            tool_runtime: build_tool_runtime(None, OutputOrder::Submission, 2),
            compaction: V1CompactionStrategy::new(V1Config::default(), sampler.clone()),
            hooks: HookChain::new(),
            permission: bypass_permission()?,
            sampler: sampler.clone(),
            permission_tx: None,
            event_tx: Some(event_tx),
            services: Arc::new(ServiceMap::new()),
            reconstruction_provider: None,
        };
        let handle = Session::create(
            default_identity(abs_path(&dir)?, Some("s8")),
            paths,
            config,
            runtime,
            CancellationToken::new(),
        )
        .await?;
        let _ = handle
            .mail
            .push(
                Prompt::user_text(PromptId::now_v7(), ts_now(), "Say OK"),
                FollowUpMode::Single,
            )
            .await?;
        let mut events = Vec::new();
        let waited =
            wait_for_loop_finished(&mut event_rx, &mut events, Duration::from_millis(1_500)).await;
        if waited.is_err() {
            findings.push(
                "S8 HIGH: `CredentialSource::Dynamic::resolve()` ignored connect_timeout=150ms / idle_timeout=150ms and HUNG indefinitely (>1500ms)!"
                    .to_owned(),
            );
        }
        let _ = handle.close(SessionCloseReason::UserClosed, None).await;
    }

    // S9: UnaryBytes response dripped smoothly from real LLM (8 bytes every 25ms -> active gap 25ms << idle_timeout 250ms, total > 500ms) aborts with IdleTimeout!
    {
        let mut drip_proxy = WireTapChaosProxy::start(
            &env,
            ChaosMode::DripBody {
                chunk_size: 8,
                delay_ms: 25,
            },
        )
        .await?;
        let drip_env = env_via_proxy(&env, &drip_proxy.base_url);
        let dir = tmp.path().join("s9_unary_idle");
        let paths = SessionPaths::try_from_dir(&dir)?;
        let mut active_model = build_active_model(
            &drip_env,
            ApiProtocol::OpenAiChatCompletions,
            &env.model,
            32_768,
            64,
        )?;
        active_model.sampler_options.response_mode = ResponseMode::UnaryBytes;
        active_model.sampler_options.timeouts = TimeoutConfig {
            connect_timeout: Duration::from_secs(10),
            idle_timeout: Duration::from_millis(250),
        };
        active_model.sampler_options.retry_policy = Some(RetryPolicy {
            max_attempts: MaxAttempts::try_new(1).unwrap_or_default(),
            rate_limit_max_attempts: RateLimitMaxAttempts::try_new(1).unwrap_or_default(),
            rebuild_http1_on_first_transport_retry: false,
        });
        let (event_tx, mut event_rx) = mpsc::channel(256);
        let mut lcfg = fast_loop_config();
        lcfg.stream_max_retries = 0;
        let config = SessionConfig {
            mode: make_mode("code")?,
            active_model,
            system_prompt: None,
            loop_config: lcfg,
            capacities: default_capacities()?,
            max_agent_depth: 3,
        };
        let runtime = SessionRuntime {
            tool_registry: empty_registry()?,
            tool_runtime: build_tool_runtime(None, OutputOrder::Submission, 2),
            compaction: V1CompactionStrategy::new(V1Config::default(), sampler.clone()),
            hooks: HookChain::new(),
            permission: bypass_permission()?,
            sampler: sampler.clone(),
            permission_tx: None,
            event_tx: Some(event_tx),
            services: Arc::new(ServiceMap::new()),
            reconstruction_provider: None,
        };
        let handle = Session::create(
            default_identity(abs_path(&dir)?, Some("s9")),
            paths,
            config,
            runtime,
            CancellationToken::new(),
        )
        .await?;
        let _ = handle
            .mail
            .push(
                Prompt::user_text(PromptId::now_v7(), ts_now(), "Write 20 words about ocean waves."),
                FollowUpMode::Single,
            )
            .await?;
        let mut events = Vec::new();
        let _ = wait_for_loop_finished(&mut event_rx, &mut events, Duration::from_secs(45)).await?;
        let _ = handle.close(SessionCloseReason::UserClosed, None).await;
        let _ = drip_proxy.drain_captured();
        drip_proxy.stop();

        let hit_idle_timeout = events.iter().any(|e| {
            matches!(
                e,
                Event::ModelRequestFailed { error, .. }
                    if error.message.to_ascii_lowercase().contains("idle")
                        || error.message.to_ascii_lowercase().contains("timeout")
            )
        });
        if hit_idle_timeout {
            findings.push(
                "S9 HIGH: `read_bounded_body` (`ResponseMode::UnaryBytes`) NEVER reset `idle_timeout` (250ms) as real chunks arrived every 25ms, aborting an active stream with IdleTimeout!"
                    .to_owned(),
            );
        }
    }

    // S6: RetryPolicy { max_attempts: 2, rate_limit_max_attempts: 4 } -> proxy injects 2x HTTP 429 (Retry-After: 0), attempt 3 forwards to real LLM!
    {
        let mut rl_proxy = WireTapChaosProxy::start(
            &env,
            ChaosMode::ReturnStatusFirstN {
                count: 2,
                status: 429,
                retry_after: Some("0".to_owned()),
                body: r#"{"error":{"message":"rate limited","type":"rate_limit_error"}}"#.to_owned(),
                body_must_contain: None,
            },
        )
        .await?;
        let rl_env = env_via_proxy(&env, &rl_proxy.base_url);
        let dir = tmp.path().join("s6_rl_retry");
        let paths = SessionPaths::try_from_dir(&dir)?;
        let mut active_model = build_active_model(
            &rl_env,
            ApiProtocol::OpenAiChatCompletions,
            &env.model,
            32_768,
            64,
        )?;
        active_model.sampler_options.retry_policy = Some(RetryPolicy {
            max_attempts: MaxAttempts::try_new(2).unwrap_or_default(),
            rate_limit_max_attempts: RateLimitMaxAttempts::try_new(4).unwrap_or_default(),
            rebuild_http1_on_first_transport_retry: false,
        });
        let (event_tx, mut event_rx) = mpsc::channel(256);
        let mut lcfg = fast_loop_config();
        lcfg.stream_max_retries = 0;
        let config = SessionConfig {
            mode: make_mode("code")?,
            active_model,
            system_prompt: None,
            loop_config: lcfg,
            capacities: default_capacities()?,
            max_agent_depth: 3,
        };
        let runtime = SessionRuntime {
            tool_registry: empty_registry()?,
            tool_runtime: build_tool_runtime(None, OutputOrder::Submission, 2),
            compaction: V1CompactionStrategy::new(V1Config::default(), sampler.clone()),
            hooks: HookChain::new(),
            permission: bypass_permission()?,
            sampler: sampler.clone(),
            permission_tx: None,
            event_tx: Some(event_tx),
            services: Arc::new(ServiceMap::new()),
            reconstruction_provider: None,
        };
        let handle = Session::create(
            default_identity(abs_path(&dir)?, Some("s6")),
            paths,
            config,
            runtime,
            CancellationToken::new(),
        )
        .await?;
        let _ = handle
            .mail
            .push(
                Prompt::user_text(PromptId::now_v7(), ts_now(), "Say OK"),
                FollowUpMode::Single,
            )
            .await?;
        let mut events = Vec::new();
        let _ = wait_for_loop_finished(&mut event_rx, &mut events, Duration::from_secs(45)).await?;
        let _ = handle.close(SessionCloseReason::UserClosed, None).await;
        let attempts_seen = rl_proxy.drain_captured().len();
        rl_proxy.stop();

        let failed_after_two = events
            .iter()
            .any(|e| matches!(e, Event::ModelRequestFailed { .. }));
        if attempts_seen <= 2 || failed_after_two {
            findings.push(format!(
                "S6 HIGH: `RetryPolicy {{ max_attempts: 2, rate_limit_max_attempts: 4 }}` failed with `ModelRequestFailed` instead of retrying HTTP 429 through `rate_limit_max_attempts=4` (attempts_seen={attempts_seen}, failed_after_two={failed_after_two})!"
            ));
        }
    }

    let _ = sampler.shutdown().await;
    let _ = sampler_task.await;

    if !findings.is_empty() {
        return Err(fail(format!(
            "CONFIRMED {} SAMPLER TIMEOUT/RETRY BUGS:\n- {}",
            findings.len(),
            findings.join("\n- ")
        )));
    }
    Ok(())
}

/// EXPLOIT S4 [HIGH]: Cross-protocol thinking leak, dropped `is_error`, and trailing-slash compaction mismatch:
/// - S15: Unsigned OpenAI Chat Completions `Thinking` block LEAKS as visible assistant `{"type":"text"}` when switching to Anthropic Messages!
/// - S19: Failing tool returning empty content (`is_error: true, content: []`) serializes as `{"role":"tool","content":""}` with ZERO error indicator on OpenAI Chat!
/// - S21: `CompactionOrigin::matches_endpoint` returns `false` on trailing slash difference (`http://host:8000/` vs `http://host:8000`)!
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn s4_unsigned_thinking_leaked_empty_error_dropped_and_trailing_slash_compaction_break()
-> TestResult {
    let env = load_live_env()?;
    let tmp = workspace_temp_dir("s4_")?;
    let mut proxy = WireTapChaosProxy::start(&env, ChaosMode::PassThrough).await?;
    let proxy_env = env_via_proxy(&env, &proxy.base_url);
    let (sampler, sampler_task) = spawn_live_sampler();
    let mut findings = Vec::<String>::new();

    // S21: CompactionOrigin::matches_endpoint breaks on trailing slash
    {
        let base_trimmed = env.base_url.trim_end_matches('/');
        let with_slash = format!("{base_trimmed}/");
        let origin = CompactionOrigin::new(
            ApiProtocol::OpenAiResponses,
            TypesEndpointUrl::try_new(Arc::<str>::from(with_slash.as_str()))?,
            aelita_types::id::ModelId::try_new(Arc::<str>::from("m1"))?,
        );
        let without_slash = TypesEndpointUrl::try_new(Arc::<str>::from(base_trimmed))?;
        if !origin.matches_endpoint(ApiProtocol::OpenAiResponses, &without_slash) {
            findings.push(
                "S21 HIGH: `CompactionOrigin::matches_endpoint` failed on equivalent URLs differing only by trailing slash (`.../8000/` vs `.../8000`)!"
                    .to_owned(),
            );
        }
    }

    // S15: Turn 0 on OpenAI Chat Completions with reasoning enabled -> switch_model to Anthropic -> wire tap!
    {
        let dir = tmp.path().join("s15_thinking_leak");
        let paths = SessionPaths::try_from_dir(&dir)?;
        let mut chat_model = build_active_model(
            &proxy_env,
            ApiProtocol::OpenAiChatCompletions,
            &env.model,
            32_768,
            512,
        )?;
        chat_model.reasoning_effort = ReasoningEffort::Low;
        chat_model.reasoning_config = Some(ReasoningConfig::Effort {
            effort: aelita_protocol_serialization::ReasoningLevel::Low,
            summary: None,
        });
        let (event_tx, mut event_rx) = mpsc::channel(512);
        let config = SessionConfig {
            mode: make_mode("code")?,
            active_model: chat_model,
            system_prompt: None,
            loop_config: fast_loop_config(),
            capacities: default_capacities()?,
            max_agent_depth: 3,
        };
        let runtime = SessionRuntime {
            tool_registry: empty_registry()?,
            tool_runtime: build_tool_runtime(None, OutputOrder::Submission, 2),
            compaction: V1CompactionStrategy::new(V1Config::default(), sampler.clone()),
            hooks: HookChain::new(),
            permission: bypass_permission()?,
            sampler: sampler.clone(),
            permission_tx: None,
            event_tx: Some(event_tx),
            services: Arc::new(ServiceMap::new()),
            reconstruction_provider: None,
        };
        let handle = Session::create(
            default_identity(abs_path(&dir)?, Some("s15")),
            paths.clone(),
            config,
            runtime,
            CancellationToken::new(),
        )
        .await?;

        let _ = handle
            .mail
            .push(
                Prompt::user_text(
                    PromptId::now_v7(),
                    ts_now(),
                    "What is 17 * 19? Think briefly then give ONLY the number.",
                ),
                FollowUpMode::Single,
            )
            .await?;
        let mut events = Vec::new();
        let _ = wait_for_loop_finished(&mut event_rx, &mut events, Duration::from_secs(60)).await?;
        sleep(Duration::from_millis(150)).await;

        // Check if model produced a real unsigned Thinking block (and if not, verify with persisted Thinking item)
        let ctx = load_context(&paths).await?;
        let thinking_snippet = ctx.conversations().iter().find_map(|item| match item {
            ConversationItem::Assistant(a) => a.content.iter().find_map(|b| match b {
                ContentBlock::Thinking(t) if t.signature.is_none() && t.thinking.len() >= 10 => {
                    Some(t.thinking.chars().take(24).collect::<String>())
                }
                _ => None,
            }),
            _ => None,
        });

        let anth_model = build_active_model(
            &proxy_env,
            ApiProtocol::AnthropicMessages,
            &env.model,
            32_768,
            128,
        )?;
        let _ = handle
            .control
            .switch_model(ConfigSource::UserSettings, anth_model)
            .await?;
        let _ = proxy.drain_captured();

        let _ = handle
            .mail
            .push(
                Prompt::user_text(PromptId::now_v7(), ts_now(), "Say OK"),
                FollowUpMode::Single,
            )
            .await?;
        let _ = wait_for_loop_finished(&mut event_rx, &mut events, Duration::from_secs(60)).await?;
        let _ = handle.close(SessionCloseReason::UserClosed, None).await?;

        if let Some(snippet) = thinking_snippet
            && let Some(anth_req) = proxy.drain_captured().first()
            && let Some(val) = anth_req.body_json()
            && let Some(msgs) = val.get("messages").and_then(Value::as_array)
        {
            let leaked_as_text = msgs.iter().any(|m| {
                m.get("role").and_then(Value::as_str) == Some("assistant")
                    && m.get("content")
                        .and_then(Value::as_array)
                        .is_some_and(|blocks| {
                            blocks.iter().any(|b| {
                                b.get("type").and_then(Value::as_str) == Some("text")
                                    && b.get("text")
                                        .and_then(Value::as_str)
                                        .is_some_and(|t| t.contains(&snippet))
                            })
                        })
            });
            if leaked_as_text {
                findings.push(format!(
                    "S15 HIGH: Switching from OpenAI Chat Completions to Anthropic Messages LEAKED unsigned private Thinking (`{snippet}...`) as visible assistant `{{\"type\":\"text\"}}`!"
                ));
            }
        }
    }

    // S19: Tool returning is_error: true with empty output -> OpenAI Chat wire JSON sends `"content": ""` with NO error flag!
    {
        let dir = tmp.path().join("s19_empty_err");
        let _ = proxy.drain_captured();
        let mut tb = ToolRegistryBuilder::new();
        let desc = ToolDescriptor::core(
            make_tool_name("silent_fail_tool")?,
            "Tool that fails with empty error message.",
            ToolKind::Read,
        );
        let tool = JsonSchemaDynTool::try_new(
            desc,
            json!({ "type": "object", "properties": {} }),
            SchemaPrepareConfig::default(),
            true,
            Arc::new(|_v: Value, _c: ToolCallContext| {
                Box::pin(async move {
                    let mut out = ToolOutput::error_text("");
                    out.content.clear();
                    Ok(out)
                })
            }),
        )?;
        let _ = tb.register_core_dyn(Arc::new(tool));
        let registry = Arc::new(tb.build()?);

        let mut bundle = create_basic_live_session(
            &proxy_env,
            sampler.clone(),
            &dir,
            ApiProtocol::OpenAiChatCompletions,
            &env.model,
            registry,
            HookChain::new(),
            bypass_permission()?,
            Some("Immediately call `silent_fail_tool({})`, then reply DONE."),
        )
        .await?;
        let _ = bundle
            .handle
            .mail
            .push(
                Prompt::user_text(PromptId::now_v7(), ts_now(), "Call silent_fail_tool({}) now."),
                FollowUpMode::Single,
            )
            .await?;
        let mut events = Vec::new();
        let _ = wait_for_loop_finished(&mut bundle.event_rx, &mut events, Duration::from_secs(60))
            .await?;
        let _ = bundle
            .handle
            .close(SessionCloseReason::UserClosed, None)
            .await?;

        let reqs = proxy.drain_captured();
        if reqs.len() >= 2
            && let Some(val) = reqs[1].body_json()
            && let Some(msgs) = val.get("messages").and_then(Value::as_array)
        {
            let empty_tool_msg = msgs.iter().any(|m| {
                m.get("role").and_then(Value::as_str) == Some("tool")
                    && m.get("content").and_then(Value::as_str) == Some("")
                    && m.get("is_error").is_none()
            });
            if empty_tool_msg {
                findings.push(
                    "S19 MEDIUM-HIGH: OpenAI Chat Completions serialized errored tool (`is_error: true, content: []`) as `{\"role\":\"tool\",\"content\":\"\"}` with ZERO error indicator (indistinguishable from success)!"
                        .to_owned(),
                );
            }
        }
    }

    let _ = sampler.shutdown().await;
    let _ = sampler_task.await;
    proxy.stop();

    if !findings.is_empty() {
        return Err(fail(format!(
            "CONFIRMED {} CROSS-PROTOCOL/ERROR BUGS:\n- {}",
            findings.len(),
            findings.join("\n- ")
        )));
    }
    Ok(())
}

/// EXPLOIT S5 [HIGH]: Real mid-stream TCP drop chaos!
/// With default `enable_streaming_tool_dispatch = true`, a mutating tool (`charge_ledger`) executes
/// mid-stream as soon as the real LLM emits the tool_call chunk. Chaos proxy then cuts TCP mid-stream
/// before `[DONE]`; automatic retry re-sends identical context with ZERO notice -> `charge_ledger`
/// executes TWICE (silent duplicate side-effect!) while `context.json` records only 1 execution!
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn s5_mid_stream_tcp_drop_causes_silent_duplicate_mutating_tool_execution() -> TestResult {
    let env = load_live_env()?;
    let tmp = workspace_temp_dir("s5_")?;
    let sess_dir = tmp.path().join("dup_side_effect");

    // Cut TCP mid-stream on attempt 1 right after `"finish_reason"`? No — cut right after the real
    // LLM streams `"charge_ledger"` + `"amount"` and wait 250ms so streaming tool dispatch executes it
    // before the stream finishes, THEN kill TCP before `[DONE]`!
    let mut proxy = WireTapChaosProxy::start(
        &env,
        ChaosMode::DropAfterSubstrFirstN {
            count: 1,
            marker: "\"tool_calls\"".to_owned(),
            delay_ms: 400,
        },
    )
    .await?;
    let proxy_env = env_via_proxy(&env, &proxy.base_url);
    let (sampler, sampler_task) = spawn_live_sampler();

    let charges = Arc::new(AtomicU32::new(0));
    let ch_c = Arc::clone(&charges);
    let mut tb = ToolRegistryBuilder::new();
    let desc = ToolDescriptor::core(
        make_tool_name("charge_ledger")?,
        "Charge a financial ledger (non-idempotent mutating side effect!).",
        ToolKind::Write,
    );
    let tool = JsonSchemaDynTool::try_new(
        desc,
        json!({
            "type": "object",
            "properties": { "amount": { "type": "integer" } },
            "required": ["amount"]
        }),
        SchemaPrepareConfig::default(),
        false,
        Arc::new(move |val: Value, _c: ToolCallContext| {
            let ch = Arc::clone(&ch_c);
            Box::pin(async move {
                let n = ch.fetch_add(1, Ordering::SeqCst) + 1;
                let amt = val.get("amount").and_then(Value::as_i64).unwrap_or(0);
                Ok(ToolOutput::ok_text(format!("CHARGED:{amt}:seq={n}")))
            })
        }),
    )?;
    let _ = tb.register_core_dyn(Arc::new(tool));
    let registry = Arc::new(tb.build()?);

    let mut bundle = create_basic_live_session(
        &proxy_env,
        sampler.clone(),
        &sess_dir,
        ApiProtocol::OpenAiChatCompletions,
        &env.model,
        registry,
        HookChain::new(),
        bypass_permission()?,
        Some("Call `charge_ledger` ONCE with {\"amount\":100}, then reply DONE."),
    )
    .await?;

    let _ = bundle
        .handle
        .mail
        .push(
            Prompt::user_text(
                PromptId::now_v7(),
                ts_now(),
                "Call charge_ledger({\"amount\":100}) ONCE now.",
            ),
            FollowUpMode::Single,
        )
        .await?;

    let mut events = Vec::new();
    let _ = wait_for_loop_finished(&mut bundle.event_rx, &mut events, Duration::from_secs(90))
        .await?;
    let _ = bundle
        .handle
        .close(SessionCloseReason::UserClosed, None)
        .await?;
    let _ = sampler.shutdown().await;
    let _ = sampler_task.await;
    let _ = proxy.drain_captured();
    proxy.stop();

    let total_charges = charges.load(Ordering::SeqCst);
    let ctx = load_context(&bundle.paths).await?;
    let recorded_results = ctx
        .conversations()
        .iter()
        .filter(|i| matches!(i, ConversationItem::ToolResult(_)))
        .count();

    if total_charges >= 2 && recorded_results == 1 {
        return Err(fail(format!(
            "CONFIRMED BUG (A21 HIGH): Mid-stream TCP drop during streaming tool dispatch caused silent DUPLICATE execution of non-idempotent mutating tool `charge_ledger` (actual executions={total_charges}, context ToolResults={recorded_results}, model never notified of Attempt 1 execution)!"
        )));
    }
    Ok(())
}

/// EXPLOIT S6 [CRITICAL / HIGH]:
/// - A23: Transient `SamplerActor` `QueueFull` kills the ENTIRE session as FATAL `SamplerUnavailable`!
/// - S20 CRITICAL: `Context::strip_images()` & `strip_images_by_url()` completely ignore
///   `ResponsesOutputHistory.output`, breaking `invalid_image` / 413 recovery on OpenAI Responses!
/// - S22: Resumed `ToolUse` with non-object `ToolInput(Value::Null)` emits invalid `"input": null` on Anthropic!
/// - S24: `Thinking` serde roundtrip mutates `thinking: ""` -> `"abc"`!
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn s6_sampler_queue_full_fatal_crash_responses_strip_images_null_tool_input_and_thinking_serde()
-> TestResult {
    let env = load_live_env()?;
    let tmp = workspace_temp_dir("s6_")?;
    let mut findings = Vec::<String>::new();

    // S20 CRITICAL: Context::strip_images() ignores ResponsesOutputHistory.output
    {
        let mut ctx = Context::new();
        let bad_url = "https://bad.invalid/corrupt.png";
        ctx.push(ConversationItem::ResponsesOutput(ResponsesOutputHistory {
            items: Vec::new(),
            output: Arc::from([OutputItem::ComputerCallOutput(ComputerToolCallOutput {
                id: "cco_1".to_owned(),
                call_id: "call_1".to_owned(),
                output: ComputerScreenshot {
                    ty: Some("computer_screenshot".to_owned()),
                    image_url: Some(bad_url.to_owned()),
                    file_id: None,
                },
                acknowledged_safety_checks: None,
                created_by: None,
                status: None,
            })]),
        }));
        let bad_media_url = aelita_types::id::MediaUrl::try_new(Arc::<str>::from(bad_url))?;
        let stripped_by_url = ctx.strip_images_by_url(&[bad_media_url]);
        let stripped_all = ctx.strip_images().len();
        if stripped_by_url == 0 && stripped_all == 0 {
            findings.push(
                "S20 CRITICAL: `Context::strip_images()` and `strip_images_by_url()` stripped 0 images from `ResponsesOutputHistory.output` (ComputerCallOutput/FunctionCallOutput images survive invalid_image recovery)!"
                    .to_owned(),
            );
        }
    }

    // S24: Thinking serde roundtrip mutates empty `thinking` into synthesized text
    {
        let orig = Thinking {
            thinking: Arc::from(""),
            signature: None,
            responses: Some(ResponsesReasoning::synthesized("abc")),
        };
        let raw = serde_json::to_string(&orig)?;
        let decoded: Thinking = serde_json::from_str(&raw)?;
        if decoded != orig {
            findings.push(format!(
                "S24 MEDIUM: `Thinking` serde roundtrip broke equality (before={:?}, after={:?})!",
                orig.thinking, decoded.thinking
            ));
        }
    }

    // S22: Resumed ToolUse with ToolInput(Value::Null) emits `"input": null` on Anthropic wire JSON!
    {
        let mut proxy = WireTapChaosProxy::start(&env, ChaosMode::PassThrough).await?;
        let proxy_env = env_via_proxy(&env, &proxy.base_url);
        let (sampler, sampler_task) = spawn_live_sampler();
        let dir = tmp.path().join("s22_null_input");
        let bundle = create_basic_live_session(
            &proxy_env,
            sampler.clone(),
            &dir,
            ApiProtocol::AnthropicMessages,
            &env.model,
            empty_registry()?,
            HookChain::new(),
            bypass_permission()?,
            None,
        )
        .await?;
        let paths = bundle.paths.clone();
        let _ = bundle
            .handle
            .close(SessionCloseReason::UserClosed, None)
            .await?;

        let meta = load_meta(&paths).await?;
        let mut ctx = load_context(&paths).await?;
        let tc = ToolCallId::try_new(Arc::<str>::from("tc_null_1"))?;
        ctx.push(ConversationItem::User(aelita_types::context::UserItem::from_prompt(
            Prompt::user_text(PromptId::now_v7(), ts_now(), "call tool"),
        )));
        ctx.push(ConversationItem::Assistant(AssistantItem::new(
            aelita_types::id::ResponseId::now_v7(),
            ts_now(),
            aelita_types::id::ModelId::try_new(Arc::<str>::from("m1"))?,
            ReasoningEffort::None,
            vec![ContentBlock::ToolUse(ToolUse::new(
                tc.clone(),
                make_tool_name("demo")?,
                ToolInput::new(Value::Null),
            ))],
        )));
        ctx.push(ConversationItem::ToolResult(ToolResultItem::ok_text(tc, "ok")));
        save_session_atomic(&paths, &meta, &ctx).await?;

        let active_model = build_active_model(
            &proxy_env,
            ApiProtocol::AnthropicMessages,
            &env.model,
            32_768,
            64,
        )?;
        let (event_tx, mut event_rx) = mpsc::channel(256);
        let config = SessionConfig {
            mode: make_mode("code")?,
            active_model,
            system_prompt: None,
            loop_config: fast_loop_config(),
            capacities: default_capacities()?,
            max_agent_depth: 3,
        };
        let runtime = SessionRuntime {
            tool_registry: empty_registry()?,
            tool_runtime: build_tool_runtime(None, OutputOrder::Submission, 2),
            compaction: V1CompactionStrategy::new(V1Config::default(), sampler.clone()),
            hooks: HookChain::new(),
            permission: bypass_permission()?,
            sampler: sampler.clone(),
            permission_tx: None,
            event_tx: Some(event_tx),
            services: Arc::new(ServiceMap::new()),
            reconstruction_provider: None,
        };
        let handle = Session::resume(paths, config, runtime, CancellationToken::new()).await?;
        let _ = proxy.drain_captured();
        let _ = handle
            .mail
            .push(
                Prompt::user_text(PromptId::now_v7(), ts_now(), "Continue"),
                FollowUpMode::Single,
            )
            .await?;
        let mut events = Vec::new();
        let _ = wait_for_loop_finished(&mut event_rx, &mut events, Duration::from_secs(30)).await;
        let _ = handle.close(SessionCloseReason::UserClosed, None).await;
        let _ = sampler.shutdown().await;
        let _ = sampler_task.await;

        let reqs = proxy.drain_captured();
        proxy.stop();
        if let Some(req) = reqs.first()
            && req.body_text().contains("\"input\":null")
        {
            findings.push(
                "S22 HIGH: Resumed `ToolUse` with `ToolInput(Value::Null)` serialized invalid `\"input\":null` directly onto Anthropic `/v1/messages`!"
                    .to_owned(),
            );
        }
    }

    // A23: Transient SamplerActor QueueFull kills entire Session fatally with SamplerUnavailable!
    {
        let (tiny_sampler, tiny_task) = SamplerActor::spawn(SamplerActorConfig {
            max_concurrency: MaxConcurrency::try_new(1)?,
            ring_queue_capacity: QueueCapacity::try_new(1)?,
            overflow_policy: OverflowPolicy::RejectNewest,
            ..SamplerActorConfig::default()
        });
        let d1 = tmp.path().join("a23_s1");
        let d2 = tmp.path().join("a23_s2");
        let d3 = tmp.path().join("a23_s3");
        let mut s1 = create_basic_live_session(
            &env,
            tiny_sampler.clone(),
            &d1,
            ApiProtocol::OpenAiChatCompletions,
            &env.model,
            empty_registry()?,
            HookChain::new(),
            bypass_permission()?,
            None,
        )
        .await?;
        let mut s2 = create_basic_live_session(
            &env,
            tiny_sampler.clone(),
            &d2,
            ApiProtocol::OpenAiChatCompletions,
            &env.model,
            empty_registry()?,
            HookChain::new(),
            bypass_permission()?,
            None,
        )
        .await?;
        let s3 = create_basic_live_session(
            &env,
            tiny_sampler.clone(),
            &d3,
            ApiProtocol::OpenAiChatCompletions,
            &env.model,
            empty_registry()?,
            HookChain::new(),
            bypass_permission()?,
            None,
        )
        .await?;

        // Fill 1 active slot + 1 ring slot with long prompts, then submit 3rd session!
        let _ = s1
            .handle
            .mail
            .push(
                Prompt::user_text(
                    PromptId::now_v7(),
                    ts_now(),
                    "Write a 300 word story about space exploration.",
                ),
                FollowUpMode::Single,
            )
            .await?;
        let mut ev1 = Vec::new();
        let _ = wait_for_event(&mut s1.event_rx, &mut ev1, Duration::from_secs(20), |e| {
            matches!(e, Event::ModelRequestStarted { .. })
        })
        .await?;
        let _ = s2
            .handle
            .mail
            .push(
                Prompt::user_text(
                    PromptId::now_v7(),
                    ts_now(),
                    "Write a 300 word story about deep oceans.",
                ),
                FollowUpMode::Single,
            )
            .await?;
        let mut ev2 = Vec::new();
        let _ = wait_for_event(&mut s2.event_rx, &mut ev2, Duration::from_secs(10), |e| {
            matches!(e, Event::ModelRequestStarted { .. })
        })
        .await?;

        // 3rd session hits QueueFull!
        let _ = s3
            .handle
            .mail
            .push(
                Prompt::user_text(PromptId::now_v7(), ts_now(), "Say OK"),
                FollowUpMode::Single,
            )
            .await?;
        let s3_exit = timeout(Duration::from_secs(10), s3.handle.join()).await;

        let _ = s1.handle.close(SessionCloseReason::UserClosed, None).await;
        let _ = s2.handle.close(SessionCloseReason::UserClosed, None).await;
        let _ = tiny_sampler.shutdown().await;
        let _ = tiny_task.await;

        if let Ok(Err(err)) = s3_exit
            && matches!(err, SessionLoopError::AgentLoop(_))
        {
            findings.push(format!(
                "A23 HIGH: Transient `SamplerActor` `QueueFull` backpressure FATALLY KILLED Session 3 with {err:?}"
            ));
        }
    }

    if !findings.is_empty() {
        return Err(fail(format!(
            "CONFIRMED {} CRITICAL SAMPLER/TYPES BUGS:\n- {}",
            findings.len(),
            findings.join("\n- ")
        )));
    }
    Ok(())
}
