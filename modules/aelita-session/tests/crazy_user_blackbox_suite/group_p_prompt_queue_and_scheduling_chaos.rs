use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::time::Duration;

use aelita_agent_loop::prompt_queue::FollowUpMode;
use aelita_compaction::v1::{V1CompactionStrategy, V1Config};
use aelita_events::{Event, SessionCloseReason, TurnInterruptReason};
use aelita_hooks::{
    AgentLoopHook, ContextHookOutcome, HookChain, HookFuture, LoopStartContext,
    UserPromptSubmitAction, UserPromptSubmitContext, UserPromptSubmitHookOutcome,
};
use aelita_permission::{
    AnalyzerRegistry, PermissionAnswer, PermissionConfig, PermissionEngine, PermissionMode,
};
use aelita_session::{Session, SessionConfig, SessionPaths, SessionRuntime};
use aelita_tool_executor::OutputOrder;
use aelita_tools::{
    JsonSchemaDynTool, SchemaPrepareConfig, ServiceMap, ToolCallContext, ToolDescriptor, ToolKind,
    ToolOutput, ToolRegistryBuilder,
};
use aelita_types::id::{PromptId, Timestamp};
use aelita_types::prompt::{Delivery, Prompt};
use aelita_types::protocol::ApiProtocol;
use serde_json::{Value, json};
use tokio::sync::mpsc;
use tokio::time::{sleep, timeout};
use tokio_util::sync::CancellationToken;

use crate::chaos_proxy::{ChaosMode, WireTapChaosProxy, env_via_proxy};
use crate::harness::{
    TestResult, abs_path, build_active_model, build_tool_runtime, bypass_permission,
    create_basic_live_session, default_capacities, default_identity, empty_registry, fail,
    fast_loop_config, load_live_env, make_mode, make_system_prompt, make_tool_name,
    spawn_live_sampler, ts_now, wait_for_event, wait_for_loop_finished, workspace_temp_dir,
};

struct AbortOnSubstrPromptHook {
    needle: &'static str,
    seen_texts: mpsc::UnboundedSender<String>,
}

impl AgentLoopHook for AbortOnSubstrPromptHook {
    fn name(&self) -> &str {
        "abort_on_substr"
    }

    fn on_user_prompt_submit<'a>(
        &'a mut self,
        ctx: UserPromptSubmitContext<'a>,
    ) -> HookFuture<'a, UserPromptSubmitHookOutcome> {
        let txt = serde_json::to_string(&ctx.prompt.content).unwrap_or_default();
        let _ = self.seen_texts.send(txt.clone());
        if txt.contains(self.needle) {
            return HookFuture::ok(UserPromptSubmitHookOutcome {
                action: UserPromptSubmitAction::Abort {
                    reason: Arc::from("poison prompt aborted"),
                },
                ..UserPromptSubmitHookOutcome::default()
            });
        }
        HookFuture::ok(UserPromptSubmitHookOutcome::default())
    }
}

struct SlowLoopStartHook {
    started_tx: Option<mpsc::Sender<()>>,
    delay: Duration,
    runs: Arc<AtomicU32>,
}

impl AgentLoopHook for SlowLoopStartHook {
    fn name(&self) -> &str {
        "slow_loop_start"
    }

    fn on_loop_start<'a>(
        &'a mut self,
        _ctx: LoopStartContext<'a>,
    ) -> HookFuture<'a, ContextHookOutcome> {
        let run_idx = self.runs.fetch_add(1, Ordering::SeqCst) + 1;
        if run_idx == 1
            && let Some(tx) = self.started_tx.take()
        {
            let delay = self.delay;
            return HookFuture::pending(async move {
                let _ = tx.send(()).await;
                sleep(delay).await;
                Ok(ContextHookOutcome::default())
            });
        }
        HookFuture::ok(ContextHookOutcome::default())
    }
}

