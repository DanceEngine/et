use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use aelita_agent_loop::prompt_queue::FollowUpMode;
use aelita_compaction::v1::{PrefireConfig, TailRetention, V1CompactionStrategy, V1Config};
use aelita_compaction::{
    ReconstructionSnapshot, RestoredFile, RestoredHandback, RestoredPlan, RestoredSkill,
    RestoredTask, RestoredTaskKind,
};
use aelita_events::{Event, LoopOutcome, SessionCloseReason, TurnInterruptReason};
use aelita_hooks::{
    AgentLoopHook, ConfigSource, ContextHookOutcome, HookChain, HookContextInjection, HookFuture,
    PostCompactContext, PreCompactAction, PreCompactContext, PreCompactHookOutcome,
};
use aelita_session::{
    ControlDisposition, ReconstructionProvider, Session, SessionConfig, SessionPaths,
    SessionRuntime, load_context,
};
use aelita_tool_executor::OutputOrder;
use aelita_tools::ServiceMap;
use aelita_types::context::{ConversationItem, SyntheticReason};
use aelita_types::id::{PromptId, Timestamp};
use aelita_types::prompt::{Prompt, PromptContent};
use aelita_types::protocol::ApiProtocol;
use smallvec::smallvec;
use tokio::sync::mpsc;
use tokio::time::{sleep, timeout};
use tokio_util::sync::CancellationToken;

use crate::harness::{
    TestResult, abs_path, build_active_model, build_real_crazy_tool_registry, build_tool_runtime,
    bypass_permission, default_capacities, default_identity, empty_registry, fail,
    fast_loop_config, load_live_env, make_mode, make_system_prompt, spawn_live_sampler, ts_now,
    wait_for_event, wait_for_loop_finished, workspace_temp_dir,
};

struct CompactControlHook {
    before_calls: Arc<AtomicU32>,
    after_calls: Arc<AtomicU32>,
    mode: Arc<AtomicU32>, // 0 = Proceed, 1 = Skip, 2 = ProceedWithInstructions, 3 = Abort
}

impl AgentLoopHook for CompactControlHook {
    fn name(&self) -> &str {
        "compact_ctrl_hook"
    }

    fn before_compact<'a>(
        &'a mut self,
        _ctx: PreCompactContext<'a>,
    ) -> HookFuture<'a, PreCompactHookOutcome> {
        let _ = self.before_calls.fetch_add(1, Ordering::Relaxed);
        let action = match self.mode.load(Ordering::Relaxed) {
            1 => PreCompactAction::Skip {
                reason: Arc::from("hook skipped compaction"),
            },
            2 => PreCompactAction::ProceedWithInstructions {
                instructions: Arc::from("Preserve the codeword PHOENIX_8888 verbatim."),
            },
            3 => PreCompactAction::Abort {
                reason: Arc::from("hook aborted compaction"),
            },
            _ => PreCompactAction::Proceed,
        };
        HookFuture::ok(PreCompactHookOutcome {
            action,
            system_message: None,
        })
    }

    fn after_compact<'a>(
        &'a mut self,
        _ctx: PostCompactContext<'a>,
    ) -> HookFuture<'a, ContextHookOutcome> {
        let _ = self.after_calls.fetch_add(1, Ordering::Relaxed);
        HookFuture::ok(ContextHookOutcome {
            additional_context: smallvec![HookContextInjection {
                content: vec![PromptContent::text("POST_COMPACT_HOOK_REMINDER")],
                reason: SyntheticReason::SystemReminder,
                tag: None,
                dedup_key: None,
            }],
            system_message: None,
        })
    }
}

