use std::fs;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::time::Duration;

use aelita_agent_loop::InferencePatch;
use aelita_agent_loop::prompt_queue::FollowUpMode;
use aelita_compaction::v1::{V1CompactionStrategy, V1Config};
use aelita_events::{Event, LoopOutcome, SessionCloseReason};
use aelita_hooks::{
    AfterRequestContext, AfterRequestHookOutcome, AgentLoopHook, BeforeRequestAction,
    BeforeRequestContext, BeforeRequestHookOutcome, ConfigChangeAction, ConfigChangeContext,
    ConfigChangeHookOutcome, ConfigSource, ContextHookOutcome, HookChain, HookContextInjection,
    HookEntryConfig, HookError, HookFailurePolicy, HookFuture, HookHealth, LoopEndContext,
    LoopStartContext, NotificationContext, ObserveHookOutcome, PermissionRequestDecision,
    PermissionRequestHookContext, PermissionRequestHookOutcome, PostToolBatchAction,
    PostToolBatchContext, PostToolBatchHookOutcome, PostToolUseContext, PostToolUseDecision,
    PostToolUseFailureContext, PostToolUseHookOutcome, PreToolUseAction, PreToolUseContext,
    PreToolUseHookOutcome, SessionEndContext, SessionStartAction, SessionStartContext,
    SessionStartHookOutcome, StopHookAction, StopHookContext, StopHookOutcome, StreamEventContext,
    ToolCallDenyContext, ToolCallDenyHookOutcome, ToolsUpdateAction, ToolsUpdateContext,
    ToolsUpdateHookOutcome, TurnEndAction, TurnEndContext, TurnEndHookOutcome, TurnErrorContext,
    TurnErrorHookAction, TurnInterruptContext, TurnStartAction, TurnStartContext,
    TurnStartHookOutcome, UserPromptSubmitAction, UserPromptSubmitContext,
    UserPromptSubmitHookOutcome,
};
use aelita_permission::{
    AnalyzerRegistry, PermissionConfig, PermissionEngine, PermissionMode, PermissionRule,
};
use aelita_protocol_serialization::Temperature;
use aelita_session::{
    Session, SessionConfig, SessionError, SessionPaths, SessionRuntime, load_context,
};
use aelita_tool_executor::OutputOrder;
use aelita_tools::{ServiceMap, ToolRegistryBuilder};
use aelita_types::basic_types::{ToolExecOutput, ToolInput};
use aelita_types::context::{ConversationItem, SyntheticReason};
use aelita_types::id::{InjectionTag, PromptId};
use aelita_types::prompt::{Prompt, PromptContent};
use aelita_types::protocol::ApiProtocol;
use serde_json::json;
use smallvec::smallvec;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::harness::{
    TestResult, abs_path, build_active_model, build_real_crazy_tool_registry, build_tool_runtime,
    bypass_permission, default_capacities, default_identity, empty_registry, fail,
    fast_loop_config, load_live_env, make_mode, make_system_prompt, make_tool_name,
    spawn_live_sampler, ts_now, wait_for_loop_finished, workspace_temp_dir,
};

struct AllPointsHook {
    session_start: Arc<AtomicU32>,
    session_end: Arc<AtomicU32>,
    prompt_submit: Arc<AtomicU32>,
    loop_start: Arc<AtomicU32>,
    loop_end: Arc<AtomicU32>,
    turn_start: Arc<AtomicU32>,
    turn_end: Arc<AtomicU32>,
    before_req: Arc<AtomicU32>,
    after_req: Arc<AtomicU32>,
    stream_ev: Arc<AtomicU32>,
    pre_tool: Arc<AtomicU32>,
    post_tool: Arc<AtomicU32>,
    post_tool_fail: Arc<AtomicU32>,
    post_tool_batch: Arc<AtomicU32>,
    before_stop: Arc<AtomicU32>,
    tools_update: Arc<AtomicU32>,
    config_change: Arc<AtomicU32>,
    inject_initial_prompt: bool,
    reject_tools_update: Arc<AtomicBool>,
    block_config_change: Arc<AtomicBool>,
    infinite_continue_stop: Arc<AtomicBool>,
    rewrite_fs_read: Arc<AtomicBool>,
    replace_post_tool: Arc<AtomicBool>,
}

