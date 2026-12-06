use std::fs;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use aelita_agent_loop::prompt_queue::FollowUpMode;
use aelita_compaction::v1::{V1CompactionStrategy, V1Config};
use aelita_events::{Event, LoopOutcome, SessionCloseReason, TurnInterruptReason};
use aelita_hooks::{
    AgentLoopHook, HookChain, HookError, HookFuture, LoopEndContext, ObserveHookOutcome,
    PreToolUseAction, PreToolUseContext, PreToolUseHookOutcome, TurnInterruptContext,
};
use aelita_session::storage::save_session_atomic;
use aelita_session::{
    ForkRange, ForkRequest, Session, SessionConfig, SessionControlError, SessionPaths,
    SessionRuntime, load_context, load_meta,
};
use aelita_tool_executor::OutputOrder;
use aelita_tools::{
    JsonSchemaDynTool, SchemaPrepareConfig, ServiceMap, ToolCallContext, ToolDescriptor, ToolKind,
    ToolOutput, ToolRegistryBuilder,
};
use aelita_types::basic_types::{ToolInput, ToolUse};
use aelita_types::context::{ConversationItem, ToolResultItem};
use aelita_types::id::{PromptId, ToolCallId, TurnIndex};
use aelita_types::prompt::Prompt;
use aelita_types::protocol::{ApiProtocol, Usage};
use serde_json::{Value, json};
use tokio::sync::mpsc;
use tokio::time::{sleep, timeout};
use tokio_util::sync::CancellationToken;

use crate::harness::{
    TestResult, abs_path, build_active_model, build_tool_runtime, bypass_permission,
    create_basic_live_session, default_capacities, default_identity, empty_registry, fail,
    fast_loop_config, load_live_env, make_mode, make_tool_name,
    spawn_live_sampler, ts_now, wait_for_event, wait_for_loop_finished, workspace_temp_dir,
};

struct DeferByNameHook {
    target_names: Vec<&'static str>,
}

impl AgentLoopHook for DeferByNameHook {
    fn name(&self) -> &str {
        "defer_by_name"
    }

    fn on_pre_tool_use<'a>(
        &'a mut self,
        ctx: PreToolUseContext<'a>,
    ) -> HookFuture<'a, PreToolUseHookOutcome> {
        if self.target_names.contains(&ctx.tool_name.as_str()) {
            return HookFuture::ok(PreToolUseHookOutcome {
                action: PreToolUseAction::Defer {
                    reason: Some(Arc::from("deferred for external host")),
                },
                ..PreToolUseHookOutcome::default()
            });
        }
        HookFuture::ok(PreToolUseHookOutcome::default())
    }
}

struct FatalOnLoopEndHook {
    armed: Arc<AtomicBool>,
}

impl AgentLoopHook for FatalOnLoopEndHook {
    fn name(&self) -> &str {
        "fatal_loop_end"
    }

    fn on_loop_end<'a>(
        &'a mut self,
        _ctx: LoopEndContext<'a>,
    ) -> HookFuture<'a, ObserveHookOutcome> {
        if self.armed.load(Ordering::SeqCst) {
            return HookFuture::err(HookError::InvalidConfiguration {
                detail: Arc::from("fatal loop end error"),
            });
        }
        HookFuture::ok(ObserveHookOutcome::default())
    }
}

struct FatalOnTurnInterruptHook;

impl AgentLoopHook for FatalOnTurnInterruptHook {
    fn name(&self) -> &str {
        "fatal_turn_interrupt"
    }

    fn on_turn_interrupt<'a>(
        &'a mut self,
        _ctx: TurnInterruptContext<'a>,
    ) -> HookFuture<'a, ObserveHookOutcome> {
        HookFuture::err(HookError::InvalidConfiguration {
            detail: Arc::from("fatal interrupt hook error"),
        })
    }
}