fn full_reconstruction_provider() -> ReconstructionProvider {
    Arc::new(|_ctx| ReconstructionSnapshot {
        recent_files: vec![RestoredFile {
            path: Arc::from("src/critical.rs"),
            content: Arc::from("pub const CODEWORD: &str = \"RECONSTRUCTED_FILE_77\";"),
            updated_at: Timestamp::new(1_700_000_000_000),
            is_artifact: false,
        }],
        invoked_skills: vec![RestoredSkill {
            name: Arc::from("crazy-audit"),
            content: Arc::from("Always verify invariants."),
            invoked_at: Timestamp::new(1_700_000_000_001),
        }],
        plan: Some(RestoredPlan {
            path: Some(Arc::from("plan.md")),
            content: Arc::from("1. Finish audit\n2. Report bugs"),
            in_plan_mode: false,
        }),
        active_tasks: vec![RestoredTask {
            task_id: Arc::from("task-1"),
            kind: RestoredTaskKind::Shell,
            status: Arc::from("running"),
            command: Some(Arc::from("cargo test")),
            description: Some(Arc::from("running live suite")),
            output_path: None,
        }],
        pending_handbacks: vec![RestoredHandback {
            id: Arc::from("hb-1"),
            source: Arc::from("subagent-alpha"),
            content: Arc::from("Handback payload 42"),
        }],
        active_goal: Some(Arc::from("Find every bug in aelita-session")),
        pending_todos: vec![Arc::from("Check compaction reconstruction")],
        environment_facts: vec![(Arc::from("os"), Arc::from("windows"))],
        transcript_archive_hint: Some(Arc::from("archive/session.jsonl")),
        extra_reminders: vec![Arc::from("EXTRA_RECONSTRUCT_REMINDER")],
    })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn g1_manual_compaction_empty_skip_abort_reconstruction_and_busy_deferred() -> TestResult {
    let env = load_live_env()?;
    let tmp = workspace_temp_dir("g1_")?;
    let ws = tmp.path().join("ws");
    std::fs::create_dir_all(&ws)?;
    let sess_dir = tmp.path().join("compact_manual");
    let (sampler, sampler_task) = spawn_live_sampler();
    let (registry, _counters, mut slow_rx) = build_real_crazy_tool_registry(ws, 1, false)?;

    let before_calls = Arc::new(AtomicU32::new(0));
    let after_calls = Arc::new(AtomicU32::new(0));
    let hook_mode = Arc::new(AtomicU32::new(0));
    let mut hooks = HookChain::new();
    hooks.try_push(Box::new(CompactControlHook {
        before_calls: Arc::clone(&before_calls),
        after_calls: Arc::clone(&after_calls),
        mode: Arc::clone(&hook_mode),
    }))?;

    let mut v1_cfg = V1Config::default();
    v1_cfg.min_summary_chars = 10;
    v1_cfg.tail_retention = TailRetention::LastHumanOnly;

    let (ev_tx, mut ev_rx) = mpsc::channel(4096);
    let paths = SessionPaths::try_from_dir(&sess_dir)?;
    let handle = Session::create(
        default_identity(abs_path(tmp.path())?, Some("compact-manual")),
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
            system_prompt: Some(make_system_prompt("Follow instructions concisely.")?),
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
            reconstruction_provider: Some(full_reconstruction_provider()),
        },
        CancellationToken::new(),
    )
    .await?;

    let mut rec = Vec::new();

    // 1. CRAZY USER: force_compact on a BRAND NEW EMPTY session! Must not crash/hang!
    let d_empty = handle.control.force_compact(None).await?;
    assert!(
        matches!(
            d_empty,
            ControlDisposition::Applied | ControlDisposition::Deferred | ControlDisposition::NoOp
        ),
        "unexpected force_compact on empty session: {d_empty:?}"
    );
    sleep(Duration::from_millis(300)).await;

    // 2. Build multi-turn real conversation with codeword PHOENIX_8888
    for i in 1..=3_u32 {
        let _ = handle
            .mail
            .push(
                Prompt::user_text(
                    PromptId::now_v7(),
                    ts_now(),
                    format!(
                        "Turn {i}: Remember codeword PHOENIX_8888 and project fact #{i}: we audited module {i}. Reply ACK_{i}."
                    ),
                ),
                FollowUpMode::Single,
            )
            .await?;
        let out = wait_for_loop_finished(&mut ev_rx, &mut rec, Duration::from_secs(60)).await?;
        assert_eq!(out, LoopOutcome::Completed);
    }

    // 3. Test PreCompactAction::Skip -> compaction MUST skip without failing session!
    hook_mode.store(1, Ordering::Relaxed);
    let _ = handle
        .control
        .force_compact(Some(Arc::from("try compact but hook skips")))
        .await?;
    sleep(Duration::from_millis(400)).await;
    assert!(
        before_calls.load(Ordering::Relaxed) >= 1,
        "before_compact hook was not invoked on force_compact"
    );

    // 4. Test PreCompactAction::Abort -> must NOT fatally kill session!
    hook_mode.store(3, Ordering::Relaxed);
    let _ = handle
        .control
        .force_compact(Some(Arc::from("try compact but hook aborts")))
        .await?;
    sleep(Duration::from_millis(400)).await;

    // 5. Real manual compaction with ProceedWithInstructions + full ReconstructionProvider!
    hook_mode.store(2, Ordering::Relaxed);
    let _ = handle
        .control
        .force_compact(Some(Arc::from("Focus on preserving PHOENIX_8888.")))
        .await?;
    let comp_ev = wait_for_event(&mut ev_rx, &mut rec, Duration::from_secs(90), |e| {
        matches!(
            e,
            Event::CompactionCompleted { .. } | Event::CompactionFailed { .. }
        )
    })
    .await?;
    assert!(
        matches!(comp_ev, Event::CompactionCompleted { .. }),
        "manual compaction failed: {comp_ev:?}"
    );
    assert!(
        after_calls.load(Ordering::Relaxed) >= 1,
        "after_compact hook was not called after CompactionCompleted!"
    );

    // Verify persisted context now contains Compaction item AND reconstructed reminders!
    let ctx = load_context(&paths).await?;
    assert!(
        ctx.conversations()
            .iter()
            .any(ConversationItem::is_compaction),
        "persisted context missing ConversationItem::Compaction after CompactionCompleted!"
    );
    let all_text: String = ctx
        .conversations()
        .iter()
        .map(ConversationItem::text_content)
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        all_text.contains("RECONSTRUCTED_FILE_77")
            && all_text.contains("EXTRA_RECONSTRUCT_REMINDER")
            && all_text.contains("POST_COMPACT_HOOK_REMINDER"),
        "reconstruction or after_compact injection missing from compacted context! text={all_text}"
    );

    // 6. CRAZY USER: Call force_compact TWICE while Busy on slow_work!
    hook_mode.store(0, Ordering::Relaxed);
    let _ = handle
        .mail
        .push(
            Prompt::user_text(
                PromptId::now_v7(),
                ts_now(),
                "Call slow_work(duration_ms=1500, label=\"compact_while_busy\").",
            ),
            FollowUpMode::Single,
        )
        .await?;
    let _started = timeout(Duration::from_secs(45), slow_rx.recv()).await;
    let d_busy1 = handle
        .control
        .force_compact(Some(Arc::from("busy compact 1")))
        .await?;
    let d_busy2 = handle
        .control
        .force_compact(Some(Arc::from("busy compact 2")))
        .await?;
    assert!(
        matches!(
            d_busy1,
            ControlDisposition::Deferred | ControlDisposition::Forwarded
        ),
        "expected Deferred/Forwarded for force_compact while busy, got {d_busy1:?}"
    );
    let _ = d_busy2;

    let _out_busy = wait_for_loop_finished(&mut ev_rx, &mut rec, Duration::from_secs(90)).await?;
    // Verify deferred compaction runs after active turn completes (or session remains healthy)
    let _ = handle
        .mail
        .push(
            Prompt::user_text(
                PromptId::now_v7(),
                ts_now(),
                "What codeword did we mention earlier? Reply briefly.",
            ),
            FollowUpMode::Single,
        )
        .await?;
    let out_after = wait_for_loop_finished(&mut ev_rx, &mut rec, Duration::from_secs(90)).await?;
    assert_eq!(out_after, LoopOutcome::Completed);

    let _ = handle.close(SessionCloseReason::Completed, None).await?;
    let _ = sampler.shutdown().await;
    let _ = sampler_task.await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn g2_auto_threshold_prefire_modelswitch_compaction_and_interrupt_compaction() -> TestResult {
    let env = load_live_env()?;
    let tmp = workspace_temp_dir("g2_")?;
    let sess_dir = tmp.path().join("compact_auto");
    let (sampler, sampler_task) = spawn_live_sampler();

    // Configure tiny auto_compact_window so multi-turn real conversation triggers REAL auto compaction & prefire!
    let mut v1_cfg = V1Config::default();
    v1_cfg.enabled = true;
    v1_cfg.auto_compact_window = Some(2_400);
    v1_cfg.trigger_percent = 50;
    v1_cfg.output_reserve_cap = 256;
    v1_cfg.safety_buffer_tokens = 100;
    v1_cfg.warn_margin_tokens = 100;
    v1_cfg.blocking_margin_tokens = 64;
    v1_cfg.summary_reserve_tokens = 512;
    v1_cfg.min_summary_chars = 10;
    v1_cfg.tail_retention = TailRetention::LastHumanOnly;
    v1_cfg.prefire = PrefireConfig {
        enabled: true,
        trigger_percent: 35,
        split_fraction: 0.70,
        wait_timeout_ms: 10_000,
    };

    let (ev_tx, mut ev_rx) = mpsc::channel(4096);
    let handle = Session::create(
        default_identity(abs_path(tmp.path())?, Some("compact-auto")),
        SessionPaths::try_from_dir(&sess_dir)?,
        SessionConfig {
            mode: make_mode("code")?,
            active_model: build_active_model(
                &env,
                ApiProtocol::OpenAiChatCompletions,
                &env.model,
                8_192,
                256,
            )?,
            system_prompt: Some(make_system_prompt("Respond concisely.")?),
            loop_config: fast_loop_config(),
            capacities: default_capacities()?,
            max_agent_depth: 3,
        },
        SessionRuntime {
            tool_registry: empty_registry()?,
            tool_runtime: build_tool_runtime(None, OutputOrder::Submission, 2),
            compaction: V1CompactionStrategy::new(v1_cfg, sampler.clone()),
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
    // Feed large-ish user messages (~1.8KB each) over 3 turns to blow past auto_compact_window=2400!
    let filler = "alpha beta gamma delta epsilon zeta eta theta iota kappa ".repeat(30);
    for i in 1..=3_u32 {
        let _ = handle
            .mail
            .push(
                Prompt::user_text(
                    PromptId::now_v7(),
                    ts_now(),
                    format!("Record batch #{i}: {filler} Reply BATCH_{i}_OK."),
                ),
                FollowUpMode::Single,
            )
            .await?;
        let out = wait_for_loop_finished(&mut ev_rx, &mut rec, Duration::from_secs(120)).await?;
        assert_eq!(out, LoopOutcome::Completed);
    }

    // Check if auto threshold compaction fired!
    let auto_compacted = rec
        .iter()
        .any(|e| matches!(e, Event::CompactionStarted { .. }));
    assert!(
        auto_compacted,
        "expected auto threshold compaction with auto_compact_window=2400 over 3 large turns"
    );

    // Trigger ModelSwitch compaction by switching to a smaller context window & different compaction_hash!
    let mut downshifted = build_active_model(
        &env,
        ApiProtocol::OpenAiResponses,
        &env.secondary_model,
        2_048,
        256,
    )?;
    downshifted.window_spec.compaction_hash = Some(Arc::from("new-compaction-epoch-v2"));
    let _ = handle
        .control
        .switch_model(ConfigSource::RuntimeOverride, downshifted)
        .await?;
    let _ = handle
        .mail
        .push(
            Prompt::user_text(PromptId::now_v7(), ts_now(), "After model switch, say SWITCH_OK."),
            FollowUpMode::Single,
        )
        .await?;
    let out_sw = wait_for_loop_finished(&mut ev_rx, &mut rec, Duration::from_secs(120)).await?;
    assert_eq!(out_sw, LoopOutcome::Completed);

    // CRAZY USER: Trigger manual force_compact and IMMEDIATELY fire Interrupt to cancel compaction mid-flight!
    let _ = handle
        .control
        .force_compact(Some(Arc::from("interrupt me mid compaction")))
        .await?;
    let _ = handle
        .control
        .interrupt(TurnInterruptReason::UserAbort)
        .await?;
    sleep(Duration::from_millis(500)).await;

    // Session MUST still be responsive and close cleanly after cancelling compaction!
    let close_res = timeout(
        Duration::from_secs(20),
        handle.close(SessionCloseReason::UserClosed, None),
    )
    .await
    .map_err(|_| fail("BUG: session hung on close() after interrupting manual compaction!"))?;
    let _exit = close_res?;

    let _ = sampler.shutdown().await;
    let _ = sampler_task.await;
    Ok(())
}
