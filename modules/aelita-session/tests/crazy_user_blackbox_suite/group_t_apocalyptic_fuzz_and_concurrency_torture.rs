use std::fs;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use aelita_agent_loop::InferencePatch;
use aelita_agent_loop::prompt_queue::FollowUpMode;
use aelita_compaction::v1::{V1CompactionStrategy, V1Config};
use aelita_events::{Event, SessionCloseReason, SessionEvictReason, TurnInterruptReason};
use aelita_hooks::{ConfigSource, HookChain};
use aelita_session::storage::save_session_atomic;
use aelita_session::{
    ForkRange, ForkRequest, Session, SessionChannelCapacities, SessionConfig, SessionPaths,
    SessionRuntime, load_context, load_meta, load_session,
};
use aelita_tool_executor::OutputOrder;
use aelita_tools::{
    JsonSchemaDynTool, SchemaPrepareConfig, ServiceMap, ToolCallContext, ToolDescriptor, ToolKind,
    ToolOutput, ToolRegistryBuilder,
};
use aelita_types::id::{ChannelCapacity, MaxOutputTokens, PromptId, Timestamp, TurnIndex};
use aelita_types::prompt::{Delivery, Prompt, PromptContent};
use aelita_types::protocol::ApiProtocol;
use serde_json::{Value, json};
use tokio::sync::mpsc;
use tokio::time::{sleep, timeout};
use tokio_util::sync::CancellationToken;

use crate::chaos_proxy::{ChaosMode, WireTapChaosProxy, env_via_proxy};
use crate::harness::{
    TINY_VALID_PNG_B64, TestResult, abs_path, build_active_model, build_real_crazy_tool_registry,
    build_tool_runtime, bypass_permission, create_basic_live_session, default_capacities,
    default_identity, empty_registry, fail, fast_loop_config, load_live_env, make_mode,
    make_system_prompt, make_tool_name, spawn_live_sampler, ts_now, wait_for_event,
    wait_for_loop_finished, workspace_temp_dir,
};

/// TORTURE T1: 4 concurrent live sessions sharing 1 SamplerActor under simultaneous multi-task
/// chaos-monkey hammering (mail push/hold/unhold/remove + switch_mode + update_loop_config +
/// fork + interrupt + live tool calls). Verifies ZERO panics, ZERO deadlocks, ZERO corrupted JSON!
#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn t1_four_session_parallel_chaos_monkey_storm() -> TestResult {
    let env = load_live_env()?;
    let tmp = workspace_temp_dir("t1_")?;
    let (sampler, sampler_task) = spawn_live_sampler();

    let mut handles = Vec::new();
    let mut paths_list = Vec::new();
    let mut event_drainers = Vec::new();

    for idx in 0..4 {
        let dir = tmp.path().join(format!("chaos_s{idx}"));
        let (reg, _, _) = build_real_crazy_tool_registry(tmp.path().to_path_buf(), 1, false)?;
        let bundle = create_basic_live_session(
            &env,
            sampler.clone(),
            &dir,
            if idx % 2 == 0 {
                ApiProtocol::OpenAiChatCompletions
            } else {
                ApiProtocol::OpenAiResponses
            },
            &env.model,
            reg,
            HookChain::new(),
            bypass_permission()?,
            Some("Be extremely brief (under 15 words)."),
        )
        .await?;
        let mut rx = bundle.event_rx;
        let drainer = tokio::spawn(async move {
            let mut count = 0_usize;
            while rx.recv().await.is_some() {
                count += 1;
            }
            count
        });
        event_drainers.push(drainer);
        paths_list.push(bundle.paths);
        handles.push(bundle.handle);
    }

    // Launch 4 concurrent chaos monkeys hammering all 4 sessions at once!
    let mut monkeys = Vec::new();
    for (idx, handle) in handles.iter().enumerate() {
        let mail = handle.mail.clone();
        let ctrl = handle.control.clone();
        let fork_dir = tmp.path().join(format!("chaos_fork_{idx}"));
        monkeys.push(tokio::spawn(async move {
            let mut base_ts = ts_now().into_inner();
            for step in 0..4 {
                base_ts += 10;
                let p = Prompt::user_text(
                    PromptId::now_v7(),
                    Timestamp::new(base_ts),
                    format!("Session {idx} step {step}: say 'OK_{idx}_{step}'."),
                );
                let pid = p.id;
                let _ = mail.push(p, FollowUpMode::Single).await;
                if step == 1 {
                    let _ = mail.hold(pid, Timestamp::new(base_ts + 1)).await;
                    let _ = mail.unhold(pid, Timestamp::new(base_ts + 2)).await;
                }
                if step == 2 {
                    let mode_name = if idx % 2 == 0 { "plan" } else { "code" };
                    if let Ok(m) = make_mode(mode_name) {
                        let _ = ctrl.switch_mode(m, None).await;
                    }
                    let _ = ctrl.interrupt(TurnInterruptReason::UserAbort).await;
                }
                if step == 3
                    && let Ok(fp) = SessionPaths::try_from_dir(&fork_dir)
                {
                    let _ = ctrl
                        .fork(ForkRequest {
                            new_id: aelita_types::id::SessionId::now_v7(),
                            target_paths: fp,
                            range: ForkRange::Full,
                            name: Some(Arc::from(format!("fork-{idx}"))),
                        })
                        .await;
                }
                sleep(Duration::from_millis(80)).await;
            }
        }));
    }

    for m in monkeys {
        timeout(Duration::from_secs(60), m)
            .await
            .map_err(|_| fail("chaos monkey task timed out"))??;
    }

    // Every session MUST cleanly close within 15s (zero deadlocks!) and have valid JSON on disk!
    for (idx, h) in handles.into_iter().enumerate() {
        let _exit = timeout(
            Duration::from_secs(15),
            h.close(SessionCloseReason::UserClosed, None),
        )
        .await
        .map_err(|_| fail(format!("DEADLOCK: chaos session {idx} hung during close()")))?
        .map_err(|err| fail(format!("chaos session {idx} died with fatal error: {err:?}")))?;
    }
    for d in event_drainers {
        let _ = timeout(Duration::from_secs(5), d).await;
    }
    for (idx, p) in paths_list.iter().enumerate() {
        let _ = load_session(p)
            .await
            .map_err(|e| fail(format!("CORRUPTED DISK on chaos session {idx}: {e}")))?;
    }

    let _ = sampler.shutdown().await;
    let _ = sampler_task.await;
    Ok(())
}

