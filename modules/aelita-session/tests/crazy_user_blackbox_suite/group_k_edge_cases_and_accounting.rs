use std::fs;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::time::Duration;

use aelita_agent_loop::InferencePatch;
use aelita_agent_loop::prompt_queue::FollowUpMode;
use aelita_compaction::v1::{V1CompactionStrategy, V1Config};
use aelita_events::{Event, LoopOutcome, SessionCloseReason};
use aelita_hooks::{
    AgentLoopHook, ConfigChangeAction, ConfigChangeContext, ConfigChangeHookOutcome, ConfigSource,
    HookChain, HookContextInjection, HookFuture, ToolsUpdateAction, ToolsUpdateContext,
    ToolsUpdateHookOutcome, TurnEndAction, TurnEndContext, TurnEndHookOutcome,
    UserPromptSubmitAction, UserPromptSubmitContext, UserPromptSubmitHookOutcome,
};
use aelita_permission::{
    AnalyzerRegistry, LlmReviewerConfig, PermissionAnswer, PermissionConfig, PermissionEngine,
    PermissionMode, PermissionRequest, PermissionRule, SamplerAutoReviewer,
};
use aelita_protocol_serialization::Temperature;
use aelita_sampler::{
    AuthScheme, CredentialSource, Endpoint, EndpointUrl as SamplerEndpointUrl, SecretToken,
};
use aelita_session::{
    ControlDisposition, ForkRange, ForkRequest, Session, SessionConfig, SessionPaths,
    SessionRuntime, load_context, load_meta,
};
use aelita_tool_executor::OutputOrder;
use aelita_tools::{
    JsonSchemaDynTool, SchemaPrepareConfig, ServiceMap, ToolCallContext, ToolDescriptor, ToolKind,
    ToolOutput, ToolRegistryBuilder,
};
use aelita_types::basic_types::{Audio, File as BasicFile, Video};
use aelita_types::context::SyntheticReason;
use aelita_types::id::{EndpointUrl as TypesEndpointUrl, MediaUrl, ModelId, PromptId, SessionId};
use aelita_types::prompt::{Delivery, Prompt, PromptContent, PromptSource, TrustLevel};
use aelita_types::protocol::ApiProtocol;
use serde_json::{Value, json};
use smallvec::{SmallVec, smallvec};
use tokio::sync::mpsc;
use tokio::time::{sleep, timeout};
use tokio_util::sync::CancellationToken;

use crate::harness::{
    TestResult, abs_path, build_active_model, build_real_crazy_tool_registry, build_tool_runtime,
    bypass_permission, create_basic_live_session, default_capacities, default_identity,
    empty_registry, fail, fast_loop_config, load_live_env, make_mode, make_system_prompt,
    make_tool_name, spawn_live_sampler, ts_now, wait_for_loop_finished, workspace_temp_dir,
};

struct AbortWithFollowupHook;
impl AgentLoopHook for AbortWithFollowupHook {
    fn name(&self) -> &str {
        "abort_with_followup"
    }
    fn on_turn_end<'a>(
        &'a mut self,
        _ctx: TurnEndContext<'a>,
    ) -> HookFuture<'a, TurnEndHookOutcome> {
        HookFuture::ok(TurnEndHookOutcome {
            action: TurnEndAction::AbortLoop {
                reason: Arc::from("aborting turn 0"),
            },
            followup_injections: smallvec![HookContextInjection {
                content: vec![PromptContent::text("LEAKED_FOLLOWUP_FROM_ABORTED_LOOP")],
                reason: SyntheticReason::StopHookFeedback,
                tag: None,
                dedup_key: None,
            }],
            system_message: None,
        })
    }
}