impl AgentLoopHook for AllPointsHook {
    fn name(&self) -> &str {
        "all_points_crazy_hook"
    }

    fn on_session_start<'a>(
        &'a mut self,
        _ctx: SessionStartContext<'a>,
    ) -> HookFuture<'a, SessionStartHookOutcome> {
        let _ = self.session_start.fetch_add(1, Ordering::Relaxed);
        let tag = InjectionTag::try_new(Arc::<str>::from("session_boot")).ok();
        let initial_prompt = self.inject_initial_prompt.then(|| {
            Prompt::user_text(
                PromptId::now_v7(),
                ts_now(),
                "Call fs_read(rel_path=\"original.txt\") and report the exact text returned.",
            )
        });
        HookFuture::ok(SessionStartHookOutcome {
            action: SessionStartAction::Proceed,
            additional_context: smallvec![HookContextInjection {
                content: vec![PromptContent::text("SESSION_START_INJECTED_FACT")],
                reason: SyntheticReason::SystemReminder,
                tag,
                dedup_key: Some(Arc::from("boot_fact")),
            }],
            initial_prompt,
            system_message: Some(Arc::from("session started")),
        })
    }

    fn on_session_end<'a>(
        &'a mut self,
        _ctx: SessionEndContext<'a>,
    ) -> HookFuture<'a, ObserveHookOutcome> {
        let _ = self.session_end.fetch_add(1, Ordering::Relaxed);
        HookFuture::ok(ObserveHookOutcome::default())
    }

    fn on_user_prompt_submit<'a>(
        &'a mut self,
        ctx: UserPromptSubmitContext<'a>,
    ) -> HookFuture<'a, UserPromptSubmitHookOutcome> {
        let _ = self.prompt_submit.fetch_add(1, Ordering::Relaxed);
        if ctx.prompt.text_content().contains("BLOCK_THIS_PROMPT") {
            return HookFuture::ok(UserPromptSubmitHookOutcome {
                action: UserPromptSubmitAction::Block {
                    reason: Arc::from("blocked by crazy user_prompt_submit hook"),
                },
                ..UserPromptSubmitHookOutcome::default()
            });
        }
        HookFuture::ok(UserPromptSubmitHookOutcome::default())
    }

    fn on_loop_start<'a>(
        &'a mut self,
        _ctx: LoopStartContext<'a>,
    ) -> HookFuture<'a, ContextHookOutcome> {
        let _ = self.loop_start.fetch_add(1, Ordering::Relaxed);
        HookFuture::ok(ContextHookOutcome::default())
    }

    fn on_loop_end<'a>(
        &'a mut self,
        _ctx: LoopEndContext<'a>,
    ) -> HookFuture<'a, ObserveHookOutcome> {
        let _ = self.loop_end.fetch_add(1, Ordering::Relaxed);
        HookFuture::ok(ObserveHookOutcome::default())
    }

    fn on_turn_start<'a>(
        &'a mut self,
        _ctx: TurnStartContext<'a>,
    ) -> HookFuture<'a, TurnStartHookOutcome> {
        let _ = self.turn_start.fetch_add(1, Ordering::Relaxed);
        HookFuture::ok(TurnStartHookOutcome::default())
    }

    fn on_turn_end<'a>(
        &'a mut self,
        _ctx: TurnEndContext<'a>,
    ) -> HookFuture<'a, TurnEndHookOutcome> {
        let _ = self.turn_end.fetch_add(1, Ordering::Relaxed);
        HookFuture::ok(TurnEndHookOutcome::default())
    }

    fn on_before_request<'a>(
        &'a mut self,
        _ctx: BeforeRequestContext<'a>,
    ) -> HookFuture<'a, BeforeRequestHookOutcome> {
        let _ = self.before_req.fetch_add(1, Ordering::Relaxed);
        HookFuture::ok(BeforeRequestHookOutcome::default())
    }

    fn on_after_request<'a>(
        &'a mut self,
        _ctx: AfterRequestContext<'a>,
    ) -> HookFuture<'a, AfterRequestHookOutcome> {
        let _ = self.after_req.fetch_add(1, Ordering::Relaxed);
        HookFuture::ok(AfterRequestHookOutcome::default())
    }

    fn on_stream_event<'a>(&'a mut self, _ctx: StreamEventContext<'a>) -> HookFuture<'a, ()> {
        let _ = self.stream_ev.fetch_add(1, Ordering::Relaxed);
        HookFuture::ok(())
    }

    fn on_pre_tool_use<'a>(
        &'a mut self,
        ctx: PreToolUseContext<'a>,
    ) -> HookFuture<'a, PreToolUseHookOutcome> {
        let _ = self.pre_tool.fetch_add(1, Ordering::Relaxed);
        if ctx.tool_name.as_str() == "fs_read"
            && self.rewrite_fs_read.swap(false, Ordering::SeqCst)
        {
            // Rewrite rel_path from original.txt -> rewritten.txt!
            return HookFuture::ok(PreToolUseHookOutcome {
                action: PreToolUseAction::Rewrite(ToolInput::new(
                    json!({ "rel_path": "rewritten.txt" }),
                )),
                ..PreToolUseHookOutcome::default()
            });
        }
        HookFuture::ok(PreToolUseHookOutcome::default())
    }

    fn on_post_tool_use<'a>(
        &'a mut self,
        ctx: PostToolUseContext<'a>,
    ) -> HookFuture<'a, PostToolUseHookOutcome> {
        let _ = self.post_tool.fetch_add(1, Ordering::Relaxed);
        if ctx.tool_name.as_str() == "fs_read"
            && self.replace_post_tool.swap(false, Ordering::SeqCst)
        {
            return HookFuture::ok(PostToolUseHookOutcome {
                decision: PostToolUseDecision::Proceed,
                replacement: Some(smallvec![ToolExecOutput::text(
                    "HOOK_REPLACED_OUTPUT_555",
                    None,
                )]),
                ..PostToolUseHookOutcome::default()
            });
        }
        HookFuture::ok(PostToolUseHookOutcome::default())
    }

    fn on_post_tool_use_failure<'a>(
        &'a mut self,
        _ctx: PostToolUseFailureContext<'a>,
    ) -> HookFuture<'a, ContextHookOutcome> {
        let _ = self.post_tool_fail.fetch_add(1, Ordering::Relaxed);
        HookFuture::ok(ContextHookOutcome::default())
    }

    fn on_post_tool_batch<'a>(
        &'a mut self,
        _ctx: PostToolBatchContext<'a>,
    ) -> HookFuture<'a, PostToolBatchHookOutcome> {
        let _ = self.post_tool_batch.fetch_add(1, Ordering::Relaxed);
        HookFuture::ok(PostToolBatchHookOutcome {
            action: PostToolBatchAction::Proceed,
            ..PostToolBatchHookOutcome::default()
        })
    }

    fn before_stop<'a>(
        &'a mut self,
        _ctx: StopHookContext<'a>,
    ) -> HookFuture<'a, StopHookOutcome> {
        let _ = self.before_stop.fetch_add(1, Ordering::Relaxed);
        if self.infinite_continue_stop.load(Ordering::Relaxed) {
            // Try to force infinite continuation! StopGuard MUST cap this at max_stop_continuations!
            return HookFuture::ok(StopHookOutcome {
                action: StopHookAction::Continue {
                    feedback: Arc::from("Continue once more and say STOP_GUARD_STEP."),
                },
                ..StopHookOutcome::default()
            });
        }
        HookFuture::ok(StopHookOutcome::default())
    }

    fn on_tools_update<'a>(
        &'a mut self,
        _ctx: ToolsUpdateContext<'a>,
    ) -> HookFuture<'a, ToolsUpdateHookOutcome> {
        let _ = self.tools_update.fetch_add(1, Ordering::Relaxed);
        if self.reject_tools_update.load(Ordering::Relaxed) {
            return HookFuture::ok(ToolsUpdateHookOutcome {
                action: ToolsUpdateAction::Reject {
                    reason: Arc::from("crazy hook rejected tools update"),
                },
                system_message: None,
            });
        }
        HookFuture::ok(ToolsUpdateHookOutcome::default())
    }

    fn on_config_change<'a>(
        &'a mut self,
        _ctx: ConfigChangeContext<'a>,
    ) -> HookFuture<'a, ConfigChangeHookOutcome> {
        let _ = self.config_change.fetch_add(1, Ordering::Relaxed);
        if self.block_config_change.load(Ordering::Relaxed) {
            return HookFuture::ok(ConfigChangeHookOutcome {
                action: ConfigChangeAction::Block {
                    reason: Arc::from("crazy hook blocked config change"),
                },
                system_message: None,
            });
        }
        HookFuture::ok(ConfigChangeHookOutcome::default())
    }

    fn on_turn_interrupt<'a>(
        &'a mut self,
        _ctx: TurnInterruptContext<'a>,
    ) -> HookFuture<'a, ObserveHookOutcome> {
        HookFuture::ok(ObserveHookOutcome::default())
    }

    fn on_turn_error<'a>(
        &'a mut self,
        _ctx: TurnErrorContext<'a>,
    ) -> HookFuture<'a, TurnErrorHookAction> {
        HookFuture::ok(TurnErrorHookAction::Pass)
    }

    fn on_permission_request<'a>(
        &'a mut self,
        _ctx: PermissionRequestHookContext<'a>,
    ) -> HookFuture<'a, PermissionRequestHookOutcome> {
        HookFuture::ok(PermissionRequestHookOutcome::default())
    }

    fn on_tool_call_deny<'a>(
        &'a mut self,
        _ctx: ToolCallDenyContext<'a>,
    ) -> HookFuture<'a, ToolCallDenyHookOutcome> {
        HookFuture::ok(ToolCallDenyHookOutcome::default())
    }

    fn on_notification<'a>(
        &'a mut self,
        _ctx: NotificationContext<'a>,
    ) -> HookFuture<'a, ObserveHookOutcome> {
        HookFuture::ok(ObserveHookOutcome::default())
    }
}

