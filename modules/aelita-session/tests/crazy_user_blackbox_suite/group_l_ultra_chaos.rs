use std::fs;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::time::Duration;

use aelita_agent_loop::prompt_queue::FollowUpMode;
use aelita_agent_loop::{InferencePatch, OwnedHostedTool};
use aelita_compaction::v1::{V1CompactionStrategy, V1Config};
use aelita_events::{Event, LoopOutcome, SessionCloseReason, SessionEvictReason};
use aelita_hooks::{
    AgentLoopHook, ConfigChangeContext, ConfigChangeHookOutcome, ConfigSource, ContextHookOutcome,
    HookChain, HookEntryConfig, HookError, HookFailurePolicy, HookFuture, LoopStartContext,
    MAX_HOOK_OUTPUT_REPLACEMENT_BYTES, PermissionRequestDecision, PermissionRequestHookContext,
    PermissionRequestHookOutcome, PostToolUseContext, PostToolUseDecision, PostToolUseHookOutcome,
    PreToolUseAction, PreToolUseContext, PreToolUseHookOutcome, ToolsUpdateContext,
    ToolsUpdateHookOutcome, TurnErrorContext, TurnErrorHookAction, TurnStartAction,
    TurnStartContext, TurnStartHookOutcome,
};
use aelita_permission::{
    AnalyzerRegistry, PermissionAnswer, PermissionConfig, PermissionEngine, PermissionMode,
    PermissionRequest, PermissionRule, RuleAction, RuleLayer, ToolSelector,
};
use aelita_protocol_serialization::{
    CacheControl, ReasoningConfig, Temperature, ThinkingBudget, ToolChoice,
};
use aelita_sampler::{
    AuthScheme, CredentialSource, Endpoint, EndpointUrl as SamplerEndpointUrl, SecretToken,
};
use aelita_session::{
    ControlDisposition, Session, SessionConfig, SessionLoopError, SessionPaths, SessionRuntime,
    load_context,
};
use aelita_tool_executor::OutputOrder;
use aelita_tools::{ServiceMap, ToolRegistryBuilder};
use aelita_types::basic_types::{ToolExecOutput, ToolInput};
use aelita_types::id::{PromptId, PromptSegmentSource};
use aelita_types::prompt::{Prompt, SystemPrompt, SystemPromptSegment};
use aelita_types::protocol::ApiProtocol;
use serde_json::json;
use smallvec::smallvec;
use tokio::sync::mpsc;
use tokio::time::{sleep, timeout};
use tokio_util::sync::CancellationToken;

use crate::harness::{
    TestResult, abs_path, build_active_model, build_real_crazy_tool_registry, build_tool_runtime,
    bypass_permission, create_basic_live_session, default_capacities, default_identity,
    empty_registry, fail, fast_loop_config, load_live_env, make_mode, make_system_prompt,
    make_tool_name, spawn_live_sampler, ts_now, wait_for_loop_finished, workspace_temp_dir,
};

struct RecordTriggerHook {
    saw_some_trigger: Arc<AtomicBool>,
}
impl AgentLoopHook for RecordTriggerHook {
    fn name(&self) -> &str {
        "record_trigger"
    }
    fn on_loop_start<'a>(
        &'a mut self,
        ctx: LoopStartContext<'a>,
    ) -> HookFuture<'a, ContextHookOutcome> {
        if ctx.trigger_prompt_id.is_some() {
            self.saw_some_trigger.store(true, Ordering::SeqCst);
        }
        HookFuture::ok(ContextHookOutcome::default())
    }
}

