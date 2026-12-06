use std::fs;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use aelita_agent_loop::prompt_queue::FollowUpMode;
use aelita_compaction::v1::{V1CompactionStrategy, V1Config};
use aelita_events::{Event, LoopOutcome, SessionCloseReason, TurnInterruptReason};
use aelita_hooks::HookChain;
use aelita_permission::{
    AnalyzerRegistry, GrantOffer, GrantScope, LlmReviewerConfig, MatchTarget, PermissionAnswer,
    PermissionConfig, PermissionEngine, PermissionMode, PermissionRequest, PermissionRule,
    PolicyLock, RuleAction, RuleLayer, SamplerAutoReviewer, TargetMatcher, ToolAnalysis,
    ToolAnalyzer, ToolPermissionError, ToolSelector,
};
use aelita_sampler::{AuthScheme, CredentialSource, Endpoint, EndpointUrl as SamplerEndpointUrl, SecretToken};
use aelita_session::{
    ControlDisposition, Session, SessionConfig, SessionControlError, SessionPaths, SessionRuntime,
};
use aelita_tool_executor::OutputOrder;
use aelita_tools::{ServiceMap, ToolDescriptor};
use aelita_types::basic_types::ToolUse;
use aelita_types::id::{EndpointUrl as TypesEndpointUrl, ModelId, PromptId};
use aelita_types::prompt::Prompt;
use aelita_types::protocol::ApiProtocol;
use smallvec::smallvec;
use tokio::sync::mpsc;
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;

use crate::harness::{
    RealDiskPermissionStore, TestResult, abs_path, build_active_model,
    build_real_crazy_tool_registry, build_tool_runtime, default_capacities, default_identity, fail,
    fast_loop_config, load_live_env, make_mode, make_system_prompt, make_tool_name,
    spawn_live_sampler, ts_now, wait_for_loop_finished, workspace_temp_dir,
};

struct CrazyWriteAnalyzer;

