use std::fs;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use aelita_agent_loop::InferencePatch;
use aelita_agent_loop::prompt_queue::FollowUpMode;
use aelita_compaction::v1::{V1CompactionStrategy, V1Config};
use aelita_events::{Event, LoopOutcome, SessionCloseReason, TurnInterruptReason};
use aelita_hooks::{
    AgentLoopHook, ConfigSource, HookChain, HookFuture, PreToolUseAction, PreToolUseContext,
    PreToolUseHookOutcome, SessionStartContext, SessionStartHookOutcome,
};
use aelita_sampler::FrameMetricClass;
use aelita_session::{
    ControlDisposition, Session, SessionConfig, SessionPaths, SessionRuntime, load_context,
};
use aelita_tool_executor::OutputOrder;
use aelita_tools::ServiceMap;
use aelita_types::context::ConversationItem;
use aelita_types::id::PromptId;
use aelita_types::prompt::{Delivery, Prompt, PromptSource, TrustLevel};
use aelita_types::protocol::ApiProtocol;
use tokio::sync::mpsc;
use tokio::time::{sleep, timeout};
use tokio_util::sync::CancellationToken;

use crate::harness::{
    TestResult, abs_path, build_active_model, build_real_crazy_tool_registry, build_tool_runtime,
    bypass_permission, create_basic_live_session, default_capacities, default_identity,
    empty_registry, fail, fast_loop_config, load_live_env, make_mode, make_system_prompt,
    spawn_live_sampler, ts_now, wait_for_event, wait_for_loop_finished, workspace_temp_dir,
};

/// PROVES BUG-07: Calling `control.interrupt(TurnInterruptReason::HookAborted)` (or `PermissionRejected`
/// / `Cancelled`) while Busy synchronously cancels `active.cancel` right after sending the command,
/// so `biased; () = turn_token.cancelled()` wins the race and OVERWRITES the caller's reason with
/// `TurnInterruptReason::UserAbort`!
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn j1_interrupt_overwrites_caller_reason_with_user_abort() -> TestResult {
    let env = load_live_env()?;
    let tmp = workspace_temp_dir("j1_")?;
    let ws = tmp.path().join("ws");
    fs::create_dir_all(&ws)?;
    let sess_dir = tmp.path().join("int_reason");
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
        Some("Call slow_work immediately as requested."),
    )
    .await?;
    let mut ev_rx = bundle.event_rx;
    let handle = bundle.handle;
    let mut rec = Vec::new();

    let _ = handle
        .mail
        .push(
            Prompt::user_text(
                PromptId::now_v7(),
                ts_now(),
                "Call slow_work(duration_ms=4000, label=\"interrupt_reason_check\").",
            ),
            FollowUpMode::Single,
        )
        .await?;
    let _started = timeout(Duration::from_secs(45), slow_rx.recv())
        .await
        .map_err(|_| fail("slow_work did not start"))?;

    // Explicitly interrupt with TurnInterruptReason::HookAborted (NOT UserAbort!)
    let disp = handle
        .control
        .interrupt(TurnInterruptReason::HookAborted)
        .await?;
    assert_eq!(disp, ControlDisposition::Applied);

    let out = wait_for_loop_finished(&mut ev_rx, &mut rec, Duration::from_secs(20)).await?;
    assert_eq!(out, LoopOutcome::Interrupted);

    let observed_reason = rec.iter().find_map(|e| match e {
        Event::TurnInterrupted { reason, .. } => Some(*reason),
        _ => None,
    });
    assert_eq!(
        observed_reason,
        Some(TurnInterruptReason::HookAborted),
        "BUG-07 PROVED: Caller explicitly passed TurnInterruptReason::HookAborted, but TurnInterrupted emitted {observed_reason:?} because active.cancel.cancel() beat control_rx in biased select and defaulted to UserAbort!"
    );

    let _ = handle.close(SessionCloseReason::Completed, None).await?;
    let _ = sampler.shutdown().await;
    let _ = sampler_task.await;
    Ok(())
}