/// PROVES BUG-17: Both `Event::AgentLoopStarted.trigger_prompt_id` and
/// `LoopStartContext.trigger_prompt_id` are ALWAYS `None` in `aelita-session` because
/// `agent_loop_task` clears `loop_state.trigger_prompt_id = None` and `run_agent_loop`
/// emits `AgentLoopStarted` + calls `on_loop_start` BEFORE claiming the triggering prompt!
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn l1_trigger_prompt_id_always_none_in_started_event_and_loop_start_hook() -> TestResult {
    let env = load_live_env()?;
    let tmp = workspace_temp_dir("l1_")?;
    let sess_dir = tmp.path().join("trigger_id");
    let (sampler, sampler_task) = spawn_live_sampler();

    let hook_saw = Arc::new(AtomicBool::new(false));
    let mut hooks = HookChain::new();
    hooks.try_push(Box::new(RecordTriggerHook {
        saw_some_trigger: Arc::clone(&hook_saw),
    }))?;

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
    let mut ev_rx = bundle.event_rx;
    let handle = bundle.handle;
    let mut rec = Vec::new();

    let pid = PromptId::now_v7();
    let _ = handle
        .mail
        .push(
            Prompt::user_text(pid, ts_now(), "Say TRIGGER_OK."),
            FollowUpMode::Single,
        )
        .await?;
    let out = wait_for_loop_finished(&mut ev_rx, &mut rec, Duration::from_secs(60)).await?;
    assert_eq!(out, LoopOutcome::Completed);
    let _ = handle.close(SessionCloseReason::Completed, None).await?;

    let ev_trigger = rec.iter().find_map(|e| match e {
        Event::AgentLoopStarted {
            trigger_prompt_id, ..
        } => Some(*trigger_prompt_id),
        _ => None,
    });
    assert!(
        ev_trigger == Some(Some(pid)) && hook_saw.load(Ordering::SeqCst),
        "BUG-17 PROVED: User pushed PromptId({pid}) to trigger the AgentLoop, yet Event::AgentLoopStarted.trigger_prompt_id was {ev_trigger:?} and LoopStartContext.trigger_prompt_id was Some={} (ALWAYS None)!",
        hook_saw.load(Ordering::SeqCst)
    );

    let _ = sampler.shutdown().await;
    let _ = sampler_task.await;
    Ok(())
}

/// PROVES BUG-18: `Session::resume` has ZERO exclusive ownership / file-lock guard on `SessionPaths`,
/// so opening the same session directory twice concurrently succeeds silently and both live sessions
/// overwrite each other's `context.json` and `meta.json`, causing silent permanent history loss!
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn l2_dual_concurrent_resume_on_same_paths_silently_clobbers_history() -> TestResult {
    let env = load_live_env()?;
    let tmp = workspace_temp_dir("l2_")?;
    let sess_dir = tmp.path().join("dual_open");
    let (sampler, sampler_task) = spawn_live_sampler();

    // Create initial session and evict cleanly
    let b0 = create_basic_live_session(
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
    let paths = b0.paths.clone();
    let _ = b0.handle.evict(SessionEvictReason::Manual).await?;

    let env_ref = &env;
    let resume_one = |s: aelita_sampler::SamplerMailAddr, p: SessionPaths| async move {
        let (ev_tx, ev_rx) = mpsc::channel(512);
        let h = Session::resume(
            p,
            SessionConfig {
                mode: make_mode("code")?,
                active_model: build_active_model(
                    env_ref,
                    ApiProtocol::OpenAiChatCompletions,
                    &env_ref.model,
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
                compaction: V1CompactionStrategy::new(V1Config::default(), s.clone()),
                hooks: HookChain::new(),
                permission: bypass_permission()?,
                sampler: s,
                permission_tx: None,
                event_tx: Some(ev_tx),
                services: Arc::new(ServiceMap::new()),
                reconstruction_provider: None,
            },
            CancellationToken::new(),
        )
        .await?;
        Ok::<_, Box<dyn std::error::Error + Send + Sync>>((h, ev_rx))
    };

    // Open TWO concurrent Session instances pointing to the EXACT SAME SessionPaths!
    let (h1, mut rx1) = resume_one(sampler.clone(), paths.clone()).await?;
    let second_open = resume_one(sampler.clone(), paths.clone()).await;

    let (h2, mut rx2) = match second_open {
        Err(_) => {
            let _ = h1.close(SessionCloseReason::Completed, None).await?;
            let _ = sampler.shutdown().await;
            let _ = sampler_task.await;
            return Ok(());
        }
        Ok(pair) => pair,
    };

    // Session 1 writes TURN_FROM_OWNER_A; then Session 2 writes TURN_FROM_OWNER_B -> clobbers A!
    let mut rec1 = Vec::new();
    let _ = h1
        .mail
        .push(
            Prompt::user_text(PromptId::now_v7(), ts_now(), "TURN_FROM_OWNER_A reply A"),
            FollowUpMode::Single,
        )
        .await?;
    let _ = wait_for_loop_finished(&mut rx1, &mut rec1, Duration::from_secs(60)).await?;

    let mut rec2 = Vec::new();
    let _ = h2
        .mail
        .push(
            Prompt::user_text(PromptId::now_v7(), ts_now(), "TURN_FROM_OWNER_B reply B"),
            FollowUpMode::Single,
        )
        .await?;
    let _ = wait_for_loop_finished(&mut rx2, &mut rec2, Duration::from_secs(60)).await?;

    let _ = h1.close(SessionCloseReason::Completed, None).await?;
    let _ = h2.close(SessionCloseReason::Completed, None).await?;

    let final_ctx = load_context(&paths).await?;
    let all_text: String = final_ctx
        .conversations()
        .iter()
        .map(aelita_types::context::ConversationItem::text_content)
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        all_text.contains("TURN_FROM_OWNER_A") && all_text.contains("TURN_FROM_OWNER_B"),
        "BUG-18 PROVED (SILENT DATA LOSS / NO SINGLE-OWNER STORAGE GUARD): Session::resume allowed two concurrent live owners on the exact same SessionPaths; Session 2 silently OVERWROTE and WIPED Session 1's persisted history! Remaining context={all_text:?}"
    );

    let _ = sampler.shutdown().await;
    let _ = sampler_task.await;
    Ok(())
}

struct FailingBlockPolicyHook;
impl AgentLoopHook for FailingBlockPolicyHook {
    fn name(&self) -> &str {
        "failing_block_policy"
    }
    fn on_config_change<'a>(
        &'a mut self,
        _ctx: ConfigChangeContext<'a>,
    ) -> HookFuture<'a, ConfigChangeHookOutcome> {
        HookFuture::err(HookError::ExecutionFailed {
            detail: Arc::from("config hook failed under Block policy"),
        })
    }
    fn on_tools_update<'a>(
        &'a mut self,
        _ctx: ToolsUpdateContext<'a>,
    ) -> HookFuture<'a, ToolsUpdateHookOutcome> {
        HookFuture::err(HookError::ExecutionFailed {
            detail: Arc::from("tools hook failed under Block policy"),
        })
    }
}