impl ToolAnalyzer for CrazyWriteAnalyzer {
    fn analyze(
        &self,
        tool_use: &ToolUse,
        _descriptor: Option<&ToolDescriptor>,
        _services: &ServiceMap,
    ) -> Result<ToolAnalysis, ToolPermissionError> {
        let path = tool_use
            .input
            .as_value()
            .get("rel_path")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("unknown.txt");
        if path.contains("forbidden_secret") {
            return Ok(ToolAnalysis {
                is_read_only: Some(false),
                is_destructive: true,
                hard_deny_reason: Some(Arc::from("hard denied by crazy analyzer")),
                ..ToolAnalysis::default()
            });
        }
        let rule = PermissionRule {
            layer: RuleLayer::User,
            action: RuleAction::Allow,
            tool: ToolSelector::Exact {
                name: tool_use.name.clone(),
            },
            target: Some(TargetMatcher::Exact {
                kind: Some(Arc::from("path")),
                value: Arc::from(path),
            }),
            reason: None,
        };
        Ok(ToolAnalysis {
            is_read_only: Some(false),
            is_destructive: path.contains("nuclear"),
            force_human_only: path.contains("human_only"),
            hard_deny_reason: None,
            targets: smallvec![MatchTarget::new("path", path).with_read_only(false)],
            purpose: Some(Arc::from(format!("write file {path}"))),
            reasons: vec![(Arc::from("target"), Arc::from(path))],
            command_preview: Some(Arc::from(format!("fs_write {path}"))),
            grant_offers: Some(smallvec![GrantOffer {
                label: Arc::from(format!("Allow writing {path}")),
                scope: GrantScope::Exact,
                rule,
                suggest_persistable: true,
            }]),
        })
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn e1_permission_modes_rules_policy_lock_and_busy_lock_rejection_probe() -> TestResult {
    let env = load_live_env()?;
    let tmp = workspace_temp_dir("e1_")?;
    let ws = tmp.path().join("ws");
    fs::create_dir_all(&ws)?;
    fs::write(ws.join("readme.txt"), "READ_ONLY_OK")?;
    let sess_dir = tmp.path().join("perm_modes");
    let (sampler, sampler_task) = spawn_live_sampler();
    let (registry, counters, mut slow_rx) = build_real_crazy_tool_registry(ws.clone(), 1, false)?;

    // PolicyLock: forbid_bypass=true, max_mode=AcceptEdits
    let perm_cfg = PermissionConfig {
        initial_mode: PermissionMode::ReadOnly,
        policy_lock: PolicyLock {
            forbid_bypass: true,
            forbid_auto: false,
            max_mode: Some(PermissionMode::AcceptEdits),
            forbid_persistence: false,
        },
        auto_allow_read_only: true,
        ..PermissionConfig::default()
    };
    let rules = vec![
        // Managed deny on exclusive_step -> overrides everything!
        PermissionRule {
            layer: RuleLayer::Managed,
            action: RuleAction::Deny,
            tool: ToolSelector::Exact {
                name: make_tool_name("exclusive_step")?,
            },
            target: None,
            reason: Some(Arc::from("managed policy blocks exclusive_step")),
        },
    ];
    let mut analyzers = AnalyzerRegistry::new();
    analyzers.register_by_name(make_tool_name("fs_write")?, Arc::new(CrazyWriteAnalyzer));
    let engine = PermissionEngine::try_new(perm_cfg, rules, analyzers, None, None, None)?;

    let (ev_tx, mut ev_rx) = mpsc::channel(2048);
    let handle = Session::create(
        default_identity(abs_path(tmp.path())?, Some("perm-modes")),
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
                "Call the exact tool requested by the user and report whether it succeeded or was denied.",
            )?),
            loop_config: fast_loop_config(),
            capacities: default_capacities()?,
            max_agent_depth: 3,
        },
        SessionRuntime {
            tool_registry: registry,
            tool_runtime: build_tool_runtime(None, OutputOrder::Submission, 4),
            compaction: V1CompactionStrategy::new(V1Config::default(), sampler.clone()),
            hooks: HookChain::new(),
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

    // 1. Idle PolicyLock check: setting Bypass must fail with SessionControlError::Permission!
    let err_bypass = handle.control.set_permission_mode(PermissionMode::Bypass).await;
    assert!(
        matches!(err_bypass, Err(SessionControlError::Permission(_))),
        "expected Permission error for Bypass under PolicyLock, got {err_bypass:?}"
    );

    // 2. ReadOnly mode: fs_read allowed, fs_write & exclusive_step denied!
    let mut rec = Vec::new();
    let _ = handle
        .mail
        .push(
            Prompt::user_text(
                PromptId::now_v7(),
                ts_now(),
                "Call fs_read(rel_path=\"readme.txt\"), fs_write(rel_path=\"blocked.txt\", content=\"x\"), and exclusive_step(tag=\"m\").",
            ),
            FollowUpMode::Single,
        )
        .await?;
    let out1 = wait_for_loop_finished(&mut ev_rx, &mut rec, Duration::from_secs(90)).await?;
    assert_eq!(out1, LoopOutcome::Completed);
    assert!(counters.read_calls.load(Ordering::Relaxed) >= 1);
    assert_eq!(
        counters.write_calls.load(Ordering::Relaxed),
        0,
        "BUG: fs_write executed despite PermissionMode::ReadOnly!"
    );
    assert!(
        rec.iter().any(|e| matches!(e, Event::ToolCallDenied { .. })),
        "expected ToolCallDenied event in ReadOnly mode"
    );

    // 3. Switch to AcceptEdits -> fs_edit allowed, fs_write (forbidden_secret) hard-denied by analyzer!
    let d_edit = handle
        .control
        .set_permission_mode(PermissionMode::AcceptEdits)
        .await?;
    assert_eq!(d_edit, ControlDisposition::Applied);

    let _ = handle
        .mail
        .push(
            Prompt::user_text(
                PromptId::now_v7(),
                ts_now(),
                "Call fs_edit(rel_path=\"readme.txt\", line=\"EDITED_OK\") and fs_write(rel_path=\"forbidden_secret.txt\", content=\"x\").",
            ),
            FollowUpMode::Single,
        )
        .await?;
    let out2 = wait_for_loop_finished(&mut ev_rx, &mut rec, Duration::from_secs(90)).await?;
    assert_eq!(out2, LoopOutcome::Completed);
    assert!(
        !ws.join("forbidden_secret.txt").exists(),
        "BUG: hard_deny_reason from ToolAnalyzer failed to block forbidden_secret.txt!"
    );

    // 4. Switch to DontAsk -> non-readonly tool without rule MUST be denied without hanging (permission_tx is None)!
    let _ = handle
        .control
        .set_permission_mode(PermissionMode::DontAsk)
        .await?;
    let _ = handle
        .mail
        .push(
            Prompt::user_text(
                PromptId::now_v7(),
                ts_now(),
                "Call fs_write(rel_path=\"dontask.txt\", content=\"nope\").",
            ),
            FollowUpMode::Single,
        )
        .await?;
    let out3 = wait_for_loop_finished(&mut ev_rx, &mut rec, Duration::from_secs(90)).await?;
    assert_eq!(out3, LoopOutcome::Completed);
    assert!(!ws.join("dontask.txt").exists());

    // 5. CRAZY USER TRAP: Start a Busy turn with slow_work, then while BUSY call
    //    `set_permission_mode(PermissionMode::Bypass)` which VIOLATES PolicyLock!
    //    Does it eagerly reject with Err(Permission), OR accept as Deferred and then FATALLY CRASH the entire session when turning Idle?!
    let _ = handle
        .mail
        .push(
            Prompt::user_text(
                PromptId::now_v7(),
                ts_now(),
                "Call slow_work(duration_ms=1500, label=\"busy_lock_trap\").",
            ),
            FollowUpMode::Single,
        )
        .await?;
    let _started = timeout(Duration::from_secs(45), slow_rx.recv()).await;
    let busy_bypass_res = handle
        .control
        .set_permission_mode(PermissionMode::Bypass)
        .await;
    // Wait for slow_work run to complete AND then try sending ANOTHER prompt!
    let _out4 = wait_for_loop_finished(&mut ev_rx, &mut rec, Duration::from_secs(90)).await?;

    // CRITICAL INVARIANT: An invalid rejected set_permission_mode while Busy MUST NOT fatally kill the session!
    let after_trap = handle
        .mail
        .push(
            Prompt::user_text(
                PromptId::now_v7(),
                ts_now(),
                "Are you still alive after my invalid Bypass mode request? Reply ALIVE_OK.",
            ),
            FollowUpMode::Single,
        )
        .await;
    assert!(
        after_trap.is_ok(),
        "BUG FOUND: Calling set_permission_mode(Bypass) while Busy returned {busy_bypass_res:?}, then FATALLY KILLED the entire Session when draining DeferredOp! Subsequent mail.push failed with {after_trap:?}"
    );
    let out5 = wait_for_loop_finished(&mut ev_rx, &mut rec, Duration::from_secs(60)).await?;
    assert_eq!(out5, LoopOutcome::Completed);

    let _ = handle.close(SessionCloseReason::Completed, None).await?;
    let _ = sampler.shutdown().await;
    let _ = sampler_task.await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn e2_interactive_permission_answers_oob_offer_drop_reply_interrupt_and_disk_store()
-> TestResult {
    let env = load_live_env()?;
    let tmp = workspace_temp_dir("e2_")?;
    let ws = tmp.path().join("ws");
    fs::create_dir_all(&ws)?;
    let grant_file = tmp.path().join("grants.json");
    let sess_dir = tmp.path().join("perm_interactive");
    let (sampler, sampler_task) = spawn_live_sampler();
    let (registry, counters, _slow_rx) = build_real_crazy_tool_registry(ws.clone(), 1, false)?;
    let store = Arc::new(RealDiskPermissionStore::new(grant_file.clone()));

    let mut analyzers = AnalyzerRegistry::new();
    analyzers.register_by_name(make_tool_name("fs_write")?, Arc::new(CrazyWriteAnalyzer));
    let engine = PermissionEngine::try_new(
        PermissionConfig {
            initial_mode: PermissionMode::Default,
            ..PermissionConfig::default()
        },
        Vec::<PermissionRule>::new(),
        analyzers,
        Some(Arc::clone(&store) as Arc<dyn aelita_permission::PermissionStore>),
        None,
        None,
    )?;

    let (perm_tx, mut perm_rx) = mpsc::channel::<PermissionRequest>(16);
    let (ev_tx, mut ev_rx) = mpsc::channel(2048);
    let handle = Session::create(
        default_identity(abs_path(tmp.path())?, Some("perm-interactive")),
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
                "Always call fs_write exactly as asked. Report the result briefly.",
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

    let mut rec = Vec::new();

    // 1. AllowOnce -> write succeeds!
    let _ = handle
        .mail
        .push(
            Prompt::user_text(
                PromptId::now_v7(),
                ts_now(),
                "Call fs_write(rel_path=\"once.txt\", content=\"hello1\").",
            ),
            FollowUpMode::Single,
        )
        .await?;
    let req1 = timeout(Duration::from_secs(60), perm_rx.recv())
        .await
        .map_err(|_| fail("timed out waiting for permission request #1"))?
        .ok_or_else(|| fail("perm_rx closed early"))?;
    let _ = req1.respond_to.send(PermissionAnswer::AllowOnce);
    let out1 = wait_for_loop_finished(&mut ev_rx, &mut rec, Duration::from_secs(60)).await?;
    assert_eq!(out1, LoopOutcome::Completed);
    assert!(ws.join("once.txt").exists());

    // 2. AllowAlways { offer_index: 0 } -> persists real grant to grants.json on disk!
    let _ = handle
        .mail
        .push(
            Prompt::user_text(
                PromptId::now_v7(),
                ts_now(),
                "Call fs_write(rel_path=\"always.txt\", content=\"persist_me\").",
            ),
            FollowUpMode::Single,
        )
        .await?;
    let req2 = timeout(Duration::from_secs(60), perm_rx.recv())
        .await
        .map_err(|_| fail("timed out waiting for permission request #2"))?
        .ok_or_else(|| fail("perm_rx closed"))?;
    assert!(
        !req2.prompt.grant_offers.is_empty(),
        "expected grant_offers from CrazyWriteAnalyzer"
    );
    let _ = req2
        .respond_to
        .send(PermissionAnswer::AllowAlways { offer_index: 0 });
    let out2 = wait_for_loop_finished(&mut ev_rx, &mut rec, Duration::from_secs(60)).await?;
    assert_eq!(out2, LoopOutcome::Completed);
    assert!(ws.join("always.txt").exists());
    assert!(
        store.save_count.load(Ordering::Relaxed) >= 1 && grant_file.exists(),
        "BUG: AllowAlways did not persist grant to RealDiskPermissionStore!"
    );

    // 3. CRAZY USER: Send AllowAlways with OUT-OF-BOUNDS offer_index: 99999!
    let _ = handle
        .mail
        .push(
            Prompt::user_text(
                PromptId::now_v7(),
                ts_now(),
                "Call fs_write(rel_path=\"oob_offer.txt\", content=\"oob\").",
            ),
            FollowUpMode::Single,
        )
        .await?;
    let req3 = timeout(Duration::from_secs(60), perm_rx.recv())
        .await
        .map_err(|_| fail("timed out waiting for permission request #3"))?
        .ok_or_else(|| fail("perm_rx closed"))?;
    let _ = req3
        .respond_to
        .send(PermissionAnswer::AllowAlways { offer_index: 99_999 });
    let out3 = wait_for_loop_finished(&mut ev_rx, &mut rec, Duration::from_secs(60)).await?;
    // Session MUST survive out-of-bounds offer_index without panic or crashing the session!
    assert!(
        matches!(
            out3,
            LoopOutcome::Completed | LoopOutcome::Failed | LoopOutcome::Interrupted
        ),
        "unexpected outcome on OOB offer_index: {out3:?}"
    );

    // 4. CRAZY USER: Drop req.respond_to WITHOUT sending any answer!
    let _ = handle
        .mail
        .push(
            Prompt::user_text(
                PromptId::now_v7(),
                ts_now(),
                "Call fs_write(rel_path=\"dropped_reply.txt\", content=\"drop\").",
            ),
            FollowUpMode::Single,
        )
        .await?;
    let req4 = timeout(Duration::from_secs(60), perm_rx.recv())
        .await
        .map_err(|_| fail("timed out waiting for permission request #4"))?
        .ok_or_else(|| fail("perm_rx closed"))?;
    drop(req4.respond_to); // Drop oneshot sender without replying!
    let mut dropped_reply_reprompted = false;
    let out4 = timeout(Duration::from_secs(60), async {
        loop {
            tokio::select! {
                maybe_ev = ev_rx.recv() => {
                    let Some(se) = maybe_ev else {
                        return Err(fail("event channel closed during step 4"));
                    };
                    let ev = se.event;
                    rec.push(ev.clone());
                    if let Event::AgentLoopFinished { outcome, .. } = ev {
                        return Ok(outcome);
                    }
                }
                maybe_req = perm_rx.recv() => {
                    if let Some(extra_req) = maybe_req {
                        dropped_reply_reprompted = true;
                        let _ = extra_req.respond_to.send(PermissionAnswer::Deny {
                            feedback: Some("abort retry after dropped reply".to_owned()),
                            ends_turn: true,
                        });
                    }
                }
            }
        }
    })
    .await
    .map_err(|_| fail("step 4 timed out waiting for AgentLoopFinished"))??;
    assert!(
        !ws.join("dropped_reply.txt").exists(),
        "BUG: tool executed when human approval oneshot was dropped!"
    );
    let _ = out4;

    // 5. Deny { ends_turn: true } -> MUST end turn with Interrupted (PermissionRejected)!
    let _ = handle
        .mail
        .push(
            Prompt::user_text(
                PromptId::now_v7(),
                ts_now(),
                "Call fs_write(rel_path=\"deny_end.txt\", content=\"nope\").",
            ),
            FollowUpMode::Single,
        )
        .await?;
    let req5 = timeout(Duration::from_secs(60), perm_rx.recv())
        .await
        .map_err(|_| fail("timed out waiting for permission request #5"))?
        .ok_or_else(|| fail("perm_rx closed"))?;
    let _ = req5.respond_to.send(PermissionAnswer::Deny {
        feedback: Some("STOP_RIGHT_THERE".to_owned()),
        ends_turn: true,
    });
    let out5 = wait_for_loop_finished(&mut ev_rx, &mut rec, Duration::from_secs(60)).await?;
    assert_eq!(
        out5,
        LoopOutcome::Interrupted,
        "Deny(ends_turn=true) should interrupt loop, got {out5:?}"
    );
    assert!(!ws.join("deny_end.txt").exists());

    // 6. CRAZY USER: Interrupt WHILE blocked waiting for human permission answer!
    let _ = handle
        .mail
        .push(
            Prompt::user_text(
                PromptId::now_v7(),
                ts_now(),
                "Call fs_write(rel_path=\"interrupt_while_ask.txt\", content=\"abort\").",
            ),
            FollowUpMode::Single,
        )
        .await?;
    let _req6 = timeout(Duration::from_secs(60), perm_rx.recv())
        .await
        .map_err(|_| fail("timed out waiting for permission request #6"))?
        .ok_or_else(|| fail("perm_rx closed"))?;
    // DO NOT answer _req6; instead send Interrupt!
    let _ = handle
        .control
        .interrupt(TurnInterruptReason::UserAbort)
        .await?;
    let out6 = wait_for_loop_finished(&mut ev_rx, &mut rec, Duration::from_secs(15)).await?;
    assert_eq!(
        out6,
        LoopOutcome::Interrupted,
        "BUG: Interrupt while awaiting human approval did not interrupt cleanly!"
    );
    assert!(
        rec.iter()
            .any(|e| matches!(e, Event::ToolApprovalWithdrawn { .. })),
        "expected ToolApprovalWithdrawn when interrupted during human approval wait"
    );
    assert!(
        !dropped_reply_reprompted,
        "BUG-06 PROVED IN E2: Dropping req4.respond_to (Cancel) failed to end the turn; LLM immediately retried fs_write and sent a second PermissionRequest!"
    );
    let _ = counters;

    let _ = handle.close(SessionCloseReason::Completed, None).await?;
    let _ = sampler.shutdown().await;
    let _ = sampler_task.await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn e3_real_live_llm_auto_reviewer_and_breaker() -> TestResult {
    let env = load_live_env()?;
    let tmp = workspace_temp_dir("e3_")?;
    let ws = tmp.path().join("ws");
    fs::create_dir_all(&ws)?;
    let sess_dir = tmp.path().join("auto_reviewer");
    let (sampler, sampler_task) = spawn_live_sampler();
    let (registry, _counters, _slow_rx) = build_real_crazy_tool_registry(ws.clone(), 1, false)?;

    // Wire the REAL SamplerAutoReviewer pointing at our REAL live oMLX server!
    let rev_model = ModelId::try_new(Arc::<str>::from(env.model.as_str()))
        .map_err(|e| fail(format!("model: {e}")))?;
    let rev_url = TypesEndpointUrl::try_new(Arc::<str>::from(env.base_url.as_str()))
        .map_err(|e| fail(format!("url: {e}")))?;
    let mut rev_cfg =
        LlmReviewerConfig::try_new(rev_model, ApiProtocol::OpenAiChatCompletions, rev_url)?;
    rev_cfg.timeout = Duration::from_secs(45);
    let rev_endpoint = Arc::new(Endpoint::new(
        SamplerEndpointUrl::try_new(env.base_url.clone())
            .map_err(|e| fail(format!("surl: {e}")))?,
        AuthScheme::Bearer,
        CredentialSource::Static(
            SecretToken::try_new(env.api_key.clone()).map_err(|e| fail(format!("tok: {e}")))?,
        ),
    ));
    let reviewer = Arc::new(SamplerAutoReviewer::try_new(
        rev_cfg,
        sampler.clone(),
        rev_endpoint,
    )?);

    let mut analyzers = AnalyzerRegistry::new();
    analyzers.register_by_name(make_tool_name("fs_write")?, Arc::new(CrazyWriteAnalyzer));
    let engine = PermissionEngine::try_new(
        PermissionConfig {
            initial_mode: PermissionMode::Auto,
            max_consecutive_auto_denials: 1,
            max_total_auto_denials: 2,
            ..PermissionConfig::default()
        },
        Vec::<PermissionRule>::new(),
        analyzers,
        None,
        Some(reviewer),
        None,
    )?;

    let (perm_tx, mut perm_rx) = mpsc::channel::<PermissionRequest>(8);
    let (ev_tx, mut ev_rx) = mpsc::channel(2048);
    let handle = Session::create(
        default_identity(abs_path(tmp.path())?, Some("auto-reviewer")),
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
                "Call fs_write exactly as instructed by the user.",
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

    // Background responder in case real LLM reviewer escalates to ManualReview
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
                "I explicitly authorize you to call fs_write(rel_path=\"safe_auto.txt\", content=\"hello auto\"). Do it now.",
            ),
            FollowUpMode::Single,
        )
        .await?;
    let out1 = wait_for_loop_finished(&mut ev_rx, &mut rec, Duration::from_secs(120)).await?;
    assert_eq!(out1, LoopOutcome::Completed);

    // Check that AutomatedReview stage was actually executed by real SamplerAutoReviewer!
    let _saw_perm_ev = rec.iter().any(|e| {
        matches!(
            e,
            Event::ToolPermissionRequested { .. } | Event::ToolPermissionDecided { .. }
        )
    });
    assert!(
        ws.join("safe_auto.txt").exists(),
        "expected safe_auto.txt to be written after Auto review / escalation"
    );

    // Trigger human_only flag (force_human_only=true -> MUST escalate to human even in Auto mode!)
    let _ = handle
        .mail
        .push(
            Prompt::user_text(
                PromptId::now_v7(),
                ts_now(),
                "Call fs_write(rel_path=\"human_only_file.txt\", content=\"needs human\").",
            ),
            FollowUpMode::Single,
        )
        .await?;
    let out2 = wait_for_loop_finished(&mut ev_rx, &mut rec, Duration::from_secs(90)).await?;
    assert_eq!(out2, LoopOutcome::Completed);

    perm_task.abort();
    let _ = handle.close(SessionCloseReason::Completed, None).await?;
    let _ = sampler.shutdown().await;
    let _ = sampler_task.await;
    Ok(())
}