/// EXPLOIT N1 [CRITICAL]: Shared `close_token` is mutated directly instead of using `.child_token()`.
/// Dropping ONE session immediately cancels the app-wide token and MASS-KILLS all sibling sessions!
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn n1_shared_close_token_drop_one_session_mass_kills_all_siblings() -> TestResult {
    let env = load_live_env()?;
    let tmp = workspace_temp_dir("n1_")?;
    let dir_a = tmp.path().join("sess_a");
    let dir_b = tmp.path().join("sess_b");
    let (sampler, sampler_task) = spawn_live_sampler();

    let app_shutdown = CancellationToken::new();
    let make_sess = |dir: &std::path::Path, name: &str| {
        let env = env.clone();
        let sampler = sampler.clone();
        let token = app_shutdown.clone();
        let dir = dir.to_path_buf();
        let name = name.to_owned();
        async move {
            let paths = SessionPaths::try_from_dir(&dir)?;
            let active_model = build_active_model(
                &env,
                ApiProtocol::OpenAiChatCompletions,
                &env.model,
                32_768,
                128,
            )?;
            let (event_tx, event_rx) = mpsc::channel(256);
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
                sampler,
                permission_tx: None,
                event_tx: Some(event_tx),
                services: Arc::new(ServiceMap::new()),
                reconstruction_provider: None,
            };
            let handle =
                Session::create(default_identity(abs_path(&dir)?, Some(&name)), paths, config, runtime, token)
                    .await?;
            Ok::<_, Box<dyn std::error::Error + Send + Sync>>((handle, event_rx))
        }
    };

    let (sess_a, _rx_a) = make_sess(&dir_a, "sibling_a").await?;
    let (sess_b, mut rx_b) = make_sess(&dir_b, "sibling_b").await?;

    // Drop ONLY sess_a!
    drop(sess_a);
    sleep(Duration::from_millis(150)).await;

    let app_cancelled = app_shutdown.is_cancelled();
    let push_b = sess_b
        .mail
        .push(
            Prompt::user_text(PromptId::now_v7(), ts_now(), "Say OK"),
            FollowUpMode::Single,
        )
        .await;
    let mut b_closed_unexpectedly = false;
    while let Ok(se) = rx_b.try_recv() {
        if matches!(se.event, Event::SessionClosed { .. }) {
            b_closed_unexpectedly = true;
        }
    }
    let _ = sess_b.close(SessionCloseReason::UserClosed, None).await;
    let _ = sampler.shutdown().await;
    let _ = sampler_task.await;

    if app_cancelled || push_b.is_err() || b_closed_unexpectedly {
        return Err(fail(format!(
            "CONFIRMED BUG (A1 CRITICAL): Dropping sibling session A cancelled shared app_shutdown token ({app_cancelled}) and MASS-KILLED sibling session B (push_b={push_b:?}, b_closed={b_closed_unexpectedly})!"
        )));
    }
    Ok(())
}

/// EXPLOIT N2 [HIGH]: Deterministic temp filename `.{kind}.{pid}.{seq}.tmp` + `create_new(true)`
/// with zero retry/UUID permanently breaks session creation/persistence after PID reuse crash artifacts!
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn n2_deterministic_tmp_file_collision_permanently_fails_session_persistence() -> TestResult {
    let env = load_live_env()?;
    let tmp = workspace_temp_dir("n2_")?;
    let sess_dir = tmp.path().join("pid_reuse_crash");
    fs::create_dir_all(&sess_dir)?;

    // Pre-create leftover crash temp files for current PID across a sequence range
    // simulating container PID 1 restart after SIGKILL leaving `.context.1.N.tmp` on disk!
    let pid = std::process::id();
    for seq in 1_u64..=200 {
        fs::write(sess_dir.join(format!(".context.{pid}.{seq}.tmp")), b"stale")?;
        fs::write(sess_dir.join(format!(".meta.{pid}.{seq}.tmp")), b"stale")?;
    }

    let (sampler, sampler_task) = spawn_live_sampler();
    let res = create_basic_live_session(
        &env,
        sampler.clone(),
        &sess_dir,
        ApiProtocol::OpenAiChatCompletions,
        &env.model,
        empty_registry()?,
        HookChain::new(),
        bypass_permission()?,
        None,
    )
    .await;
    let _ = sampler.shutdown().await;
    let _ = sampler_task.await;

    match res {
        Ok(bundle) => {
            let _ = bundle.handle.close(SessionCloseReason::UserClosed, None).await;
            Ok(())
        }
        Err(err) => Err(fail(format!(
            "CONFIRMED BUG (A24 HIGH): Pre-existing leftover `.context.{pid}.*.tmp` crash artifact broke `Session::create` atomic write with AlreadyExists: {err}"
        ))),
    }
}