/// TORTURE T2: 1-byte-at-a-time TCP fragmentation & multi-byte UTF-8 CJK/Emoji splitting across
/// ALL THREE protocols (`OpenAiChatCompletions`, `OpenAiResponses`, `AnthropicMessages`)!
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn t2_one_byte_tcp_fragmentation_utf8_split_across_all_three_protocols() -> TestResult {
    let env = load_live_env()?;
    let tmp = workspace_temp_dir("t2_")?;
    let proxy = WireTapChaosProxy::start(
        &env,
        ChaosMode::DripBody {
            chunk_size: 1,
            delay_ms: 0,
        },
    )
    .await?;
    let proxy_env = env_via_proxy(&env, &proxy.base_url);
    let (sampler, sampler_task) = spawn_live_sampler();

    for (tag, proto) in [
        ("chat", ApiProtocol::OpenAiChatCompletions),
        ("resp", ApiProtocol::OpenAiResponses),
        ("anth", ApiProtocol::AnthropicMessages),
    ] {
        let dir = tmp.path().join(format!("drip_{tag}"));
        let mut bundle = create_basic_live_session(
            &proxy_env,
            sampler.clone(),
            &dir,
            proto,
            &env.model,
            empty_registry()?,
            HookChain::new(),
            bypass_permission()?,
            None,
        )
        .await?;
        let _ = bundle
            .handle
            .mail
            .push(
                Prompt::user_text(
                    PromptId::now_v7(),
                    ts_now(),
                    "Reply with ONLY this exact string: 你好世界🚀🔥🦀日本語",
                ),
                FollowUpMode::Single,
            )
            .await?;
        let mut events = Vec::new();
        let outcome =
            wait_for_loop_finished(&mut bundle.event_rx, &mut events, Duration::from_secs(90))
                .await?;
        let _ = bundle
            .handle
            .close(SessionCloseReason::UserClosed, None)
            .await?;

        let ctx = load_context(&bundle.paths).await?;
        let json = serde_json::to_string(&ctx)?;
        if json.contains('\u{FFFD}') {
            proxy.stop();
            let _ = sampler.shutdown().await;
            let _ = sampler_task.await;
            return Err(fail(format!(
                "UTF-8 CORRUPTION under 1-byte TCP fragmentation on {proto:?}: replacement char U+FFFD found in context! outcome={outcome:?}"
            )));
        }
    }

    proxy.stop();
    let _ = sampler.shutdown().await;
    let _ = sampler_task.await;
    Ok(())
}