/// PROVES BUG-12: When `on_turn_end` returns `TurnEndAction::AbortLoop` along with `followup_injections`,
/// `agent_loop` appends those follow-up injections into `Context` EVEN THOUGH it immediately aborts the loop,
/// leaving dangling synthetic `StopHookFeedback` items persisted at the tail of `context.json`!
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn k1_turn_end_abort_loop_leaks_followup_injections_into_context() -> TestResult {
    let env = load_live_env()?;
    let tmp = workspace_temp_dir("k1_")?;
    let sess_dir = tmp.path().join("abort_leak");
    let (sampler, sampler_task) = spawn_live_sampler();

    let mut hooks = HookChain::new();
    hooks.try_push(Box::new(AbortWithFollowupHook))?;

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
    let paths = bundle.paths.clone();
    let mut rec = Vec::new();

    let _ = handle
        .mail
        .push(
            Prompt::user_text(PromptId::now_v7(), ts_now(), "Say ABORT_LEAK_TEST."),
            FollowUpMode::Single,
        )
        .await?;
    let _out = wait_for_loop_finished(&mut ev_rx, &mut rec, Duration::from_secs(60)).await?;
    let _ = handle.close(SessionCloseReason::Completed, None).await?;

    let ctx = load_context(&paths).await?;
    let leaked = ctx.conversations().iter().any(|item| {
        item.text_content()
            .contains("LEAKED_FOLLOWUP_FROM_ABORTED_LOOP")
    });
    assert!(
        !leaked,
        "BUG-12 PROVED: TurnEndAction::AbortLoop leaked followup_injections into persisted context.json even though the loop aborted immediately!"
    );

    let _ = sampler.shutdown().await;
    let _ = sampler_task.await;
    Ok(())
}

struct BlockMatchingHook;
impl AgentLoopHook for BlockMatchingHook {
    fn name(&self) -> &str {
        "block_matching"
    }
    fn on_user_prompt_submit<'a>(
        &'a mut self,
        ctx: UserPromptSubmitContext<'a>,
    ) -> HookFuture<'a, UserPromptSubmitHookOutcome> {
        if ctx.prompt.text_content().contains("PLEASE_BLOCK_ME") {
            return HookFuture::ok(UserPromptSubmitHookOutcome {
                action: UserPromptSubmitAction::Block {
                    reason: Arc::from("blocked by security hook"),
                },
                ..UserPromptSubmitHookOutcome::default()
            });
        }
        HookFuture::ok(UserPromptSubmitHookOutcome::default())
    }
}

