use std::fs;
use std::num::NonZeroUsize;
use std::sync::Arc;
use std::time::Duration;

use aelita_agent_loop::prompt_queue::FollowUpMode;
use aelita_compaction::v1::{V1CompactionStrategy, V1Config};
use aelita_events::{Event, LoopOutcome, SessionCloseReason, SessionEvictReason};
use aelita_hooks::{ConfigSource, HookChain};
use aelita_sampler::{
    AuthScheme, CredentialSource, Endpoint, EndpointUrl as SamplerEndpointUrl, SecretToken,
};
use aelita_session::{
    ControlDisposition, ForkRange, ForkRequest, Session, SessionConfig, SessionControlError,
    SessionEvictError, SessionExitReason, SessionLoopError, SessionMeta, SessionPaths,
    SessionRuntime, load_context, load_meta,
};
use aelita_tool_executor::OutputOrder;
use aelita_tools::ServiceMap;
use aelita_types::context::ConversationItem;
use aelita_types::id::{PromptId, SessionId};
use aelita_types::prompt::Prompt;
use aelita_types::protocol::{ApiProtocol, Usage};
use tokio::sync::mpsc;
use tokio::time::{sleep, timeout};
use tokio_util::sync::CancellationToken;

use crate::group_d_tools_deferred::assert_strict_tool_pairing;
use crate::harness::{
    TestResult, abs_path, build_active_model, build_real_crazy_tool_registry, build_tool_runtime,
    bypass_permission, create_basic_live_session, default_capacities, default_identity,
    empty_registry, fail, fast_loop_config, load_live_env, make_mode, make_system_prompt,
    spawn_live_sampler, ts_now, wait_for_event, wait_for_loop_finished, workspace_temp_dir,
};

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn h1_fork_all_ranges_evil_inputs_mid_tool_split_and_concurrent_parent_child() -> TestResult {
    let env = load_live_env()?;
    let tmp = workspace_temp_dir("h1_")?;
    let ws = tmp.path().join("ws");
    fs::create_dir_all(&ws)?;
    fs::write(ws.join("fork_data.txt"), "FORK_SECRET_9001")?;
    let src_dir = tmp.path().join("src_sess");
    let (sampler, sampler_task) = spawn_live_sampler();
    let (registry, _counters, _slow_rx) = build_real_crazy_tool_registry(ws, 1, false)?;

    let bundle = create_basic_live_session(
        &env,
        sampler.clone(),
        &src_dir,
        ApiProtocol::OpenAiChatCompletions,
        &env.model,
        Arc::clone(&registry),
        HookChain::new(),
        bypass_permission()?,
        Some("Always call fs_read when asked. Be concise."),
    )
    .await?;
    let mut ev_rx = bundle.event_rx;
    let handle = bundle.handle;
    let src_paths = bundle.paths.clone();
    let mut rec = Vec::new();

    // Turn 1 with tool call so context has [User, Assistant(ToolUse), ToolResult, Assistant(final)]
    let _ = handle
        .mail
        .push(
            Prompt::user_text(
                PromptId::now_v7(),
                ts_now(),
                "Call fs_read(rel_path=\"fork_data.txt\") and tell me the value.",
            ),
            FollowUpMode::Single,
        )
        .await?;
    let out1 = wait_for_loop_finished(&mut ev_rx, &mut rec, Duration::from_secs(90)).await?;
    assert_eq!(out1, LoopOutcome::Completed);

    let ctx = load_context(&src_paths).await?;
    assert!(ctx.len() >= 4, "expected tool turn context len >= 4, got {}", ctx.len());

    // 1. Evil fork inputs:
    //    - same target paths -> ForkSamePaths
    let err_same = handle
        .control
        .fork(ForkRequest {
            new_id: SessionId::now_v7(),
            name: Some(Arc::from("same")),
            target_paths: src_paths.clone(),
            range: ForkRange::Full,
        })
        .await;
    assert!(
        matches!(err_same, Err(SessionControlError::ForkSamePaths)),
        "expected ForkSamePaths, got {err_same:?}"
    );

    //    - same session id -> Fork(InvalidLineage)
    let err_id = handle
        .control
        .fork(ForkRequest {
            new_id: handle.identity.id,
            name: Some(Arc::from("same-id")),
            target_paths: SessionPaths::try_from_dir(tmp.path().join("fork_bad_id"))?,
            range: ForkRange::Full,
        })
        .await;
    assert!(
        matches!(err_id, Err(SessionControlError::Fork(_))),
        "expected Fork error for duplicate id, got {err_id:?}"
    );

    //    - blank name -> Fork(BlankName)
    let err_blank = handle
        .control
        .fork(ForkRequest {
            new_id: SessionId::now_v7(),
            name: Some(Arc::from("   ")),
            target_paths: SessionPaths::try_from_dir(tmp.path().join("fork_blank"))?,
            range: ForkRange::Full,
        })
        .await;
    assert!(
        matches!(err_blank, Err(SessionControlError::Fork(_))),
        "expected Fork error for blank name, got {err_blank:?}"
    );

    //    - out-of-bounds ContextLen -> Fork(InvalidForkPoint)
    let err_oob = handle
        .control
        .fork(ForkRequest {
            new_id: SessionId::now_v7(),
            name: Some(Arc::from("oob")),
            target_paths: SessionPaths::try_from_dir(tmp.path().join("fork_oob"))?,
            range: ForkRange::ContextLen(ctx.len() + 50),
        })
        .await;
    assert!(
        matches!(err_oob, Err(SessionControlError::Fork(_))),
        "expected Fork error for OOB ContextLen, got {err_oob:?}"
    );

    // 2. ForkRange::ContextLen(0) (empty fork)
    let f_zero = handle
        .control
        .fork(ForkRequest {
            new_id: SessionId::now_v7(),
            name: Some(Arc::from("zero")),
            target_paths: SessionPaths::try_from_dir(tmp.path().join("fork_zero"))?,
            range: ForkRange::ContextLen(0),
        })
        .await?;
    assert_eq!(load_context(&f_zero).await?.len(), 0);

    // 3. CRAZY SPLIT: ContextLen cutting RIGHT AFTER Assistant(ToolUse) BEFORE its ToolResult!
    let split_after_tool_use = ctx
        .conversations()
        .iter()
        .position(|i| matches!(i, ConversationItem::Assistant(a) if a.has_tool_uses()))
        .map_or(2, |idx| idx + 1);
    let f_mid = handle
        .control
        .fork(ForkRequest {
            new_id: SessionId::now_v7(),
            name: Some(Arc::from("mid-split")),
            target_paths: SessionPaths::try_from_dir(tmp.path().join("fork_mid"))?,
            range: ForkRange::ContextLen(split_after_tool_use),
        })
        .await?;
    let mid_ctx = load_context(&f_mid).await?;
    // repair_tool_pairs MUST have inserted synthetic ToolResult so mid-split fork is 100% protocol-valid!
    assert_strict_tool_pairing(&mid_ctx)?;

    // 4. ForkRange::LastTurns(1) and duplicate target path rejection
    let f_last_dir = tmp.path().join("fork_last");
    let f_last = handle
        .control
        .fork(ForkRequest {
            new_id: SessionId::now_v7(),
            name: Some(Arc::from("last-1")),
            target_paths: SessionPaths::try_from_dir(&f_last_dir)?,
            range: ForkRange::LastTurns(
                NonZeroUsize::new(1).ok_or_else(|| fail("nonzero 1"))?,
            ),
        })
        .await?;
    let err_exists = handle
        .control
        .fork(ForkRequest {
            new_id: SessionId::now_v7(),
            name: Some(Arc::from("dup-target")),
            target_paths: SessionPaths::try_from_dir(&f_last_dir)?,
            range: ForkRange::Full,
        })
        .await;
    assert!(
        matches!(err_exists, Err(SessionControlError::Storage(_))),
        "forking to existing target_paths should fail with Storage(AlreadyExists), got {err_exists:?}"
    );

    // 5. Resume mid-split fork AND run BOTH parent and forked child CONCURRENTLY against live LLM!
    let (cev_tx, mut cev_rx) = mpsc::channel(1024);
    let child = Session::resume(
        f_mid,
        SessionConfig {
            mode: make_mode("code")?,
            active_model: build_active_model(
                &env,
                ApiProtocol::OpenAiChatCompletions,
                &env.model,
                32_768,
                256,
            )?,
            system_prompt: None,
            loop_config: fast_loop_config(),
            capacities: default_capacities()?,
            max_agent_depth: 3,
        },
        SessionRuntime {
            tool_registry: registry,
            tool_runtime: build_tool_runtime(None, OutputOrder::Submission, 2),
            compaction: V1CompactionStrategy::new(V1Config::default(), sampler.clone()),
            hooks: HookChain::new(),
            permission: bypass_permission()?,
            sampler: sampler.clone(),
            permission_tx: None,
            event_tx: Some(cev_tx),
            services: Arc::new(ServiceMap::new()),
            reconstruction_provider: None,
        },
        CancellationToken::new(),
    )
    .await?;

    let _ = handle
        .mail
        .push(
            Prompt::user_text(PromptId::now_v7(), ts_now(), "Parent reply PARENT_CONC_OK."),
            FollowUpMode::Single,
        )
        .await?;
    let _ = child
        .mail
        .push(
            Prompt::user_text(PromptId::now_v7(), ts_now(), "Forked child reply CHILD_CONC_OK."),
            FollowUpMode::Single,
        )
        .await?;

    let mut crec = Vec::new();
    let (p_out, c_out) = tokio::join!(
        wait_for_loop_finished(&mut ev_rx, &mut rec, Duration::from_secs(90)),
        wait_for_loop_finished(&mut cev_rx, &mut crec, Duration::from_secs(90)),
    );
    assert_eq!(p_out?, LoopOutcome::Completed);
    assert_eq!(
        c_out?,
        LoopOutcome::Completed,
        "mid-tool-split forked child failed live LLM turn!"
    );

    let _ = f_last;
    let _ = handle.close(SessionCloseReason::Completed, None).await?;
    let _ = child.close(SessionCloseReason::Completed, None).await?;
    let _ = sampler.shutdown().await;
    let _ = sampler_task.await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn h2_evict_while_busy_returns_handle_and_idle_evict_preserves_state() -> TestResult {
    let env = load_live_env()?;
    let tmp = workspace_temp_dir("h2_")?;
    let ws = tmp.path().join("ws");
    fs::create_dir_all(&ws)?;
    let sess_dir = tmp.path().join("evict_busy");
    let (sampler, sampler_task) = spawn_live_sampler();
    let (registry, _counters, mut slow_rx) = build_real_crazy_tool_registry(ws, 1, false)?;

    let bundle = create_basic_live_session(
        &env,
        sampler.clone(),
        &sess_dir,
        ApiProtocol::OpenAiChatCompletions,
        &env.model,
        registry,
        HookChain::new(),
        bypass_permission()?,
        Some("Call slow_work when asked."),
    )
    .await?;
    let mut ev_rx = bundle.event_rx;
    let mut handle = bundle.handle;
    let paths = bundle.paths.clone();
    let mut rec = Vec::new();

    // Start slow_work so session is guaranteed Busy
    let _ = handle
        .mail
        .push(
            Prompt::user_text(
                PromptId::now_v7(),
                ts_now(),
                "Call slow_work(duration_ms=2000, label=\"busy_evict\").",
            ),
            FollowUpMode::Single,
        )
        .await?;
    let got_slow = timeout(Duration::from_secs(45), slow_rx.recv()).await;
    if got_slow.is_ok() {
        // Attempt evict WHILE BUSY -> MUST return Err(SessionEvictError::Busy(handle))!
        match handle.evict(SessionEvictReason::MemoryPressure).await {
            Err(SessionEvictError::Busy(returned)) => {
                handle = *returned;
            }
            other => {
                return Err(fail(format!(
                    "BUG: evict while Busy did not return Err(Busy(handle)), got {other:?}"
                )));
            }
        }
    }

    // Session MUST still finish its turn using the returned handle!
    let out = wait_for_loop_finished(&mut ev_rx, &mut rec, Duration::from_secs(90)).await?;
    assert_eq!(out, LoopOutcome::Completed);

    // Now evict while Idle -> MUST succeed with Evicted(IdleTimeout) and non-zero usage!
    let exit = handle.evict(SessionEvictReason::IdleTimeout).await?;
    assert_eq!(
        exit.reason,
        SessionExitReason::Evicted(SessionEvictReason::IdleTimeout)
    );
    assert!(
        exit.usage.total_tokens > 0,
        "expected non-zero usage on SessionExit after live turn, got {:?}",
        exit.usage
    );
    let persisted_meta = load_meta(&paths).await?;
    assert_eq!(
        persisted_meta.usage, exit.usage,
        "BUG: persisted meta.usage ({:?}) != SessionExit.usage ({:?})",
        persisted_meta.usage, exit.usage
    );

    let _ = sampler.shutdown().await;
    let _ = sampler_task.await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn h3_switch_mode_and_update_loop_config_invalid_while_busy_and_max_turns() -> TestResult {
    let env = load_live_env()?;
    let tmp = workspace_temp_dir("h3_")?;
    let ws = tmp.path().join("ws");
    fs::create_dir_all(&ws)?;
    fs::write(ws.join("a.txt"), "AAA")?;
    let sess_dir = tmp.path().join("mode_loopcfg");
    let (sampler, sampler_task) = spawn_live_sampler();
    let (registry, _counters, mut slow_rx) = build_real_crazy_tool_registry(ws, 1, false)?;

    let bundle = create_basic_live_session(
        &env,
        sampler.clone(),
        &sess_dir,
        ApiProtocol::OpenAiChatCompletions,
        &env.model,
        registry,
        HookChain::new(),
        bypass_permission()?,
        Some("Always call the tool requested by the user."),
    )
    .await?;
    let mut ev_rx = bundle.event_rx;
    let handle = bundle.handle;
    let mut rec = Vec::new();

    // 1. switch_mode while Idle: code -> plan -> plan (same mode!)
    let d1 = handle
        .control
        .switch_mode(make_mode("plan")?, Some(Arc::from("entering plan")))
        .await?;
    assert_eq!(d1, ControlDisposition::Applied);
    let d_same = handle.control.switch_mode(make_mode("plan")?, None).await?;
    let _ = d_same;

    // 2. Invalid update_loop_config while Idle -> MUST return InvalidLoopConfig
    let bad_cfg = aelita_session::LoopConfigPatch {
        max_turns: Some(Some(0)),
        ..aelita_session::LoopConfigPatch::default()
    };
    let err_idle = handle
        .control
        .update_loop_config(ConfigSource::RuntimeOverride, bad_cfg.clone())
        .await;
    assert!(
        matches!(err_idle, Err(SessionControlError::InvalidLoopConfig(_))),
        "expected InvalidLoopConfig on idle max_turns=0, got {err_idle:?}"
    );

    // 3. CRAZY USER TRAP: Call update_loop_config(INVALID max_turns=0) WHILE BUSY!
    //    AND spam 4 switch_mode calls while Busy!
    //    Does invalid update_loop_config get rejected eagerly, OR deferred and then FATALLY CRASH the session?!
    let _ = handle
        .mail
        .push(
            Prompt::user_text(
                PromptId::now_v7(),
                ts_now(),
                "Call slow_work(duration_ms=1500, label=\"bad_cfg_trap\").",
            ),
            FollowUpMode::Single,
        )
        .await?;
    let _started = timeout(Duration::from_secs(45), slow_rx.recv()).await;

    for m in ["review", "debug", "code"] {
        let _ = handle
            .control
            .switch_mode(make_mode(m)?, Some(Arc::from(format!("rapid->{m}"))))
            .await?;
    }
    let busy_bad_cfg_res = handle
        .control
        .update_loop_config(ConfigSource::RuntimeOverride, bad_cfg)
        .await;

    let _out1 = wait_for_loop_finished(&mut ev_rx, &mut rec, Duration::from_secs(90)).await?;

    // CRITICAL INVARIANT: Session MUST still be alive after sending invalid loop_config while Busy!
    let set_max1 = handle
        .control
        .update_loop_config(
            ConfigSource::RuntimeOverride,
            aelita_session::LoopConfigPatch {
                max_turns: Some(Some(1)),
                ..aelita_session::LoopConfigPatch::default()
            },
        )
        .await;
    assert!(
        set_max1.is_ok(),
        "BUG FOUND: update_loop_config(invalid) while Busy returned {busy_bad_cfg_res:?}, then FATALLY KILLED the Session on idle! Next control call failed: {set_max1:?}"
    );

    // 4. With max_turns=1, ask LLM to call fs_read -> hits MaxTurnsReached!
    let _ = handle
        .mail
        .push(
            Prompt::user_text(
                PromptId::now_v7(),
                ts_now(),
                "Call fs_read(rel_path=\"a.txt\") right now.",
            ),
            FollowUpMode::Single,
        )
        .await?;
    let out_max = wait_for_loop_finished(&mut ev_rx, &mut rec, Duration::from_secs(60)).await?;
    assert!(
        matches!(
            out_max,
            LoopOutcome::MaxTurnsReached | LoopOutcome::Completed
        ),
        "unexpected outcome for max_turns=1: {out_max:?}"
    );

    let _ = handle.close(SessionCloseReason::Completed, None).await?;
    let _ = sampler.shutdown().await;
    let _ = sampler_task.await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn h4_event_channel_backpressure_deadlock_probe_and_event_drop_recovery() -> TestResult {
    let env = load_live_env()?;
    let tmp = workspace_temp_dir("h4_")?;
    let (sampler, sampler_task) = spawn_live_sampler();

    // PART 1: THE DEADLOCK KILLER!
    // Create session with event_tx capacity = 1, NEVER read event_rx, start a live streaming turn,
    // wait 2s so event_tx fills up completely, then call handle.control.interrupt() AND handle.close()!
    // A resilient session MUST NOT deadlock forever on a slow/stalled UI event consumer!
    let dir1 = tmp.path().join("backpressure_deadlock");
    let (ev_tx1, _ev_rx1_unread) = mpsc::channel(1);
    let handle1 = Session::create(
        default_identity(abs_path(tmp.path())?, Some("bp-deadlock")),
        SessionPaths::try_from_dir(&dir1)?,
        SessionConfig {
            mode: make_mode("code")?,
            active_model: build_active_model(
                &env,
                ApiProtocol::OpenAiChatCompletions,
                &env.model,
                32_768,
                256,
            )?,
            system_prompt: Some(make_system_prompt("Write detailed explanations.")?),
            loop_config: fast_loop_config(),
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
            event_tx: Some(ev_tx1),
            services: Arc::new(ServiceMap::new()),
            reconstruction_provider: None,
        },
        CancellationToken::new(),
    )
    .await?;

    let _ = handle1
        .mail
        .push(
            Prompt::user_text(
                PromptId::now_v7(),
                ts_now(),
                "Write a 200-word explanation of Rust ownership.",
            ),
            FollowUpMode::Single,
        )
        .await?;
    // Let live streaming produce >1 event and fill the capacity-1 event_tx completely!
    sleep(Duration::from_secs(3)).await;

    let close_with_stalled_ui = timeout(
        Duration::from_secs(5),
        handle1.close(SessionCloseReason::UserClosed, Some(Arc::from("abort stalled"))),
    )
    .await;
    assert!(
        close_with_stalled_ui.is_ok(),
        "BUG FOUND (DEADLOCK): When the user's event_rx stops draining (capacity=1 full), run_session_loop blocks forever in event_tx.send().await and CANNOT process OwnerCommand::Close, ControlHandle::Interrupt, or even close_token cancellation!"
    );

    // PART 2: Drop event_rx mid-flight! Session MUST exit cleanly with EventChannelClosed and NOT corrupt disk!
    let dir2 = tmp.path().join("event_rx_dropped");
    let paths2 = SessionPaths::try_from_dir(&dir2)?;
    let (ev_tx2, mut ev_rx2) = mpsc::channel(16);
    let handle2 = Session::create(
        default_identity(abs_path(tmp.path())?, Some("ev-drop")),
        paths2.clone(),
        SessionConfig {
            mode: make_mode("code")?,
            active_model: build_active_model(
                &env,
                ApiProtocol::OpenAiChatCompletions,
                &env.model,
                32_768,
                128,
            )?,
            system_prompt: None,
            loop_config: fast_loop_config(),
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
            event_tx: Some(ev_tx2),
            services: Arc::new(ServiceMap::new()),
            reconstruction_provider: None,
        },
        CancellationToken::new(),
    )
    .await?;

    let _ = handle2
        .mail
        .push(
            Prompt::user_text(PromptId::now_v7(), ts_now(), "Count from 1 to 20."),
            FollowUpMode::Single,
        )
        .await?;
    let mut r2 = Vec::new();
    let _ = wait_for_event(&mut ev_rx2, &mut r2, Duration::from_secs(30), |e| {
        matches!(
            e,
            Event::ModelRequestStarted { .. } | Event::ModelStreamDelta { .. }
        )
    })
    .await?;
    drop(ev_rx2);

    let join2 = timeout(Duration::from_secs(15), handle2.join())
        .await
        .map_err(|_| fail("session hung after event_rx was dropped mid-turn"))?;
    assert!(
        matches!(join2, Err(SessionLoopError::EventChannelClosed)),
        "expected Err(EventChannelClosed) when event_rx dropped mid-turn, got {join2:?}"
    );
    // Disk files MUST remain valid JSON and loadable!
    let _ = aelita_session::load_session(&paths2).await?;

    let _ = sampler.shutdown().await;
    let _ = sampler_task.await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn h5_usage_overflow_unreachable_endpoint_wrong_auth_and_sampler_shutdown() -> TestResult {
    let env = load_live_env()?;
    let tmp = workspace_temp_dir("h5_")?;
    let (sampler, sampler_task) = spawn_live_sampler();

    // 1. Seed a session on disk with usage.total_tokens = u64::MAX - 2, resume it, and run 1 real LLM turn!
    let ov_dir = tmp.path().join("usage_overflow");
    fs::create_dir_all(&ov_dir)?;
    let ov_paths = SessionPaths::try_from_dir(&ov_dir)?;
    let mut ov_meta = SessionMeta::new(default_identity(abs_path(tmp.path())?, Some("overflow")));
    ov_meta.usage = Usage {
        total_tokens: u64::MAX - 2,
        ..Usage::default()
    };
    fs::write(ov_paths.meta.as_path(), serde_json::to_vec(&ov_meta)?)?;
    fs::write(ov_paths.context.as_path(), b"{\"conversations\":[]}")?;

    let (ev_tx_ov, mut ev_rx_ov) = mpsc::channel(512);
    let ov_handle = Session::resume(
        ov_paths.clone(),
        SessionConfig {
            mode: make_mode("code")?,
            active_model: build_active_model(
                &env,
                ApiProtocol::OpenAiChatCompletions,
                &env.model,
                32_768,
                64,
            )?,
            system_prompt: None,
            loop_config: fast_loop_config(),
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
            event_tx: Some(ev_tx_ov),
            services: Arc::new(ServiceMap::new()),
            reconstruction_provider: None,
        },
        CancellationToken::new(),
    )
    .await?;

    let _ = ov_handle
        .mail
        .push(
            Prompt::user_text(PromptId::now_v7(), ts_now(), "Say OVERFLOW."),
            FollowUpMode::Single,
        )
        .await?;
    // Drain events in background so channel doesn't block
    let drain_ov = tokio::spawn(async move {
        while ev_rx_ov.recv().await.is_some() {}
    });
    let ov_join = timeout(Duration::from_secs(60), ov_handle.join())
        .await
        .map_err(|_| fail("usage overflow session hung instead of exiting with UsageOverflow"))?;
    let _ = drain_ov.await;
    assert!(
        matches!(ov_join, Err(SessionLoopError::UsageOverflow(_))),
        "expected SessionLoopError::UsageOverflow near u64::MAX, got {ov_join:?}"
    );

    // 2. Unreachable endpoint -> wrong API key -> switch_model back to real live endpoint -> MUST RECOVER!
    let net_dir = tmp.path().join("net_errors");
    let mut bad_port_model = build_active_model(
        &env,
        ApiProtocol::OpenAiChatCompletions,
        &env.model,
        32_768,
        128,
    )?;
    bad_port_model.endpoint = Arc::new(Endpoint::new(
        SamplerEndpointUrl::try_new("http://127.0.0.1:1".to_owned())
            .map_err(|e| fail(format!("url: {e}")))?,
        AuthScheme::Bearer,
        CredentialSource::None,
    ));
    bad_port_model.sampler_options.timeouts.connect_timeout = Duration::from_secs(2);

    let (ev_tx_net, mut ev_rx_net) = mpsc::channel(2048);
    let mut net_loop_cfg = fast_loop_config();
    net_loop_cfg.stream_max_retries = 0;
    net_loop_cfg.overloaded_max_retries = 0;
    let net_handle = Session::create(
        default_identity(abs_path(tmp.path())?, Some("net-recovery")),
        SessionPaths::try_from_dir(&net_dir)?,
        SessionConfig {
            mode: make_mode("code")?,
            active_model: bad_port_model,
            system_prompt: None,
            loop_config: net_loop_cfg,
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
            event_tx: Some(ev_tx_net),
            services: Arc::new(ServiceMap::new()),
            reconstruction_provider: None,
        },
        CancellationToken::new(),
    )
    .await?;

    let mut rec = Vec::new();
    let _ = net_handle
        .mail
        .push(
            Prompt::user_text(PromptId::now_v7(), ts_now(), "Unreachable port test"),
            FollowUpMode::Single,
        )
        .await?;
    let out_conn = wait_for_loop_finished(&mut ev_rx_net, &mut rec, Duration::from_secs(30)).await?;
    assert_eq!(out_conn, LoopOutcome::Failed);

    // Wrong API key (real 401 from oMLX!)
    let mut bad_auth_model = build_active_model(
        &env,
        ApiProtocol::OpenAiChatCompletions,
        &env.model,
        32_768,
        128,
    )?;
    bad_auth_model.endpoint = Arc::new(Endpoint::new(
        SamplerEndpointUrl::try_new(env.base_url.clone())
            .map_err(|e| fail(format!("url: {e}")))?,
        AuthScheme::Bearer,
        CredentialSource::Static(
            SecretToken::try_new("WRONG_KEY_999999".to_owned())
                .map_err(|e| fail(format!("tok: {e}")))?,
        ),
    ));
    let _ = net_handle
        .control
        .switch_model(ConfigSource::RuntimeOverride, bad_auth_model)
        .await?;
    let _ = net_handle
        .mail
        .push(
            Prompt::user_text(PromptId::now_v7(), ts_now(), "Bad auth test"),
            FollowUpMode::Single,
        )
        .await?;
    let out_auth = wait_for_loop_finished(&mut ev_rx_net, &mut rec, Duration::from_secs(30)).await?;
    assert_eq!(out_auth, LoopOutcome::Failed);

    // Now switch_model to GOOD live endpoint -> Session MUST fully recover!
    let good_model = build_active_model(
        &env,
        ApiProtocol::OpenAiChatCompletions,
        &env.model,
        32_768,
        128,
    )?;
    let _ = net_handle
        .control
        .switch_model(ConfigSource::RuntimeOverride, good_model)
        .await?;
    let _ = net_handle
        .mail
        .push(
            Prompt::user_text(PromptId::now_v7(), ts_now(), "Recovered! Reply RECOVERED_OK."),
            FollowUpMode::Single,
        )
        .await?;
    let out_ok = wait_for_loop_finished(&mut ev_rx_net, &mut rec, Duration::from_secs(60)).await?;
    assert_eq!(
        out_ok,
        LoopOutcome::Completed,
        "BUG: Session could not recover after unreachable port + 401 auth error!"
    );

    // 3. CRAZY USER: Shut down SamplerActor while Session is still alive, then push a prompt!
    let _ = sampler.shutdown().await;
    let _ = sampler_task.await;
    let _ = net_handle
        .mail
        .push(
            Prompt::user_text(PromptId::now_v7(), ts_now(), "Prompt after sampler shutdown"),
            FollowUpMode::Single,
        )
        .await?;
    let out_dead_sampler =
        wait_for_loop_finished(&mut ev_rx_net, &mut rec, Duration::from_secs(15)).await?;
    assert_eq!(
        out_dead_sampler,
        LoopOutcome::Failed,
        "expected LoopOutcome::Failed when SamplerActor is shut down, got {out_dead_sampler:?}"
    );

    let _ = net_handle
        .close(SessionCloseReason::Completed, None)
        .await?;
    Ok(())
}
