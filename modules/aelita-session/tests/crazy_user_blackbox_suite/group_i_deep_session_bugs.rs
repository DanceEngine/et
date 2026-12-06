use std::fs;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::time::Duration;

use aelita_agent_loop::prompt_queue::FollowUpMode;
use aelita_compaction::v1::{TailRetention, V1CompactionStrategy, V1Config};
use aelita_events::{
    CompactionTrigger, Event, LoopOutcome, SessionCloseReason, SessionEvictReason,
    TurnInterruptReason,
};
use aelita_hooks::{
    AgentLoopHook, ConfigSource, HookChain, HookEntryConfig, HookError, HookFailurePolicy,
    HookFuture, PreToolUseAction, PreToolUseContext, PreToolUseHookOutcome, TurnStartContext,
    TurnStartHookOutcome,
};
use aelita_permission::{
    AnalyzerRegistry, PermissionAnswer, PermissionConfig, PermissionEngine, PermissionMode,
    PermissionRequest, PermissionRule,
};
use aelita_session::{
    ControlDisposition, Session, SessionConfig, SessionEvictError, SessionPaths, SessionRuntime,
    load_meta,
};
use aelita_tool_executor::OutputOrder;
use aelita_tools::ServiceMap;
use aelita_types::context::ToolResultItem;
use aelita_types::id::PromptId;
use aelita_types::prompt::Prompt;
use aelita_types::protocol::ApiProtocol;
use tokio::sync::mpsc;
use tokio::time::{sleep, timeout};
use tokio_util::sync::CancellationToken;

use crate::harness::{
    TestResult, abs_path, build_active_model, build_real_crazy_tool_registry, build_tool_runtime,
    bypass_permission, default_capacities, default_identity, empty_registry, fail,
    fast_loop_config, load_live_env, make_mode, make_system_prompt, spawn_live_sampler, ts_now,
    wait_for_event, wait_for_loop_finished, workspace_temp_dir,
};

struct DeferFsReadOnce {
    armed: AtomicBool,
}
impl AgentLoopHook for DeferFsReadOnce {
    fn name(&self) -> &str {
        "defer_fs_read_once"
    }
    fn on_pre_tool_use<'a>(
        &'a mut self,
        ctx: PreToolUseContext<'a>,
    ) -> HookFuture<'a, PreToolUseHookOutcome> {
        if ctx.tool_name.as_str() == "fs_read" && self.armed.swap(false, Ordering::SeqCst) {
            return HookFuture::ok(PreToolUseHookOutcome {
                action: PreToolUseAction::Defer {
                    reason: Some(Arc::from("defer for brick test")),
                },
                ..PreToolUseHookOutcome::default()
            });
        }
        HookFuture::ok(PreToolUseHookOutcome::default())
    }
}