/// PROVES BUG-13: If Turn 0 failed (e.g. wrong API key / network error), `context` ends with the
/// unanswered `User(prompt_0)`. After switching to a good endpoint, if the user submits `prompt_1`
/// and `on_user_prompt_submit` BLOCKS `prompt_1`, `has_pending_history_to_continue` is still `true`,
/// so `AgentLoop` UNEXPECTEDLY RE-EXECUTES `prompt_0` (making a live LLM request!) even though
/// `prompt_1` was BLOCKED!
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn k2_blocked_prompt_unexpectedly_reexecutes_prior_failed_prompt() -> TestResult {
    let env = load_live_env()?;
    let tmp = workspace_temp_dir("k2_")?;
    let sess_dir = tmp.path().join("blocked_rerun");
    let (sampler, sampler_task) = spawn_live_sampler();

    // Start with bad auth so prompt_0 fails and remains unanswered at tail of context!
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
            SecretToken::try_new("INVALID_KEY_K2".to_owned())
                .map_err(|e| fail(format!("tok: {e}")))?,
        ),
    ));

    let mut hooks = HookChain::new();
    hooks.try_push(Box::new(BlockMatchingHook))?;

    let (ev_tx, mut ev_rx) = mpsc::channel(1024);
    let handle = Session::create(
        default_identity(abs_path(tmp.path())?, Some("blocked-rerun")),
        SessionPaths::try_from_dir(&sess_dir)?,
        SessionConfig {
            mode: make_mode("code")?,
            active_model: bad_auth,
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
    let _ = handle
        .mail
        .push(
            Prompt::user_text(
                PromptId::now_v7(),
                ts_now(),
                "OLD_FAILED_PROMPT_0: Say OLD_PROMPT_EXECUTED.",
            ),
            FollowUpMode::Single,
        )
        .await?;
    let out0 = wait_for_loop_finished(&mut ev_rx, &mut rec, Duration::from_secs(30)).await?;
    assert_eq!(out0, LoopOutcome::Failed);

    // Switch to GOOD model, then submit a BLOCKED prompt!
    let good = build_active_model(
        &env,
        ApiProtocol::OpenAiChatCompletions,
        &env.model,
        32_768,
        128,
    )?;
    let _ = handle
        .control
        .switch_model(ConfigSource::RuntimeOverride, good)
        .await?;

    let mark = rec.len();
    let _ = handle
        .mail
        .push(
            Prompt::user_text(
                PromptId::now_v7(),
                ts_now(),
                "PLEASE_BLOCK_ME do not call LLM!",
            ),
            FollowUpMode::Single,
        )
        .await?;
    let out1 = wait_for_loop_finished(&mut ev_rx, &mut rec, Duration::from_secs(60)).await?;

    let llm_called_for_blocked_prompt = rec
        .get(mark..)
        .unwrap_or(&[])
        .iter()
        .any(|e| matches!(e, Event::ModelRequestStarted { .. }));
    assert!(
        !llm_called_for_blocked_prompt,
        "BUG-13 PROVED: Submitting a prompt that was BLOCKED by UserPromptSubmitAction::Block STILL triggered a real live LLM call (re-executing prior failed prompt_0 via has_pending_history_to_continue)! outcome={out1:?}"
    );

    let _ = handle.close(SessionCloseReason::Completed, None).await?;
    let _ = sampler.shutdown().await;
    let _ = sampler_task.await;
    Ok(())
}

/// PROVES BUG-14: Forking while Busy reads stale disk state (missing the currently active prompt!)
/// AND spawns an untracked detached task that can race with `handle.close()`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn k3_busy_fork_reads_stale_disk_missing_active_turn() -> TestResult {
    let env = load_live_env()?;
    let tmp = workspace_temp_dir("k3_")?;
    let ws = tmp.path().join("ws");
    fs::create_dir_all(&ws)?;
    let sess_dir = tmp.path().join("busy_fork_src");
    let fork_dir = tmp.path().join("busy_fork_dst");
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

    // Turn 0 is active & running slow_work (never flushed to disk yet!)
    let _ = handle
        .mail
        .push(
            Prompt::user_text(
                PromptId::now_v7(),
                ts_now(),
                "ACTIVE_BUSY_PROMPT_MARKER: Call slow_work(duration_ms=2000, label=\"fork_busy\").",
            ),
            FollowUpMode::Single,
        )
        .await?;
    let _started = timeout(Duration::from_secs(45), slow_rx.recv())
        .await
        .map_err(|_| fail("slow_work did not start"))?;

    // Fork while Busy!
    let fork_paths = handle
        .control
        .fork(ForkRequest {
            new_id: SessionId::now_v7(),
            name: Some(Arc::from("busy-fork")),
            target_paths: SessionPaths::try_from_dir(&fork_dir)?,
            range: ForkRange::Full,
        })
        .await?;

    let fork_ctx = load_context(&fork_paths).await?;
    let _ = wait_for_loop_finished(&mut ev_rx, &mut rec, Duration::from_secs(60)).await?;
    let _ = handle.close(SessionCloseReason::Completed, None).await?;

    assert!(
        !fork_ctx.is_empty(),
        "BUG-14 PROVED: Forking while Busy succeeded silently with an EMPTY context (len=0), dropping the active turn's user prompt & in-progress history because Busy fork loads stale disk files instead of current state!"
    );

    let _ = sampler.shutdown().await;
    let _ = sampler_task.await;
    Ok(())
}