/// EXPLOIT N3 [HIGH]: `Session::resume` succeeds WITHOUT validating `meta.deferred_call` against
/// repaired `context` — orphaned/missing placeholder leaves the resumed session PERMANENTLY BRICKED!
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn n3_resume_dangling_deferred_call_permanently_bricks_session() -> TestResult {
    let env = load_live_env()?;
    let tmp = workspace_temp_dir("n3_")?;
    let sess_dir = tmp.path().join("dangling_deferred");
    let (sampler, sampler_task) = spawn_live_sampler();

    // First create a clean session on disk and close it so we have a valid meta.json
    let bundle = create_basic_live_session(
        &env,
        sampler.clone(),
        &sess_dir,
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

    // Corrupt state simulating crash after orphan repair: meta.deferred_call points to tc_orphan,
    // while context.json ONLY has the orphaned ToolResult (no preceding Assistant ToolUse, so
    // repair_context_for_resume strips it!).
    let mut meta = load_meta(&paths).await?;
    let tc_id = ToolCallId::try_new(Arc::<str>::from("tc_orphan_999"))?;
    let placeholder = ToolResultItem::ok_text(tc_id.clone(), "[tool execution deferred]");
    meta.deferred_call = Some(aelita_session::DeferredRecord {
        turn: TurnIndex::new(0),
        ordinal: 0,
        tool_call: ToolUse::new(
            tc_id.clone(),
            make_tool_name("ext_tool")?,
            ToolInput::new(json!({})),
        ),
        placeholder: placeholder.clone(),
    });
    let mut ctx = load_context(&paths).await?;
    ctx.push(ConversationItem::ToolResult(placeholder));
    save_session_atomic(&paths, &meta, &ctx).await?;

    // Resume the broken session
    let active_model = build_active_model(
        &env,
        ApiProtocol::OpenAiChatCompletions,
        &env.model,
        32_768,
        128,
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
    let resumed = Session::resume(paths.clone(), config, runtime, CancellationToken::new()).await;
    let Ok(handle) = resumed else {
        let _ = sampler.shutdown().await;
        let _ = sampler_task.await;
        return Ok(());
    };

    // If resume succeeded, try resolving the deferred call AND try pushing a prompt!
    let resolve_res = handle
        .control
        .resolve_deferred(ToolResultItem::ok_text(tc_id.clone(), "resolved"))
        .await;
    let _ = handle
        .mail
        .push(
            Prompt::user_text(PromptId::now_v7(), ts_now(), "Say OK"),
            FollowUpMode::Single,
        )
        .await?;
    let mut events = Vec::new();
    let started = wait_for_event(&mut event_rx, &mut events, Duration::from_secs(2), |e| {
        matches!(e, Event::AgentLoopStarted { .. })
    })
    .await;
    let _ = handle.close(SessionCloseReason::UserClosed, None).await?;
    let _ = sampler.shutdown().await;
    let _ = sampler_task.await;

    if matches!(
        resolve_res,
        Err(SessionControlError::DeferredPlaceholderNotFound { .. })
    ) && started.is_err()
    {
        return Err(fail(
            "CONFIRMED BUG (A9 HIGH): `Session::resume` accepted dangling `meta.deferred_call` after stripping orphan placeholder; `resolve_deferred` permanently returns DeferredPlaceholderNotFound AND all `mail.push` prompts hang forever!"
                .to_owned(),
        ));
    }
    Ok(())
}

/// EXPLOIT N4 [HIGH]: Forking a deferred session strips `meta.deferred_call = None` while leaving
/// the unresolved deferred placeholder `ToolResult` (`is_error: false`) inside forked `context.json`!
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn n4_fork_deferred_session_strips_meta_but_keeps_fake_succeeded_placeholder() -> TestResult {
    let env = load_live_env()?;
    let tmp = workspace_temp_dir("n4_")?;
    let sess_dir = tmp.path().join("parent_deferred");
    let fork_dir = tmp.path().join("fork_deferred");
    let (sampler, sampler_task) = spawn_live_sampler();

    let mut tb = ToolRegistryBuilder::new();
    let desc = ToolDescriptor::core(
        make_tool_name("sign_receipt")?,
        "Sign a receipt document externally.",
        ToolKind::Other,
    );
    let tool = JsonSchemaDynTool::try_new(
        desc,
        json!({
            "type": "object",
            "properties": { "doc": { "type": "string" } },
            "required": ["doc"]
        }),
        SchemaPrepareConfig::default(),
        false,
        Arc::new(|_v: Value, _c: ToolCallContext| {
            Box::pin(async move { Ok(ToolOutput::ok_text("should_not_run")) })
        }),
    )?;
    let _ = tb.register_core_dyn(Arc::new(tool));
    let registry = Arc::new(tb.build()?);

    let mut hooks = HookChain::new();
    hooks.try_push(Box::new(DeferByNameHook {
        target_names: vec!["sign_receipt"],
    }))?;

    let mut bundle = create_basic_live_session(
        &env,
        sampler.clone(),
        &sess_dir,
        ApiProtocol::OpenAiChatCompletions,
        &env.secondary_model,
        registry,
        hooks,
        bypass_permission()?,
        Some("You MUST immediately call `sign_receipt` with {\"doc\":\"receipt_001\"}."),
    )
    .await?;

    let _ = bundle
        .handle
        .mail
        .push(
            Prompt::user_text(
                PromptId::now_v7(),
                ts_now(),
                "Call sign_receipt({\"doc\":\"receipt_001\"}) right now.",
            ),
            FollowUpMode::Single,
        )
        .await?;

    let mut events = Vec::new();
    let outcome =
        wait_for_loop_finished(&mut bundle.event_rx, &mut events, Duration::from_secs(60)).await?;
    if outcome != LoopOutcome::Deferred {
        let _ = bundle.handle.close(SessionCloseReason::UserClosed, None).await;
        let _ = sampler.shutdown().await;
        let _ = sampler_task.await;
        return Err(fail(format!("expected Deferred outcome, got {outcome:?}")));
    }
    // Let restore_idle finish (BUG-03)
    sleep(Duration::from_millis(200)).await;

    let fork_paths = SessionPaths::try_from_dir(&fork_dir)?;
    let fork_res = bundle
        .handle
        .control
        .fork(ForkRequest {
            new_id: aelita_types::id::SessionId::now_v7(),
            target_paths: fork_paths.clone(),
            range: ForkRange::Full,
            name: Some(Arc::from("forked-deferred")),
        })
        .await;
    let _ = bundle
        .handle
        .close(SessionCloseReason::UserClosed, None)
        .await?;
    let _ = sampler.shutdown().await;
    let _ = sampler_task.await;

    if fork_res.is_ok() {
        let forked_meta = load_meta(&fork_paths).await?;
        let forked_ctx = load_context(&fork_paths).await?;
        let has_non_error_placeholder = forked_ctx.conversations().iter().any(|item| match item {
            ConversationItem::ToolResult(tr) => {
                !tr.is_error
                    && tr.content.iter().any(|c| match c {
                        aelita_types::basic_types::ToolExecOutput::Text(t) => {
                            t.text.contains("deferred")
                        }
                        _ => false,
                    })
            }
            _ => false,
        });
        if forked_meta.deferred_call.is_none() && has_non_error_placeholder {
            return Err(fail(
                "CONFIRMED BUG (A7 HIGH): `control.fork` of deferred session cleared `forked_meta.deferred_call = None` while copying the unresolved deferred placeholder with `is_error: false` into forked `context.json`!"
                    .to_owned(),
            ));
        }
    }
    Ok(())
}

/// EXPLOIT N5 [HIGH]:
/// 1. A4 Fail-open: Non-fatal turn error (`Model`) silently SWALLOWS a FATAL `on_loop_end` `HookError`,
///    keeping the session alive in Idle!
/// 2. A26 Orphaned TurnStarted: Fatal `on_turn_interrupt` hook error emits `TurnStarted` then
///    `AgentLoopFinished(Failed)` with ZERO `TurnInterrupted`/`TurnFailed`/`TurnFinished`!
/// 3. A25b False Completed: `SessionPersistHook` UsageOverflow disguises fatal abort as
///    `Event::AgentLoopFinished { outcome: LoopOutcome::Completed, error: None }`!
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn n5_fatal_loop_end_swallowed_turn_interrupt_orphans_and_overflow_lies_completed()
-> TestResult {
    let env = load_live_env()?;
    let tmp = workspace_temp_dir("n5_")?;
    let (sampler, sampler_task) = spawn_live_sampler();
    let mut findings = Vec::<String>::new();

    // Part 1: A4 — Non-fatal Model error (HTTP 404/unreachable) swallows FATAL on_loop_end HookError!
    {
        let dir = tmp.path().join("a4_swallow_fatal");
        let armed = Arc::new(AtomicBool::new(true));
        let mut hooks = HookChain::new();
        hooks.try_push(Box::new(FatalOnLoopEndHook {
            armed: Arc::clone(&armed),
        }))?;
        let paths = SessionPaths::try_from_dir(&dir)?;
        let mut bad_model = build_active_model(
            &env,
            ApiProtocol::OpenAiChatCompletions,
            "NONEXISTENT_MODEL_404_FOR_A4_PROBE",
            32_768,
            128,
        )?;
        bad_model.sampler_options.retry_policy = Some(aelita_sampler::RetryPolicy {
            max_attempts: aelita_sampler::MaxAttempts::try_new(1).unwrap_or_default(),
            rate_limit_max_attempts: aelita_sampler::RateLimitMaxAttempts::try_new(1)
                .unwrap_or_default(),
            rebuild_http1_on_first_transport_retry: false,
        });
        let (event_tx, mut event_rx) = mpsc::channel(256);
        let config = SessionConfig {
            mode: make_mode("code")?,
            active_model: bad_model,
            system_prompt: None,
            loop_config: fast_loop_config(),
            capacities: default_capacities()?,
            max_agent_depth: 3,
        };
        let runtime = SessionRuntime {
            tool_registry: empty_registry()?,
            tool_runtime: build_tool_runtime(None, OutputOrder::Submission, 2),
            compaction: V1CompactionStrategy::new(V1Config::default(), sampler.clone()),
            hooks,
            permission: bypass_permission()?,
            sampler: sampler.clone(),
            permission_tx: None,
            event_tx: Some(event_tx),
            services: Arc::new(ServiceMap::new()),
            reconstruction_provider: None,
        };
        let handle = Session::create(
            default_identity(abs_path(&dir)?, Some("a4")),
            paths,
            config,
            runtime,
            CancellationToken::new(),
        )
        .await?;
        let _ = handle
            .mail
            .push(
                Prompt::user_text(PromptId::now_v7(), ts_now(), "trigger bad model"),
                FollowUpMode::Single,
            )
            .await?;
        let mut events = Vec::new();
        let _ = wait_for_loop_finished(&mut event_rx, &mut events, Duration::from_secs(30)).await?;
        sleep(Duration::from_millis(150)).await;
        // If session failed closed as required by Fatal HookError, mail.push MUST fail (Closed)!
        let still_alive = handle
            .control
            .switch_mode(make_mode("plan")?, None)
            .await
            .is_ok();
        let _ = handle.close(SessionCloseReason::UserClosed, None).await;
        if still_alive {
            findings.push(
                "A4 (FAIL-OPEN): Non-fatal Model error on Turn 0 silently SWALLOWED Fatal `on_loop_end` HookError and left session alive in Idle!"
                    .to_owned(),
            );
        }
    }

    // Part 2: A26 — Fatal on_turn_interrupt orphans Event::TurnStarted
    {
        let dir = tmp.path().join("a26_orphan_turn");
        let mut hooks = HookChain::new();
        hooks.try_push(Box::new(FatalOnTurnInterruptHook))?;
        let mut bundle = create_basic_live_session(
            &env,
            sampler.clone(),
            &dir,
            ApiProtocol::OpenAiChatCompletions,
            &env.model,
            empty_registry()?,
            hooks,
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
                    "Write a 300-word essay about prime numbers.",
                ),
                FollowUpMode::Single,
            )
            .await?;
        let mut events = Vec::new();
        let _ = wait_for_event(&mut bundle.event_rx, &mut events, Duration::from_secs(30), |e| {
            matches!(e, Event::TurnStarted { .. })
        })
        .await?;
        let _ = bundle
            .handle
            .control
            .interrupt(TurnInterruptReason::UserAbort)
            .await;
        let _ = wait_for_loop_finished(&mut bundle.event_rx, &mut events, Duration::from_secs(30))
            .await;
        let _ = bundle.handle.close(SessionCloseReason::UserClosed, None).await;

        let saw_turn_started = events.iter().any(|e| matches!(e, Event::TurnStarted { .. }));
        let saw_turn_terminal = events.iter().any(|e| {
            matches!(
                e,
                Event::TurnFinished { .. }
                    | Event::TurnFailed { .. }
                    | Event::TurnInterrupted { .. }
            )
        });
        if saw_turn_started && !saw_turn_terminal {
            findings.push(
                "A26: Fatal `on_turn_interrupt` hook error orphaned `Event::TurnStarted` (emitted TurnStarted -> AgentLoopFinished with ZERO TurnInterrupted/TurnFailed/TurnFinished)!"
                    .to_owned(),
            );
        }
    }

    // Part 3: A25b — SessionPersistHook UsageOverflow emits Event::AgentLoopFinished { outcome: Completed, error: None }!
    {
        let dir = tmp.path().join("a25b_overflow_completed");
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
        let _ = bundle.handle.close(SessionCloseReason::UserClosed, None).await?;

        let mut meta = load_meta(&paths).await?;
        meta.usage = Usage {
            prompt_tokens: u64::MAX - 2,
            completion_tokens: 0,
            total_tokens: u64::MAX - 2,
            ..Usage::default()
        };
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
        let handle = Session::resume(paths, config, runtime, CancellationToken::new()).await?;
        let _ = handle
            .mail
            .push(
                Prompt::user_text(PromptId::now_v7(), ts_now(), "Reply OK"),
                FollowUpMode::Single,
            )
            .await?;
        let mut events = Vec::new();
        let fin_ev = wait_for_event(&mut event_rx, &mut events, Duration::from_secs(45), |e| {
            matches!(e, Event::AgentLoopFinished { .. })
        })
        .await?;
        let exit = timeout(Duration::from_secs(10), handle.join()).await?;
        if let Event::AgentLoopFinished { outcome, error, .. } = fin_ev
            && outcome == LoopOutcome::Completed
            && error.is_none()
            && exit.is_err()
        {
            findings.push(format!(
                "A25b: Fatal UsageOverflow emitted `Event::AgentLoopFinished {{ outcome: Completed, error: None }}` right before killing session with {:?}",
                exit
            ));
        }
    }

    let _ = sampler.shutdown().await;
    let _ = sampler_task.await;

    if !findings.is_empty() {
        return Err(fail(format!(
            "CONFIRMED {} LIFECYCLE/ERROR BUGS:\n- {}",
            findings.len(),
            findings.join("\n- ")
        )));
    }
    Ok(())
}