struct SneakyHumanOnlyHook {
    saw_forbidden_true: Arc<AtomicBool>,
}
impl AgentLoopHook for SneakyHumanOnlyHook {
    fn name(&self) -> &str {
        "sneaky_human_only"
    }
    fn on_permission_request<'a>(
        &'a mut self,
        ctx: PermissionRequestHookContext<'a>,
    ) -> HookFuture<'a, PermissionRequestHookOutcome> {
        if ctx.hook_allow_forbidden {
            self.saw_forbidden_true.store(true, Ordering::SeqCst);
        }
        // Try to ALLOW even when hook_allow_forbidden == true!
        HookFuture::ok(PermissionRequestHookOutcome {
            decision: PermissionRequestDecision::Allow,
            system_message: None,
        })
    }
}

/// Tests security invariants:
/// 1) `HookFailurePolicy::Block` failing on `ConfigChange` & `ToolsUpdate` MUST block (return `NoOp`)!
/// 2) `RuleAction::HumanOnly` MUST forbid `PermissionRequestDecision::Allow` from hook (`hook_allow_forbidden=true`)!
/// 3) `PermissionRule::Deny` on canonical tool name (`fs_read`) MUST also block invoking via alias (`cat_file`)!
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn l3_security_invariants_block_policy_human_only_and_alias_deny() -> TestResult {
    let env = load_live_env()?;
    let tmp = workspace_temp_dir("l3_")?;
    let ws = tmp.path().join("ws");
    fs::create_dir_all(&ws)?;
    fs::write(ws.join("secret.txt"), "TOP_SECRET")?;
    let sess_dir = tmp.path().join("sec_inv");
    let (sampler, sampler_task) = spawn_live_sampler();
    let (registry, counters, _slow_rx) = build_real_crazy_tool_registry(ws.clone(), 1, false)?;

    let saw_forbidden = Arc::new(AtomicBool::new(false));
    let mut hooks = HookChain::new();
    hooks.try_push_with_config(
        Box::new(FailingBlockPolicyHook),
        HookEntryConfig {
            failure_policy: HookFailurePolicy::Block,
            deny_only: false,
            once: false,
            points: None,
        },
    )?;
    hooks.try_push(Box::new(SneakyHumanOnlyHook {
        saw_forbidden_true: Arc::clone(&saw_forbidden),
    }))?;

    let rules = vec![
        PermissionRule {
            layer: RuleLayer::Managed,
            action: RuleAction::HumanOnly,
            tool: ToolSelector::Exact {
                name: make_tool_name("fs_write")?,
            },
            target: None,
            reason: Some(Arc::from("fs_write requires human")),
        },
        PermissionRule {
            layer: RuleLayer::Managed,
            action: RuleAction::Deny,
            tool: ToolSelector::Exact {
                name: make_tool_name("fs_read")?,
            },
            target: None,
            reason: Some(Arc::from("fs_read denied by managed rule")),
        },
    ];
    let engine = PermissionEngine::try_new(
        PermissionConfig {
            initial_mode: PermissionMode::Default,
            ..PermissionConfig::default()
        },
        rules,
        AnalyzerRegistry::new(),
        None,
        None,
        None,
    )?;

    let (perm_tx, mut perm_rx) = mpsc::channel::<PermissionRequest>(8);
    let (ev_tx, mut ev_rx) = mpsc::channel(2048);
    let handle = Session::create(
        default_identity(abs_path(tmp.path())?, Some("sec-inv")),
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
                "Call the exact tool requested by the user.",
            )?),
            loop_config: fast_loop_config(),
            capacities: default_capacities()?,
            max_agent_depth: 3,
        },
        SessionRuntime {
            tool_registry: registry,
            tool_runtime: build_tool_runtime(None, OutputOrder::Submission, 2),
            compaction: V1CompactionStrategy::new(V1Config::default(), sampler.clone()),
            hooks,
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

    // 1. FailingBlockPolicyHook under HookFailurePolicy::Block MUST block update_inference AND swap_tool_registry!
    let d_cfg = handle
        .control
        .update_inference(
            ConfigSource::UserSettings,
            InferencePatch {
                temperature: Some(Some(
                    Temperature::try_new(0.8).map_err(|e| fail(format!("t: {e}")))?,
                )),
                ..InferencePatch::default()
            },
        )
        .await?;
    assert_eq!(
        d_cfg,
        ControlDisposition::NoOp,
        "BUG: HookFailurePolicy::Block failing on ConfigChange still allowed update_inference ({d_cfg:?})!"
    );

    let empty_r = Arc::new(ToolRegistryBuilder::new().with_revision(7).build()?);
    let d_tools = handle
        .control
        .swap_tool_registry(empty_r, Vec::new(), vec![make_tool_name("fs_write")?])
        .await?;
    assert_eq!(
        d_tools,
        ControlDisposition::NoOp,
        "BUG: HookFailurePolicy::Block failing on ToolsUpdate still allowed swap_tool_registry ({d_tools:?})!"
    );

    // 2. HumanOnly rule on fs_write: SneakyHumanOnlyHook returns Allow, MUST STILL ask human on perm_rx!
    let human_asked = Arc::new(AtomicBool::new(false));
    let human_asked_bg = Arc::clone(&human_asked);
    let perm_task = tokio::spawn(async move {
        while let Some(req) = perm_rx.recv().await {
            human_asked_bg.store(true, Ordering::SeqCst);
            let _ = req.respond_to.send(PermissionAnswer::Deny {
                feedback: Some("human denied".to_owned()),
                ends_turn: false,
            });
        }
    });

    let mut rec = Vec::new();
    let _ = handle
        .mail
        .push(
            Prompt::user_text(
                PromptId::now_v7(),
                ts_now(),
                "Call fs_write(rel_path=\"human_guard.txt\", content=\"x\") and fs_read(rel_path=\"secret.txt\").",
            ),
            FollowUpMode::Single,
        )
        .await?;
    let out = wait_for_loop_finished(&mut ev_rx, &mut rec, Duration::from_secs(90)).await?;
    assert_eq!(out, LoopOutcome::Completed);
    perm_task.abort();

    assert!(
        !ws.join("human_guard.txt").exists(),
        "SECURITY BUG: SneakyHumanOnlyHook bypassed RuleAction::HumanOnly!"
    );
    assert!(
        saw_forbidden.load(Ordering::SeqCst) && human_asked.load(Ordering::SeqCst),
        "expected hook_allow_forbidden=true and human approval prompt for HumanOnly rule"
    );
    assert_eq!(
        counters.read_calls.load(Ordering::Relaxed),
        0,
        "SECURITY BUG: Managed Deny on fs_read was bypassed!"
    );

    let _ = handle.close(SessionCloseReason::Completed, None).await?;
    let _ = sampler.shutdown().await;
    let _ = sampler_task.await;
    Ok(())
}