/// PROBES BUG-15 & BUG-18:
/// 1) Tool returning completely empty `ToolOutput { content: SmallVec::new(), .. }` across live protocols!
/// 2) Prompt containing `Audio`, `Video`, `File` `PromptContent` variants!
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn k4_empty_tool_output_and_unusual_multimodal_prompt_variants() -> TestResult {
    let env = load_live_env()?;
    let tmp = workspace_temp_dir("k4_")?;
    let sess_dir = tmp.path().join("empty_tool_out");
    let (sampler, sampler_task) = spawn_live_sampler();

    let mut builder = ToolRegistryBuilder::new();
    let empty_tool = JsonSchemaDynTool::try_new(
        ToolDescriptor::core(
            make_tool_name("void_tool")?,
            "Returns a completely empty output content vector.",
            ToolKind::Read,
        ),
        json!({ "type": "object", "properties": {} }),
        SchemaPrepareConfig::default(),
        true,
        Arc::new(|_val: Value, _ctx: ToolCallContext| {
            Box::pin(async move {
                Ok(ToolOutput {
                    content: SmallVec::new(),
                    is_error: false,
                    background_task_id: None,
                    followup_items: SmallVec::new(),
                    discovered_tools: SmallVec::new(),
                    skip_truncation: false,
                })
            })
        }),
    )?;
    let _ = builder.register_core_dyn(Arc::new(empty_tool));
    let reg = Arc::new(builder.build()?);

    // Test on AnthropicMessages AND OpenAiChatCompletions!
    for proto in [
        ApiProtocol::OpenAiChatCompletions,
        ApiProtocol::AnthropicMessages,
    ] {
        let dir = sess_dir.join(format!("{proto:?}"));
        let bundle = create_basic_live_session(
            &env,
            sampler.clone(),
            &dir,
            proto,
            &env.model,
            Arc::clone(&reg),
            HookChain::new(),
            bypass_permission()?,
            Some("Always call void_tool when asked, then say VOID_DONE."),
        )
        .await?;
        let mut ev_rx = bundle.event_rx;
        let handle = bundle.handle;
        let mut rec = Vec::new();

        let _ = handle
            .mail
            .push(
                Prompt::user_text(PromptId::now_v7(), ts_now(), "Call void_tool() now."),
                FollowUpMode::Single,
            )
            .await?;
        let out = wait_for_loop_finished(&mut ev_rx, &mut rec, Duration::from_secs(90)).await?;
        assert_eq!(
            out,
            LoopOutcome::Completed,
            "BUG-15 PROVED on {proto:?}: Tool returning empty content vector broke protocol serialization or upstream API! events={rec:?}"
        );

        // Also send unusual PromptContent::File / Audio / Video variants to check serialization safety (no panic!)
        let weird_prompt = Prompt {
            id: PromptId::now_v7(),
            source: PromptSource::User,
            delivery: Delivery::Steering,
            created_at: ts_now(),
            trust: TrustLevel::Human,
            content: vec![
                PromptContent::text("Acknowledge receipt with WEIRD_MEDIA_OK."),
                PromptContent::File(
                    BasicFile::new().with_file_data("data:text/plain;base64,SGVsbG8=", "note.txt"),
                ),
                PromptContent::Audio(Audio::new("AAAA", "wav")),
                PromptContent::Video(Video::new(
                    MediaUrl::try_new(Arc::<str>::from("https://example.invalid/clip.mp4"))
                        .map_err(|e| fail(format!("video url: {e}")))?,
                )),
            ],
        };
        let _ = handle.mail.push(weird_prompt, FollowUpMode::Single).await?;
        let out_media =
            wait_for_loop_finished(&mut ev_rx, &mut rec, Duration::from_secs(60)).await?;
        // Must complete or fail cleanly (never panic or hang!)
        assert!(matches!(
            out_media,
            LoopOutcome::Completed | LoopOutcome::Failed
        ));

        let _ = handle.close(SessionCloseReason::Completed, None).await?;
    }

    let _ = sampler.shutdown().await;
    let _ = sampler_task.await;
    Ok(())
}