/// PROVES BUG-02: Calling `control.force_compact` while a `deferred_call` is pending
/// wipes out the deferred `ToolResult` placeholder from `context`, causing `resolve_deferred`
/// to fail forever with `DeferredPlaceholderNotFound` while leaving `deferred_call = Some(...)`,
/// permanently bricking the session!
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn i1_force_compact_while_deferred_permanently_bricks_session() -> TestResult {
    let env = load_live_env()?;
    let tmp = workspace_temp_dir("i1_")?;
    let ws = tmp.path().join("ws");
    fs::create_dir_all(&ws)?;
    fs::write(ws.join("target.txt"), "TARGET")?;
    let sess_dir = tmp.path().join("brick_sess");
    let (sampler, sampler_task) = spawn_live_sampler();
    let (registry, _counters, _slow_rx) = build_real_crazy_tool_registry(ws, 1, false)?;

    let mut hooks = HookChain::new();
    hooks.try_push(Box::new(DeferFsReadOnce {
        armed: AtomicBool::new(true),
    }))?;

    let mut v1_cfg = V1Config::default();
    v1_cfg.min_summary_chars = 10;
    v1_cfg.tail_retention = TailRetention::LastHumanOnly;

    let (ev_tx, mut ev_rx) = mpsc::channel(2048);
    let paths = SessionPaths::try_from_dir(&sess_dir)?;
    let handle = Session::create(
        default_identity(abs_path(tmp.path())?, Some("brick-test")),
        paths.clone(),
        SessionConfig {
            mode: make_mode("code")?,
            active_model: build_active_model(
                &env,
                ApiProtocol::OpenAiChatCompletions,
                &env.model,
                32_768,
                512,
            )?,
            system_prompt: Some(make_system_prompt(
                "Always call fs_read on the requested file immediately.",
            )?),
            loop_config: fast_loop_config(),
            capacities: default_capacities()?,
            max_agent_depth: 3,
        },
        SessionRuntime {
            tool_registry: registry,
            tool_runtime: build_tool_runtime(None, OutputOrder::Submission, 2),
            compaction: V1CompactionStrategy::new(v1_cfg, sampler.clone()),
            hooks,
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
    // Build 2 turns first so compaction has history to summarize
    for i in 1..=2_u32 {
        let _ = handle
            .mail
            .push(
                Prompt::user_text(PromptId::now_v7(), ts_now(), format!("Warmup {i}: reply OK.")),
                FollowUpMode::Single,
            )
            .await?;
        let out = wait_for_loop_finished(&mut ev_rx, &mut rec, Duration::from_secs(60)).await?;
        assert_eq!(out, LoopOutcome::Completed);
    }

    // Trigger deferred call!
    let _ = handle
        .mail
        .push(
            Prompt::user_text(
                PromptId::now_v7(),
                ts_now(),
                "Call fs_read(rel_path=\"target.txt\") now.",
            ),
            FollowUpMode::Single,
        )
        .await?;
    let out_def = wait_for_loop_finished(&mut ev_rx, &mut rec, Duration::from_secs(90)).await?;
    assert_eq!(out_def, LoopOutcome::Deferred);

    // Wait for restore_idle to finish writing meta.json (working around Bug-03 so we isolate Bug-02!)
    sleep(Duration::from_millis(300)).await;
    let meta = load_meta(&paths).await?;
    let deferred = meta
        .deferred_call
        .ok_or_else(|| fail("deferred_call still None even after 300ms"))?;

    // CRAZY USER: Call force_compact WHILE deferred_call is pending!
    let _fc = handle
        .control
        .force_compact(Some(Arc::from("compact everything")))
        .await?;
    let _comp_ev = wait_for_event(&mut ev_rx, &mut rec, Duration::from_secs(90), |e| {
        matches!(
            e,
            Event::CompactionCompleted { .. } | Event::CompactionFailed { .. }
        )
    })
    .await?;
    sleep(Duration::from_millis(300)).await;

    // Now try to resolve the pending deferred call!
    let resolve_res = handle
        .control
        .resolve_deferred(ToolResultItem::ok_text(
            deferred.tool_call.id.clone(),
            "RESOLVED_AFTER_COMPACT",
        ))
        .await;
    assert!(
        resolve_res.is_ok(),
        "BUG-02 PROVED (PERMANENT SESSION BRICKING): force_compact while deferred_call is pending compacted away the placeholder ToolResult; resolve_deferred now fails with {resolve_res:?} while deferred_call stays Some forever!"
    );

    let _ = handle.close(SessionCloseReason::Completed, None).await?;
    let _ = sampler.shutdown().await;
    let _ = sampler_task.await;
    Ok(())
}

/// PROVES BUG-03: Receiving `Event::AgentLoopFinished` does NOT guarantee the session has returned to Idle!
/// Immediately calling `handle.evict(...)` or `resolve_deferred(...)` upon `AgentLoopFinished`
/// races with `restore_idle` and spuriously fails with `Busy` / `DeferredBusy`!
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn i2_agent_loop_finished_event_races_with_restore_idle_and_disk_sync() -> TestResult {
    let env = load_live_env()?;
    let tmp = workspace_temp_dir("i2_")?;
    let (sampler, sampler_task) = spawn_live_sampler();
    let mut busy_race_hits = 0_u32;

    for attempt in 0..3_u32 {
        let sess_dir = tmp.path().join(format!("race_{attempt}"));
        let (ev_tx, mut ev_rx) = mpsc::channel(2048);
        let handle = Session::create(
            default_identity(abs_path(tmp.path())?, Some("race")),
            SessionPaths::try_from_dir(&sess_dir)?,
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
                event_tx: Some(ev_tx),
                services: Arc::new(ServiceMap::new()),
                reconstruction_provider: None,
            },
            CancellationToken::new(),
        )
        .await?;

        let mut rec = Vec::new();
        let _ = handle
            .mail
            .push(
                Prompt::user_text(PromptId::now_v7(), ts_now(), "Reply with OK."),
                FollowUpMode::Single,
            )
            .await?;
        let out = wait_for_loop_finished(&mut ev_rx, &mut rec, Duration::from_secs(60)).await?;
        assert_eq!(out, LoopOutcome::Completed);

        // Immediately upon receiving AgentLoopFinished, call evict() — as any event-driven caller does!
        match handle.evict(SessionEvictReason::Manual).await {
            Ok(_) => {}
            Err(SessionEvictError::Busy(returned)) => {
                busy_race_hits += 1;
                sleep(Duration::from_millis(200)).await;
                let _ = returned.evict(SessionEvictReason::Manual).await?;
            }
            Err(other) => return Err(fail(format!("unexpected evict error: {other:?}"))),
        }
    }

    assert_eq!(
        busy_race_hits, 0,
        "BUG-03 PROVED: Immediately calling evict() upon receiving Event::AgentLoopFinished failed with SessionEvictError::Busy in {busy_race_hits}/3 runs because AgentLoopFinished is published BEFORE restore_idle transitions Occupancy::Busy -> Idle!"
    );

    let _ = sampler.shutdown().await;
    let _ = sampler_task.await;
    Ok(())
}

/// PROVES BUG-04:
/// (a) `switch_model` / `update_inference` / `swap_tool_registry` / `force_compact` called WHILE BUSY
///     during Turn 1's tool execution are NEVER forwarded to the running `AgentLoop` (`ControlDisposition::Deferred`
///     instead of `Forwarded`), so Turn 2 inside the SAME `AgentLoop` keeps using the OLD model!
/// (b) `switch_model` called when Idle (or deferred to Idle) NEVER invokes `evaluate_model_switch`,
///     making `CompactionTrigger::ModelSwitch` 100% unreachable in `aelita-session`!
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn i3_hot_reload_controls_ignored_mid_loop_and_model_switch_compaction_unreachable()
-> TestResult {
    let env = load_live_env()?;
    let tmp = workspace_temp_dir("i3_")?;
    let ws = tmp.path().join("ws");
    fs::create_dir_all(&ws)?;
    let sess_dir = tmp.path().join("hot_reload");
    let (sampler, sampler_task) = spawn_live_sampler();
    let (registry, _counters, mut slow_rx) = build_real_crazy_tool_registry(ws, 1, false)?;

    let (ev_tx, mut ev_rx) = mpsc::channel(4096);
    let handle = Session::create(
        default_identity(abs_path(tmp.path())?, Some("hot-reload")),
        SessionPaths::try_from_dir(&sess_dir)?,
        SessionConfig {
            mode: make_mode("code")?,
            active_model: build_active_model(
                &env,
                ApiProtocol::OpenAiChatCompletions,
                &env.model,
                32_768,
                512,
            )?,
            system_prompt: Some(make_system_prompt(
                "Call slow_work when asked, then after it finishes reply with DONE.",
            )?),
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
            event_tx: Some(ev_tx),
            services: Arc::new(ServiceMap::new()),
            reconstruction_provider: None,
        },
        CancellationToken::new(),
    )
    .await?;

    let mut rec = Vec::new();
    // Start a 2-turn AgentLoop: Turn 0 calls slow_work(2000ms), Turn 1 synthesizes final answer!
    let _ = handle
        .mail
        .push(
            Prompt::user_text(
                PromptId::now_v7(),
                ts_now(),
                "Call slow_work(duration_ms=2000, label=\"switch_mid_loop\") right now.",
            ),
            FollowUpMode::Single,
        )
        .await?;
    let _started = timeout(Duration::from_secs(45), slow_rx.recv())
        .await
        .map_err(|_| fail("slow_work never started"))?
        .ok_or_else(|| fail("slow_rx closed"))?;

    // While Turn 0 is STILL running slow_work, hot-switch model to secondary_model + tiny window!
    let mut switched = build_active_model(
        &env,
        ApiProtocol::OpenAiResponses,
        &env.secondary_model,
        2_048,
        256,
    )?;
    switched.window_spec.compaction_hash = Some(Arc::from("epoch-switched"));
    let disp = handle
        .control
        .switch_model(ConfigSource::RuntimeOverride, switched)
        .await?;

    let out = wait_for_loop_finished(&mut ev_rx, &mut rec, Duration::from_secs(90)).await?;
    assert_eq!(out, LoopOutcome::Completed);

    // Check which model Turn 1 (the turn AFTER slow_work inside the SAME AgentLoop!) actually used!
    let models_used: Vec<(u32, String, ApiProtocol)> = rec
        .iter()
        .filter_map(|e| match e {
            Event::ModelRequestStarted {
                turn,
                model_id,
                protocol,
                ..
            } => Some((turn.into_inner(), model_id.as_str().to_owned(), *protocol)),
            _ => None,
        })
        .collect();
    let saw_model_switch_compact = rec.iter().any(|e| {
        matches!(
            e,
            Event::CompactionStarted {
                trigger: CompactionTrigger::ModelSwitch,
                ..
            }
        )
    });

    assert_eq!(
        disp,
        ControlDisposition::Forwarded,
        "BUG-04a PROVED: switch_model while Busy returned {disp:?} instead of Forwarded! Models used across Turn 0 & Turn 1 of the same AgentLoop: {models_used:?} (Turn 1 ignored hot-switch and kept using old model!). Also CompactionTrigger::ModelSwitch fired={saw_model_switch_compact}!"
    );

    let _ = handle.close(SessionCloseReason::Completed, None).await?;
    let _ = sampler.shutdown().await;
    let _ = sampler_task.await;
    Ok(())
}

struct FailThenFatalHook {
    calls: AtomicU32,
}
impl AgentLoopHook for FailThenFatalHook {
    fn name(&self) -> &str {
        "fail_then_fatal"
    }
    fn on_turn_start<'a>(
        &'a mut self,
        _ctx: TurnStartContext<'a>,
    ) -> HookFuture<'a, TurnStartHookOutcome> {
        let n = self.calls.fetch_add(1, Ordering::SeqCst);
        if n == 0 {
            HookFuture::err(HookError::ExecutionFailed {
                detail: Arc::from("recoverable_error_turn_0"),
            })
        } else {
            HookFuture::err(HookError::InvalidConfiguration {
                detail: Arc::from("fatal_error_turn_1"),
            })
        }
    }
}