/// EXPLOIT T3 [HIGH]: Hostile boundary & backpressure attacks (A32):
/// - A32a: `TurnIndex(u32::MAX)` saturates across consecutive turns — emitting DUPLICATE `TurnIndex(u32::MAX)`!
/// - A32b: `SessionChannelCapacities.mail = 1` backpressure is COMPLETELY DEFEATED while Busy —
///         SessionLoop eagerly drains 300 rapid `mail.push()` calls straight into unbounded `prompt_tx`!
/// - A32c: `control.update_inference` accepts `max_output_tokens >= context_window` with ZERO validation,
///         collapsing effective input window to 0!
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn t3_turn_index_u32_max_saturation_unbounded_mail_drain_and_invalid_max_output_patch()
-> TestResult {
    let env = load_live_env()?;
    let tmp = workspace_temp_dir("t3_")?;
    let (sampler, sampler_task) = spawn_live_sampler();
    let mut findings = Vec::<String>::new();

    // Part A (A32c): InferencePatch pushing max_output_tokens >= context_window accepted with 0 validation!
    {
        let dir = tmp.path().join("a32c_max_out");
        let bundle = create_basic_live_session(
            &env,
            sampler.clone(),
            &dir,
            ApiProtocol::OpenAiChatCompletions,
            &env.model,
            empty_registry()?,
            HookChain::new(),
            bypass_permission()?,
            None,
        )
        .await?;
        // Session active_model has context_window = 32_768; patch max_output_tokens to 999_999!
        let mut patch = InferencePatch::default();
        patch.max_output_tokens = Some(MaxOutputTokens::try_new(999_999)?);
        let res = bundle
            .handle
            .control
            .update_inference(ConfigSource::UserSettings, patch)
            .await;
        let _ = bundle
            .handle
            .close(SessionCloseReason::UserClosed, None)
            .await;
        if res.is_ok() {
            findings.push(format!(
                "A32c HIGH: `control.update_inference` accepted `max_output_tokens=999_999 > context_window=32_768` with ZERO validation (returned {res:?})!"
            ));
        }
    }

    // Part B (A32b): Bounded `mail` capacity=1 completely defeated while Busy by eager drain into unbounded `prompt_tx`!
    {
        let dir = tmp.path().join("a32b_mail_unbounded");
        let (slow_tx, mut slow_rx) = mpsc::channel::<()>(2);
        let release = Arc::new(AtomicBool::new(false));
        let rel_c = Arc::clone(&release);
        let mut tb = ToolRegistryBuilder::new();
        let desc = ToolDescriptor::core(
            make_tool_name("busy_hold")?,
            "Hold busy.",
            ToolKind::Read,
        );
        let tool = JsonSchemaDynTool::try_new(
            desc,
            json!({ "type": "object", "properties": {} }),
            SchemaPrepareConfig::default(),
            true,
            Arc::new(move |_v: Value, _c: ToolCallContext| {
                let rel = Arc::clone(&rel_c);
                let tx = slow_tx.clone();
                Box::pin(async move {
                    let _ = tx.send(()).await;
                    for _ in 0..200 {
                        if rel.load(Ordering::SeqCst) {
                            break;
                        }
                        sleep(Duration::from_millis(25)).await;
                    }
                    Ok(ToolOutput::ok_text("done"))
                })
            }),
        )?;
        let _ = tb.register_core_dyn(Arc::new(tool));
        let registry = Arc::new(tb.build()?);

        let paths = SessionPaths::try_from_dir(&dir)?;
        let active_model = build_active_model(
            &env,
            ApiProtocol::OpenAiChatCompletions,
            &env.model,
            32_768,
            256,
        )?;
        let (event_tx, _event_rx) = mpsc::channel(2048);
        let config = SessionConfig {
            mode: make_mode("code")?,
            active_model,
            system_prompt: Some(make_system_prompt("Call `busy_hold({})` immediately.")?),
            loop_config: fast_loop_config(),
            capacities: SessionChannelCapacities {
                mail: ChannelCapacity::try_new(1)?,
                commands: ChannelCapacity::try_new(16)?,
                owner: ChannelCapacity::try_new(8)?,
                observation: ChannelCapacity::try_new(256)?,
            },
            max_agent_depth: 3,
        };
        let runtime = SessionRuntime {
            tool_registry: registry,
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
            default_identity(abs_path(&dir)?, Some("a32b")),
            paths,
            config,
            runtime,
            CancellationToken::new(),
        )
        .await?;
        let _ = handle
            .mail
            .push(
                Prompt::user_text(PromptId::now_v7(), ts_now(), "Call busy_hold({}) now."),
                FollowUpMode::Single,
            )
            .await?;
        let _ = timeout(Duration::from_secs(45), slow_rx.recv())
            .await
            .map_err(|_| fail("timed out waiting for busy_hold"))?;

        // Attempt 300 rapid pushes while session is Busy and mail capacity is literally 1!
        let mail = handle.mail.clone();
        let mut accepted = 0_u32;
        for i in 0..300 {
            let p = Prompt::user_text(
                PromptId::now_v7(),
                Timestamp::new(ts_now().into_inner() + i),
                format!("FLOOD_{i}"),
            );
            let pushed = timeout(Duration::from_millis(50), mail.push(p, FollowUpMode::Single)).await;
            if matches!(pushed, Ok(Ok(_))) {
                accepted += 1;
            } else {
                break;
            }
        }
        release.store(true, Ordering::SeqCst);
        let _ = handle.close(SessionCloseReason::UserClosed, None).await;

        if accepted >= 250 {
            findings.push(format!(
                "A32b MEDIUM-HIGH: `SessionChannelCapacities.mail = 1` backpressure was COMPLETELY DEFEATED while Busy — SessionLoop eagerly drained {accepted}/300 rapid pushes into unbounded `prompt_tx`!"
            ));
        }
    }

    // Part C (A32a): TurnIndex saturates at u32::MAX across consecutive turns!
    {
        let dir = tmp.path().join("a32a_turn_max");
        let bundle = create_basic_live_session(
            &env,
            sampler.clone(),
            &dir,
            ApiProtocol::OpenAiChatCompletions,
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

        let mut meta = load_meta(&paths).await?;
        meta.next_turn = TurnIndex::new(u32::MAX);
        let ctx = load_context(&paths).await?;
        save_session_atomic(&paths, &meta, &ctx).await?;

        let active_model = build_active_model(
            &env,
            ApiProtocol::OpenAiChatCompletions,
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
        let resumed = Session::resume(paths, config, runtime, CancellationToken::new()).await;
        if let Ok(handle) = resumed {
            let mut events = Vec::new();
            for msg in ["Reply A", "Reply B"] {
                let _ = handle
                    .mail
                    .push(
                        Prompt::user_text(PromptId::now_v7(), ts_now(), msg),
                        FollowUpMode::Single,
                    )
                    .await?;
                let _ = wait_for_loop_finished(&mut event_rx, &mut events, Duration::from_secs(45))
                    .await?;
                sleep(Duration::from_millis(120)).await;
            }
            let _ = handle.close(SessionCloseReason::UserClosed, None).await;
            let max_turns_emitted = events
                .iter()
                .filter(|e| matches!(e, Event::TurnStarted { turn, .. } if turn.into_inner() == u32::MAX))
                .count();
            if max_turns_emitted >= 2 {
                findings.push(format!(
                    "A32a MEDIUM: `Session::resume` accepted `next_turn = u32::MAX` and saturated across consecutive turns, emitting {max_turns_emitted} duplicate `Event::TurnStarted {{ turn: u32::MAX }}`!"
                ));
            }
        }
    }

    // Part D: Hostile corrupted disk JSON fuzzing (BOM, NUL, truncated, binary garbage) must return clean Err, zero panic!
    for (name, bad_bytes) in [
        ("utf8_bom", b"\xEF\xBB\xBF{}".as_slice()),
        ("nul_garbage", b"\x00\xFF\xFE\x00".as_slice()),
        ("truncated_json", b"{\"identity\":{\"id\":".as_slice()),
        ("wrong_root_type", b"[1,2,3]".as_slice()),
    ] {
        let dir = tmp.path().join(format!("fuzz_disk_{name}"));
        fs::create_dir_all(&dir)?;
        fs::write(dir.join("meta.json"), bad_bytes)?;
        fs::write(dir.join("context.json"), bad_bytes)?;
        let paths = SessionPaths::try_from_dir(&dir)?;
        let active_model = build_active_model(
            &env,
            ApiProtocol::OpenAiChatCompletions,
            &env.model,
            32_768,
            64,
        )?;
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
            event_tx: None,
            services: Arc::new(ServiceMap::new()),
            reconstruction_provider: None,
        };
        let res = Session::resume(paths, config, runtime, CancellationToken::new()).await;
        if res.is_ok() {
            findings.push(format!(
                "HOSTILE DISK FUZZ: `Session::resume` unexpectedly succeeded on corrupted `{name}`!"
            ));
        }
    }

    let _ = sampler.shutdown().await;
    let _ = sampler_task.await;

    if !findings.is_empty() {
        return Err(fail(format!(
            "CONFIRMED {} BOUNDARY/BACKPRESSURE BUGS:\n- {}",
            findings.len(),
            findings.join("\n- ")
        )));
    }
    Ok(())
}

/// TORTURE T4: 6-stage cross-protocol live marathon:
/// OpenAiChatCompletions (tool call) -> switch_model -> OpenAiResponses (tool call) ->
/// switch_model -> AnthropicMessages (VLM base64 image) -> ForceCompact -> Fork -> Evict ->
/// Session::resume BOTH parent AND fork -> live turns on BOTH!
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn t4_six_stage_cross_protocol_tool_image_compact_fork_evict_resume_marathon() -> TestResult {
    let env = load_live_env()?;
    let tmp = workspace_temp_dir("t4_")?;
    let parent_dir = tmp.path().join("marathon_parent");
    let fork_dir = tmp.path().join("marathon_fork");
    let (sampler, sampler_task) = spawn_live_sampler();

    let mut tb = ToolRegistryBuilder::new();
    let desc = ToolDescriptor::core(
        make_tool_name("echo_tag")?,
        "Echo a tag back.",
        ToolKind::Read,
    );
    let tool = JsonSchemaDynTool::try_new(
        desc,
        json!({
            "type": "object",
            "properties": { "tag": { "type": "string" } },
            "required": ["tag"]
        }),
        SchemaPrepareConfig::default(),
        true,
        Arc::new(|v: Value, _c: ToolCallContext| {
            Box::pin(async move {
                let tag = v.get("tag").and_then(Value::as_str).unwrap_or("");
                Ok(ToolOutput::ok_text(format!("ECHO:{tag}")))
            })
        }),
    )?;
    let _ = tb.register_core_dyn(Arc::new(tool));
    let registry = Arc::new(tb.build()?);

    let mut bundle = create_basic_live_session(
        &env,
        sampler.clone(),
        &parent_dir,
        ApiProtocol::OpenAiChatCompletions,
        &env.model,
        Arc::clone(&registry),
        HookChain::new(),
        bypass_permission()?,
        Some("Keep replies under 15 words."),
    )
    .await?;

    let mut events = Vec::new();
    // Stage 1: Chat Completions tool call
    let _ = bundle
        .handle
        .mail
        .push(
            Prompt::user_text(
                PromptId::now_v7(),
                ts_now(),
                "Call `echo_tag({\"tag\":\"CHAT_STAGE1\"})` then reply DONE1.",
            ),
            FollowUpMode::Single,
        )
        .await?;
    let _ = wait_for_loop_finished(&mut bundle.event_rx, &mut events, Duration::from_secs(60))
        .await?;
    sleep(Duration::from_millis(150)).await;

    // Stage 2: Switch to OpenAiResponses + tool call
    let resp_model = build_active_model(
        &env,
        ApiProtocol::OpenAiResponses,
        &env.model,
        32_768,
        512,
    )?;
    let _ = bundle
        .handle
        .control
        .switch_model(ConfigSource::UserSettings, resp_model)
        .await?;
    let _ = bundle
        .handle
        .mail
        .push(
            Prompt::user_text(
                PromptId::now_v7(),
                ts_now(),
                "Call `echo_tag({\"tag\":\"RESP_STAGE2\"})` then reply DONE2.",
            ),
            FollowUpMode::Single,
        )
        .await?;
    let _ = wait_for_loop_finished(&mut bundle.event_rx, &mut events, Duration::from_secs(60))
        .await?;
    sleep(Duration::from_millis(150)).await;

    // Stage 3: Switch to AnthropicMessages + real VLM base64 image
    let anth_model = build_active_model(
        &env,
        ApiProtocol::AnthropicMessages,
        &env.model,
        32_768,
        256,
    )?;
    let _ = bundle
        .handle
        .control
        .switch_model(ConfigSource::UserSettings, anth_model)
        .await?;
    let mut img_prompt = Prompt::user_text(
        PromptId::now_v7(),
        ts_now(),
        "Describe this tiny pixel image in 5 words.",
    );
    img_prompt.delivery = Delivery::FollowUp;
    img_prompt.content.push(PromptContent::Image(
        aelita_types::basic_types::Image::base64_png(TINY_VALID_PNG_B64, None),
    ));
    let _ = bundle
        .handle
        .mail
        .push(img_prompt, FollowUpMode::Single)
        .await?;
    let _ = wait_for_loop_finished(&mut bundle.event_rx, &mut events, Duration::from_secs(60))
        .await?;
    sleep(Duration::from_millis(150)).await;

    // Stage 4: ForceCompact + Fork + Evict
    let _ = bundle.handle.control.force_compact(None).await?;
    let _ = wait_for_event(&mut bundle.event_rx, &mut events, Duration::from_secs(60), |e| {
        matches!(
            e,
            Event::CompactionCompleted { .. } | Event::CompactionFailed { .. }
        )
    })
    .await?;
    sleep(Duration::from_millis(200)).await;

    let fork_paths = SessionPaths::try_from_dir(&fork_dir)?;
    let _ = bundle
        .handle
        .control
        .fork(ForkRequest {
            new_id: aelita_types::id::SessionId::now_v7(),
            target_paths: fork_paths.clone(),
            range: ForkRange::Full,
            name: Some(Arc::from("marathon-fork")),
        })
        .await?;
    let _ = bundle
        .handle
        .evict(SessionEvictReason::IdleTimeout)
        .await
        .map_err(|e| fail(format!("evict failed: {e}")))?;

    // Stage 5 & 6: Resume BOTH parent (on Chat Completions) AND fork (on Responses) and run live turns!
    for (label, paths, proto) in [
        ("parent", bundle.paths.clone(), ApiProtocol::OpenAiChatCompletions),
        ("fork", fork_paths, ApiProtocol::OpenAiResponses),
    ] {
        let active_model = build_active_model(&env, proto, &env.model, 32_768, 256)?;
        let (event_tx, mut event_rx) = mpsc::channel(512);
        let config = SessionConfig {
            mode: make_mode("code")?,
            active_model,
            system_prompt: None,
            loop_config: fast_loop_config(),
            capacities: default_capacities()?,
            max_agent_depth: 3,
        };
        let runtime = SessionRuntime {
            tool_registry: Arc::clone(&registry),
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
        let handle = Session::resume(paths.clone(), config, runtime, CancellationToken::new())
            .await
            .map_err(|e| fail(format!("marathon resume failed for {label}: {e}")))?;
        let _ = handle
            .mail
            .push(
                Prompt::user_text(
                    PromptId::now_v7(),
                    ts_now(),
                    format!("Final marathon turn for {label}: reply MARATHON_OK."),
                ),
                FollowUpMode::Single,
            )
            .await?;
        let mut ev = Vec::new();
        let outcome =
            wait_for_loop_finished(&mut event_rx, &mut ev, Duration::from_secs(60)).await?;
        let _ = handle.close(SessionCloseReason::UserClosed, None).await?;
        if outcome != aelita_events::LoopOutcome::Completed {
            let _ = sampler.shutdown().await;
            let _ = sampler_task.await;
            return Err(fail(format!(
                "MARATHON FAILURE on resumed {label} ({proto:?}): outcome={outcome:?}"
            )));
        }
    }

    let _ = sampler.shutdown().await;
    let _ = sampler_task.await;
    Ok(())
}
