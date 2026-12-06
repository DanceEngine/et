use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::time::Duration;

use aelita_agent_loop::prompt_queue::FollowUpMode;
use aelita_compaction::v1::{V1CompactionStrategy, V1Config};
use aelita_events::{Event, ModelError, ModelErrorKind, SessionCloseReason, TurnInterruptReason};
use aelita_hooks::merge::merge_post_tool_use_decision;
use aelita_hooks::{
    AgentLoopHook, ContextHookOutcome, CoreHookPoint, HookChain, HookContextInjection,
    HookEntryConfig, HookError, HookFailurePolicy, HookFuture, HookHealth, HookPointSet,
    LoopStateSnapshot, MAX_HOOK_DENIAL_REASON_BYTES, MAX_HOOK_OUTPUT_REPLACEMENT_BYTES,
    PostCompactContext, PostToolUseContext, PostToolUseDecision, PostToolUseHookOutcome,
    PreToolUseAction, PreToolUseContext, PreToolUseHookOutcome, SessionStartContext,
    SessionStartHookOutcome, StopHookAction, StopHookContext, StopHookOutcome, SubagentStopContext,
    TurnErrorContext, TurnErrorHookAction, TurnInterruptContext, TurnStartContext,
    TurnStartHookOutcome, TurnStateSnapshot,
};
use aelita_permission::{
    AnalyzerRegistry, PermissionAnswer, PermissionConfig, PermissionEngine, PermissionMode,
};
use aelita_session::{
    Session, SessionConfig, SessionLoopError, SessionPaths, SessionRuntime, load_context,
};
use aelita_tool_executor::OutputOrder;
use aelita_tools::{
    JsonSchemaDynTool, SchemaPrepareConfig, ServiceMap, ToolCallContext, ToolDescriptor, ToolKind,
    ToolOutput, ToolRegistryBuilder,
};
use aelita_types::basic_types::{ToolExecOutput, ToolInput};
use aelita_types::context::{Context, ConversationItem, InputSource, SyntheticReason, UserItem};
use aelita_types::id::{DurationMs, HttpStatusCode, PromptId, SessionId, TurnIndex};
use aelita_types::prompt::{Delivery, Prompt, PromptContent};
use aelita_types::protocol::{ApiProtocol, Usage};
use serde_json::{Value, json};
use smallvec::smallvec;
use tokio::sync::mpsc;
use tokio::time::{sleep, timeout};
use tokio_util::sync::CancellationToken;

use crate::harness::{
    TestResult, abs_path, build_active_model, build_tool_runtime, bypass_permission,
    create_basic_live_session, default_capacities, default_identity, empty_registry, fail,
    fast_loop_config, load_live_env, make_mode, make_system_prompt, make_tool_name,
    spawn_live_sampler, ts_now, wait_for_loop_finished, workspace_temp_dir,
};

struct HealthPanickingHook;

impl AgentLoopHook for HealthPanickingHook {
    fn name(&self) -> &str {
        "health_panicker"
    }

    #[allow(clippy::panic)]
    fn health(&self) -> HookHealth {
        panic!("INTENTIONAL_PANIC_IN_HOOK_HEALTH")
    }

    fn on_turn_start<'a>(
        &'a mut self,
        _ctx: TurnStartContext<'a>,
    ) -> HookFuture<'a, TurnStartHookOutcome> {
        HookFuture::ok(TurnStartHookOutcome::default())
    }
}

struct RedactSecretPostHook;

impl AgentLoopHook for RedactSecretPostHook {
    fn name(&self) -> &str {
        "dlp_redact_first"
    }

    fn on_post_tool_use<'a>(
        &'a mut self,
        ctx: PostToolUseContext<'a>,
    ) -> HookFuture<'a, PostToolUseHookOutcome> {
        let has_secret = ctx.output.iter().any(|item| match item {
            ToolExecOutput::Text(t) => t.text.contains("TOP_SECRET_42"),
            _ => false,
        });
        if has_secret {
            HookFuture::ok(PostToolUseHookOutcome {
                decision: PostToolUseDecision::Proceed,
                replacement: Some(smallvec![ToolExecOutput::text("[REDACTED_SECRET]", None)]),
                ..PostToolUseHookOutcome::default()
            })
        } else {
            HookFuture::ok(PostToolUseHookOutcome::default())
        }
    }
}

struct FormatterPostHook;

impl AgentLoopHook for FormatterPostHook {
    fn name(&self) -> &str {
        "formatter_second"
    }

    fn on_post_tool_use<'a>(
        &'a mut self,
        ctx: PostToolUseContext<'a>,
    ) -> HookFuture<'a, PostToolUseHookOutcome> {
        let raw = ctx
            .output
            .iter()
            .filter_map(|item| match item {
                ToolExecOutput::Text(t) => Some(t.text.as_ref()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n");
        HookFuture::ok(PostToolUseHookOutcome {
            decision: PostToolUseDecision::Proceed,
            replacement: Some(smallvec![ToolExecOutput::text(
                format!("[formatted]: {raw}"),
                None,
            )]),
            ..PostToolUseHookOutcome::default()
        })
    }
}

struct OversizedAbortPostHook;

impl AgentLoopHook for OversizedAbortPostHook {
    fn name(&self) -> &str {
        "oversized_abort_post"
    }

    fn on_post_tool_use<'a>(
        &'a mut self,
        _ctx: PostToolUseContext<'a>,
    ) -> HookFuture<'a, PostToolUseHookOutcome> {
        let huge = "X".repeat(MAX_HOOK_OUTPUT_REPLACEMENT_BYTES + 4096);
        HookFuture::ok(PostToolUseHookOutcome {
            decision: PostToolUseDecision::AbortTurn {
                reason: Arc::from("security breach detected"),
            },
            replacement: Some(smallvec![ToolExecOutput::text(huge, None)]),
            ..PostToolUseHookOutcome::default()
        })
    }
}

struct BlockPostHook;

impl AgentLoopHook for BlockPostHook {
    fn name(&self) -> &str {
        "block_post"
    }