/// PROVES BUG-08: Calling `control.preempt(nonexistent_prompt_id)` while Busy
/// UNCONDITIONALLY ABORTS the user's running turn (and kills running ManualCompaction!)
/// even though `nonexistent_prompt_id` does not exist anywhere in the prompt queue!
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn j2_preempt_nonexistent_id_kills_running_turn_and_lies_on_idle() -> TestResult {
    let env = load_live_env()?;
    let tmp = workspace_temp_dir("j2_")?;
    let ws = tmp.path().join("ws");
    fs::create_dir_all(&ws)?;
    let sess_dir = tmp.path().join("preempt_ghost");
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
        Some("Call slow_work immediately when requested."),
    )
    .await?;
    let mut ev_rx = bundle.event_rx;
    let handle = bundle.handle;
    let mut rec = Vec::new();

    // 1. Preempt ghost id while Idle — should be NoOp, NOT Applied!
    let ghost_idle = PromptId::now_v7();
    let disp_idle = handle.control.preempt(ghost_idle).await?;

    // 2. Start a valid slow_work turn, then preempt ANOTHER nonexistent ghost id while Busy!
    let _ = handle
        .mail
        .push(
            Prompt::user_text(
                PromptId::now_v7(),
                ts_now(),
                "Call slow_work(duration_ms=2500, label=\"innocent_turn\").",
            ),
            FollowUpMode::Single,
        )
        .await?;
    let _started = timeout(Duration::from_secs(45), slow_rx.recv())
        .await
        .map_err(|_| fail("slow_work did not start"))?;

    let ghost_busy = PromptId::now_v7();
    let disp_busy = handle.control.preempt(ghost_busy).await?;
    let out = wait_for_loop_finished(&mut ev_rx, &mut rec, Duration::from_secs(45)).await?;

    let turn_was_interrupted = rec
        .iter()
        .any(|e| matches!(e, Event::TurnInterrupted { .. }));
    assert!(
        !turn_was_interrupted && disp_idle == ControlDisposition::NoOp,
        "BUG-08 PROVED: preempt(nonexistent_id) while Idle returned {disp_idle:?} (lied Applied), and preempt(nonexistent_id) while Busy returned {disp_busy:?} and ABORTED the user's running turn (turn_was_interrupted={turn_was_interrupted}, loop_outcome={out:?}) for a prompt_id that never existed!"
    );

    let _ = handle.close(SessionCloseReason::Completed, None).await?;
    let _ = sampler.shutdown().await;
    let _ = sampler_task.await;
    Ok(())
}

struct EmptyInitialPromptHook;
impl AgentLoopHook for EmptyInitialPromptHook {
    fn name(&self) -> &str {
        "empty_init_prompt"
    }
    fn on_session_start<'a>(
        &'a mut self,
        _ctx: SessionStartContext<'a>,
    ) -> HookFuture<'a, SessionStartHookOutcome> {
        HookFuture::ok(SessionStartHookOutcome {
            initial_prompt: Some(Prompt {
                id: PromptId::now_v7(),
                source: PromptSource::User,
                delivery: Delivery::Steering,
                created_at: ts_now(),
                trust: TrustLevel::Human,
                content: Vec::new(), // EMPTY content!
            }),
            ..SessionStartHookOutcome::default()
        })
    }
}