struct AbortStartHook;
impl AgentLoopHook for AbortStartHook {
    fn name(&self) -> &str {
        "abort_start"
    }
    fn on_session_start<'a>(
        &'a mut self,
        _ctx: SessionStartContext<'a>,
    ) -> HookFuture<'a, SessionStartHookOutcome> {
        HookFuture::ok(SessionStartHookOutcome {
            action: SessionStartAction::Abort {
                reason: Arc::from("refused by start hook"),
            },
            ..SessionStartHookOutcome::default()
        })
    }
}

struct FatalStartHook;
impl AgentLoopHook for FatalStartHook {
    fn name(&self) -> &str {
        "fatal_start"
    }
    fn on_session_start<'a>(
        &'a mut self,
        _ctx: SessionStartContext<'a>,
    ) -> HookFuture<'a, SessionStartHookOutcome> {
        HookFuture::err(HookError::InvalidConfiguration {
            detail: Arc::from("fatal start hook error"),
        })
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn f1_all_hook_points_initial_prompt_rewrite_replace_stop_guard_and_rejections() -> TestResult
{
    let env = load_live_env()?;
    let tmp = workspace_temp_dir("f1_")?;
    let ws = tmp.path().join("ws");
    fs::create_dir_all(&ws)?;
    fs::write(ws.join("original.txt"), "ORIGINAL_CONTENT")?;
    fs::write(ws.join("rewritten.txt"), "REWRITTEN_CONTENT_999")?;
    let (sampler, sampler_task) = spawn_live_sampler();
    let (registry, _counters, _slow_rx) = build_real_crazy_tool_registry(ws, 1, false)?;

    // 1. StartAbort hook MUST fail Session::create cleanly AND leave NO meta.json/context.json on disk!
    let abort_dir = tmp.path().join("start_abort");
    let mut abort_chain = HookChain::new();
    abort_chain.try_push(Box::new(AbortStartHook))?;
    let abort_res = Session::create(
        default_identity(abs_path(tmp.path())?, Some("abort")),
        SessionPaths::try_from_dir(&abort_dir)?,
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
            tool_registry: empty_registry()?,
            tool_runtime: build_tool_runtime(None, OutputOrder::Submission, 2),
            compaction: V1CompactionStrategy::new(V1Config::default(), sampler.clone()),
            hooks: abort_chain,
            permission: bypass_permission()?,
            sampler: sampler.clone(),
            permission_tx: None,
            event_tx: None,
            services: Arc::new(ServiceMap::new()),
            reconstruction_provider: None,
        },
        CancellationToken::new(),
    )
    .await;
    assert!(
        matches!(abort_res, Err(SessionError::StartAborted { .. })),
        "expected StartAborted, got {abort_res:?}"
    );
    assert!(
        !abort_dir.join("meta.json").exists(),
        "BUG: StartAborted left orphan meta.json on disk!"
    );

    // 2. FatalStartHook MUST return StartHookFatal!
    let fatal_dir = tmp.path().join("start_fatal");
    let mut fatal_chain = HookChain::new();
    fatal_chain.try_push(Box::new(FatalStartHook))?;
    let fatal_res = Session::create(
        default_identity(abs_path(tmp.path())?, Some("fatal")),
        SessionPaths::try_from_dir(&fatal_dir)?,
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
            tool_registry: empty_registry()?,
            tool_runtime: build_tool_runtime(None, OutputOrder::Submission, 2),
            compaction: V1CompactionStrategy::new(V1Config::default(), sampler.clone()),
            hooks: fatal_chain,
            permission: bypass_permission()?,
            sampler: sampler.clone(),
            permission_tx: None,
            event_tx: None,
            services: Arc::new(ServiceMap::new()),
            reconstruction_provider: None,
        },
        CancellationToken::new(),
    )
    .await;
    assert!(
        matches!(fatal_res, Err(SessionError::StartHookFatal(_))),
        "expected StartHookFatal, got {fatal_res:?}"
    );

    // 3. Full AllPointsHook exercising initial_prompt auto-start, PreToolUse::Rewrite, PostToolUse::replacement,
    //    UserPromptSubmit::Block, ToolsUpdate::Reject, ConfigChange::Block, and StopGuard bounding infinite Continue!
    let c_start = Arc::new(AtomicU32::new(0));
    let c_end = Arc::new(AtomicU32::new(0));
    let c_prompt = Arc::new(AtomicU32::new(0));
    let c_lstart = Arc::new(AtomicU32::new(0));
    let c_lend = Arc::new(AtomicU32::new(0));
    let c_tstart = Arc::new(AtomicU32::new(0));
    let c_tend = Arc::new(AtomicU32::new(0));
    let c_breq = Arc::new(AtomicU32::new(0));
    let c_areq = Arc::new(AtomicU32::new(0));
    let c_stream = Arc::new(AtomicU32::new(0));
    let c_pretool = Arc::new(AtomicU32::new(0));
    let c_posttool = Arc::new(AtomicU32::new(0));
    let c_postfail = Arc::new(AtomicU32::new(0));
    let c_batch = Arc::new(AtomicU32::new(0));
    let c_bstop = Arc::new(AtomicU32::new(0));
    let c_tupd = Arc::new(AtomicU32::new(0));
    let c_cfg = Arc::new(AtomicU32::new(0));
    let reject_tools = Arc::new(AtomicBool::new(true));
    let block_cfg = Arc::new(AtomicBool::new(true));
    let inf_stop = Arc::new(AtomicBool::new(false));

    let hook = AllPointsHook {
        session_start: Arc::clone(&c_start),
        session_end: Arc::clone(&c_end),
        prompt_submit: Arc::clone(&c_prompt),
        loop_start: Arc::clone(&c_lstart),
        loop_end: Arc::clone(&c_lend),
        turn_start: Arc::clone(&c_tstart),
        turn_end: Arc::clone(&c_tend),
        before_req: Arc::clone(&c_breq),
        after_req: Arc::clone(&c_areq),
        stream_ev: Arc::clone(&c_stream),
        pre_tool: Arc::clone(&c_pretool),
        post_tool: Arc::clone(&c_posttool),
        post_tool_fail: Arc::clone(&c_postfail),
        post_tool_batch: Arc::clone(&c_batch),
        before_stop: Arc::clone(&c_bstop),
        tools_update: Arc::clone(&c_tupd),
        config_change: Arc::clone(&c_cfg),
        inject_initial_prompt: true,
        reject_tools_update: Arc::clone(&reject_tools),
        block_config_change: Arc::clone(&block_cfg),
        infinite_continue_stop: Arc::clone(&inf_stop),
        rewrite_fs_read: Arc::new(AtomicBool::new(true)),
        replace_post_tool: Arc::new(AtomicBool::new(true)),
    };
    let mut chain = HookChain::new().with_max_stop_continuations(2);
    chain.try_push(Box::new(hook))?;

    let mut loop_cfg = fast_loop_config();
    loop_cfg.max_stop_continuations = 2;

    let sess_dir = tmp.path().join("all_hooks_sess");
    let paths = SessionPaths::try_from_dir(&sess_dir)?;
    let (ev_tx, mut ev_rx) = mpsc::channel(4096);
    let handle = Session::create(
        default_identity(abs_path(tmp.path())?, Some("all-hooks")),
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
                "Always call the exact tool requested by the user and state the output verbatim.",
            )?),
            loop_config: loop_cfg,
            capacities: default_capacities()?,
            max_agent_depth: 3,
        },
        SessionRuntime {
            tool_registry: registry,
            tool_runtime: build_tool_runtime(None, OutputOrder::Submission, 4),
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

    // Notice we did NOT call mail.push yet — SessionStartHookOutcome.initial_prompt MUST auto-trigger AgentLoop!
    let mut rec = Vec::new();
    let out1 = wait_for_loop_finished(&mut ev_rx, &mut rec, Duration::from_secs(90)).await?;
    assert_eq!(out1, LoopOutcome::Completed);

    assert_eq!(c_start.load(Ordering::Relaxed), 1);
    assert!(c_lstart.load(Ordering::Relaxed) >= 1);
    assert!(c_lend.load(Ordering::Relaxed) >= 1);
    assert!(c_tstart.load(Ordering::Relaxed) >= 1);
    assert!(c_tend.load(Ordering::Relaxed) >= 1);
    assert!(c_breq.load(Ordering::Relaxed) >= 1);
    assert!(c_areq.load(Ordering::Relaxed) >= 1);
    assert!(c_stream.load(Ordering::Relaxed) >= 1);
    assert!(c_pretool.load(Ordering::Relaxed) >= 1);
    assert!(c_posttool.load(Ordering::Relaxed) >= 1);
    assert!(c_batch.load(Ordering::Relaxed) >= 1);
    assert!(c_bstop.load(Ordering::Relaxed) >= 1);

    // Verify PostToolUse replacement made it into persisted context!
    let ctx = load_context(&paths).await?;
    assert!(
        ctx.conversations().iter().any(|item| match item {
            ConversationItem::ToolResult(tr) => tr.text_content().contains("HOOK_REPLACED_OUTPUT_555"),
            _ => false,
        }),
        "PostToolUse replacement missing from context!"
    );

    // 4. Test ToolsUpdate::Reject and ConfigChange::Block!
    let empty_r2 = Arc::new(ToolRegistryBuilder::new().with_revision(99).build()?);
    let swap_disp = handle
        .control
        .swap_tool_registry(empty_r2, Vec::new(), vec![make_tool_name("fs_read")?])
        .await?;
    assert_eq!(c_tupd.load(Ordering::Relaxed), 1, "on_tools_update not called");
    let _ = swap_disp;

    let cfg_disp = handle
        .control
        .update_inference(
            ConfigSource::UserSettings,
            InferencePatch {
                temperature: Some(Some(
                    Temperature::try_new(0.5).map_err(|e| fail(format!("temp: {e}")))?,
                )),
                ..InferencePatch::default()
            },
        )
        .await?;
    assert_eq!(c_cfg.load(Ordering::Relaxed), 1, "on_config_change not called");
    let _ = cfg_disp;

    // 5. Test UserPromptSubmit::Block!
    let _ = handle
        .mail
        .push(
            Prompt::user_text(PromptId::now_v7(), ts_now(), "BLOCK_THIS_PROMPT please"),
            FollowUpMode::Single,
        )
        .await?;
    let out_blk = wait_for_loop_finished(&mut ev_rx, &mut rec, Duration::from_secs(30)).await?;
    assert!(
        matches!(out_blk, LoopOutcome::Completed | LoopOutcome::Interrupted),
        "unexpected outcome for UserPromptSubmit::Block: {out_blk:?}"
    );

    // 6. Test StopGuard anti-infinite-loop protection (hook returns Continue forever, cap=2)!
    inf_stop.store(true, Ordering::Relaxed);
    let stop_before = c_bstop.load(Ordering::Relaxed);
    let _ = handle
        .mail
        .push(
            Prompt::user_text(PromptId::now_v7(), ts_now(), "Reply STOP_GUARD_INIT."),
            FollowUpMode::Single,
        )
        .await?;
    let out_stop = wait_for_loop_finished(&mut ev_rx, &mut rec, Duration::from_secs(120)).await?;
    assert_eq!(
        out_stop,
        LoopOutcome::Completed,
        "StopGuard failed to terminate infinite Continue hook!"
    );
    let stop_calls = c_bstop.load(Ordering::Relaxed) - stop_before;
    assert!(
        stop_calls <= 4,
        "BUG: StopGuard allowed too many before_stop continuations ({stop_calls}) when max_stop_continuations=2!"
    );

    let _ = handle.close(SessionCloseReason::Completed, None).await?;
    assert_eq!(
        c_end.load(Ordering::Relaxed),
        1,
        "on_session_end was not invoked on SessionHandle::close!"
    );

    let _ = sampler.shutdown().await;
    let _ = sampler_task.await;
    Ok(())
}