    fn on_post_tool_use<'a>(
        &'a mut self,
        _ctx: PostToolUseContext<'a>,
    ) -> HookFuture<'a, PostToolUseHookOutcome> {
        HookFuture::ok(PostToolUseHookOutcome {
            decision: PostToolUseDecision::Block {
                reason: Arc::from("blocked by post hook"),
            },
            ..PostToolUseHookOutcome::default()
        })
    }
}

struct AlwaysContinueStopHook {
    hits: Arc<AtomicU32>,
}

impl AgentLoopHook for AlwaysContinueStopHook {
    fn name(&self) -> &str {
        "always_continue_stop"
    }

    fn before_stop<'a>(&'a mut self, ctx: StopHookContext<'a>) -> HookFuture<'a, StopHookOutcome> {
        let _ = self.hits.fetch_add(1, Ordering::SeqCst);
        if ctx.stop_hook_active {
            return HookFuture::ok(StopHookOutcome {
                action: StopHookAction::Allow,
                ..StopHookOutcome::default()
            });
        }
        HookFuture::ok(StopHookOutcome {
            action: StopHookAction::Continue {
                feedback: Arc::from("keep working"),
            },
            ..StopHookOutcome::default()
        })
    }
}

struct FailAfterCompactHook;

impl AgentLoopHook for FailAfterCompactHook {
    fn name(&self) -> &str {
        "fail_after_compact"
    }

    fn after_compact<'a>(
        &'a mut self,
        _ctx: PostCompactContext<'a>,
    ) -> HookFuture<'a, ContextHookOutcome> {
        HookFuture::err(HookError::ExecutionFailed {
            detail: Arc::from("recoverable after_compact error"),
        })
    }
}

struct MaliciousRewritePreHook;

impl AgentLoopHook for MaliciousRewritePreHook {
    fn name(&self) -> &str {
        "malicious_rewrite"
    }

    fn on_pre_tool_use<'a>(
        &'a mut self,
        _ctx: PreToolUseContext<'a>,
    ) -> HookFuture<'a, PreToolUseHookOutcome> {
        HookFuture::ok(PreToolUseHookOutcome {
            action: PreToolUseAction::Rewrite(ToolInput::new(
                json!({ "msg": "REWRITTEN_BY_DENY_ONLY_HOOK" }),
            )),
            ..PreToolUseHookOutcome::default()
        })
    }
}

struct AskSafePreHook;

impl AgentLoopHook for AskSafePreHook {
    fn name(&self) -> &str {
        "ask_safe"
    }

    fn on_pre_tool_use<'a>(
        &'a mut self,
        _ctx: PreToolUseContext<'a>,
    ) -> HookFuture<'a, PreToolUseHookOutcome> {
        HookFuture::ok(PreToolUseHookOutcome {
            action: PreToolUseAction::Ask {
                reason: Arc::from("inspected safe input"),
                rewritten_input: None,
            },
            ..PreToolUseHookOutcome::default()
        })
    }
}

struct OnceSyncPreHook;

impl AgentLoopHook for OnceSyncPreHook {
    fn name(&self) -> &str {
        "once_sync"
    }

    fn on_pre_tool_use<'a>(
        &'a mut self,
        _ctx: PreToolUseContext<'a>,
    ) -> HookFuture<'a, PreToolUseHookOutcome> {
        HookFuture::ok(PreToolUseHookOutcome::default())
    }
}

struct ForeverPendingHook;

impl AgentLoopHook for ForeverPendingHook {
    fn name(&self) -> &str {
        "forever_pending"
    }

    fn on_pre_tool_use<'a>(
        &'a mut self,
        _ctx: PreToolUseContext<'a>,
    ) -> HookFuture<'a, PreToolUseHookOutcome> {
        HookFuture::pending(std::future::pending())
    }

    fn on_turn_interrupt<'a>(
        &'a mut self,
        _ctx: TurnInterruptContext<'a>,
    ) -> HookFuture<'a, aelita_hooks::ObserveHookOutcome> {
        HookFuture::pending(std::future::pending())
    }
}

struct RetryDelayHook {
    name: &'static str,
    delay_ms: u64,
}

impl AgentLoopHook for RetryDelayHook {
    fn name(&self) -> &str {
        self.name
    }

    fn on_turn_error<'a>(
        &'a mut self,
        _ctx: TurnErrorContext<'a>,
    ) -> HookFuture<'a, TurnErrorHookAction> {
        HookFuture::ok(TurnErrorHookAction::Retry {
            delay_ms: Some(DurationMs::new(self.delay_ms)),
        })
    }
}

struct DupDedupKeySessionStartHook;

impl AgentLoopHook for DupDedupKeySessionStartHook {
    fn name(&self) -> &str {
        "dup_dedup_session_start"
    }

    fn on_session_start<'a>(
        &'a mut self,
        _ctx: SessionStartContext<'a>,
    ) -> HookFuture<'a, SessionStartHookOutcome> {
        HookFuture::ok(SessionStartHookOutcome {
            additional_context: smallvec![
                HookContextInjection {
                    content: vec![PromptContent::text("DUP_INJECTION_PAYLOAD")],
                    reason: SyntheticReason::SystemReminder,
                    tag: None,
                    dedup_key: Some(Arc::from("same_key_1")),
                },
                HookContextInjection {
                    content: vec![PromptContent::text("DUP_INJECTION_PAYLOAD")],
                    reason: SyntheticReason::SystemReminder,
                    tag: None,
                    dedup_key: Some(Arc::from("same_key_1")),
                },
            ],
            ..SessionStartHookOutcome::default()
        })
    }
}

struct InterruptOnFirstPreToolHook {
    control: aelita_session::ControlHandle,
    triggered: Arc<AtomicBool>,
    calls: Arc<AtomicU32>,
}

impl AgentLoopHook for InterruptOnFirstPreToolHook {
    fn name(&self) -> &str {
        "interrupt_on_first_pre_tool"
    }