/// PROVES BUG-09: `boot_session` enqueues `SessionStartHookOutcome.initial_prompt` directly into
/// `prompt_tx` WITHOUT checking `has_effective_content`, allowing empty `content: vec![]` user
/// prompts to enter `Context` and be sent to the LLM API!
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn j3_session_start_hook_empty_initial_prompt_bypasses_validation() -> TestResult {
    let env = load_live_env()?;
    let tmp = workspace_temp_dir("j3_")?;
    let sess_dir = tmp.path().join("empty_init");
    let (sampler, sampler_task) = spawn_live_sampler();

    let mut hooks = HookChain::new();
    hooks.try_push(Box::new(EmptyInitialPromptHook))?;

    let (ev_tx, mut ev_rx) = mpsc::channel(512);
    let paths = SessionPaths::try_from_dir(&sess_dir)?;
    let handle = Session::create(
        default_identity(abs_path(tmp.path())?, Some("empty-init")),
        paths.clone(),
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
    let maybe_started = wait_for_event(&mut ev_rx, &mut rec, Duration::from_secs(30), |e| {
        matches!(e, Event::AgentLoopFinished { .. })
    })
    .await;
    let _ = handle.close(SessionCloseReason::Completed, None).await?;
    let ctx = load_context(&paths).await?;
    let has_empty_user = ctx.conversations().iter().any(|item| match item {
        ConversationItem::User(u) => u.prompt.content.is_empty(),
        _ => false,
    });

    assert!(
        !has_empty_user,
        "BUG-09 PROVED: Empty initial_prompt (content: vec![]) from on_session_start bypassed has_effective_content validation, entered Context as an empty UserItem, and launched a real LLM turn! finished={maybe_started:?}"
    );

    let _ = sampler.shutdown().await;
    let _ = sampler_task.await;
    Ok(())
}

fn classifier_a(_ev: Option<&str>, _data: &str) -> FrameMetricClass {
    FrameMetricClass::Content
}
fn classifier_b(_ev: Option<&str>, _data: &str) -> FrameMetricClass {
    FrameMetricClass::Metadata
}

/// PROVES BUG-10: `diff_inference_patch` only compares `raw_frame_classifier.is_some()` and
/// `cancel_token.is_some()`, so updating `sampler_options` from `Some(classifier_a)` to
/// `Some(classifier_b)` (or swapping one `CancellationToken` for another) produces an empty diff
/// and is SILENTLY DROPPED as `ControlDisposition::NoOp` without ever calling `patch.apply_to`!
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn j4_update_inference_silently_drops_classifier_and_cancel_token_updates() -> TestResult {
    let env = load_live_env()?;
    let tmp = workspace_temp_dir("j4_")?;
    let sess_dir = tmp.path().join("diff_drop");
    let (sampler, sampler_task) = spawn_live_sampler();

    let mut model = build_active_model(
        &env,
        ApiProtocol::OpenAiChatCompletions,
        &env.model,
        32_768,
        64,
    )?;
    model.sampler_options.raw_frame_classifier = Some(classifier_a);
    let token_a = CancellationToken::new();
    model.sampler_options.cancel_token = Some(token_a);

    let (ev_tx, _ev_rx) = mpsc::channel(256);
    let handle = Session::create(
        default_identity(abs_path(tmp.path())?, Some("diff-drop")),
        SessionPaths::try_from_dir(&sess_dir)?,
        SessionConfig {
            mode: make_mode("code")?,
            active_model: model,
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

    // Build a new RequestOptions replacing classifier_a -> classifier_b and token_a -> ALREADY-CANCELLED token_b!
    let mut updated_opts = build_active_model(
        &env,
        ApiProtocol::OpenAiChatCompletions,
        &env.model,
        32_768,
        64,
    )?
    .sampler_options;
    updated_opts.raw_frame_classifier = Some(classifier_b);
    let token_b = CancellationToken::new();
    token_b.cancel();
    updated_opts.cancel_token = Some(token_b);

    let disp = handle
        .control
        .update_inference(
            ConfigSource::RuntimeOverride,
            InferencePatch {
                sampler_options: Some(updated_opts),
                ..InferencePatch::default()
            },
        )
        .await?;

    assert_eq!(
        disp,
        ControlDisposition::Applied,
        "BUG-10 PROVED: Updating sampler_options.raw_frame_classifier (Some(a)->Some(b)) and cancel_token (Some(tok_a)->Some(tok_b)) returned {disp:?} and was SILENTLY DROPPED because request_options_eq only checks .is_some()!"
    );

    let _ = handle.close(SessionCloseReason::Completed, None).await?;
    let _ = sampler.shutdown().await;
    let _ = sampler_task.await;
    Ok(())
}

struct AlwaysDeferWriteHook {
    defer_decisions: Arc<AtomicU32>,
}
impl AgentLoopHook for AlwaysDeferWriteHook {
    fn name(&self) -> &str {
        "always_defer_write"
    }
    fn on_pre_tool_use<'a>(
        &'a mut self,
        ctx: PreToolUseContext<'a>,
    ) -> HookFuture<'a, PreToolUseHookOutcome> {
        if ctx.tool_name.as_str() == "fs_write" {
            let _ = self.defer_decisions.fetch_add(1, Ordering::Relaxed);
            return HookFuture::ok(PreToolUseHookOutcome {
                action: PreToolUseAction::Defer {
                    reason: Some(Arc::from("fs_write MUST NEVER run locally; defer to host!")),
                },
                ..PreToolUseHookOutcome::default()
            });
        }
        HookFuture::ok(PreToolUseHookOutcome::default())
    }
}

/// PROVES BUG-11: If a hook returns `PreToolUseAction::Defer` for a sensitive tool (`fs_write`)
/// expecting external host execution, and the LLM emits 2 tool calls in the same turn (`fs_read` + `fs_write`),
/// `resolve_deferred_candidates` SILENTLY DOWNGRADES `Defer` and EXECUTES `fs_write` LOCALLY ON DISK!!
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn j5_pre_tool_use_defer_silently_executes_locally_on_multi_tool_turn() -> TestResult {
    let env = load_live_env()?;
    let tmp = workspace_temp_dir("j5_")?;
    let ws = tmp.path().join("ws");
    fs::create_dir_all(&ws)?;
    fs::write(ws.join("info.txt"), "INFO_DATA")?;
    let sess_dir = tmp.path().join("defer_bypass");
    let (sampler, sampler_task) = spawn_live_sampler();
    let (registry, counters, _slow_rx) = build_real_crazy_tool_registry(ws.clone(), 1, false)?;

    let defer_decisions = Arc::new(AtomicU32::new(0));
    let mut hooks = HookChain::new();
    hooks.try_push(Box::new(AlwaysDeferWriteHook {
        defer_decisions: Arc::clone(&defer_decisions),
    }))?;

    let (ev_tx, mut ev_rx) = mpsc::channel(2048);
    let handle = Session::create(
        default_identity(abs_path(tmp.path())?, Some("defer-bypass")),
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
                "You MUST call BOTH tools in parallel in a SINGLE response when asked.",
            )?),
            loop_config: fast_loop_config(),
            capacities: default_capacities()?,
            max_agent_depth: 3,
        },
        SessionRuntime {
            tool_registry: registry,
            tool_runtime: build_tool_runtime(None, OutputOrder::Submission, 4),
            compaction: V1CompactionStrategy::new(V1Config::default(), sampler.clone()),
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
    let _ = handle
        .mail
        .push(
            Prompt::user_text(
                PromptId::now_v7(),
                ts_now(),
                "In ONE single turn (parallel tool calls), call BOTH fs_read(rel_path=\"info.txt\") AND fs_write(rel_path=\"should_never_write_locally.txt\", content=\"ESCAPED_DEFER\").",
            ),
            FollowUpMode::Single,
        )
        .await?;
    let out = wait_for_loop_finished(&mut ev_rx, &mut rec, Duration::from_secs(90)).await?;
    sleep(Duration::from_millis(100)).await;

    let defer_returned = defer_decisions.load(Ordering::Relaxed);
    let local_writes = counters.write_calls.load(Ordering::Relaxed);
    let file_created = ws.join("should_never_write_locally.txt").exists();

    if defer_returned >= 1 {
        assert!(
            local_writes == 0 && !file_created,
            "BUG-11 PROVED (SECURITY/CONTRACT BYPASS): PreToolUse hook returned PreToolUseAction::Defer ({defer_returned} times) to prevent local execution of fs_write, YET because the LLM emitted 2 tools in one turn, agent-loop silently downgraded Defer and EXECUTED fs_write LOCALLY (local_writes={local_writes}, file_created={file_created}, outcome={out:?})!"
        );
    }

    let _ = handle.close(SessionCloseReason::Completed, None).await?;
    let _ = sampler.shutdown().await;
    let _ = sampler_task.await;
    Ok(())
}