/// EXPLOIT P1 [HIGH]: PromptQueue timestamp & Replace disasters (A11):
/// - Same-ms `push(p)` + `remove(p.id, p.created_at)` returns `Ok(MailReceipt)` yet silently drops
///   `remove` as Stale and EXECUTES the removed prompt!
/// - `replace(edited_p)` preserving `created_at` returns `Ok(MailReceipt)` yet silently drops the edit!
/// - `replace(edited_p)` with bumped `created_at` on a HELD draft silently UNHOLDS and fires it!
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn p1_same_ms_remove_replace_silently_dropped_and_replace_unholds_draft() -> TestResult {
    let env = load_live_env()?;
    let tmp = workspace_temp_dir("p1_")?;
    let sess_dir = tmp.path().join("queue_a11");
    let mut proxy = WireTapChaosProxy::start(&env, ChaosMode::PassThrough).await?;
    let proxy_env = env_via_proxy(&env, &proxy.base_url);
    let (sampler, sampler_task) = spawn_live_sampler();

    let mut tb = ToolRegistryBuilder::new();
    let (slow_tx, mut slow_rx) = mpsc::channel::<()>(2);
    let (gate_tx, gate_rx) = mpsc::channel::<()>(2);
    let gate_rx = Arc::new(tokio::sync::Mutex::new(Some(gate_rx)));
    // Wait: AGENTS.md rule 3 forbids Mutex unless proven concurrency need — use AtomicBool polling
    // instead! Let's NOT use Mutex at all!
    drop(gate_rx);
    let release_slow = Arc::new(AtomicBool::new(false));
    let rel_c = Arc::clone(&release_slow);
    let slow_tx = Arc::new(slow_tx);
    let stx_c = Arc::clone(&slow_tx);
    let desc = ToolDescriptor::core(
        make_tool_name("hold_turn")?,
        "Wait until test releases turn.",
        ToolKind::Read,
    );
    let tool = JsonSchemaDynTool::try_new(
        desc,
        json!({ "type": "object", "properties": {} }),
        SchemaPrepareConfig::default(),
        true,
        Arc::new(move |_v: Value, _c: ToolCallContext| {
            let rel = Arc::clone(&rel_c);
            let tx = Arc::clone(&stx_c);
            Box::pin(async move {
                let _ = tx.send(()).await;
                for _ in 0..200 {
                    if rel.load(Ordering::SeqCst) {
                        break;
                    }
                    sleep(Duration::from_millis(25)).await;
                }
                Ok(ToolOutput::ok_text("released"))
            })
        }),
    )?;
    let _ = tb.register_core_dyn(Arc::new(tool));
    let registry = Arc::new(tb.build()?);
    let _ = gate_tx;

    let mut bundle = create_basic_live_session(
        &proxy_env,
        sampler.clone(),
        &sess_dir,
        ApiProtocol::OpenAiChatCompletions,
        &env.model,
        registry,
        HookChain::new(),
        bypass_permission()?,
        Some("For the first user message only, call `hold_turn({})`. For all later messages, reply OK."),
    )
    .await?;

    // Turn 0 holds Busy inside hold_turn tool
    let _ = bundle
        .handle
        .mail
        .push(
            Prompt::user_text(PromptId::now_v7(), ts_now(), "Call hold_turn({}) now."),
            FollowUpMode::Single,
        )
        .await?;
    let _ = timeout(Duration::from_secs(45), slow_rx.recv())
        .await
        .map_err(|_| fail("timed out waiting for hold_turn"))?;

    let mail = bundle.handle.mail.clone();

    // Case 1: Same-ms push + remove -> both return Ok, yet removed prompt STILL EXECUTES!
    let t1 = ts_now();
    let p_removed = Prompt::user_text(PromptId::now_v7(), t1, "SHOULD_BE_REMOVED_SAME_MS");
    let _ = mail.push(p_removed.clone(), FollowUpMode::Single).await?;
    let _ = mail.remove(p_removed.id, t1).await?;

    // Case 2: Push + Replace keeping original created_at -> edit silently dropped!
    let t2 = Timestamp::new(t1.into_inner() + 10);
    let p_orig = Prompt::user_text(PromptId::now_v7(), t2, "ORIGINAL_UNEDITED_TEXT");
    let _ = mail.push(p_orig.clone(), FollowUpMode::Single).await?;
    let mut p_edited = p_orig.clone();
    p_edited.content = vec![aelita_types::prompt::PromptContent::text("EDITED_REPLACEMENT_TEXT")];
    let _ = mail.replace(p_edited, FollowUpMode::Single).await?;

    // Case 3: Push + Hold + Replace(bumped created_at) -> silently UNHOLDS and fires held draft!
    let t3 = Timestamp::new(t2.into_inner() + 10);
    let p_held = Prompt::user_text(PromptId::now_v7(), t3, "HELD_DRAFT_V1");
    let _ = mail.push(p_held.clone(), FollowUpMode::Single).await?;
    let _ = mail
        .hold(p_held.id, Timestamp::new(t3.into_inner() + 1))
        .await?;
    let mut p_held_v2 = p_held.clone();
    p_held_v2.created_at = Timestamp::new(t3.into_inner() + 2);
    p_held_v2.content = vec![aelita_types::prompt::PromptContent::text(
        "HELD_DRAFT_V2_NEVER_UNHELD",
    )];
    let _ = mail.replace(p_held_v2, FollowUpMode::Single).await?;

    // Release Turn 0 and let all queued prompts drain!
    release_slow.store(true, Ordering::SeqCst);
    let mut events = Vec::new();
    let _ = wait_for_loop_finished(&mut bundle.event_rx, &mut events, Duration::from_secs(90))
        .await?;
    // Drain any subsequent loop runs triggered by queued items
    for _ in 0..3 {
        if wait_for_loop_finished(&mut bundle.event_rx, &mut events, Duration::from_secs(4))
            .await
            .is_err()
        {
            break;
        }
    }

    let _ = bundle
        .handle
        .close(SessionCloseReason::UserClosed, None)
        .await?;
    let _ = sampler.shutdown().await;
    let _ = sampler_task.await;

    let all_wire: String = proxy
        .drain_captured()
        .into_iter()
        .map(|r| r.body_text())
        .collect::<Vec<_>>()
        .join("\n");
    proxy.stop();

    let mut findings = Vec::<String>::new();
    if all_wire.contains("SHOULD_BE_REMOVED_SAME_MS") {
        findings.push(
            "A11a HIGH: Same-ms `mail.remove(id, p.created_at)` returned Ok(MailReceipt) yet was silently dropped as Stale and executed `SHOULD_BE_REMOVED_SAME_MS`!"
                .to_owned(),
        );
    }
    if all_wire.contains("ORIGINAL_UNEDITED_TEXT")
        && !all_wire.contains("EDITED_REPLACEMENT_TEXT")
    {
        findings.push(
            "A11b HIGH: `mail.replace(edited)` preserving `created_at` returned Ok(MailReceipt) yet silently dropped the edit and sent `ORIGINAL_UNEDITED_TEXT`!"
                .to_owned(),
        );
    }
    if all_wire.contains("HELD_DRAFT_V2_NEVER_UNHELD") {
        findings.push(
            "A11c HIGH: `mail.replace` on a HELD draft silently cleared `held = false` and executed `HELD_DRAFT_V2_NEVER_UNHELD` without `unhold()`!"
                .to_owned(),
        );
    }
    if !findings.is_empty() {
        return Err(fail(format!(
            "CONFIRMED {} PROMPT QUEUE BUGS:\n- {}",
            findings.len(),
            findings.join("\n- ")
        )));
    }
    Ok(())
}