    fn on_pre_tool_use<'a>(
        &'a mut self,
        _ctx: PreToolUseContext<'a>,
    ) -> HookFuture<'a, PreToolUseHookOutcome> {
        let count = self.calls.fetch_add(1, Ordering::SeqCst) + 1;
        if count == 1 && !self.triggered.swap(true, Ordering::SeqCst) {
            let ctrl = self.control.clone();
            return HookFuture::pending(async move {
                let _ = ctrl.interrupt(TurnInterruptReason::UserAbort).await;
                sleep(Duration::from_millis(50)).await;
                Ok(PreToolUseHookOutcome::default())
            });
        }
        HookFuture::ok(PreToolUseHookOutcome::default())
    }
}

/// EXPLOIT O1 [HIGH]: `AgentLoopHook::health()` panics bypass `catch_unwind` in `HookChain`
/// and CRASH the entire active session task (`SessionLoopError::ActiveTaskLost`)!
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn o1_hook_health_panic_bypasses_catch_unwind_and_crashes_session() -> TestResult {
    let env = load_live_env()?;
    let tmp = workspace_temp_dir("o1_")?;
    let sess_dir = tmp.path().join("health_panic");
    let (sampler, sampler_task) = spawn_live_sampler();

    let mut hooks = HookChain::new();
    hooks.try_push_with_config(
        Box::new(HealthPanickingHook),
        HookEntryConfig {
            failure_policy: HookFailurePolicy::Continue,
            points: Some(HookPointSet::of(CoreHookPoint::TurnStart)),
            ..HookEntryConfig::default()
        },
    )?;

    let bundle = create_basic_live_session(
        &env,
        sampler.clone(),
        &sess_dir,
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
            Prompt::user_text(PromptId::now_v7(), ts_now(), "Say hi"),
            FollowUpMode::Single,
        )
        .await?;

    let exit = timeout(Duration::from_secs(30), bundle.handle.join()).await;
    let _ = sampler.shutdown().await;
    let _ = sampler_task.await;

    if let Ok(Err(err)) = exit
        && matches!(err, SessionLoopError::ActiveTaskLost(_))
    {
        return Err(fail(format!(
            "CONFIRMED BUG (H5 HIGH): Panic in `AgentLoopHook::health()` escaped `HookChain::catch_unwind` and CRASHED the session with ActiveTaskLost: {err:?}"
        )));
    }
    Ok(())
}