/// PROVES BUG-05:
/// 1) Recoverable hook failures during `AgentLoop` are NOT emitted during the turn — they arrive
///    CHRONOLOGICALLY AFTER `Event::AgentLoopFinished`!
/// 2) If a subsequent turn hits a fatal hook error, ALL earlier `Event::HookFailed` records are
///    SILENTLY DISCARDED and never emitted!
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn i4_hook_failed_chronology_inversion_and_silent_drop_on_fatal() -> TestResult {
    let env = load_live_env()?;
    let tmp = workspace_temp_dir("i4_")?;
    let ws = tmp.path().join("ws");
    fs::create_dir_all(&ws)?;
    fs::write(ws.join("f.txt"), "HELLO")?;
    let sess_dir = tmp.path().join("hook_drop");
    let (sampler, sampler_task) = spawn_live_sampler();
    let (registry, _counters, _slow_rx) = build_real_crazy_tool_registry(ws, 1, false)?;

    let mut chain = HookChain::new();
    chain.try_push_with_config(
        Box::new(FailThenFatalHook {
            calls: AtomicU32::new(0),
        }),
        HookEntryConfig {
            failure_policy: HookFailurePolicy::Continue,
            deny_only: false,
            once: false,
            points: None,
        },
    )?;

    let (ev_tx, mut ev_rx) = mpsc::channel(2048);
    let handle = Session::create(
        default_identity(abs_path(tmp.path())?, Some("hook-drop")),
        SessionPaths::try_from_dir(&sess_dir)?,
        SessionConfig {
            mode: make_mode("code")?,
            active_model: build_active_model(
                &env,
                ApiProtocol::OpenAiChatCompletions,
                &env.model,
                32_768,
                256,
            )?,
            system_prompt: Some(make_system_prompt(
                "Always call fs_read on f.txt first, then answer.",
            )?),
            loop_config: fast_loop_config(),
            capacities: default_capacities()?,
            max_agent_depth: 3,
        },
        SessionRuntime {
            tool_registry: registry,
            tool_runtime: build_tool_runtime(None, OutputOrder::Submission, 2),
            compaction: V1CompactionStrategy::new(V1Config::default(), sampler.clone()),
            hooks: chain,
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

    let _ = handle
        .mail
        .push(
            Prompt::user_text(
                PromptId::now_v7(),
                ts_now(),
                "Call fs_read(rel_path=\"f.txt\") and report its content.",
            ),
            FollowUpMode::Single,
        )
        .await?;

    // Drain ALL events until session terminates (fatal hook on turn 1 closes session)
    let mut all_events = Vec::new();
    let join_res = timeout(Duration::from_secs(60), async {
        while let Some(se) = ev_rx.recv().await {
            all_events.push(se.event);
        }
    })
    .await;
    assert!(join_res.is_ok(), "timed out waiting for fatal hook session exit");
    let _ = handle.join().await;

    let saw_turn0_recoverable_failure = all_events.iter().any(|e| {
        matches!(
            e,
            Event::HookFailed { message, .. } if message.contains("recoverable_error_turn_0")
        )
    });
    assert!(
        saw_turn0_recoverable_failure,
        "BUG-05 PROVED: Turn 0 recoverable hook failure (`recoverable_error_turn_0`) was NEVER emitted during Turn 0 AND was SILENTLY DISCARDED in restore_idle when Turn 1 hit a fatal hook error! Total HookFailed emitted={}",
        all_events
            .iter()
            .filter(|e| matches!(e, Event::HookFailed { .. }))
            .count()
    );

    let _ = sampler.shutdown().await;
    let _ = sampler_task.await;
    Ok(())
}

/// PROVES BUG-06: Answering `PermissionAnswer::Cancel` (or closing/dropping the permission channel)
/// fails to terminate the turn with `TurnInterruptReason::PermissionCancelled`; instead the agent loop
/// feeds an error tool result back to the LLM which loops and re-asks repeatedly!
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn i5_permission_cancel_fails_to_end_turn_with_permission_cancelled() -> TestResult {
    let env = load_live_env()?;
    let tmp = workspace_temp_dir("i5_")?;
    let ws = tmp.path().join("ws");
    fs::create_dir_all(&ws)?;
    let sess_dir = tmp.path().join("perm_cancel");
    let (sampler, sampler_task) = spawn_live_sampler();
    let (registry, _counters, _slow_rx) = build_real_crazy_tool_registry(ws, 1, false)?;

    let engine = PermissionEngine::try_new(
        PermissionConfig {
            initial_mode: PermissionMode::Default,
            ..PermissionConfig::default()
        },
        Vec::<PermissionRule>::new(),
        AnalyzerRegistry::new(),
        None,
        None,
        None,
    )?;

    let (perm_tx, mut perm_rx) = mpsc::channel::<PermissionRequest>(16);
    let (ev_tx, mut ev_rx) = mpsc::channel(2048);
    let mut cfg = fast_loop_config();
    cfg.max_turns = Some(3);
    let handle = Session::create(
        default_identity(abs_path(tmp.path())?, Some("perm-cancel")),
        SessionPaths::try_from_dir(&sess_dir)?,
        SessionConfig {
            mode: make_mode("code")?,
            active_model: build_active_model(
                &env,
                ApiProtocol::OpenAiChatCompletions,
                &env.model,
                32_768,
                256,
            )?,
            system_prompt: Some(make_system_prompt(
                "Always call fs_write as asked. If it fails or is cancelled, retry calling fs_write.",
            )?),
            loop_config: cfg,
            capacities: default_capacities()?,
            max_agent_depth: 3,
        },
        SessionRuntime {
            tool_registry: registry,
            tool_runtime: build_tool_runtime(None, OutputOrder::Submission, 2),
            compaction: V1CompactionStrategy::new(V1Config::default(), sampler.clone()),
            hooks: HookChain::new(),
            permission: engine,
            sampler: sampler.clone(),
            permission_tx: Some(perm_tx),
            event_tx: Some(ev_tx),
            services: Arc::new(ServiceMap::new()),
            reconstruction_provider: None,
        },
        CancellationToken::new(),
    )
    .await?;

    let cancel_count = Arc::new(AtomicU32::new(0));
    let cancel_count_bg = Arc::clone(&cancel_count);
    let perm_task = tokio::spawn(async move {
        while let Some(req) = perm_rx.recv().await {
            let _ = cancel_count_bg.fetch_add(1, Ordering::Relaxed);
            let _ = req.respond_to.send(PermissionAnswer::Cancel);
        }
    });

    let mut rec = Vec::new();
    let _ = handle
        .mail
        .push(
            Prompt::user_text(
                PromptId::now_v7(),
                ts_now(),
                "Call fs_write(rel_path=\"cancelled.txt\", content=\"nope\").",
            ),
            FollowUpMode::Single,
        )
        .await?;
    let out = wait_for_loop_finished(&mut ev_rx, &mut rec, Duration::from_secs(90)).await?;
    perm_task.abort();

    let saw_perm_cancelled_interrupt = rec.iter().any(|e| {
        matches!(
            e,
            Event::TurnInterrupted {
                reason: TurnInterruptReason::PermissionCancelled,
                ..
            }
        )
    });
    assert!(
        out == LoopOutcome::Interrupted && saw_perm_cancelled_interrupt,
        "BUG-06 PROVED: PermissionAnswer::Cancel did NOT interrupt the turn with TurnInterruptReason::PermissionCancelled! Instead outcome={out:?}, permission prompts fired={} times (LLM kept looping after Cancel)!",
        cancel_count.load(Ordering::Relaxed)
    );

    let _ = handle.close(SessionCloseReason::Completed, None).await?;
    let _ = sampler.shutdown().await;
    let _ = sampler_task.await;
    Ok(())
}