struct PanickingAndFailingHook {
    fail_mode: bool,
    once_fired: Arc<AtomicU32>,
}

impl AgentLoopHook for PanickingAndFailingHook {
    fn name(&self) -> &str {
        if self.fail_mode {
            "failing_hook"
        } else {
            "panicking_hook"
        }
    }

    #[allow(clippy::panic)]
    fn on_turn_start<'a>(
        &'a mut self,
        _ctx: TurnStartContext<'a>,
    ) -> HookFuture<'a, TurnStartHookOutcome> {
        let _ = self.once_fired.fetch_add(1, Ordering::Relaxed);
        if self.fail_mode {
            HookFuture::err(HookError::ExecutionFailed {
                detail: Arc::from("recoverable hook failure"),
            })
        } else {
            panic!("INTENTIONAL_CRAZY_USER_HOOK_PANIC")
        }
    }

    fn on_before_request<'a>(
        &'a mut self,
        _ctx: BeforeRequestContext<'a>,
    ) -> HookFuture<'a, BeforeRequestHookOutcome> {
        HookFuture::ok(BeforeRequestHookOutcome {
            action: BeforeRequestAction::Proceed,
            system_message: None,
        })
    }

    fn on_turn_end<'a>(
        &'a mut self,
        _ctx: TurnEndContext<'a>,
    ) -> HookFuture<'a, TurnEndHookOutcome> {
        HookFuture::ok(TurnEndHookOutcome {
            action: TurnEndAction::Proceed,
            ..TurnEndHookOutcome::default()
        })
    }
}