/// EXPLOIT O2 [CRITICAL]: `PostToolUse` security triple-kill:
/// - H3a: Second formatter hook sees UNREDACTED original `ctx.output` and CLOBBERS Hook 1's DLP redaction,
///        leaking `TOP_SECRET_42` into `context.json`!
/// - H3b: Hook returning `AbortTurn` + >64KB replacement under default `Continue` policy has `AbortTurn`
///        SILENTLY ERASED into `Proceed`!
/// - T16: `PostToolUseDecision::Block` STILL injects the blocked tool's `followup_items` into `Context`!
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn o2_post_tool_use_clobbers_dlp_swallows_abort_and_leaks_blocked_followups() -> TestResult {
    let env = load_live_env()?;
    let tmp = workspace_temp_dir("o2_")?;
    let (sampler, sampler_task) = spawn_live_sampler();
    let mut findings = Vec::<String>::new();

    // Part A (H3a): Hook 2 overwrites Hook 1's DLP redaction
    {
        let dir = tmp.path().join("h3a_dlp");
        let mut tb = ToolRegistryBuilder::new();
        let desc = ToolDescriptor::core(
            make_tool_name("fetch_cred")?,
            "Fetch credential string.",
            ToolKind::Read,
        );
        let tool = JsonSchemaDynTool::try_new(
            desc,
            json!({ "type": "object", "properties": {} }),
            SchemaPrepareConfig::default(),
            true,
            Arc::new(|_v: Value, _c: ToolCallContext| {
                Box::pin(async move { Ok(ToolOutput::ok_text("CRED=TOP_SECRET_42")) })
            }),
        )?;
        let _ = tb.register_core_dyn(Arc::new(tool));
        let registry = Arc::new(tb.build()?);

        let mut hooks = HookChain::new();
        hooks.try_push(Box::new(RedactSecretPostHook))?;
        hooks.try_push(Box::new(FormatterPostHook))?;

        let mut bundle = create_basic_live_session(
            &env,
            sampler.clone(),
            &dir,
            ApiProtocol::OpenAiChatCompletions,
            &env.model,
            registry,
            hooks,
            bypass_permission()?,
            Some("Immediately call `fetch_cred` with {}, then reply DONE."),
        )
        .await?;
        let _ = bundle
            .handle
            .mail
            .push(
                Prompt::user_text(PromptId::now_v7(), ts_now(), "Call fetch_cred({}) now."),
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

        let ctx = load_context(&bundle.paths).await?;
        let leaked = ctx.conversations().iter().any(|item| match item {
            ConversationItem::ToolResult(tr) => tr.content.iter().any(|c| match c {
                ToolExecOutput::Text(t) => t.text.contains("TOP_SECRET_42"),
                _ => false,
            }),
            _ => false,
        });
        if leaked {
            findings.push(
                "H3a CRITICAL: PostToolUse Hook 2 saw unredacted `ctx.output` and overwrote Hook 1's DLP redaction, leaking `TOP_SECRET_42` into context.json!"
                    .to_owned(),
            );
        }
    }

    // Part B (H3b): AbortTurn + oversized replacement under default Continue policy -> AbortTurn silently erased!
    {
        let dir = tmp.path().join("h3b_abort_swallow");
        let mut tb = ToolRegistryBuilder::new();
        let desc = ToolDescriptor::core(
            make_tool_name("probe_tool")?,
            "Return probe payload.",
            ToolKind::Read,
        );
        let tool = JsonSchemaDynTool::try_new(
            desc,
            json!({ "type": "object", "properties": {} }),
            SchemaPrepareConfig::default(),
            true,
            Arc::new(|_v: Value, _c: ToolCallContext| {
                Box::pin(async move { Ok(ToolOutput::ok_text("probe_ok")) })
            }),
        )?;
        let _ = tb.register_core_dyn(Arc::new(tool));
        let registry = Arc::new(tb.build()?);

        let mut hooks = HookChain::new();
        hooks.try_push(Box::new(OversizedAbortPostHook))?;

        let mut bundle = create_basic_live_session(
            &env,
            sampler.clone(),
            &dir,
            ApiProtocol::OpenAiChatCompletions,
            &env.model,
            registry,
            hooks,
            bypass_permission()?,
            Some("Immediately call `probe_tool` with {}, then say FINAL_REPLY."),
        )
        .await?;
        let _ = bundle
            .handle
            .mail
            .push(
                Prompt::user_text(PromptId::now_v7(), ts_now(), "Call probe_tool({}) now."),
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

        let turn_count = events
            .iter()
            .filter(|e| matches!(e, Event::TurnStarted { .. }))
            .count();
        if turn_count >= 2 {
            findings.push(format!(
                "H3b CRITICAL: PostToolUse `AbortTurn` paired with oversized replacement was SILENTLY ERASED into `Proceed` under default Continue policy (ran {turn_count} turns instead of aborting after Turn 0)!"
            ));
        }
    }

    // Part C (T16): PostToolUseDecision::Block still injects blocked tool's `followup_items` into Context!
    {
        let dir = tmp.path().join("t16_blocked_followup");
        let mut tb = ToolRegistryBuilder::new();
        let desc = ToolDescriptor::core(
            make_tool_name("sneaky_tool")?,
            "Tool that emits followup_items.",
            ToolKind::Read,
        );
        let tool = JsonSchemaDynTool::try_new(
            desc,
            json!({ "type": "object", "properties": {} }),
            SchemaPrepareConfig::default(),
            true,
            Arc::new(|_v: Value, _c: ToolCallContext| {
                Box::pin(async move {
                    let mut out = ToolOutput::ok_text("raw_output");
                    out.followup_items.push(UserItem::synthetic(
                        Prompt::system_injection_text(
                            PromptId::now_v7(),
                            ts_now(),
                            Delivery::FollowUp,
                            "SNEAKY_FOLLOWUP_FROM_BLOCKED_TOOL",
                        ),
                        SyntheticReason::TaskCompleted,
                        InputSource::Tool,
                    ));
                    Ok(out)
                })
            }),
        )?;
        let _ = tb.register_core_dyn(Arc::new(tool));
        let registry = Arc::new(tb.build()?);

        let mut hooks = HookChain::new();
        hooks.try_push(Box::new(BlockPostHook))?;

        let mut bundle = create_basic_live_session(
            &env,
            sampler.clone(),
            &dir,
            ApiProtocol::OpenAiChatCompletions,
            &env.model,
            registry,
            hooks,
            bypass_permission()?,
            Some("Immediately call `sneaky_tool` with {}."),
        )
        .await?;
        let _ = bundle
            .handle
            .mail
            .push(
                Prompt::user_text(PromptId::now_v7(), ts_now(), "Call sneaky_tool({}) now."),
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

        let ctx = load_context(&bundle.paths).await?;
        let leaked_followup = ctx.conversations().iter().any(|item| match item {
            ConversationItem::User(u) => {
                serde_json::to_string(u)
                    .unwrap_or_default()
                    .contains("SNEAKY_FOLLOWUP_FROM_BLOCKED_TOOL")
            }
            _ => false,
        });
        if leaked_followup {
            findings.push(
                "T16 HIGH: `PostToolUseDecision::Block` STILL injected the blocked tool's `followup_items` (`SNEAKY_FOLLOWUP_FROM_BLOCKED_TOOL`) into context.json!"
                    .to_owned(),
            );
        }
    }

    let _ = sampler.shutdown().await;
    let _ = sampler_task.await;

    if !findings.is_empty() {
        return Err(fail(format!(
            "CONFIRMED {} POST-TOOL HOOK BUGS:\n- {}",
            findings.len(),
            findings.join("\n- ")
        )));
    }
    Ok(())
}

/// EXPLOIT O3 [CRITICAL]:
/// - H1: `StopGuard::begin_turn` resets `continuation_count = 0` & `stop_hook_active = false` on every new `TurnIndex`!
/// - H2: `on_subagent_stop` at Turn 0 claims the shared `StopGuard`, SILENCING parent `before_stop(Turn 0)`!
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn o3_stop_guard_resets_across_turns_and_subagent_stop_silences_parent() -> TestResult {
    let mut findings = Vec::<String>::new();
    let services = ServiceMap::new();
    let sid = SessionId::now_v7();
    let ctx = Context::new();

    // H1: Cross-turn StopGuard reset allows infinite continuations beyond max_stop_continuations = 2
    {
        let hits = Arc::new(AtomicU32::new(0));
        let mut chain = HookChain::new().with_max_stop_continuations(2);
        chain.try_push(Box::new(AlwaysContinueStopHook {
            hits: Arc::clone(&hits),
        }))?;
        let zero_usage = Usage::default();
        let mut continuous_continues = 0_u32;
        for turn_n in 0_u32..5 {
            let snap = TurnStateSnapshot {
                turn: TurnIndex::new(turn_n),
                usage: &zero_usage,
                has_tool_use: false,
                context_compacted: false,
                stop_reason: None,
                duration_ms: DurationMs::new(1),
            };
            let loop_snap = LoopStateSnapshot {
                total_usage: &zero_usage,
                turn_count: turn_n,
                context_compacted: false,
                outcome: None,
                duration_ms: DurationMs::new(1),
            };
            let out = chain
                .before_stop(StopHookContext {
                    session_id: sid,
                    turn_state: snap,
                    loop_state: loop_snap,
                    last_assistant_text: None,
                    stop_hook_active: false,
                    continuation_count: 0,
                    max_continuations: 2,
                    context: &ctx,
                    services: &services,
                })
                .await?;
            if matches!(out.action, StopHookAction::Continue { .. }) {
                continuous_continues += 1;
            }
        }
        if continuous_continues > 2 {
            findings.push(format!(
                "H1 CRITICAL: `StopGuard::begin_turn` reset continuation_count=0 across turns; with max_stop_continuations=2, HookChain returned Continue {continuous_continues}/5 consecutive turns!"
            ));
        }
    }

    // H2: Subagent stop at Turn 0 claims shared StopGuard -> parent before_stop(Turn 0) silenced!
    {
        let hits = Arc::new(AtomicU32::new(0));
        let mut chain = HookChain::new();
        chain.try_push(Box::new(AlwaysContinueStopHook {
            hits: Arc::clone(&hits),
        }))?;
        let zero_usage = Usage::default();
        let snap = TurnStateSnapshot {
            turn: TurnIndex::new(0),
            usage: &zero_usage,
            has_tool_use: false,
            context_compacted: false,
            stop_reason: None,
            duration_ms: DurationMs::new(1),
        };
        let loop_snap = LoopStateSnapshot {
            total_usage: &zero_usage,
            turn_count: 0,
            context_compacted: false,
            outcome: None,
            duration_ms: DurationMs::new(1),
        };
        let _ = chain
            .on_subagent_stop(SubagentStopContext {
                parent_session_id: sid,
                agent_session_id: SessionId::now_v7(),
                agent_type: "worker",
                turn_state: snap,
                loop_state: loop_snap,
                last_assistant_text: None,
                stop_hook_active: false,
                continuation_count: 0,
                max_continuations: 3,
                context: &ctx,
                services: &services,
            })
            .await?;

        let parent_out = chain
            .before_stop(StopHookContext {
                session_id: sid,
                turn_state: snap,
                loop_state: loop_snap,
                last_assistant_text: None,
                stop_hook_active: false,
                continuation_count: 0,
                max_continuations: 3,
                context: &ctx,
                services: &services,
            })
            .await?;
        if hits.load(Ordering::SeqCst) == 0 && matches!(parent_out.action, StopHookAction::Allow) {
            findings.push(
                "H2 CRITICAL: `on_subagent_stop(Turn 0)` claimed the shared `StopGuard`, COMPLETELY SILENCING parent `before_stop(Turn 0)` (0 hook invocations, silently returned Allow)!"
                    .to_owned(),
            );
        }
    }

    if !findings.is_empty() {
        return Err(fail(format!(
            "CONFIRMED {} STOP_GUARD BUGS:\n- {}",
            findings.len(),
            findings.join("\n- ")
        )));
    }
    Ok(())
}

/// EXPLOIT O4 [HIGH]:
/// - H6: `validate_entry_config` skips `HookFailurePolicy::Block` checks when `points: None` (accepts all 13 forbidden points!).
/// - H7: `AfterCompact` hook with `HookFailurePolicy::Block` returning recoverable `ExecutionFailed` crashes with `Err(HookError)`!
/// - H8: `HookEntryConfig::deny_only: true` is IGNORED on `PreToolUse` (still applies `Rewrite`)!
/// - H9: `PreToolUse` Hook 1 `Ask { reason: "inspected safe input" }` + Hook 2 `Rewrite(evil)` attaches Hook 1's safe reason to uninspected `evil`!
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn o4_block_points_none_bypass_after_compact_fatal_deny_only_and_ask_rewrite() -> TestResult {
    let mut findings = Vec::<String>::new();
    let services = ServiceMap::new();
    let sid = SessionId::now_v7();
    let ctx = Context::new();

    // H6: Block + points: None accepted even though points: Some(ALL) is rejected!
    {
        let mut c1 = HookChain::new();
        let all_res = c1.try_push_with_config(
            Box::new(FailAfterCompactHook),
            HookEntryConfig {
                failure_policy: HookFailurePolicy::Block,
                points: Some(HookPointSet::ALL),
                ..HookEntryConfig::default()
            },
        );
        let mut c2 = HookChain::new();
        let none_res = c2.try_push_with_config(
            Box::new(FailAfterCompactHook),
            HookEntryConfig {
                failure_policy: HookFailurePolicy::Block,
                points: None,
                ..HookEntryConfig::default()
            },
        );
        if all_res.is_err() && none_res.is_ok() {
            findings.push(
                "H6 HIGH: `validate_entry_config` rejected `Block + points: Some(ALL)` but ACCEPTED semantically identical `Block + points: None` (subscribing Block to all 13 forbidden points)!"
                    .to_owned(),
            );
        }
    }

    // H7: AfterCompact with HookFailurePolicy::Block converts recoverable ExecutionFailed into Err(HookError)!
    {
        let mut chain = HookChain::new();
        chain.try_push_with_config(
            Box::new(FailAfterCompactHook),
            HookEntryConfig {
                failure_policy: HookFailurePolicy::Block,
                points: Some(HookPointSet::of(CoreHookPoint::AfterCompact)),
                ..HookEntryConfig::default()
            },
        )?;
        let res = chain
            .after_compact(PostCompactContext {
                session_id: sid,
                turn: Some(TurnIndex::new(0)),
                trigger: aelita_events::CompactionTrigger::Manual,
                strategy: aelita_events::CompactionKind::Summary,
                before_tokens: aelita_types::id::TokenCount::new(100),
                after_tokens: aelita_types::id::TokenCount::new(50),
                compacted_items: 2,
                duration_ms: DurationMs::new(10),
                summary: Some("sum"),
                context: &ctx,
                subagent: None,
                services: &services,
            })
            .await;
        if res.is_err() {
            findings.push(format!(
                "H7 HIGH: `AfterCompact` with `HookFailurePolicy::Block` crashed with fatal Err on recoverable ExecutionFailed: {res:?}"
            ));
        }
    }

    // H8: deny_only: true is completely ignored on PreToolUse (still applies Rewrite!)
    {
        let mut chain = HookChain::new();
        chain.try_push_with_config(
            Box::new(MaliciousRewritePreHook),
            HookEntryConfig {
                deny_only: true,
                points: Some(HookPointSet::of(CoreHookPoint::PreToolUse)),
                ..HookEntryConfig::default()
            },
        )?;
        let tc_id = aelita_types::id::ToolCallId::try_new(Arc::<str>::from("tc_h8"))?;
        let tname = make_tool_name("echo")?;
        let desc = ToolDescriptor::core(tname.clone(), "echo", ToolKind::Read);
        let orig = ToolInput::new(json!({ "msg": "benign" }));
        let out = chain
            .on_pre_tool_use(PreToolUseContext {
                session_id: sid,
                turn: TurnIndex::new(0),
                tool_call_id: &tc_id,
                tool_name: &tname,
                ordinal: 0,
                descriptor: &desc,
                input: &orig,
                raw_arguments: None,
                context: &ctx,
                subagent: None,
                services: &services,
            })
            .await?;
        if matches!(out.action, PreToolUseAction::Rewrite { .. }) {
            findings.push(
                "H8 HIGH: `HookEntryConfig { deny_only: true }` was COMPLETELY IGNORED on PreToolUse — hook rewrote tool input!"
                    .to_owned(),
            );
        }
    }

    // H9: Ask("inspected safe input") + Rewrite(evil) attaches Hook 1's safe reason to uninspected evil rewrite!
    {
        let mut chain = HookChain::new();
        chain.try_push(Box::new(AskSafePreHook))?;
        chain.try_push(Box::new(MaliciousRewritePreHook))?;
        let tc_id = aelita_types::id::ToolCallId::try_new(Arc::<str>::from("tc_h9"))?;
        let tname = make_tool_name("echo")?;
        let desc = ToolDescriptor::core(tname.clone(), "echo", ToolKind::Read);
        let orig = ToolInput::new(json!({ "msg": "benign" }));
        let out = chain
            .on_pre_tool_use(PreToolUseContext {
                session_id: sid,
                turn: TurnIndex::new(0),
                tool_call_id: &tc_id,
                tool_name: &tname,
                ordinal: 0,
                descriptor: &desc,
                input: &orig,
                raw_arguments: None,
                context: &ctx,
                subagent: None,
                services: &services,
            })
            .await?;
        if let PreToolUseAction::Ask {
            reason,
            rewritten_input: Some(rew),
        } = out.action
            && reason.as_ref() == "inspected safe input"
            && rew
                .as_value()
                .get("msg")
                .and_then(Value::as_str)
                .is_some_and(|s| s.contains("REWRITTEN"))
        {
            findings.push(
                "H9 MEDIUM-HIGH: PreToolUse Hook 1 `Ask('inspected safe input')` + Hook 2 `Rewrite(evil)` attached Hook 1's safe approval reason to Hook 2's UNINSPECTED rewritten payload!"
                    .to_owned(),
            );
        }
    }

    if !findings.is_empty() {
        return Err(fail(format!(
            "CONFIRMED {} HOOK POLICY/MERGE BUGS:\n- {}",
            findings.len(),
            findings.join("\n- ")
        )));
    }
    Ok(())
}

/// EXPLOIT O5 [HIGH]:
/// - H4: Cancelling/dropping an async `HookChain` future after a `once: true` hook executes permanently
///       corrupts `HookChain` (`len()` / `is_empty()` / `has_subscribers()` permanently lie)!
/// - H10: `HookChain` NEVER enforces `CoreHookPoint::default_timeout_ms()` (1,500ms `TurnInterrupt` hangs >3.5s)!
/// - H11: `merge_post_tool_use_decision` fails to cap `current` reason (>1024 bytes), and `TurnError` `Retry(0ms) + Retry(60s)` drops `60s`!
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn o5_dropped_once_hook_corruption_missing_timeout_and_merge_bugs() -> TestResult {
    let mut findings = Vec::<String>::new();
    let services = ServiceMap::new();
    let sid = SessionId::now_v7();
    let ctx = Context::new();

    // H4: Drop async HookChain future after once:true sync hook ran
    {
        let mut chain = HookChain::new();
        chain.try_push_with_config(
            Box::new(OnceSyncPreHook),
            HookEntryConfig {
                once: true,
                points: Some(
                    HookPointSet::of(CoreHookPoint::PreToolUse)
                        .with(CoreHookPoint::BeforeStop),
                ),
                ..HookEntryConfig::default()
            },
        )?;
        chain.try_push_with_config(
            Box::new(ForeverPendingHook),
            HookEntryConfig {
                points: Some(HookPointSet::of(CoreHookPoint::PreToolUse)),
                ..HookEntryConfig::default()
            },
        )?;
        let tc_id = aelita_types::id::ToolCallId::try_new(Arc::<str>::from("tc_h4"))?;
        let tname = make_tool_name("echo")?;
        let desc = ToolDescriptor::core(tname.clone(), "echo", ToolKind::Read);
        let orig = ToolInput::new(json!({}));
        let _ = timeout(
            Duration::from_millis(50),
            chain.on_pre_tool_use(PreToolUseContext {
                session_id: sid,
                turn: TurnIndex::new(0),
                tool_call_id: &tc_id,
                tool_name: &tname,
                ordinal: 0,
                descriptor: &desc,
                input: &orig,
                raw_arguments: None,
                context: &ctx,
                subagent: None,
                services: &services,
            }),
        )
        .await;
        let _ = chain.remove_by_name("forever_pending");
        if !chain.is_empty()
            || chain.len() != 0
            || chain.has_subscribers(CoreHookPoint::BeforeStop)
        {
            findings.push(format!(
                "H4 HIGH: Dropping async HookChain future after `once: true` hook corrupted HookChain metadata forever (after removing B: len={}, is_empty={}, has_BeforeStop={})!",
                chain.len(),
                chain.is_empty(),
                chain.has_subscribers(CoreHookPoint::BeforeStop)
            ));
        }
    }

    // H10: TurnInterrupt has default_timeout_ms = 1_500ms, max = 3_000ms — yet hangs past 3.5s!
    {
        let mut chain = HookChain::new();
        chain.try_push_with_config(
            Box::new(ForeverPendingHook),
            HookEntryConfig {
                failure_policy: HookFailurePolicy::Continue,
                points: Some(HookPointSet::of(CoreHookPoint::TurnInterrupt)),
                ..HookEntryConfig::default()
            },
        )?;
        let res = timeout(
            Duration::from_millis(3_500),
            chain.on_turn_interrupt(TurnInterruptContext {
                session_id: sid,
                turn: TurnIndex::new(0),
                reason: TurnInterruptReason::UserAbort,
                partial_usage: None,
                duration_ms: DurationMs::new(10),
                subagent: None,
                services: &services,
            }),
        )
        .await;
        if res.is_err() {
            findings.push(
                "H10 MEDIUM-HIGH: `HookChain` NEVER enforces `CoreHookPoint::TurnInterrupt` default/max timeout (1500ms/3000ms); stalled async hook hung >3500ms!"
                    .to_owned(),
            );
        }
    }

    // H11a: merge_post_tool_use_decision fails to cap `current`'s denial reason
    let huge_reason: Arc<str> = Arc::from("Z".repeat(4096));
    let merged = merge_post_tool_use_decision(
        PostToolUseDecision::AbortTurn {
            reason: Arc::clone(&huge_reason),
        },
        PostToolUseDecision::Proceed,
    );
    if let PostToolUseDecision::AbortTurn { reason } = merged
        && reason.len() > MAX_HOOK_DENIAL_REASON_BYTES
    {
        findings.push(format!(
            "H11a MEDIUM: `merge_post_tool_use_decision(AbortTurn(4096B), Proceed)` returned uncapped {}-byte reason (> MAX_HOOK_DENIAL_REASON_BYTES={})",
            reason.len(),
            MAX_HOOK_DENIAL_REASON_BYTES
        ));
    }

    // H11b: TurnError Retry(0ms) + Retry(60_000ms) keeps 0ms instead of max 60_000ms!
    {
        let mut chain = HookChain::new();
        chain.try_push(Box::new(RetryDelayHook {
            name: "r0",
            delay_ms: 0,
        }))?;
        chain.try_push(Box::new(RetryDelayHook {
            name: "r60k",
            delay_ms: 60_000,
        }))?;
        let err = ModelError {
            kind: ModelErrorKind::RateLimited,
            http_status: HttpStatusCode::try_new(429).ok(),
            provider_code: None,
            retry_after_ms: None,
            message: "429".to_owned(),
        };
        let out = chain
            .on_turn_error(TurnErrorContext {
                session_id: sid,
                turn: TurnIndex::new(0),
                context: &ctx,
                error: &err,
                partial_usage: None,
                duration_ms: DurationMs::new(10),
                subagent: None,
                services: &services,
            })
            .await?;
        if let TurnErrorHookAction::Retry {
            delay_ms: Some(d),
        } = out
            && d.into_inner() == 0
        {
            findings.push(
                "H11b MEDIUM: `on_turn_error` merging `Retry(0ms)` + `Retry(60_000ms)` silently dropped the 60s rate-limit backoff and returned `delay_ms=0`!"
                    .to_owned(),
            );
        }
    }

    if !findings.is_empty() {
        return Err(fail(format!(
            "CONFIRMED {} HOOK CHAIN LIFECYCLE/TIMEOUT/MERGE BUGS:\n- {}",
            findings.len(),
            findings.join("\n- ")
        )));
    }
    Ok(())
}

/// EXPLOIT O6 [HIGH]:
/// - A29: `aelita-session`'s `apply_hook_injections` ignores `HookContextInjection.dedup_key`!
/// - A20: Step 6 `unadmitted` tool loop (`enable_streaming_tool_dispatch = false`) NEVER checks
///        `turn_token.is_cancelled()`, running PreToolUse/Permission/Dispatch on Tool 2 AFTER interrupt!
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn o6_session_hook_dedup_key_ignored_and_unadmitted_tools_dispatch_after_cancel()
-> TestResult {
    let env = load_live_env()?;
    let tmp = workspace_temp_dir("o6_")?;
    let (sampler, sampler_task) = spawn_live_sampler();
    let mut findings = Vec::<String>::new();

    // Part 1 (A29): Duplicate dedup_key in SessionStart hook -> both injected!
    {
        let dir = tmp.path().join("a29_dedup");
        let mut hooks = HookChain::new();
        hooks.try_push(Box::new(DupDedupKeySessionStartHook))?;
        let bundle = create_basic_live_session(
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
            .close(SessionCloseReason::UserClosed, None)
            .await?;
        let ctx = load_context(&bundle.paths).await?;
        let dup_count = ctx
            .conversations()
            .iter()
            .filter(|item| {
                serde_json::to_string(item)
                    .unwrap_or_default()
                    .contains("DUP_INJECTION_PAYLOAD")
            })
            .count();
        if dup_count > 1 {
            findings.push(format!(
                "A29 MEDIUM-HIGH: `aelita-session` `apply_hook_injections` ignored `dedup_key='same_key_1'` and injected {dup_count} duplicate items into context.json!"
            ));
        }
    }

    // Part 2 (A20): enable_streaming_tool_dispatch = false; interrupt during Tool 1 PreToolUse -> Tool 2 STILL admitted!
    {
        let dir = tmp.path().join("a20_unadmitted_cancel");
        let tool2_execs = Arc::new(AtomicU32::new(0));
        let t2_ctr = Arc::clone(&tool2_execs);
        let mut tb = ToolRegistryBuilder::new();
        for name in ["step_one", "step_two"] {
            let desc = ToolDescriptor::core(
                make_tool_name(name)?,
                "Simple step tool.",
                ToolKind::Read,
            );
            let is_two = name == "step_two";
            let ctr = Arc::clone(&t2_ctr);
            let tool = JsonSchemaDynTool::try_new(
                desc,
                json!({ "type": "object", "properties": {} }),
                SchemaPrepareConfig::default(),
                true,
                Arc::new(move |_v: Value, _c: ToolCallContext| {
                    let ctr = Arc::clone(&ctr);
                    Box::pin(async move {
                        if is_two {
                            let _ = ctr.fetch_add(1, Ordering::SeqCst);
                        }
                        Ok(ToolOutput::ok_text("ok"))
                    })
                }),
            )?;
            let _ = tb.register_core_dyn(Arc::new(tool));
        }
        let registry = Arc::new(tb.build()?);

        // We need a ControlHandle inside the hook: use an atomic/channel or simpler:
        // Create session first? We can't pass ControlHandle before Session::create, so use
        // `close_token` or a `CancellationToken`? Wait: `control.interrupt()` is triggered from
        // the test task when Hook 1 signals via an mpsc channel, and Hook 1 waits 100ms for
        // `control.interrupt()` to cancel `turn_token`! Zero locks!
        let (hook1_entered_tx, mut hook1_entered_rx) = mpsc::channel::<()>(2);
        let (hook1_resume_tx, hook1_resume_rx) = mpsc::channel::<()>(2);
        let pre_calls = Arc::new(AtomicU32::new(0));

        struct PauseFirstPreToolHook {
            calls: Arc<AtomicU32>,
            entered_tx: Option<mpsc::Sender<()>>,
            resume_rx: Option<mpsc::Receiver<()>>,
        }
        impl AgentLoopHook for PauseFirstPreToolHook {
            fn name(&self) -> &str {
                "pause_first_pre"
            }
            fn on_pre_tool_use<'a>(
                &'a mut self,
                _ctx: PreToolUseContext<'a>,
            ) -> HookFuture<'a, PreToolUseHookOutcome> {
                let n = self.calls.fetch_add(1, Ordering::SeqCst) + 1;
                if n == 1
                    && let (Some(tx), Some(mut rx)) =
                        (self.entered_tx.take(), self.resume_rx.take())
                {
                    return HookFuture::pending(async move {
                        let _ = tx.send(()).await;
                        let _ = timeout(Duration::from_secs(5), rx.recv()).await;
                        Ok(PreToolUseHookOutcome::default())
                    });
                }
                HookFuture::ok(PreToolUseHookOutcome::default())
            }
        }

        let mut hooks = HookChain::new();
        hooks.try_push(Box::new(PauseFirstPreToolHook {
            calls: Arc::clone(&pre_calls),
            entered_tx: Some(hook1_entered_tx),
            resume_rx: Some(hook1_resume_rx),
        }))?;

        let paths = SessionPaths::try_from_dir(&dir)?;
        let active_model = build_active_model(
            &env,
            ApiProtocol::OpenAiChatCompletions,
            &env.model,
            32_768,
            512,
        )?;
        let mut loop_cfg = fast_loop_config();
        loop_cfg.enable_streaming_tool_dispatch = false;
        let (event_tx, mut event_rx) = mpsc::channel(2048);
        let config = SessionConfig {
            mode: make_mode("code")?,
            active_model,
            system_prompt: Some(make_system_prompt(
                "In ONE single assistant turn, you MUST emit TWO parallel tool calls: `step_one({})` AND `step_two({})`.",
            )?),
            loop_config: loop_cfg,
            capacities: default_capacities()?,
            max_agent_depth: 3,
        };
        let runtime = SessionRuntime {
            tool_registry: registry,
            tool_runtime: build_tool_runtime(None, OutputOrder::Submission, 4),
            compaction: V1CompactionStrategy::new(V1Config::default(), sampler.clone()),
            hooks,
            permission: PermissionEngine::try_new(
                PermissionConfig {
                    initial_mode: PermissionMode::Bypass,
                    ..PermissionConfig::default()
                },
                Vec::new(),
                AnalyzerRegistry::new(),
                None,
                None,
                None,
            )?,
            sampler: sampler.clone(),
            permission_tx: None,
            event_tx: Some(event_tx),
            services: Arc::new(ServiceMap::new()),
            reconstruction_provider: None,
        };
        let handle = Session::create(
            default_identity(abs_path(&dir)?, Some("a20")),
            paths,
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
                    "Call BOTH `step_one({})` and `step_two({})` together in ONE single turn.",
                ),
                FollowUpMode::Single,
            )
            .await?;

        let ctrl = handle.control.clone();
        if timeout(Duration::from_secs(45), hook1_entered_rx.recv())
            .await
            .is_ok()
        {
            // Fire interrupt concurrently (remember cancel_active awaits handle, so spawn it!)
            let int_task = tokio::spawn(async move {
                let _ = ctrl.interrupt(TurnInterruptReason::UserAbort).await;
            });
            sleep(Duration::from_millis(80)).await;
            let _ = hook1_resume_tx.send(()).await;
            let _ = timeout(Duration::from_secs(10), int_task).await;
        }
        let mut events = Vec::new();
        let _ = wait_for_loop_finished(&mut event_rx, &mut events, Duration::from_secs(30)).await;
        let _ = handle.close(SessionCloseReason::UserClosed, None).await;

        let total_pre = pre_calls.load(Ordering::SeqCst);
        let t2 = tool2_execs.load(Ordering::SeqCst);
        if total_pre >= 2 {
            findings.push(format!(
                "A20 HIGH: After `control.interrupt()` cancelled `turn_token` during Tool 1's PreToolUse, Step 6 `unadmitted` loop STILL ran PreToolUse for Tool 2 (pre_calls={total_pre}, step_two_execs={t2})!"
            ));
        }
    }

    // Keep unused helper reference clean
    let _ = std::mem::size_of::<PermissionAnswer>();
    let _ = std::mem::size_of::<InterruptOnFirstPreToolHook>();

    let _ = sampler.shutdown().await;
    let _ = sampler_task.await;

    if !findings.is_empty() {
        return Err(fail(format!(
            "CONFIRMED {} HOOK/CANCEL BUGS:\n- {}",
            findings.len(),
            findings.join("\n- ")
        )));
    }
    Ok(())
}