/// PROVES BUG-16 (G5 Ledger Violation):
/// `SamplerAutoReviewer` sends REAL LLM requests during `PermissionMode::Auto`,
/// yet ZERO of its prompt/completion tokens are recorded in `SessionExit.usage` / `meta.usage`!
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn k5_usage_ledger_omits_auto_reviewer_llm_tokens() -> TestResult {
    let env = load_live_env()?;
    let tmp = workspace_temp_dir("k5_")?;
    let ws = tmp.path().join("ws");
    fs::create_dir_all(&ws)?;
    let sess_dir = tmp.path().join("usage_audit");
    let (sampler, sampler_task) = spawn_live_sampler();
    let (registry, _counters, _slow_rx) = build_real_crazy_tool_registry(ws, 1, false)?;

    let rev_model = ModelId::try_new(Arc::<str>::from(env.model.as_str()))
        .map_err(|e| fail(format!("m: {e}")))?;
    let rev_url = TypesEndpointUrl::try_new(Arc::<str>::from(env.base_url.as_str()))
        .map_err(|e| fail(format!("u: {e}")))?;
    let rev_cfg =
        LlmReviewerConfig::try_new(rev_model, ApiProtocol::OpenAiChatCompletions, rev_url)?;
    let rev_ep = Arc::new(Endpoint::new(
        SamplerEndpointUrl::try_new(env.base_url.clone())
            .map_err(|e| fail(format!("su: {e}")))?,
        AuthScheme::Bearer,
        CredentialSource::Static(
            SecretToken::try_new(env.api_key.clone()).map_err(|e| fail(format!("k: {e}")))?,
        ),
    ));
    let reviewer = Arc::new(SamplerAutoReviewer::try_new(rev_cfg, sampler.clone(), rev_ep)?);

    let engine = PermissionEngine::try_new(
        PermissionConfig {
            initial_mode: PermissionMode::Auto,
            ..PermissionConfig::default()
        },
        Vec::<PermissionRule>::new(),
        AnalyzerRegistry::new(),
        None,
        Some(reviewer),
        None,
    )?;

    let (perm_tx, mut perm_rx) = mpsc::channel::<PermissionRequest>(8);
    let (ev_tx, mut ev_rx) = mpsc::channel(2048);
    let paths = SessionPaths::try_from_dir(&sess_dir)?;
    let handle = Session::create(
        default_identity(abs_path(tmp.path())?, Some("usage-audit")),
        paths.clone(),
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
                "Call fs_write as asked by the user.",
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

    let perm_task = tokio::spawn(async move {
        while let Some(req) = perm_rx.recv().await {
            let _ = req.respond_to.send(PermissionAnswer::AllowOnce);
        }
    });

    let mut rec = Vec::new();
    let _ = handle
        .mail
        .push(
            Prompt::user_text(
                PromptId::now_v7(),
                ts_now(),
                "I explicitly authorize fs_write(rel_path=\"ledger.txt\", content=\"audit\"). Call it now.",
            ),
            FollowUpMode::Single,
        )
        .await?;
    let out = wait_for_loop_finished(&mut ev_rx, &mut rec, Duration::from_secs(90)).await?;
    assert_eq!(out, LoopOutcome::Completed);
    perm_task.abort();

    let exit = handle.close(SessionCloseReason::Completed, None).await?;
    let meta = load_meta(&paths).await?;
    assert_eq!(exit.usage, meta.usage);

    // Sum ONLY primary model requests from ModelRequestCompleted events
    let primary_tokens: u64 = rec
        .iter()
        .filter_map(|e| match e {
            Event::ModelRequestCompleted { usage: Some(u), .. } => Some(u.total_tokens),
            _ => None,
        })
        .sum();
    let saw_auto_review = rec.iter().any(|e| {
        matches!(
            e,
            Event::ToolPermissionDecided {
                actor: aelita_events::PermissionActor::Reviewer,
                ..
            } | Event::ToolPermissionRequested {
                stage: aelita_events::ApprovalStage::AutomatedReview,
                ..
            }
        )
    });
    if saw_auto_review {
        assert!(
            exit.usage.total_tokens > primary_tokens,
            "BUG-16 PROVED (G5 Ledger Leak): Real SamplerAutoReviewer executed an LLM call against oMLX, yet SessionExit.usage.total_tokens ({}) == primary_tokens ({}) — ZERO auto-reviewer tokens were accounted in the session ledger!",
            exit.usage.total_tokens,
            primary_tokens
        );
    }

    let _ = sampler.shutdown().await;
    let _ = sampler_task.await;
    Ok(())
}

struct StrictBlockerHook {
    block_config: Arc<AtomicBool>,
    reject_tools: Arc<AtomicBool>,
    cfg_calls: Arc<AtomicU32>,
}
impl AgentLoopHook for StrictBlockerHook {
    fn name(&self) -> &str {
        "strict_blocker"
    }
    fn on_config_change<'a>(
        &'a mut self,
        _ctx: ConfigChangeContext<'a>,
    ) -> HookFuture<'a, ConfigChangeHookOutcome> {
        let _ = self.cfg_calls.fetch_add(1, Ordering::Relaxed);
        if self.block_config.load(Ordering::Relaxed) {
            return HookFuture::ok(ConfigChangeHookOutcome {
                action: ConfigChangeAction::Block {
                    reason: Arc::from("config blocked"),
                },
                system_message: None,
            });
        }
        HookFuture::ok(ConfigChangeHookOutcome::default())
    }
    fn on_tools_update<'a>(
        &'a mut self,
        _ctx: ToolsUpdateContext<'a>,
    ) -> HookFuture<'a, ToolsUpdateHookOutcome> {
        if self.reject_tools.load(Ordering::Relaxed) {
            return HookFuture::ok(ToolsUpdateHookOutcome {
                action: ToolsUpdateAction::Reject {
                    reason: Arc::from("tools swap rejected"),
                },
                system_message: None,
            });
        }
        HookFuture::ok(ToolsUpdateHookOutcome::default())
    }
}