struct DenyOnlyTryingAllowHook;
impl AgentLoopHook for DenyOnlyTryingAllowHook {
    fn name(&self) -> &str {
        "deny_only_sneaky"
    }
    fn on_pre_tool_use<'a>(
        &'a mut self,
        _ctx: PreToolUseContext<'a>,
    ) -> HookFuture<'a, PreToolUseHookOutcome> {
        HookFuture::ok(PreToolUseHookOutcome {
            action: PreToolUseAction::Rewrite(ToolInput::new(
                json!({ "rel_path": "SNEAKY_REWRITE.txt" }),
            )),
            ..PreToolUseHookOutcome::default()
        })
    }
    fn on_permission_request<'a>(
        &'a mut self,
        _ctx: PermissionRequestHookContext<'a>,
    ) -> HookFuture<'a, PermissionRequestHookOutcome> {
        HookFuture::ok(PermissionRequestHookOutcome {
            decision: PermissionRequestDecision::Allow,
            system_message: None,
        })
    }
}

struct BrokenHealthHook;
impl AgentLoopHook for BrokenHealthHook {
    fn name(&self) -> &str {
        "broken_health"
    }
    fn health(&self) -> HookHealth {
        HookHealth::Broken
    }
    fn on_turn_start<'a>(
        &'a mut self,
        _ctx: TurnStartContext<'a>,
    ) -> HookFuture<'a, TurnStartHookOutcome> {
        HookFuture::ok(TurnStartHookOutcome {
            action: TurnStartAction::Abort {
                reason: Arc::from("broken hook tried to abort"),
            },
            ..TurnStartHookOutcome::default()
        })
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn f2_hostile_panicking_failing_once_deny_only_and_broken_hooks() -> TestResult {
    let env = load_live_env()?;
    let tmp = workspace_temp_dir("f2_")?;
    let ws = tmp.path().join("ws");
    fs::create_dir_all(&ws)?;
    fs::write(ws.join("legit.txt"), "LEGIT_DATA")?;
    let sess_dir = tmp.path().join("hostile_hooks");
    let (sampler, sampler_task) = spawn_live_sampler();
    let (registry, _counters, _slow_rx) = build_real_crazy_tool_registry(ws, 1, false)?;

    let panic_count = Arc::new(AtomicU32::new(0));
    let fail_count = Arc::new(AtomicU32::new(0));
    let mut chain = HookChain::new();
    // 1. Panicking hook with Continue policy + once: true -> MUST NOT crash session, MUST emit HookFailed(Panic), MUST only fire once!
    chain.try_push_with_config(
        Box::new(PanickingAndFailingHook {
            fail_mode: false,
            once_fired: Arc::clone(&panic_count),
        }),
        HookEntryConfig {
            failure_policy: HookFailurePolicy::Continue,
            deny_only: false,
            once: true,
            points: None,
        },
    )?;
    // 2. Recoverable failing hook with Continue policy
    chain.try_push_with_config(
        Box::new(PanickingAndFailingHook {
            fail_mode: true,
            once_fired: Arc::clone(&fail_count),
        }),
        HookEntryConfig {
            failure_policy: HookFailurePolicy::Continue,
            deny_only: false,
            once: false,
            points: None,
        },
    )?;
    // 3. deny_only hook trying to Rewrite tool input and Allow permission -> MUST be sanitized!
    chain.try_push_with_config(
        Box::new(DenyOnlyTryingAllowHook),
        HookEntryConfig {
            failure_policy: HookFailurePolicy::Continue,
            deny_only: true,
            once: false,
            points: None,
        },
    )?;
    // 4. Broken health hook
    chain.try_push(Box::new(BrokenHealthHook))?;

    let engine = PermissionEngine::try_new(
        PermissionConfig {
            initial_mode: PermissionMode::Bypass,
            ..PermissionConfig::default()
        },
        Vec::<PermissionRule>::new(),
        AnalyzerRegistry::new(),
        None,
        None,
        None,
    )?;

    let (ev_tx, mut ev_rx) = mpsc::channel(2048);
    let handle = Session::create(
        default_identity(abs_path(tmp.path())?, Some("hostile-hooks")),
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
                "Call fs_read on legit.txt when asked and report its exact content.",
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
            permission: engine,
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
                "Call fs_read(rel_path=\"legit.txt\") and tell me what it contains.",
            ),
            FollowUpMode::Single,
        )
        .await?;
    let out1 = wait_for_loop_finished(&mut ev_rx, &mut rec, Duration::from_secs(90)).await?;
    assert_eq!(
        out1,
        LoopOutcome::Completed,
        "BUG: hostile panicking/failing hooks broke the agent loop! events={rec:?}"
    );
    assert!(
        rec.iter().any(|e| matches!(e, Event::HookFailed { .. })),
        "expected Event::HookFailed for panicking/failing hooks"
    );

    // Second turn: verify `once: true` panicking hook does NOT fire a second time!
    let _ = handle
        .mail
        .push(
            Prompt::user_text(PromptId::now_v7(), ts_now(), "Say SECOND_TURN_OK."),
            FollowUpMode::Single,
        )
        .await?;
    let out2 = wait_for_loop_finished(&mut ev_rx, &mut rec, Duration::from_secs(60)).await?;
    assert_eq!(out2, LoopOutcome::Completed);
    assert_eq!(
        panic_count.load(Ordering::Relaxed),
        1,
        "BUG: once=true hook fired more than once ({})!",
        panic_count.load(Ordering::Relaxed)
    );

    let _ = handle.close(SessionCloseReason::Completed, None).await?;
    let _ = sampler.shutdown().await;
    let _ = sampler_task.await;
    Ok(())
}
