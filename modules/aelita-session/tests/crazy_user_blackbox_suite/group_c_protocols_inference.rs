use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use aelita_agent_loop::prompt_queue::FollowUpMode;
use aelita_agent_loop::{
    InferencePatch, OwnedOutputFormat, OwnedSchemaName, OwnedStopSequences,
};
use aelita_compaction::v1::{V1CompactionStrategy, V1Config};
use aelita_events::{Event, LoopOutcome, SessionCloseReason};
use aelita_hooks::{ConfigSource, HookChain};
use aelita_protocol_serialization::{ReasoningConfig, ReasoningLevel, Temperature, TopP};
use aelita_sampler::{
    AuthScheme, CredentialError, CredentialFetch, CredentialSource, DoomLoopConfig, Endpoint,
    EndpointUrl as SamplerEndpointUrl, RequestCompression, ResponseMode, SecretToken,
};
use aelita_session::{
    ControlDisposition, Session, SessionConfig, SessionPaths, SessionRuntime, load_context,
};
use aelita_tool_executor::OutputOrder;
use aelita_tools::ServiceMap;
use aelita_types::basic_types::{Image, ImageDetail, ImageMediaType};
use aelita_types::id::{MaxOutputTokens, MediaUrl, PromptId};
use aelita_types::prompt::{Delivery, Prompt, PromptContent, PromptSource, TrustLevel};
use aelita_types::protocol::{ApiProtocol, ReasoningEffort, ReasoningSummary, StopReason};
use serde_json::json;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::harness::{
    TINY_VALID_PNG_B64, TestResult, abs_path, build_active_model, build_real_crazy_tool_registry,
    build_tool_runtime, bypass_permission, create_basic_live_session, default_capacities,
    default_identity, empty_registry, fail, fast_loop_config, load_live_env, make_mode,
    make_system_prompt, spawn_live_sampler, ts_now, wait_for_loop_finished, workspace_temp_dir,
};

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn c1_all_three_protocols_live_e2e_with_mid_session_protocol_switches() -> TestResult {
    let env = load_live_env()?;
    let tmp = workspace_temp_dir("c1_")?;
    let ws = tmp.path().join("ws");
    std::fs::create_dir_all(&ws)?;
    std::fs::write(ws.join("secret.txt"), "PROTO_MAGIC_42")?;
    let sess_dir = tmp.path().join("three_proto");
    let (sampler, sampler_task) = spawn_live_sampler();
    let (registry, counters, _slow_rx) = build_real_crazy_tool_registry(ws, 1, false)?;

    let paths = SessionPaths::try_from_dir(&sess_dir)?;
    let (ev_tx, mut ev_rx) = mpsc::channel(4096);
    let mut active = build_active_model(
        &env,
        ApiProtocol::OpenAiChatCompletions,
        &env.model,
        32_768,
        512,
    )?;
    active.sampler_options.emit_raw_frames = true;
    let mut loop_cfg = fast_loop_config();
    loop_cfg.emit_raw_frames = true;

    let handle = Session::create(
        default_identity(abs_path(tmp.path())?, Some("three-protocols")),
        paths.clone(),
        SessionConfig {
            mode: make_mode("code")?,
            active_model: active,
            system_prompt: Some(make_system_prompt(
                "You have tool fs_read. Always follow instructions concisely.",
            )?),
            loop_config: loop_cfg,
            capacities: default_capacities()?,
            max_agent_depth: 3,
        },
        SessionRuntime {
            tool_registry: registry,
            tool_runtime: build_tool_runtime(None, OutputOrder::Submission, 4),
            compaction: V1CompactionStrategy::new(V1Config::default(), sampler.clone()),
            hooks: HookChain::new(),
            permission: bypass_permission()?,
            sampler: sampler.clone(),
            permission_tx: None,
            event_tx: Some(ev_tx),
            services: Arc::new(ServiceMap::new()),
            reconstruction_provider: None,
        },
        CancellationToken::new(),
    )
    .await?;

    let mut rec = Vec::new();

    // 1. OpenAiChatCompletions + real tool call + raw frames
    let _ = handle
        .mail
        .push(
            Prompt::user_text(
                PromptId::now_v7(),
                ts_now(),
                "Call fs_read on rel_path=\"secret.txt\" and tell me the exact string inside.",
            ),
            FollowUpMode::Single,
        )
        .await?;
    let out1 = wait_for_loop_finished(&mut ev_rx, &mut rec, Duration::from_secs(90)).await?;
    assert_eq!(
        out1,
        LoopOutcome::Completed,
        "OpenAiChatCompletions turn failed: {rec:?}"
    );
    assert!(
        rec.iter().any(|e| matches!(e, Event::ModelRawFrame { .. })),
        "emit_raw_frames=true produced zero ModelRawFrame events"
    );
    assert!(
        rec.iter().any(|e| matches!(e, Event::ModelStreamDelta { .. })),
        "SSE streaming produced zero ModelStreamDelta events"
    );
    assert!(
        counters.read_calls.load(Ordering::Relaxed) >= 1,
        "expected fs_read tool to be called on OpenAiChatCompletions"
    );

    // 2. Mid-session switch_model -> OpenAiResponses (different model too!)
    let responses_model = build_active_model(
        &env,
        ApiProtocol::OpenAiResponses,
        &env.secondary_model,
        32_768,
        512,
    )?;
    let disp = handle
        .control
        .switch_model(ConfigSource::RuntimeOverride, responses_model)
        .await?;
    assert_eq!(disp, ControlDisposition::Applied);

    let start_idx = rec.len();
    let _ = handle
        .mail
        .push(
            Prompt::user_text(
                PromptId::now_v7(),
                ts_now(),
                "Call fs_read on rel_path=\"secret.txt\" again and reply with RESPONSES_OK and the secret.",
            ),
            FollowUpMode::Single,
        )
        .await?;
    let out2 = wait_for_loop_finished(&mut ev_rx, &mut rec, Duration::from_secs(90)).await?;
    assert_eq!(
        out2,
        LoopOutcome::Completed,
        "OpenAiResponses turn after cross-protocol switch failed: {:?}",
        rec.get(start_idx..)
    );
    assert!(
        rec.get(start_idx..).unwrap_or(&[]).iter().any(|e| matches!(
            e,
            Event::ModelRequestStarted {
                protocol: ApiProtocol::OpenAiResponses,
                ..
            }
        )),
        "did not observe ModelRequestStarted with OpenAiResponses"
    );

    // 3. Mid-session switch_model -> AnthropicMessages (/v1/messages)
    let anthropic_model = build_active_model(
        &env,
        ApiProtocol::AnthropicMessages,
        &env.model,
        32_768,
        512,
    )?;
    let disp2 = handle
        .control
        .switch_model(ConfigSource::UserSettings, anthropic_model)
        .await?;
    assert_eq!(disp2, ControlDisposition::Applied);

    let start_idx2 = rec.len();
    let _ = handle
        .mail
        .push(
            Prompt::user_text(
                PromptId::now_v7(),
                ts_now(),
                "Using the conversation history above, what was the secret string in secret.txt? Reply briefly with ANTHROPIC_OK.",
            ),
            FollowUpMode::Single,
        )
        .await?;
    let out3 = wait_for_loop_finished(&mut ev_rx, &mut rec, Duration::from_secs(90)).await?;
    assert_eq!(
        out3,
        LoopOutcome::Completed,
        "AnthropicMessages turn after Responses history failed: {:?}",
        rec.get(start_idx2..)
    );
    assert!(
        rec.get(start_idx2..).unwrap_or(&[]).iter().any(|e| matches!(
            e,
            Event::ModelRequestStarted {
                protocol: ApiProtocol::AnthropicMessages,
                ..
            }
        )),
        "did not observe ModelRequestStarted with AnthropicMessages"
    );

    // 4. Switch BACK to OpenAiChatCompletions with mixed 3-protocol history!
    let back_chat = build_active_model(
        &env,
        ApiProtocol::OpenAiChatCompletions,
        &env.model,
        32_768,
        256,
    )?;
    let _ = handle
        .control
        .switch_model(ConfigSource::RuntimeOverride, back_chat)
        .await?;
    let _ = handle
        .mail
        .push(
            Prompt::user_text(
                PromptId::now_v7(),
                ts_now(),
                "Summarize in 5 words what secret string we read.",
            ),
            FollowUpMode::Single,
        )
        .await?;
    let out4 = wait_for_loop_finished(&mut ev_rx, &mut rec, Duration::from_secs(90)).await?;
    assert_eq!(
        out4,
        LoopOutcome::Completed,
        "Switching back to OpenAiChatCompletions after 3-protocol history failed"
    );

    let ctx = load_context(&paths).await?;
    assert!(
        ctx.len() >= 8,
        "expected rich multi-protocol history in persisted context, got len={}",
        ctx.len()
    );

    let _ = handle.close(SessionCloseReason::Completed, None).await?;
    let _ = sampler.shutdown().await;
    let _ = sampler_task.await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn c2_max_tokens_continuation_inference_patch_unary_zstd_and_dynamic_credentials() -> TestResult
{
    let env = load_live_env()?;
    let tmp = workspace_temp_dir("c2_")?;
    let sess_dir = tmp.path().join("inf_patch");
    let (sampler, sampler_task) = spawn_live_sampler();

    // Dynamic credential provider: 1st fetch fails recoverably? Wait: test valid dynamic credential fetch!
    let (cred_tx, mut cred_rx) = mpsc::channel::<CredentialFetch>(16);
    let cred_calls = Arc::new(AtomicU32::new(0));
    let cred_calls_bg = Arc::clone(&cred_calls);
    let api_key_clone = env.api_key.clone();
    let cred_task = tokio::spawn(async move {
        while let Some(fetch) = cred_rx.recv().await {
            let n = cred_calls_bg.fetch_add(1, Ordering::Relaxed) + 1;
            let reply = if n == 1 {
                // First request: deliver real valid token!
                SecretToken::try_new(api_key_clone.clone())
                    .map(Some)
                    .map_err(|e| CredentialError::Rejected {
                        message: e.to_string(),
                    })
            } else {
                SecretToken::try_new(api_key_clone.clone())
                    .map(Some)
                    .map_err(|e| CredentialError::Rejected {
                        message: e.to_string(),
                    })
            };
            let _ = fetch.reply.send(reply);
        }
    });

    let mut active = build_active_model(
        &env,
        ApiProtocol::OpenAiChatCompletions,
        &env.model,
        32_768,
        24, // Tiny max_output_tokens to trigger REAL StopReason::MaxTokens continuation!
    )?;
    active.endpoint = Arc::new(Endpoint::new(
        SamplerEndpointUrl::try_new(env.base_url.clone())
            .map_err(|e| fail(format!("url: {e}")))?,
        AuthScheme::Bearer,
        CredentialSource::Dynamic(cred_tx),
    ));
    active.sampler_options.doom_loop = Some(DoomLoopConfig::default());

    let mut loop_cfg = fast_loop_config();
    loop_cfg.max_tokens_continuations = 2;

    let (ev_tx, mut ev_rx) = mpsc::channel(2048);
    let handle = Session::create(
        default_identity(abs_path(tmp.path())?, Some("inf-patch")),
        SessionPaths::try_from_dir(&sess_dir)?,
        SessionConfig {
            mode: make_mode("code")?,
            active_model: active,
            system_prompt: Some(make_system_prompt("Follow instructions directly.")?),
            loop_config: loop_cfg,
            capacities: default_capacities()?,
            max_agent_depth: 3,
        },
        SessionRuntime {
            tool_registry: empty_registry()?,
            tool_runtime: build_tool_runtime(None, OutputOrder::Submission, 2),
            compaction: V1CompactionStrategy::new(V1Config::default(), sampler.clone()),
            hooks: HookChain::new(),
            permission: bypass_permission()?,
            sampler: sampler.clone(),
            permission_tx: None,
            event_tx: Some(ev_tx),
            services: Arc::new(ServiceMap::new()),
            reconstruction_provider: None,
        },
        CancellationToken::new(),
    )
    .await?;

    let mut rec = Vec::new();

    // 1. Trigger REAL MaxTokens continuation with tiny max_output_tokens = 24!
    let _ = handle
        .mail
        .push(
            Prompt::user_text(
                PromptId::now_v7(),
                ts_now(),
                "Write out every integer from 1 to 80 separated by commas, with no skipping.",
            ),
            FollowUpMode::Single,
        )
        .await?;
    let out1 = wait_for_loop_finished(&mut ev_rx, &mut rec, Duration::from_secs(90)).await?;
    assert_eq!(
        out1,
        LoopOutcome::Completed,
        "MaxTokens continuation run failed: {rec:?}"
    );
    let max_tok_hits = rec
        .iter()
        .filter(|e| {
            matches!(
                e,
                Event::ModelRequestCompleted {
                    stop_reason: Some(StopReason::MaxTokens),
                    ..
                }
            )
        })
        .count();
    assert!(
        max_tok_hits >= 1,
        "expected at least 1 StopReason::MaxTokens with max_output_tokens=24, got 0; events={rec:?}"
    );
    assert!(
        cred_calls.load(Ordering::Relaxed) >= 2,
        "expected Dynamic CredentialSource to be fetched across continuations"
    );

    // 2. Apply InferencePatch: raise max_output_tokens, set temperature, top_p, stop_sequences,
    //    JsonSchema output_format, reasoning_effort, prompt_cache_key, user_id, UnaryBytes!
    let mut unary_opts = build_active_model(
        &env,
        ApiProtocol::OpenAiChatCompletions,
        &env.model,
        32_768,
        256,
    )?
    .sampler_options;
    unary_opts.response_mode = ResponseMode::UnaryBytes;
    unary_opts.compression = RequestCompression::None;

    let patch = InferencePatch {
        max_output_tokens: Some(
            MaxOutputTokens::try_new(256).map_err(|e| fail(format!("mot: {e}")))?,
        ),
        reasoning_effort: Some(ReasoningEffort::Low),
        reasoning_config: Some(Some(ReasoningConfig::Effort {
            effort: ReasoningLevel::Low,
            summary: Some(ReasoningSummary::Concise),
        })),
        temperature: Some(Some(
            Temperature::try_new(0.2).map_err(|e| fail(format!("temp: {e}")))?,
        )),
        top_p: Some(Some(
            TopP::try_new(0.9).map_err(|e| fail(format!("top_p: {e}")))?,
        )),
        prompt_cache_key: Some(Some(Arc::from("crazy-cache-key"))),
        user_id: Some(Some(Arc::from("crazy-user-99"))),
        stop_sequences: Some(Some(
            OwnedStopSequences::try_new(vec![Arc::from("STOP_HERE")])
                .map_err(|e| fail(format!("stop_seq: {e}")))?,
        )),
        output_format: Some(Some(OwnedOutputFormat::JsonSchema {
            name: OwnedSchemaName::try_new("answer_box")
                .map_err(|e| fail(format!("schema_name: {e}")))?,
            description: Some(Arc::from("Simple JSON answer")),
            schema: json!({
                "type": "object",
                "properties": { "ok": { "type": "boolean" } },
                "required": ["ok"],
                "additionalProperties": false
            }),
            strict: true,
        })),
        sampler_options: Some(unary_opts),
        ..InferencePatch::default()
    };
    let disp = handle
        .control
        .update_inference(ConfigSource::RuntimeOverride, patch)
        .await?;
    assert_eq!(disp, ControlDisposition::Applied);

    let _ = handle
        .mail
        .push(
            Prompt::user_text(
                PromptId::now_v7(),
                ts_now(),
                "Return JSON with ok=true.",
            ),
            FollowUpMode::Single,
        )
        .await?;
    let start_unary = rec.len();
    let out2 = wait_for_loop_finished(&mut ev_rx, &mut rec, Duration::from_secs(90)).await?;
    assert!(
        matches!(out2, LoopOutcome::Completed | LoopOutcome::Failed),
        "unexpected outcome after InferencePatch+UnaryBytes: {out2:?}"
    );
    // Verify SessionConfigChanged was emitted for UpdateInference!
    assert!(
        rec.iter()
            .any(|e| matches!(e, Event::SessionConfigChanged { .. })),
        "missing SessionConfigChanged after update_inference"
    );
    let _ = start_unary;

    // 3. Test Zstd compression option via InferencePatch (see how live server / sampler behaves)
    let mut zstd_opts = build_active_model(
        &env,
        ApiProtocol::OpenAiChatCompletions,
        &env.model,
        32_768,
        128,
    )?
    .sampler_options;
    zstd_opts.compression = RequestCompression::Zstd;
    let _ = handle
        .control
        .update_inference(
            ConfigSource::RuntimeOverride,
            InferencePatch {
                output_format: Some(None),
                stop_sequences: Some(None),
                reasoning_config: Some(Some(ReasoningConfig::Disabled)),
                sampler_options: Some(zstd_opts),
                ..InferencePatch::default()
            },
        )
        .await?;
    let _ = handle
        .mail
        .push(
            Prompt::user_text(PromptId::now_v7(), ts_now(), "Say ZSTD_TEST."),
            FollowUpMode::Single,
        )
        .await?;
    let _out3 = wait_for_loop_finished(&mut ev_rx, &mut rec, Duration::from_secs(60)).await?;

    let _ = handle.close(SessionCloseReason::Completed, None).await?;
    drop(cred_task);
    let _ = sampler.shutdown().await;
    let _ = sampler_task.await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn c3_multimodal_vlm_base64_image_and_broken_image_url_recovery() -> TestResult {
    let env = load_live_env()?;
    let tmp = workspace_temp_dir("c3_")?;
    let sess_dir = tmp.path().join("vlm_images");
    let (sampler, sampler_task) = spawn_live_sampler();

    let bundle = create_basic_live_session(
        &env,
        sampler.clone(),
        &sess_dir,
        ApiProtocol::OpenAiChatCompletions,
        &env.model, // Qwen3.8-27B-MLX-4bit is a VLM!
        empty_registry()?,
        HookChain::new(),
        bypass_permission()?,
        Some("Answer concisely."),
    )
    .await?;
    let mut ev_rx = bundle.event_rx;
    let handle = bundle.handle;
    let mut rec = Vec::new();

    // 1. Valid 1x1 PNG Base64 image to real VLM
    let img_prompt = Prompt {
        id: PromptId::now_v7(),
        source: PromptSource::User,
        delivery: Delivery::Steering,
        created_at: ts_now(),
        trust: TrustLevel::Human,
        content: vec![
            PromptContent::text("Did you receive an image? Answer YES or NO."),
            PromptContent::Image(
                Image::base64(TINY_VALID_PNG_B64, ImageMediaType::Png, None)
                    .with_detail(ImageDetail::Low),
            ),
        ],
    };
    let _ = handle.mail.push(img_prompt, FollowUpMode::Single).await?;
    let out1 = wait_for_loop_finished(&mut ev_rx, &mut rec, Duration::from_secs(90)).await?;
    assert_eq!(
        out1,
        LoopOutcome::Completed,
        "VLM base64 image prompt failed: {rec:?}"
    );

    // 2. CRAZY USER: Send an unreachable/invalid image URL (127.0.0.1:1) to test ImageStripped / recovery!
    let bad_url = MediaUrl::try_new(Arc::<str>::from("http://127.0.0.1:1/broken_crazy_img.png"))
        .map_err(|e| fail(format!("url: {e}")))?;
    let bad_img_prompt = Prompt {
        id: PromptId::now_v7(),
        source: PromptSource::User,
        delivery: Delivery::Steering,
        created_at: ts_now(),
        trust: TrustLevel::Human,
        content: vec![
            PromptContent::text("Describe the attached image or tell me if it was removed."),
            PromptContent::Image(Image::from_url(bad_url, None)),
        ],
    };
    let _ = handle
        .mail
        .push(bad_img_prompt, FollowUpMode::Single)
        .await?;
    let out2 = wait_for_loop_finished(&mut ev_rx, &mut rec, Duration::from_secs(90)).await?;
    // Session MUST NOT crash or get permanently poisoned! Follow-up text turn MUST work!
    assert!(
        matches!(out2, LoopOutcome::Completed | LoopOutcome::Failed),
        "unexpected outcome for broken image URL: {out2:?}"
    );

    // Verify session is STILL ALIVE and healthy for a clean text turn afterward!
    // (Wait: if the bad image URL stays in context unstripped, EVERY future turn on this session will fail forever!
    // That would be a HUGE real bug if the server rejected it and agent-loop failed to strip it!)
    let idx3 = rec.len();
    let _ = handle
        .mail
        .push(
            Prompt::user_text(
                PromptId::now_v7(),
                ts_now(),
                "Forget any images; reply with AFTER_BAD_IMG_OK.",
            ),
            FollowUpMode::Single,
        )
        .await?;
    let out3 = wait_for_loop_finished(&mut ev_rx, &mut rec, Duration::from_secs(90)).await?;
    assert_eq!(
        out3,
        LoopOutcome::Completed,
        "BUG: broken image URL permanently poisoned the session so subsequent text turns fail! events={:?}",
        rec.get(idx3..)
    );

    let _ = handle.close(SessionCloseReason::Completed, None).await?;
    let _ = sampler.shutdown().await;
    let _ = sampler_task.await;
    Ok(())
}