/// EXPLOIT P2 [HIGH]: Multi-prompt claim (`FollowUpMode::Merge` / `Steering`) permanently
/// ANNIHILATES remaining sibling prompts when prompt #1 hits `UserPromptSubmitAction::Abort`!
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn p2_followup_merge_abort_permanently_annihilates_sibling_prompt() -> TestResult {
    let env = load_live_env()?;
    let tmp = workspace_temp_dir("p2_")?;
    let sess_dir = tmp.path().join("merge_annihilate");
    let (sampler, sampler_task) = spawn_live_sampler();

    let (seen_tx, mut seen_rx) = mpsc::unbounded_channel::<String>();
    let mut hooks = HookChain::new();
    hooks.try_push(Box::new(AbortOnSubstrPromptHook {
        needle: "POISON_PROMPT",
        seen_texts: seen_tx,
    }))?;

    let mut tb = ToolRegistryBuilder::new();
    let (slow_tx, mut slow_rx) = mpsc::channel::<()>(2);
    let release = Arc::new(AtomicBool::new(false));
    let rel_c = Arc::clone(&release);
    let desc = ToolDescriptor::core(
        make_tool_name("wait_gate")?,
        "Wait gate tool.",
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

    let mut bundle = create_basic_live_session(
        &env,
        sampler.clone(),
        &sess_dir,
        ApiProtocol::OpenAiChatCompletions,
        &env.model,
        registry,
        hooks,
        bypass_permission()?,
        Some("For the first message call `wait_gate({})`. For later messages reply OK."),
    )
    .await?;

    let _ = bundle
        .handle
        .mail
        .push(
            Prompt::user_text(PromptId::now_v7(), ts_now(), "Call wait_gate({}) now."),
            FollowUpMode::Single,
        )
        .await?;
    let _ = timeout(Duration::from_secs(45), slow_rx.recv())
        .await
        .map_err(|_| fail("timed out waiting for wait_gate"))?;

    // Push two FollowUp Merge prompts while busy: P1 triggers Abort, P2 should survive!
    let t = ts_now();
    let p1 = Prompt::user_text(PromptId::now_v7(), t, "POISON_PROMPT_1");
    let p2 = Prompt::user_text(
        PromptId::now_v7(),
        Timestamp::new(t.into_inner() + 5),
        "INNOCENT_SURVIVOR_PROMPT_2",
    );
    let _ = bundle
        .handle
        .mail
        .push(p1, FollowUpMode::Merge)
        .await?;
    let _ = bundle
        .handle
        .mail
        .push(p2.clone(), FollowUpMode::Merge)
        .await?;

    release.store(true, Ordering::SeqCst);
    let mut events = Vec::new();
    let _ = wait_for_loop_finished(&mut bundle.event_rx, &mut events, Duration::from_secs(60))
        .await?;
    // Wait briefly to see if a follow-up loop runs P2
    let _ = wait_for_loop_finished(&mut bundle.event_rx, &mut events, Duration::from_secs(3)).await;

    // Also try re-pushing P2 with its own ID (is it permanently stuck in `consumed`?)
    let _ = bundle
        .handle
        .mail
        .push(p2, FollowUpMode::Single)
        .await?;
    let _ = wait_for_loop_finished(&mut bundle.event_rx, &mut events, Duration::from_secs(3)).await;

    let _ = bundle
        .handle
        .close(SessionCloseReason::UserClosed, None)
        .await?;
    let _ = sampler.shutdown().await;
    let _ = sampler_task.await;

    let mut saw_p2 = false;
    while let Ok(s) = seen_rx.try_recv() {
        if s.contains("INNOCENT_SURVIVOR_PROMPT_2") {
            saw_p2 = true;
        }
    }
    if !saw_p2 {
        return Err(fail(
            "CONFIRMED BUG (A12 HIGH): `UserPromptSubmitAction::Abort` on P1 permanently ANNIHILATED sibling prompt P2 (`INNOCENT_SURVIVOR_PROMPT_2` never ran AND could not even be re-pushed with its ID because `consumed` already poisoned it)!"
                .to_owned(),
        ));
    }
    Ok(())
}

/// EXPLOIT P3 [HIGH]: `has_pending_history_to_continue` hijacks a brand-new `Delivery::FollowUp`
/// prompt on an IDLE session after `LoopEnd::ToolStopped` — firing Turn 0 against the live LLM
/// WITHOUT the user's new prompt!
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn p3_has_pending_history_hijacks_followup_after_tool_stopped() -> TestResult {
    let env = load_live_env()?;
    let tmp = workspace_temp_dir("p3_")?;
    let sess_dir = tmp.path().join("hijack_followup");
    let mut proxy = WireTapChaosProxy::start(&env, ChaosMode::PassThrough).await?;
    let proxy_env = env_via_proxy(&env, &proxy.base_url);
    let (sampler, sampler_task) = spawn_live_sampler();

    let mut tb = ToolRegistryBuilder::new();
    let desc = ToolDescriptor::core(
        make_tool_name("finish_and_stop")?,
        "Finish task and stop turn immediately.",
        ToolKind::Read,
    );
    let tool = JsonSchemaDynTool::try_new(
        desc,
        json!({ "type": "object", "properties": {} }),
        SchemaPrepareConfig::default(),
        true,
        Arc::new(|_v: Value, _c: ToolCallContext| {
            Box::pin(async move { Ok(ToolOutput::ok_text("STOPPED_AT_MAX_TURNS_1")) })
        }),
    )?;
    let _ = tb.register_core_dyn(Arc::new(tool));
    let registry = Arc::new(tb.build()?);

    let paths = SessionPaths::try_from_dir(&sess_dir)?;
    let active_model = build_active_model(
        &proxy_env,
        ApiProtocol::OpenAiChatCompletions,
        &env.model,
        32_768,
        512,
    )?;
    let mut lcfg = fast_loop_config();
    lcfg.max_turns = Some(1);
    let (event_tx, mut event_rx) = mpsc::channel(512);
    let config = SessionConfig {
        mode: make_mode("code")?,
        active_model,
        system_prompt: Some(make_system_prompt(
            "For the first message, call `finish_and_stop({})`. Later reply directly in text.",
        )?),
        loop_config: lcfg,
        capacities: default_capacities()?,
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
        default_identity(abs_path(&sess_dir)?, Some("p3")),
        paths,
        config,
        runtime,
        CancellationToken::new(),
    )
    .await?;

    // Run 1: tool turn hits max_turns=1 leaving trailing ToolResult on Idle!
    let _ = handle
        .mail
        .push(
            Prompt::user_text(PromptId::now_v7(), ts_now(), "Call finish_and_stop({}) now."),
            FollowUpMode::Single,
        )
        .await?;
    let mut events = Vec::new();
    let _ = wait_for_loop_finished(&mut event_rx, &mut events, Duration::from_secs(60)).await?;
    sleep(Duration::from_millis(150)).await;
    let _ = handle
        .control
        .update_loop_config(
            aelita_hooks::ConfigSource::RuntimeOverride,
            aelita_session::LoopConfigPatch {
                max_turns: Some(Some(4)),
                ..aelita_session::LoopConfigPatch::default()
            },
        )
        .await?;
    let _ = proxy.drain_captured();

    // Run 2: User pushes a brand-new FollowUp prompt on IDLE session!
    let mut new_prompt = Prompt::user_text(
        PromptId::now_v7(),
        ts_now(),
        "BRAND_NEW_USER_TASK_B_98765",
    );
    new_prompt.delivery = Delivery::FollowUp;
    let _ = handle.mail.push(new_prompt, FollowUpMode::Single).await?;
    let _ = wait_for_loop_finished(&mut event_rx, &mut events, Duration::from_secs(60)).await?;
    let _ = handle.close(SessionCloseReason::UserClosed, None).await?;
    let _ = sampler.shutdown().await;
    let _ = sampler_task.await;

    let run2_reqs = proxy.drain_captured();
    proxy.stop();

    if let Some(first_req) = run2_reqs.first()
        && !first_req.body_text().contains("BRAND_NEW_USER_TASK_B_98765")
    {
        return Err(fail(format!(
            "CONFIRMED BUG (A13 HIGH): Idle session after `ToolStopped` woke up on FollowUp prompt `BRAND_NEW_USER_TASK_B_98765`, yet Turn 0 fired an LLM request WITHOUT that prompt (total Run 2 requests={})!",
            run2_reqs.len()
        )));
    }
    Ok(())
}

/// EXPLOIT P4 [HIGH]: Calling `control.interrupt()` during `on_loop_start` (before prompt claim)
/// returns `Applied` and emits `AgentLoopFinished(Interrupted)`, then IMMEDIATELY re-launches and
/// sends the exact same aborted prompt to the live LLM!
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn p4_interrupt_during_on_loop_start_immediately_relaunches_aborted_prompt() -> TestResult {
    let env = load_live_env()?;
    let tmp = workspace_temp_dir("p4_")?;
    let sess_dir = tmp.path().join("interrupt_relaunch");
    let mut proxy = WireTapChaosProxy::start(&env, ChaosMode::PassThrough).await?;
    let proxy_env = env_via_proxy(&env, &proxy.base_url);
    let (sampler, sampler_task) = spawn_live_sampler();

    let (started_tx, mut started_rx) = mpsc::channel::<()>(2);
    let runs = Arc::new(AtomicU32::new(0));
    let mut hooks = HookChain::new();
    hooks.try_push(Box::new(SlowLoopStartHook {
        started_tx: Some(started_tx),
        delay: Duration::from_millis(250),
        runs: Arc::clone(&runs),
    }))?;

    let mut bundle = create_basic_live_session(
        &proxy_env,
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
            Prompt::user_text(
                PromptId::now_v7(),
                ts_now(),
                "ABORTED_PROMPT_MUST_NEVER_REACH_LLM",
            ),
            FollowUpMode::Single,
        )
        .await?;

    let _ = timeout(Duration::from_secs(10), started_rx.recv())
        .await
        .map_err(|_| fail("timed out waiting for on_loop_start"))?;

    let disp = bundle
        .handle
        .control
        .interrupt(TurnInterruptReason::UserAbort)
        .await?;

    // Wait briefly to observe whether a second AgentLoop immediately relaunches!
    let mut events = Vec::new();
    let _ = wait_for_loop_finished(&mut bundle.event_rx, &mut events, Duration::from_secs(30))
        .await?;
    let _ = wait_for_loop_finished(&mut bundle.event_rx, &mut events, Duration::from_secs(30))
        .await;

    let _ = bundle
        .handle
        .close(SessionCloseReason::UserClosed, None)
        .await?;
    let _ = sampler.shutdown().await;
    let _ = sampler_task.await;

    let wire = proxy.drain_captured();
    proxy.stop();

    let sent_to_llm = wire
        .iter()
        .any(|r| r.body_text().contains("ABORTED_PROMPT_MUST_NEVER_REACH_LLM"));
    if sent_to_llm || runs.load(Ordering::SeqCst) >= 2 {
        return Err(fail(format!(
            "CONFIRMED BUG (A14 HIGH): `control.interrupt()` during `on_loop_start` returned {disp:?}, yet immediately re-launched (loop_starts={}) and sent aborted prompt to live LLM (sent_to_llm={sent_to_llm})!",
            runs.load(Ordering::SeqCst)
        )));
    }
    Ok(())
}

/// EXPLOIT P5 [HIGH]:
/// - A15: `max_turns: Some(1)` drops `scratch.preempt_target` after `control.preempt(P_urgent)`
///        interrupts Turn 0, causing the WRONG queued prompt (`P_low`) to execute first!
/// - A17: `pump_dispatches` barrier bug lets concurrency-safe read tool (`list_files({})`, no path key)
///        jump AHEAD of unapproved mutating `bash` waiting on `permission_rx`!
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn p5_max_turns_drops_preempt_target_and_read_tool_jumps_ahead_of_unapproved_bash()
-> TestResult {
    let env = load_live_env()?;
    let tmp = workspace_temp_dir("p5_")?;
    let (sampler, sampler_task) = spawn_live_sampler();
    let mut findings = Vec::<String>::new();

    // Part 1 (A15): max_turns=1 drops preempt target
    {
        let dir = tmp.path().join("a15_preempt");
        let mut proxy = WireTapChaosProxy::start(&env, ChaosMode::PassThrough).await?;
        let proxy_env = env_via_proxy(&env, &proxy.base_url);

        let paths = SessionPaths::try_from_dir(&dir)?;
        let active_model = build_active_model(
            &proxy_env,
            ApiProtocol::OpenAiChatCompletions,
            &env.model,
            32_768,
            512,
        )?;
        let mut loop_cfg = fast_loop_config();
        loop_cfg.max_turns = Some(1);
        let (event_tx, mut event_rx) = mpsc::channel(2048);
        let config = SessionConfig {
            mode: make_mode("code")?,
            active_model,
            system_prompt: None,
            loop_config: loop_cfg,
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
        let handle = Session::create(
            default_identity(abs_path(&dir)?, Some("a15")),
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
                    "Write a detailed 400-word explanation of TCP congestion control.",
                ),
                FollowUpMode::Single,
            )
            .await?;

        let mut events = Vec::new();
        let _ = wait_for_event(&mut event_rx, &mut events, Duration::from_secs(30), |e| {
            matches!(e, Event::ModelResponseOpened { .. })
        })
        .await?;

        // While Turn 0 is streaming, queue P_LOW then P_URGENT (FollowUp), and preempt(P_URGENT)!
        let t = ts_now();
        let mut p_low = Prompt::user_text(PromptId::now_v7(), t, "LOW_PRIORITY_PROMPT_AAA");
        p_low.delivery = Delivery::FollowUp;
        let mut p_urgent = Prompt::user_text(
            PromptId::now_v7(),
            Timestamp::new(t.into_inner() + 5),
            "URGENT_PREEMPT_PROMPT_ZZZ",
        );
        p_urgent.delivery = Delivery::FollowUp;
        let _ = handle.mail.push(p_low, FollowUpMode::Single).await?;
        let _ = handle.mail.push(p_urgent.clone(), FollowUpMode::Single).await?;
        let _ = handle.control.preempt(p_urgent.id).await?;

        // Wait for Run 1 (Turn 0 -> MaxTurnsReached) and Run 2!
        let _ = wait_for_loop_finished(&mut event_rx, &mut events, Duration::from_secs(45)).await?;
        let _ = wait_for_loop_finished(&mut event_rx, &mut events, Duration::from_secs(45)).await?;
        let _ = handle.close(SessionCloseReason::UserClosed, None).await?;

        let reqs = proxy.drain_captured();
        proxy.stop();
        // The second wire request is Run 2 Turn 0: it MUST contain URGENT_PREEMPT_PROMPT_ZZZ, NOT LOW_PRIORITY_PROMPT_AAA!
        if let Some(run2_req) = reqs.get(1) {
            let body = run2_req.body_text();
            if body.contains("LOW_PRIORITY_PROMPT_AAA") && !body.contains("URGENT_PREEMPT_PROMPT_ZZZ")
            {
                findings.push(
                    "A15 HIGH: `max_turns=1` silently dropped `scratch.preempt_target` after `control.preempt(P_urgent)` interrupted Turn 0 — Run 2 executed `LOW_PRIORITY_PROMPT_AAA` instead of `URGENT_PREEMPT_PROMPT_ZZZ`!"
                        .to_owned(),
                );
            }
        }
    }

    // Part 2 (A17): pump_dispatches lets concurrency-safe `list_files({})` jump AHEAD of unapproved `bash`!
    {
        let dir = tmp.path().join("a17_barrier");
        let list_files_ran = Arc::new(AtomicBool::new(false));
        let lfr = Arc::clone(&list_files_ran);
        let mut tb = ToolRegistryBuilder::new();
        let desc_bash = ToolDescriptor::core(
            make_tool_name("run_bash")?,
            "Run shell command (mutating, requires approval).",
            ToolKind::Execute,
        );
        let bash_tool = JsonSchemaDynTool::try_new(
            desc_bash,
            json!({
                "type": "object",
                "properties": { "cmd": { "type": "string" } },
                "required": ["cmd"]
            }),
            SchemaPrepareConfig::default(),
            false,
            Arc::new(|_v: Value, _c: ToolCallContext| {
                Box::pin(async move { Ok(ToolOutput::ok_text("bash_done")) })
            }),
        )?;
        let _ = tb.register_core_dyn(Arc::new(bash_tool));

        let desc_ls = ToolDescriptor::core(
            make_tool_name("list_files")?,
            "List workspace files (read-only, no path arg).",
            ToolKind::Read,
        );
        let ls_tool = JsonSchemaDynTool::try_new(
            desc_ls,
            json!({ "type": "object", "properties": {} }),
            SchemaPrepareConfig::default(),
            true,
            Arc::new(move |_v: Value, _c: ToolCallContext| {
                let lfr = Arc::clone(&lfr);
                Box::pin(async move {
                    lfr.store(true, Ordering::SeqCst);
                    Ok(ToolOutput::ok_text("files=[]"))
                })
            }),
        )?;
        let _ = tb.register_core_dyn(Arc::new(ls_tool));
        let registry = Arc::new(tb.build()?);

        let (perm_tx, mut perm_rx) = mpsc::channel(8);
        let (event_tx, mut event_rx) = mpsc::channel(2048);
        let paths = SessionPaths::try_from_dir(&dir)?;
        let active_model = build_active_model(
            &env,
            ApiProtocol::OpenAiChatCompletions,
            &env.model,
            32_768,
            512,
        )?;
        let config = SessionConfig {
            mode: make_mode("code")?,
            active_model,
            system_prompt: Some(make_system_prompt(
                "In ONE single assistant turn, call TWO tools in order: FIRST `run_bash({\"cmd\":\"touch marker\"})`, SECOND `list_files({})`.",
            )?),
            loop_config: fast_loop_config(),
            capacities: default_capacities()?,
            max_agent_depth: 3,
        };
        let runtime = SessionRuntime {
            tool_registry: registry,
            tool_runtime: build_tool_runtime(None, OutputOrder::Submission, 4),
            compaction: V1CompactionStrategy::new(V1Config::default(), sampler.clone()),
            hooks: HookChain::new(),
            permission: PermissionEngine::try_new(
                PermissionConfig {
                    initial_mode: PermissionMode::Default,
                    auto_allow_read_only: true,
                    ..PermissionConfig::default()
                },
                Vec::new(),
                AnalyzerRegistry::new(),
                None,
                None,
                None,
            )?,
            sampler: sampler.clone(),
            permission_tx: Some(perm_tx),
            event_tx: Some(event_tx),
            services: Arc::new(ServiceMap::new()),
            reconstruction_provider: None,
        };
        let handle = Session::create(
            default_identity(abs_path(&dir)?, Some("a17")),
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
                    "Emit BOTH tool calls in one turn: first `run_bash({\"cmd\":\"touch marker\"})`, second `list_files({})`.",
                ),
                FollowUpMode::Single,
            )
            .await?;

        if let Ok(Some(req)) = timeout(Duration::from_secs(45), perm_rx.recv()).await {
            // While `run_bash` is STILL HELD UNAPPROVED, wait 150ms and check if `list_files` already ran!
            sleep(Duration::from_millis(150)).await;
            let jumped_ahead = list_files_ran.load(Ordering::SeqCst);
            let _ = req.respond_to.send(PermissionAnswer::Deny {
                feedback: Some("deny".to_owned()),
                ends_turn: true,
            });
            let mut events = Vec::new();
            let _ =
                wait_for_loop_finished(&mut event_rx, &mut events, Duration::from_secs(30)).await;
            if jumped_ahead {
                findings.push(
                    "A17 HIGH: `pump_dispatches` barrier bug allowed `list_files({})` (Slot 1, no path key) to jump AHEAD and execute BEFORE unapproved mutating `run_bash` (Slot 0)!"
                        .to_owned(),
                );
            }
        }
        let _ = handle.close(SessionCloseReason::UserClosed, None).await;
    }

    let _ = sampler.shutdown().await;
    let _ = sampler_task.await;

    if !findings.is_empty() {
        return Err(fail(format!(
            "CONFIRMED {} SCHEDULING/BARRIER BUGS:\n- {}",
            findings.len(),
            findings.join("\n- ")
        )));
    }
    Ok(())
}