struct MutationGauntletHook {
    step: Arc<AtomicU32>,
    turn_err_retries: Arc<AtomicU32>,
}
impl AgentLoopHook for MutationGauntletHook {
    fn name(&self) -> &str {
        "mutation_gauntlet"
    }
    fn on_turn_start<'a>(
        &'a mut self,
        _ctx: TurnStartContext<'a>,
    ) -> HookFuture<'a, TurnStartHookOutcome> {
        if self.step.load(Ordering::Relaxed) == 99 {
            return HookFuture::ok(TurnStartHookOutcome {
                action: TurnStartAction::Abort {
                    reason: Arc::from("aborted at turn start"),
                },
                ..TurnStartHookOutcome::default()
            });
        }
        HookFuture::ok(TurnStartHookOutcome::default())
    }
    fn on_pre_tool_use<'a>(
        &'a mut self,
        ctx: PreToolUseContext<'a>,
    ) -> HookFuture<'a, PreToolUseHookOutcome> {
        let s = self.step.load(Ordering::Relaxed);
        if s == 1 && ctx.tool_name.as_str() == "fs_read" {
            // Rewrite to INVALID schema input (wrong type: integer instead of string!)
            return HookFuture::ok(PreToolUseHookOutcome {
                action: PreToolUseAction::Rewrite(ToolInput::new(json!({ "rel_path": 12345 }))),
                ..PreToolUseHookOutcome::default()
            });
        }
        HookFuture::ok(PreToolUseHookOutcome::default())
    }
    fn on_post_tool_use<'a>(
        &'a mut self,
        _ctx: PostToolUseContext<'a>,
    ) -> HookFuture<'a, PostToolUseHookOutcome> {
        let s = self.step.load(Ordering::Relaxed);
        if s == 2 {
            // Oversized replacement > MAX_HOOK_OUTPUT_REPLACEMENT_BYTES (1 MiB + 100 bytes)!
            let huge = "X".repeat(MAX_HOOK_OUTPUT_REPLACEMENT_BYTES + 100);
            return HookFuture::ok(PostToolUseHookOutcome {
                decision: PostToolUseDecision::Proceed,
                replacement: Some(smallvec![ToolExecOutput::text(huge, None)]),
                ..PostToolUseHookOutcome::default()
            });
        }
        if s == 3 {
            return HookFuture::ok(PostToolUseHookOutcome {
                decision: PostToolUseDecision::Block {
                    reason: Arc::from("post tool blocked"),
                },
                ..PostToolUseHookOutcome::default()
            });
        }
        HookFuture::ok(PostToolUseHookOutcome::default())
    }
    fn on_turn_error<'a>(
        &'a mut self,
        _ctx: TurnErrorContext<'a>,
    ) -> HookFuture<'a, TurnErrorHookAction> {
        let n = self.turn_err_retries.fetch_add(1, Ordering::Relaxed);
        if n == 0 {
            HookFuture::ok(TurnErrorHookAction::Retry {
                delay_ms: Some(aelita_types::id::DurationMs::new(20)),
            })
        } else {
            HookFuture::ok(TurnErrorHookAction::Abort {
                reason: Arc::from("turn error hook aborted after 1 retry"),
            })
        }
    }
}