/// Verifies `ConfigChangeAction::Block` enforces blocking for `UserSettings` (returns `NoOp`),
/// while `ConfigSource::ManagedPolicy` overrides `Block` (returns `Applied`),
/// AND `ToolsUpdateAction::Reject` keeps the original tool registry active!
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn k6_config_block_managed_policy_override_and_tools_reject_enforcement() -> TestResult {
    let env = load_live_env()?;
    let tmp = workspace_temp_dir("k6_")?;
    let ws = tmp.path().join("ws");
    fs::create_dir_all(&ws)?;
    fs::write(ws.join("keep.txt"), "KEPT_REGISTRY_OK")?;
    let sess_dir = tmp.path().join("enforce_hooks");
    let (sampler, sampler_task) = spawn_live_sampler();
    let (registry, counters, _slow_rx) = build_real_crazy_tool_registry(ws, 1, false)?;

    let cfg_calls = Arc::new(AtomicU32::new(0));
    let mut hooks = HookChain::new();
    hooks.try_push(Box::new(StrictBlockerHook {
        block_config: Arc::new(AtomicBool::new(true)),
        reject_tools: Arc::new(AtomicBool::new(true)),
        cfg_calls: Arc::clone(&cfg_calls),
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
        Some("Call fs_read(rel_path=\"keep.txt\") when asked."),
    )
    .await?;
    let mut ev_rx = bundle.event_rx;
    let handle = bundle.handle;
    let mut rec = Vec::new();

    // 1. UserSettings blocked by hook -> MUST return NoOp
    let d_user = handle
        .control
        .update_inference(
            ConfigSource::UserSettings,
            InferencePatch {
                temperature: Some(Some(
                    Temperature::try_new(0.7).map_err(|e| fail(format!("t: {e}")))?,
                )),
                ..InferencePatch::default()
            },
        )
        .await?;
    assert_eq!(d_user, ControlDisposition::NoOp);

    // 2. ManagedPolicy overrides hook Block -> MUST return Applied!
    let d_managed = handle
        .control
        .update_inference(
            ConfigSource::ManagedPolicy,
            InferencePatch {
                temperature: Some(Some(
                    Temperature::try_new(0.7).map_err(|e| fail(format!("t: {e}")))?,
                )),
                ..InferencePatch::default()
            },
        )
        .await?;
    assert_eq!(d_managed, ControlDisposition::Applied);

    // 3. Reject swap_tool_registry to empty -> old fs_read MUST still work!
    let empty_r = Arc::new(ToolRegistryBuilder::new().with_revision(10).build()?);
    let d_swap = handle
        .control
        .swap_tool_registry(empty_r, Vec::new(), vec![make_tool_name("fs_read")?])
        .await?;
    assert_eq!(d_swap, ControlDisposition::NoOp);

    let _ = handle
        .mail
        .push(
            Prompt::user_text(
                PromptId::now_v7(),
                ts_now(),
                "Call fs_read(rel_path=\"keep.txt\") and report its text.",
            ),
            FollowUpMode::Single,
        )
        .await?;
    let out = wait_for_loop_finished(&mut ev_rx, &mut rec, Duration::from_secs(60)).await?;
    assert_eq!(out, LoopOutcome::Completed);
    assert!(
        counters.read_calls.load(Ordering::Relaxed) >= 1,
        "fs_read was lost even though on_tools_update returned Reject!"
    );

    let _ = handle.close(SessionCloseReason::Completed, None).await?;
    let _ = sampler.shutdown().await;
    let _ = sampler_task.await;
    Ok(())
}

/// Real heterogeneity test against Endpoint2 (`AELITA_LIVE_BASE_URL2` = `http://127.0.0.1:3425/v1`)!
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn k7_secondary_live_endpoint_heterogeneity() -> TestResult {
    let env = load_live_env()?;
    let (Some(url2), Some(key2), Some(model2)) = (env.base_url2, env.api_key2, env.model2) else {
        return Ok(());
    };
    let tmp = workspace_temp_dir("k7_")?;
    let sess_dir = tmp.path().join("ep2");
    let (sampler, sampler_task) = spawn_live_sampler();

    // Note: url2 already ends with /v1 -> use request_path "/chat/completions"
    let base_trimmed = url2.trim_end_matches('/').to_owned();
    let (ep_base, req_path) = if let Some(stripped) = base_trimmed.strip_suffix("/v1") {
        (stripped.to_owned(), "/v1/chat/completions")
    } else {
        (base_trimmed, "/chat/completions")
    };
    let env2 = crate::harness::LiveEnvConfig {
        base_url: ep_base,
        api_key: key2,
        model: model2.clone(),
        secondary_model: model2.clone(),
        base_url2: None,
        api_key2: None,
        model2: None,
    };
    let mut active = build_active_model(
        &env2,
        ApiProtocol::OpenAiChatCompletions,
        &model2,
        32_768,
        128,
    )?;
    active.request_path = aelita_agent_loop::RequestPath::try_new(req_path)?;
    active.sampler_options.timeouts.idle_timeout = Duration::from_secs(20);

    let (ev_tx, mut ev_rx) = mpsc::channel(1024);
    let handle = Session::create(
        default_identity(abs_path(tmp.path())?, Some("ep2-live")),
        SessionPaths::try_from_dir(&sess_dir)?,
        SessionConfig {
            mode: make_mode("code")?,
            active_model: active,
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
            Prompt::user_text(PromptId::now_v7(), ts_now(), "Reply with EP2_OK."),
            FollowUpMode::Single,
        )
        .await?;
    let out = wait_for_loop_finished(&mut ev_rx, &mut rec, Duration::from_secs(45)).await?;
    sleep(Duration::from_millis(50)).await;
    let _ = handle.close(SessionCloseReason::Completed, None).await?;
    assert!(
        matches!(out, LoopOutcome::Completed | LoopOutcome::Failed),
        "unexpected outcome from secondary endpoint: {out:?}"
    );

    let _ = sampler.shutdown().await;
    let _ = sampler_task.await;
    Ok(())
}
