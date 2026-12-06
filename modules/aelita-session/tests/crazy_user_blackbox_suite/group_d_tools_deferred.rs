use std::fs;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use aelita_agent_loop::prompt_queue::FollowUpMode;
use aelita_compaction::v1::{V1CompactionStrategy, V1Config};
use aelita_events::{Event, LoopOutcome, SessionCloseReason, SessionEvictReason};
use aelita_hooks::{
    AgentLoopHook, HookChain, HookFuture, PreToolUseAction, PreToolUseContext,
    PreToolUseHookOutcome,
};
use aelita_session::{
    ControlDisposition, ForkRange, ForkRequest, Session, SessionConfig, SessionControlError,
    SessionPaths, SessionRuntime, load_context, load_meta,
};
use aelita_tool_executor::OutputOrder;
use aelita_tools::{ServiceMap, ToolRegistryBuilder};
use aelita_types::context::{ConversationItem, ToolResultItem};
use aelita_types::id::{PromptId, SessionId, ToolCallId};
use aelita_types::prompt::Prompt;
use aelita_types::protocol::ApiProtocol;
use tokio::sync::mpsc;
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;

use crate::harness::{
    RealDiskSpillStore, TestResult, abs_path, build_active_model, build_real_crazy_tool_registry,
    build_tool_runtime, bypass_permission, default_capacities, default_identity, fail,
    fast_loop_config, load_live_env, make_mode, make_system_prompt, make_tool_name,
    spawn_live_sampler, ts_now, wait_for_loop_finished, workspace_temp_dir,
};

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn d1_tool_gauntlet_concurrent_exclusive_fail_timeout_panic_spill_background() -> TestResult {
    let env = load_live_env()?;
    let tmp = workspace_temp_dir("d1_")?;
    let ws = tmp.path().join("ws");
    fs::create_dir_all(&ws)?;
    fs::write(ws.join("alpha.txt"), "ALPHA_CONTENT_123")?;
    let spill_dir = tmp.path().join("spills");
    let sess_dir = tmp.path().join("tool_gauntlet");
    let (sampler, sampler_task) = spawn_live_sampler();
    let (registry, counters, _slow_rx) = build_real_crazy_tool_registry(ws.clone(), 1, false)?;
    let spill_store = Arc::new(RealDiskSpillStore::new(spill_dir.clone()));

    let (ev_tx, mut ev_rx) = mpsc::channel(4096);
    let paths = SessionPaths::try_from_dir(&sess_dir)?;
    let handle = Session::create(
        default_identity(abs_path(tmp.path())?, Some("tool-gauntlet")),
        paths.clone(),
        SessionConfig {
            mode: make_mode("code")?,
            active_model: build_active_model(
                &env,
                ApiProtocol::OpenAiChatCompletions,
                &env.model,
                32_768,
                1024,
            )?,
            system_prompt: Some(make_system_prompt(
                "You are a test executor. Always call ALL tools explicitly requested by the user. Never skip calling a requested tool even if its name sounds scary like panic_bomb or always_fail or always_timeout.",
            )?),
            loop_config: fast_loop_config(),
            capacities: default_capacities()?,
            max_agent_depth: 3,
        },
        SessionRuntime {
            tool_registry: registry,
            tool_runtime: build_tool_runtime(
                Some(Arc::clone(&spill_store) as Arc<dyn aelita_tools::OutputSpillStore>),
                OutputOrder::Completion,
                4,
            ),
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

    // Turn 1: Trigger parallel exclusive_step x2 (verify zero overlap!) + slow_work (progress) + bg_launcher (background + followup) + huge_dump (real disk spill!)
    let _ = handle
        .mail
        .push(
            Prompt::user_text(
                PromptId::now_v7(),
                ts_now(),
                "In this turn, please call these tools: \
                1) exclusive_step(tag=\"e1\"), \
                2) exclusive_step(tag=\"e2\"), \
                3) slow_work(duration_ms=250, label=\"fast_prog\"), \
                4) huge_dump(size_kb=32), \
                5) bg_launcher(job_name=\"nightly\"), \
                6) fs_write(rel_path=\"out.txt\", content=\"WRITTEN_BY_AGENT\").",
            ),
            FollowUpMode::Single,
        )
        .await?;
    let out1 = wait_for_loop_finished(&mut ev_rx, &mut rec, Duration::from_secs(120)).await?;
    assert_eq!(out1, LoopOutcome::Completed, "Turn 1 tool gauntlet failed");
    assert!(
        !counters.exclusive_overlap_detected.load(Ordering::SeqCst),
        "BUG: non-concurrency-safe tool `exclusive_step` ran concurrently!"
    );
    assert!(
        counters.spill_calls.load(Ordering::Relaxed) >= 1,
        "expected huge_dump to be called"
    );
    assert!(
        spill_store.spill_count.load(Ordering::Relaxed) >= 1,
        "BUG: huge_dump output did not trigger RealDiskSpillStore despite exceeding max_result_chars!"
    );
    let spill_files: Vec<_> = fs::read_dir(&spill_dir)?
        .filter_map(Result::ok)
        .collect();
    assert!(
        !spill_files.is_empty(),
        "spill directory has no files on disk!"
    );
    assert!(
        ws.join("out.txt").exists(),
        "real fs_write tool did not write out.txt to workspace"
    );
    assert!(
        rec.iter().any(|e| matches!(e, Event::ToolCallProgress { .. })),
        "expected ToolCallProgress events from slow_work/bg_launcher"
    );

    // Turn 2: Trigger panic_bomb (PANIC inside tool!), always_fail (ToolExecError::Failed), always_timeout (120ms timeout!)
    let _ = handle
        .mail
        .push(
            Prompt::user_text(
                PromptId::now_v7(),
                ts_now(),
                "Now test error resilience by calling all three of these tools right now: \
                1) panic_bomb(), \
                2) always_fail(reason=\"crazy_boom\"), \
                3) always_timeout(). \
                Then summarize the errors you got.",
            ),
            FollowUpMode::Single,
        )
        .await?;
    let out2 = wait_for_loop_finished(&mut ev_rx, &mut rec, Duration::from_secs(120)).await?;
    assert_eq!(
        out2,
        LoopOutcome::Completed,
        "BUG: panicking/failing/timing-out tools broke the agent loop! out={out2:?}"
    );
    assert!(
        counters.panic_calls.load(Ordering::Relaxed) >= 1,
        "expected panic_bomb to be invoked"
    );
    assert!(
        counters.fail_calls.load(Ordering::Relaxed) >= 1,
        "expected always_fail to be invoked"
    );
    assert!(
        counters.timeout_calls.load(Ordering::Relaxed) >= 1,
        "expected always_timeout to be invoked"
    );

    // Verify 1:1 tool_call <-> tool_result pairing across the ENTIRE persisted context!
    let ctx = load_context(&paths).await?;
    assert_strict_tool_pairing(&ctx)?;

    // Turn 3: Disable streaming tool dispatch via update_loop_config & verify non-streaming tool dispatch works!
    let non_stream_cfg = aelita_session::LoopConfigPatch {
        enable_streaming_tool_dispatch: Some(false),
        ..aelita_session::LoopConfigPatch::default()
    };
    let disp = handle
        .control
        .update_loop_config(aelita_hooks::ConfigSource::RuntimeOverride, non_stream_cfg)
        .await?;
    assert_eq!(disp, ControlDisposition::Applied);

    let _ = handle
        .mail
        .push(
            Prompt::user_text(
                PromptId::now_v7(),
                ts_now(),
                "Call fs_read on rel_path=\"out.txt\" and capture_png(), then report what out.txt says.",
            ),
            FollowUpMode::Single,
        )
        .await?;
    let out3 = wait_for_loop_finished(&mut ev_rx, &mut rec, Duration::from_secs(90)).await?;
    assert_eq!(out3, LoopOutcome::Completed);

    let _ = handle.close(SessionCloseReason::Completed, None).await?;
    let _ = sampler.shutdown().await;
    let _ = sampler_task.await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn d2_deferred_tools_search_use_tool_persistence_and_live_registry_swap() -> TestResult {
    let env = load_live_env()?;
    let tmp = workspace_temp_dir("d2_")?;
    let ws = tmp.path().join("ws");
    fs::create_dir_all(&ws)?;
    let sess_dir = tmp.path().join("deferred_tools");
    let (sampler, sampler_task) = spawn_live_sampler();
    let (registry, counters, mut slow_rx) = build_real_crazy_tool_registry(ws.clone(), 1, true)?;
    assert!(registry.has_deferred_tools());

    let (ev_tx, mut ev_rx) = mpsc::channel(4096);
    let paths = SessionPaths::try_from_dir(&sess_dir)?;
    let handle = Session::create(
        default_identity(abs_path(tmp.path())?, Some("deferred-search")),
        paths.clone(),
        SessionConfig {
            mode: make_mode("code")?,
            active_model: build_active_model(
                &env,
                ApiProtocol::OpenAiChatCompletions,
                &env.model,
                32_768,
                1024,
            )?,
            system_prompt: Some(make_system_prompt(
                "Some tools are deferred. Use tool_search to discover deferred tools and use_tool (or direct call) to execute them.",
            )?),
            loop_config: fast_loop_config(),
            capacities: default_capacities()?,
            max_agent_depth: 3,
        },
        SessionRuntime {
            tool_registry: Arc::clone(&registry),
            tool_runtime: build_tool_runtime(None, OutputOrder::Submission, 4),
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
            Prompt::user_text(
                PromptId::now_v7(),
                ts_now(),
                "Search for a quantum checksum tool using tool_search, then invoke quantum_checksum with token=\"AELITA\" and tell me the exact QSUM result.",
            ),
            FollowUpMode::Single,
        )
        .await?;
    let out1 = wait_for_loop_finished(&mut ev_rx, &mut rec, Duration::from_secs(120)).await?;
    assert_eq!(out1, LoopOutcome::Completed);
    assert!(
        counters.deferred_target_calls.load(Ordering::Relaxed) >= 1,
        "expected deferred tool quantum_checksum to be discovered and called"
    );

    // Check that meta.json persisted discovered_tools!
    let meta_after = load_meta(&paths).await?;
    assert!(
        meta_after
            .discovered_tools
            .iter()
            .any(|t| t.as_str() == "quantum_checksum"),
        "BUG: discovered deferred tool `quantum_checksum` was NOT persisted into meta.json! discovered={:?}",
        meta_after.discovered_tools
    );

    // CRAZY USER: Swap tool registry WHILE BUSY executing slow_work, removing slow_work itself!
    let _ = handle
        .mail
        .push(
            Prompt::user_text(
                PromptId::now_v7(),
                ts_now(),
                "Call slow_work(duration_ms=1500, label=\"mid_swap\").",
            ),
            FollowUpMode::Single,
        )
        .await?;
    let _started = timeout(Duration::from_secs(45), slow_rx.recv()).await;

    // Build an EMPTY tool registry (revision 2) and swap it in while slow_work is mid-execution!
    let empty_reg = Arc::new(ToolRegistryBuilder::new().with_revision(2).build()?);
    let swap_disp = handle
        .control
        .swap_tool_registry(
            empty_reg,
            Vec::new(),
            vec![make_tool_name("slow_work")?, make_tool_name("quantum_checksum")?],
        )
        .await?;
    assert!(
        matches!(
            swap_disp,
            ControlDisposition::Forwarded | ControlDisposition::Applied | ControlDisposition::Deferred
        ),
        "unexpected swap_tool_registry disposition: {swap_disp:?}"
    );

    let out2 = wait_for_loop_finished(&mut ev_rx, &mut rec, Duration::from_secs(90)).await?;
    assert_eq!(
        out2,
        LoopOutcome::Completed,
        "BUG: swapping tool registry to empty mid-execution broke the active run!"
    );
    assert!(
        rec.iter()
            .any(|e| matches!(e, Event::DynamicToolsActivated { .. })),
        "expected DynamicToolsActivated event after swap_tool_registry"
    );

    // Evict and resume to verify discovered_tools survive restart cleanly
    let _exit = handle.evict(SessionEvictReason::Manual).await?;
    let meta_reloaded = load_meta(&paths).await?;
    assert!(
        meta_reloaded
            .discovered_tools
            .iter()
            .any(|t| t.as_str() == "quantum_checksum"),
        "discovered_tools lost on evict!"
    );

    let _ = sampler.shutdown().await;
    let _ = sampler_task.await;
    Ok(())
}

struct DeferOnceHook {
    armed: AtomicBool,
}

impl AgentLoopHook for DeferOnceHook {
    fn name(&self) -> &str {
        "defer_once_hook"
    }

    fn on_pre_tool_use<'a>(
        &'a mut self,
        ctx: PreToolUseContext<'a>,
    ) -> HookFuture<'a, PreToolUseHookOutcome> {
        if ctx.tool_name.as_str() == "fs_read" && self.armed.swap(false, Ordering::SeqCst) {
            return HookFuture::ok(PreToolUseHookOutcome {
                action: PreToolUseAction::Defer {
                    reason: Some(Arc::from("deferred for external crazy host resolution")),
                },
                ..PreToolUseHookOutcome::default()
            });
        }
        HookFuture::ok(PreToolUseHookOutcome::default())
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn d3_deferred_tool_suspension_and_resolve_deferred_evil_gauntlet() -> TestResult {
    let env = load_live_env()?;
    let tmp = workspace_temp_dir("d3_")?;
    let ws = tmp.path().join("ws");
    fs::create_dir_all(&ws)?;
    fs::write(ws.join("deferred.txt"), "UNUSED_LOCAL_FILE")?;
    let sess_dir = tmp.path().join("defer_sess");
    let fork_dir = tmp.path().join("defer_fork");
    let (sampler, sampler_task) = spawn_live_sampler();
    let (registry, _counters, _slow_rx) = build_real_crazy_tool_registry(ws, 1, false)?;

    let mut hooks = HookChain::new();
    hooks.try_push(Box::new(DeferOnceHook {
        armed: AtomicBool::new(true),
    }))?;

    let (ev_tx, mut ev_rx) = mpsc::channel(2048);
    let paths = SessionPaths::try_from_dir(&sess_dir)?;
    let handle = Session::create(
        default_identity(abs_path(tmp.path())?, Some("defer-sess")),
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
                "Always call fs_read when asked to read a file. Report the exact tool output.",
            )?),
            loop_config: fast_loop_config(),
            capacities: default_capacities()?,
            max_agent_depth: 3,
        },
        SessionRuntime {
            tool_registry: Arc::clone(&registry),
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

    // 1. Calling resolve_deferred BEFORE any deferred call exists -> MUST fail with NoDeferredCall
    let dummy_id = ToolCallId::try_new(Arc::<str>::from("call_nonexistent"))
        .map_err(|e| fail(format!("id: {e}")))?;
    let err0 = handle
        .control
        .resolve_deferred(ToolResultItem::ok_text(dummy_id.clone(), "nope"))
        .await;
    assert!(
        matches!(err0, Err(SessionControlError::NoDeferredCall)),
        "expected NoDeferredCall when idle with no deferred call, got {err0:?}"
    );

    // 2. Trigger PreToolUseAction::Defer via real live LLM calling fs_read!
    let mut rec = Vec::new();
    let _ = handle
        .mail
        .push(
            Prompt::user_text(
                PromptId::now_v7(),
                ts_now(),
                "Call fs_read on rel_path=\"deferred.txt\" and tell me the exact result.",
            ),
            FollowUpMode::Single,
        )
        .await?;
    let out1 = wait_for_loop_finished(&mut ev_rx, &mut rec, Duration::from_secs(90)).await?;
    assert_eq!(
        out1,
        LoopOutcome::Deferred,
        "expected LoopOutcome::Deferred from DeferOnceHook, got {out1:?}"
    );

    // Verify meta.json persisted deferred_call!
    let meta = load_meta(&paths).await?;
    let deferred = meta
        .deferred_call
        .clone()
        .ok_or_else(|| fail("BUG: LoopOutcome::Deferred did not persist meta.deferred_call!"))?;

    // 3. CRAZY USER: Try resolving with WRONG tool_call_id -> MUST return DeferredCallMismatch and NOT clear deferred_call!
    let mismatch = handle
        .control
        .resolve_deferred(ToolResultItem::ok_text(dummy_id, "wrong id"))
        .await;
    assert!(
        matches!(mismatch, Err(SessionControlError::DeferredCallMismatch { .. })),
        "expected DeferredCallMismatch, got {mismatch:?}"
    );

    // 4. CRAZY USER: Push a new mail prompt while deferred_call is pending!
    // Per session_loop.md: while deferred_call is Some, Idle MUST NOT launch a new AgentLoop!
    let parked_prompt_id = PromptId::now_v7();
    let _ = handle
        .mail
        .push(
            Prompt::user_text(
                parked_prompt_id,
                ts_now(),
                "PARKED_WHILE_DEFERRED: also mention PARKED_OK.",
            ),
            FollowUpMode::Single,
        )
        .await?;
    // Verify no new AgentLoopStarted fires within 500ms while deferred is unresolved!
    let premature_start = timeout(Duration::from_millis(500), async {
        while let Some(se) = ev_rx.recv().await {
            rec.push(se.event.clone());
            if matches!(se.event, Event::AgentLoopStarted { .. }) {
                return true;
            }
        }
        false
    })
    .await;
    assert!(
        premature_start.is_err(),
        "BUG: Session started a new AgentLoop while deferred_call was still unresolved!"
    );

    // 5. CRAZY USER: Fork the session WHILE deferred_call is pending!
    let fork_paths = handle
        .control
        .fork(ForkRequest {
            new_id: SessionId::now_v7(),
            name: Some(Arc::from("fork-during-defer")),
            target_paths: SessionPaths::try_from_dir(&fork_dir)?,
            range: ForkRange::Full,
        })
        .await?;
    let fork_meta = load_meta(&fork_paths).await?;
    assert!(
        fork_meta.deferred_call.is_none(),
        "forked session should have deferred_call cleared"
    );
    let fork_ctx = load_context(&fork_paths).await?;
    assert_strict_tool_pairing(&fork_ctx)?;

    // 6. CRAZY USER: Evict session while deferred_call is pending, then RESUME from disk!
    let _exit = handle.evict(SessionEvictReason::Manual).await?;
    let meta_after_evict = load_meta(&paths).await?;
    assert!(
        meta_after_evict.deferred_call.is_some(),
        "BUG: deferred_call was lost during evict!"
    );

    let (ev_tx2, mut ev_rx2) = mpsc::channel(2048);
    let resumed = Session::resume(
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
                "Report the exact tool output you received.",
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

    // Now resolve the deferred call on the RESUMED session!
    let resolve_disp = resumed
        .control
        .resolve_deferred(ToolResultItem::ok_text(
            deferred.tool_call.id.clone(),
            "EXTERNAL_HOST_RESOLVED_TOKEN_98765",
        ))
        .await?;
    assert_eq!(resolve_disp, ControlDisposition::Applied);

    let mut rec2 = Vec::new();
    let out2 = wait_for_loop_finished(&mut ev_rx2, &mut rec2, Duration::from_secs(90)).await?;
    assert_eq!(
        out2,
        LoopOutcome::Completed,
        "BUG: resumed session failed to complete after resolve_deferred! events={rec2:?}"
    );

    let final_meta = load_meta(&paths).await?;
    assert!(
        final_meta.deferred_call.is_none(),
        "deferred_call should be cleared after successful resolution"
    );
    let final_ctx = load_context(&paths).await?;
    assert_strict_tool_pairing(&final_ctx)?;
    let has_resolved = final_ctx.conversations().iter().any(|item| match item {
        ConversationItem::ToolResult(tr) => {
            tr.text_content().contains("EXTERNAL_HOST_RESOLVED_TOKEN_98765")
        }
        _ => false,
    });
    assert!(
        has_resolved,
        "resolved ToolResultItem payload missing from persisted context!"
    );

    let _ = resumed.close(SessionCloseReason::Completed, None).await?;
    let _ = sampler.shutdown().await;
    let _ = sampler_task.await;
    Ok(())
}

pub fn assert_strict_tool_pairing(ctx: &aelita_types::context::Context) -> TestResult {
    let mut pending_calls: Vec<String> = Vec::new();
    for item in ctx.conversations() {
        match item {
            ConversationItem::Assistant(asst) => {
                if !pending_calls.is_empty() {
                    return Err(fail(format!(
                        "PROTOCOL VIOLATION: new Assistant item appeared while tool calls {:?} had no ToolResult!",
                        pending_calls
                    )));
                }
                for tu in asst.tool_uses() {
                    pending_calls.push(tu.id.as_str().to_owned());
                }
            }
            ConversationItem::ToolResult(tr) => {
                if let Some(pos) = pending_calls
                    .iter()
                    .position(|id| id == tr.tool_call_id.as_str())
                {
                    let _ = pending_calls.remove(pos);
                } else {
                    return Err(fail(format!(
                        "PROTOCOL VIOLATION: orphan or duplicate ToolResult for `{}` (pending={:?})",
                        tr.tool_call_id, pending_calls
                    )));
                }
            }
            ConversationItem::User(_) => {
                if !pending_calls.is_empty() {
                    return Err(fail(format!(
                        "PROTOCOL VIOLATION: User item appeared while tool calls {:?} had no ToolResult!",
                        pending_calls
                    )));
                }
            }
            _ => {}
        }
    }
    if !pending_calls.is_empty() {
        return Err(fail(format!(
            "PROTOCOL VIOLATION: dangling unmatched tool_calls at end of context: {:?}",
            pending_calls
        )));
    }
    Ok(())
}