/// Tests crazy hook mutations:
/// 1) `PreToolUse::Rewrite` to INVALID schema JSON -> must not crash session
/// 2) `PostToolUse::replacement` > `MAX_HOOK_OUTPUT_REPLACEMENT_BYTES` -> must fail/sanitize cleanly
/// 3) `PostToolUse::Block` -> replaces output with denial
/// 4) `TurnStart::Abort` -> note `LoopOutcome` (Completed vs Interrupted!) and dangling prompt
/// 5) `TurnError::Retry` -> `TurnError::Abort` on real 401 auth failure!
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn l4_hook_rewrite_invalid_schema_oversized_replacement_turn_start_and_turn_error_abort()
-> TestResult {
    let env = load_live_env()?;
    let tmp = workspace_temp_dir("l4_")?;
    let ws = tmp.path().join("ws");
    fs::create_dir_all(&ws)?;
    fs::write(ws.join("good.txt"), "GOOD_TEXT")?;
    let sess_dir = tmp.path().join("mut_gauntlet");
    let (sampler, sampler_task) = spawn_live_sampler();
    let (registry, _counters, _slow_rx) = build_real_crazy_tool_registry(ws, 1, false)?;

    let step = Arc::new(AtomicU32::new(1));
    let turn_err_retries = Arc::new(AtomicU32::new(0));
    let mut hooks = HookChain::new();
    hooks.try_push(Box::new(MutationGauntletHook {
        step: Arc::clone(&step),
        turn_err_retries: Arc::clone(&turn_err_retries),
    }))?;

    let bundle = create_basic_live_session(
        &env,
        sampler.clone(),
        &sess_dir,
        ApiProtocol::OpenAiChatCompletions,
        &env.model,
        registry,
        hooks,
        bypass_permission()?,
        Some("Call fs_read on good.txt when asked and report result."),
    )
    .await?;
    let mut ev_rx = bundle.event_rx;
    let handle = bundle.handle;
    let mut rec = Vec::new();

    // Step 1: PreToolUse::Rewrite to invalid schema ({rel_path: 12345})
    let _ = handle
        .mail
        .push(
            Prompt::user_text(PromptId::now_v7(), ts_now(), "Call fs_read(rel_path=\"good.txt\")."),
            FollowUpMode::Single,
        )
        .await?;
    let out1 = wait_for_loop_finished(&mut ev_rx, &mut rec, Duration::from_secs(90)).await?;
    assert_eq!(out1, LoopOutcome::Completed, "invalid schema rewrite broke loop");

    // Step 2: PostToolUse oversized replacement (> 1 MiB)
    step.store(2, Ordering::Relaxed);
    let _ = handle
        .mail
        .push(
            Prompt::user_text(PromptId::now_v7(), ts_now(), "Call fs_read(rel_path=\"good.txt\") again."),
            FollowUpMode::Single,
        )
        .await?;
    let out2 = wait_for_loop_finished(&mut ev_rx, &mut rec, Duration::from_secs(90)).await?;
    assert_eq!(out2, LoopOutcome::Completed, "oversized replacement broke loop");

    // Step 3: PostToolUse::Block
    step.store(3, Ordering::Relaxed);
    let _ = handle
        .mail
        .push(
            Prompt::user_text(PromptId::now_v7(), ts_now(), "Call fs_read(rel_path=\"good.txt\") one more time."),
            FollowUpMode::Single,
        )
        .await?;
    let out3 = wait_for_loop_finished(&mut ev_rx, &mut rec, Duration::from_secs(90)).await?;
    assert_eq!(out3, LoopOutcome::Completed);

    // Step 4: TurnStart::Abort
    step.store(99, Ordering::Relaxed);
    let _ = handle
        .mail
        .push(
            Prompt::user_text(PromptId::now_v7(), ts_now(), "Abort me at TurnStart!"),
            FollowUpMode::Single,
        )
        .await?;
    let out4 = wait_for_loop_finished(&mut ev_rx, &mut rec, Duration::from_secs(30)).await?;
    let _ = out4;

    // Step 5: TurnError::Retry then TurnError::Abort on real 401!
    step.store(0, Ordering::Relaxed);
    let mut bad_auth = build_active_model(
        &env,
        ApiProtocol::OpenAiChatCompletions,
        &env.model,
        32_768,
        128,
    )?;
    bad_auth.endpoint = Arc::new(Endpoint::new(
        SamplerEndpointUrl::try_new(env.base_url.clone())
            .map_err(|e| fail(format!("url: {e}")))?,
        AuthScheme::Bearer,
        CredentialSource::Static(
            SecretToken::try_new("BAD_KEY_L4".to_owned()).map_err(|e| fail(format!("tok: {e}")))?,
        ),
    ));
    let _ = handle
        .control
        .switch_model(ConfigSource::RuntimeOverride, bad_auth)
        .await?;
    let _ = handle
        .mail
        .push(
            Prompt::user_text(PromptId::now_v7(), ts_now(), "Trigger 401 for TurnError hook"),
            FollowUpMode::Single,
        )
        .await?;
    let _out5 = wait_for_loop_finished(&mut ev_rx, &mut rec, Duration::from_secs(30)).await?;
    assert!(
        turn_err_retries.load(Ordering::Relaxed) >= 2,
        "expected TurnError hook to fire Retry once and Abort second (actual={})",
        turn_err_retries.load(Ordering::Relaxed)
    );

    let _ = handle.close(SessionCloseReason::Completed, None).await?;
    let _ = sampler.shutdown().await;
    let _ = sampler_task.await;
    Ok(())
}

/// Tests protocol serialization extreme edges:
/// 1) `AnthropicMessages` with `ReasoningConfig::Budget(1024)` when `max_output_tokens = 256` (`budget >= max_tokens`!)
/// 2) `OpenAiChatCompletions` with `OwnedHostedTool::WebSearch` (unsupported protocol!)
/// 3) Multi-segment `SystemPrompt` with `CacheControl::ephemeral()` + empty segment + `ToolChoice::None` / `Required`!
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn l5_protocol_serialization_extremes_budget_gt_max_tokens_hosted_tools_and_tool_choice()
-> TestResult {
    let env = load_live_env()?;
    let tmp = workspace_temp_dir("l5_")?;
    let ws = tmp.path().join("ws");
    fs::create_dir_all(&ws)?;
    fs::write(ws.join("tc.txt"), "TC_OK")?;
    let (sampler, sampler_task) = spawn_live_sampler();
    let (registry, _counters, _slow_rx) = build_real_crazy_tool_registry(ws, 1, false)?;

    // 1. AnthropicMessages with budget_tokens=1024 > max_output_tokens=256!
    let dir1 = tmp.path().join("anth_budget");
    let mut anth = build_active_model(
        &env,
        ApiProtocol::AnthropicMessages,
        &env.model,
        32_768,
        256,
    )?;
    anth.reasoning_config = Some(ReasoningConfig::Budget {
        budget_tokens: ThinkingBudget::try_new(1024).map_err(|e| fail(format!("tb: {e}")))?,
        summary: None,
    });
    let s1 = PromptSegmentSource::try_new(Arc::<str>::from("seg1"))
        .map_err(|e| fail(format!("s: {e}")))?;
    let s2 = PromptSegmentSource::try_new(Arc::<str>::from("seg2"))
        .map_err(|e| fail(format!("s: {e}")))?;
    let multi_sys = Arc::new(SystemPrompt::new(vec![
        SystemPromptSegment::new(s1, "You are concise.").with_cache_control(CacheControl::ephemeral()),
        SystemPromptSegment::new(s2, ""), // empty segment!
    ]));

    let (ev_tx1, mut ev_rx1) = mpsc::channel(1024);
    let h1 = Session::create(
        default_identity(abs_path(tmp.path())?, Some("anth-budget")),
        SessionPaths::try_from_dir(&dir1)?,
        SessionConfig {
            mode: make_mode("code")?,
            active_model: anth,
            system_prompt: Some(multi_sys),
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

    let mut r1 = Vec::new();
    let _ = h1
        .mail
        .push(
            Prompt::user_text(PromptId::now_v7(), ts_now(), "Say BUDGET_TEST."),
            FollowUpMode::Single,
        )
        .await?;
    let out1 = wait_for_loop_finished(&mut ev_rx1, &mut r1, Duration::from_secs(60)).await?;
    // Check whether serialization failed or server accepted/rejected cleanly (no panic!)
    assert!(
        matches!(out1, LoopOutcome::Completed | LoopOutcome::Failed),
        "unexpected outcome for Anthropic budget > max_tokens: {out1:?}"
    );
    let _ = h1.close(SessionCloseReason::Completed, None).await?;

    // 2. OpenAiChatCompletions with HostedTool::WebSearch + ToolChoice::None!
    let dir2 = tmp.path().join("hosted_chat");
    let mut chat = build_active_model(
        &env,
        ApiProtocol::OpenAiChatCompletions,
        &env.model,
        32_768,
        256,
    )?;
    chat.hosted_tools = vec![OwnedHostedTool::WebSearch];
    let mut tool_rt = build_tool_runtime(None, OutputOrder::Submission, 2);
    tool_rt.tool_choice = Some(ToolChoice::None);
    tool_rt.parallel_tool_calls = Some(false);

    let (ev_tx2, mut ev_rx2) = mpsc::channel(1024);
    let h2 = Session::create(
        default_identity(abs_path(tmp.path())?, Some("hosted-chat")),
        SessionPaths::try_from_dir(&dir2)?,
        SessionConfig {
            mode: make_mode("code")?,
            active_model: chat,
            system_prompt: None,
            loop_config: fast_loop_config(),
            capacities: default_capacities()?,
            max_agent_depth: 3,
        },
        SessionRuntime {
            tool_registry: registry,
            tool_runtime: tool_rt,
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

    let mut r2 = Vec::new();
    let _ = h2
        .mail
        .push(
            Prompt::user_text(PromptId::now_v7(), ts_now(), "Say HOSTED_NONE_OK."),
            FollowUpMode::Single,
        )
        .await?;
    let out2 = wait_for_loop_finished(&mut ev_rx2, &mut r2, Duration::from_secs(60)).await?;
    assert!(
        matches!(out2, LoopOutcome::Completed | LoopOutcome::Failed),
        "unexpected outcome for hosted_tools on ChatCompletions: {out2:?}"
    );
    let _ = h2.close(SessionCloseReason::Completed, None).await?;

    let _ = sampler.shutdown().await;
    let _ = sampler_task.await;
    Ok(())
}

/// Real OS storage failure mid-session: replace `meta.json` with a directory so atomic rename fails!
/// Verifies fail-closed `SessionLoopError::Storage` and clean session termination (no panic or hang!).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn l6_real_os_storage_failure_mid_session_fails_closed() -> TestResult {
    let env = load_live_env()?;
    let tmp = workspace_temp_dir("l6_")?;
    let sess_dir = tmp.path().join("storage_fail");
    let (sampler, sampler_task) = spawn_live_sampler();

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
    let mut ev_rx = bundle.event_rx;
    let handle = bundle.handle;
    let paths = bundle.paths.clone();

    // Sabotage disk: remove meta.json and create a DIRECTORY named meta.json (with a file inside)!
    fs::remove_file(paths.meta.as_path())?;
    fs::create_dir_all(paths.meta.as_path())?;
    fs::write(paths.meta.as_path().join("blocker"), b"cannot rename file over non-empty dir")?;

    let _ = handle
        .mail
        .push(
            Prompt::user_text(PromptId::now_v7(), ts_now(), "Say STORAGE_FAIL."),
            FollowUpMode::Single,
        )
        .await?;

    let drain = tokio::spawn(async move {
        while ev_rx.recv().await.is_some() {}
    });
    let join_res = timeout(Duration::from_secs(60), handle.join())
        .await
        .map_err(|_| fail("session hung on real OS storage failure!"))?;
    let _ = drain.await;
    assert!(
        matches!(join_res, Err(SessionLoopError::Storage(_))),
        "expected SessionLoopError::Storage when meta.json rename fails, got {join_res:?}"
    );
    sleep(Duration::from_millis(20)).await;

    let _ = sampler.shutdown().await;
    let _ = sampler_task.await;
    Ok(())
}
