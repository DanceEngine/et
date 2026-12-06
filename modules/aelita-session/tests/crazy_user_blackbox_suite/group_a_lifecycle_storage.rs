use std::fs;
use std::sync::Arc;
use std::time::Duration;

use aelita_agent_loop::{AgentLoopConfig, MAX_RETRY_BACKOFF_MS};
use aelita_compaction::v1::{V1CompactionStrategy, V1Config};
use aelita_events::{
    Event, LoopOutcome, SessionCloseReason, SessionEvictReason, SessionOrigin,
};
use aelita_hooks::HookChain;
use aelita_session::{
    Session, SessionConfig, SessionError, SessionExitReason, SessionIdentity, SessionMeta,
    SessionPaths, SessionRuntime, SessionStorageError, load_context, load_meta,
    repair_context_for_resume,
};
use aelita_tool_executor::{DefaultToolRuntime, OutputOrder};
use aelita_tools::ServiceMap;
use aelita_types::basic_types::{ContentBlock, Text, ToolInput, ToolUse};
use aelita_types::context::{AssistantItem, Context, ConversationItem, ToolResultItem};
use aelita_types::id::{ModelId, PromptId, ResponseId, SessionId, ToolCallId, ToolName};
use aelita_types::prompt::Prompt;
use aelita_types::protocol::{ApiProtocol, ReasoningEffort};
use serde_json::json;
use tokio::sync::mpsc;
use tokio::time::{sleep, timeout};
use tokio_util::sync::CancellationToken;

use crate::harness::{
    TestResult, abs_path, build_active_model, build_tool_runtime, bypass_permission,
    create_basic_live_session, default_capacities, default_identity, empty_registry, fail,
    fast_loop_config, load_live_env, make_mode, spawn_live_sampler, ts_now,
    wait_for_event, wait_for_loop_finished, workspace_temp_dir,
};

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a1_create_validation_gauntlet_and_precancelled_token() -> TestResult {
    let env = load_live_env()?;
    let tmp = workspace_temp_dir("a1_")?;
    let (sampler, sampler_task) = spawn_live_sampler();

    let make_runtime = |s: aelita_sampler::SamplerMailAddr| -> TestResult<SessionRuntime> {
        Ok(SessionRuntime {
            tool_registry: empty_registry()?,
            tool_runtime: DefaultToolRuntime::new(),
            compaction: V1CompactionStrategy::new(V1Config::default(), s.clone()),
            hooks: HookChain::new(),
            permission: bypass_permission()?,
            sampler: s,
            permission_tx: None,
            event_tx: None,
            services: Arc::new(ServiceMap::new()),
            reconstruction_provider: None,
        })
    };

    let make_cfg = |loop_config: AgentLoopConfig| -> TestResult<SessionConfig> {
        Ok(SessionConfig {
            mode: make_mode("code")?,
            active_model: build_active_model(
                &env,
                ApiProtocol::OpenAiChatCompletions,
                &env.model,
                32_768,
                256,
            )?,
            system_prompt: None,
            loop_config,
            capacities: default_capacities()?,
            max_agent_depth: 2,
        })
    };

    // 1. Relative path must fail
    let rel_err = SessionPaths::try_from_dir("relative/session/dir");
    assert!(
        matches!(rel_err, Err(SessionStorageError::InvalidPath { .. })),
        "expected InvalidPath for relative dir, got {rel_err:?}"
    );

    // 2. Forked origin rejected by Session::create
    let d_fork = tmp.path().join("fork_origin");
    let mut id_fork = default_identity(abs_path(tmp.path())?, Some("ok"));
    id_fork.origin = SessionOrigin::Forked {
        parent_session_id: SessionId::now_v7(),
    };
    let res = Session::create(
        id_fork,
        SessionPaths::try_from_dir(&d_fork)?,
        make_cfg(fast_loop_config())?,
        make_runtime(sampler.clone())?,
        CancellationToken::new(),
    )
    .await;
    assert!(
        matches!(res, Err(SessionError::CreateRequiresCreatedOrigin)),
        "expected CreateRequiresCreatedOrigin, got {res:?}"
    );

    // 3. Blank/whitespace names rejected
    for blank in ["", "   \t\r\n  "] {
        let d = tmp.path().join("blank_name");
        let id = default_identity(abs_path(tmp.path())?, Some(blank));
        let res = Session::create(
            id,
            SessionPaths::try_from_dir(&d)?,
            make_cfg(fast_loop_config())?,
            make_runtime(sampler.clone())?,
            CancellationToken::new(),
        )
        .await;
        assert!(
            matches!(res, Err(SessionError::BlankName)),
            "expected BlankName for {blank:?}, got {res:?}"
        );
    }

    // 4. Lineage contradictions: parent Some + depth 0, parent None + depth 1, self-parent, depth > max
    let sid = SessionId::now_v7();
    let bad_identities = [
        SessionIdentity {
            id: sid,
            name: Some(Arc::from("bad1")),
            cwd: abs_path(tmp.path())?,
            origin: SessionOrigin::Created,
            parent: Some(SessionId::now_v7()),
            depth: 0,
            created_at: ts_now(),
        },
        SessionIdentity {
            id: sid,
            name: Some(Arc::from("bad2")),
            cwd: abs_path(tmp.path())?,
            origin: SessionOrigin::Created,
            parent: None,
            depth: 1,
            created_at: ts_now(),
        },
        SessionIdentity {
            id: sid,
            name: Some(Arc::from("bad3")),
            cwd: abs_path(tmp.path())?,
            origin: SessionOrigin::Created,
            parent: Some(sid),
            depth: 1,
            created_at: ts_now(),
        },
    ];
    for (idx, bad) in bad_identities.into_iter().enumerate() {
        let d = tmp.path().join(format!("lineage_{idx}"));
        let res = Session::create(
            bad,
            SessionPaths::try_from_dir(&d)?,
            make_cfg(fast_loop_config())?,
            make_runtime(sampler.clone())?,
            CancellationToken::new(),
        )
        .await;
        assert!(
            matches!(res, Err(SessionError::InvalidLineage { .. })),
            "expected InvalidLineage for case {idx}, got {res:?}"
        );
    }

    let deep_id = SessionIdentity {
        id: SessionId::now_v7(),
        name: Some(Arc::from("too_deep")),
        cwd: abs_path(tmp.path())?,
        origin: SessionOrigin::Created,
        parent: Some(SessionId::now_v7()),
        depth: 3,
        created_at: ts_now(),
    };
    let res = Session::create(
        deep_id,
        SessionPaths::try_from_dir(tmp.path().join("too_deep"))?,
        make_cfg(fast_loop_config())?,
        make_runtime(sampler.clone())?,
        CancellationToken::new(),
    )
    .await;
    assert!(
        matches!(
            res,
            Err(SessionError::DepthExceeded {
                depth: 3,
                max_agent_depth: 2
            })
        ),
        "expected DepthExceeded, got {res:?}"
    );

    // 5. Invalid AgentLoopConfig cases
    let invalid_loop_cfgs = [
        AgentLoopConfig {
            max_turns: Some(0),
            ..fast_loop_config()
        },
        AgentLoopConfig {
            sampler_event_channel_capacity: 0,
            ..fast_loop_config()
        },
        AgentLoopConfig {
            retry_base_delay_ms: 0,
            ..fast_loop_config()
        },
        AgentLoopConfig {
            retry_base_delay_ms: MAX_RETRY_BACKOFF_MS + 1,
            ..fast_loop_config()
        },
        AgentLoopConfig {
            max_overflow_compact_passes: 0,
            ..fast_loop_config()
        },
    ];
    for (idx, bad_cfg) in invalid_loop_cfgs.into_iter().enumerate() {
        let d = tmp.path().join(format!("bad_cfg_{idx}"));
        let res = Session::create(
            default_identity(abs_path(tmp.path())?, None),
            SessionPaths::try_from_dir(&d)?,
            make_cfg(bad_cfg)?,
            make_runtime(sampler.clone())?,
            CancellationToken::new(),
        )
        .await;
        assert!(
            matches!(res, Err(SessionError::InvalidConfig(_))),
            "expected InvalidConfig for cfg #{idx}, got {res:?}"
        );
    }

    // 6. Regular file blocking session dir path
    let file_blocker = tmp.path().join("not_a_dir");
    fs::write(&file_blocker, b"i am a regular file")?;
    let res = Session::create(
        default_identity(abs_path(tmp.path())?, None),
        SessionPaths::try_from_dir(&file_blocker)?,
        make_cfg(fast_loop_config())?,
        make_runtime(sampler.clone())?,
        CancellationToken::new(),
    )
    .await;
    assert!(
        matches!(res, Err(SessionError::Storage(_))),
        "expected Storage error when dir is a file, got {res:?}"
    );

    // 7. Partial leftover context.json or meta.json -> AlreadyExists
    for leftover in ["meta.json", "context.json"] {
        let d = tmp.path().join(format!("partial_{leftover}"));
        fs::create_dir_all(&d)?;
        fs::write(d.join(leftover), b"{}")?;
        let res = Session::create(
            default_identity(abs_path(tmp.path())?, None),
            SessionPaths::try_from_dir(&d)?,
            make_cfg(fast_loop_config())?,
            make_runtime(sampler.clone())?,
            CancellationToken::new(),
        )
        .await;
        assert!(
            matches!(
                res,
                Err(SessionError::Storage(SessionStorageError::AlreadyExists { .. }))
            ),
            "expected AlreadyExists when {leftover} exists, got {res:?}"
        );
    }

    // 8. Already-cancelled close_token before Session::create
    let d_cancel = tmp.path().join("precancelled");
    let pre_token = CancellationToken::new();
    pre_token.cancel();
    let (ev_tx, mut ev_rx) = mpsc::channel(64);
    let mut rt = make_runtime(sampler.clone())?;
    rt.event_tx = Some(ev_tx);
    let handle = Session::create(
        default_identity(abs_path(tmp.path())?, Some("precancelled")),
        SessionPaths::try_from_dir(&d_cancel)?,
        make_cfg(fast_loop_config())?,
        rt,
        pre_token,
    )
    .await?;
    let exit = timeout(Duration::from_secs(5), handle.join())
        .await
        .map_err(|_| fail("precancelled session hung on join()"))??;
    assert_eq!(
        exit.reason,
        SessionExitReason::Closed {
            reason: SessionCloseReason::HostShutdown,
            message: None,
        }
    );
    let mut events = Vec::new();
    while let Ok(se) = ev_rx.try_recv() {
        events.push(se.event);
    }
    assert!(
        events
            .iter()
            .any(|e| matches!(e, Event::SessionInitialized { .. })),
        "missing SessionInitialized on precancelled session: {events:?}"
    );
    assert!(
        events
            .iter()
            .any(|e| matches!(e, Event::SessionClosed { .. })),
        "missing SessionClosed on precancelled session: {events:?}"
    );

    // 9. Duplicate create on existing session dir must fail with AlreadyExists
    let dup = Session::create(
        default_identity(abs_path(tmp.path())?, Some("dup")),
        SessionPaths::try_from_dir(&d_cancel)?,
        make_cfg(fast_loop_config())?,
        make_runtime(sampler.clone())?,
        CancellationToken::new(),
    )
    .await;
    assert!(
        matches!(
            dup,
            Err(SessionError::Storage(SessionStorageError::AlreadyExists { .. }))
        ),
        "duplicate Session::create should fail with AlreadyExists, got {dup:?}"
    );

    let _ = sampler.shutdown().await;
    let _ = sampler_task.await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a2_corrupted_storage_and_crash_resume_repair_then_live_turn() -> TestResult {
    let env = load_live_env()?;
    let tmp = workspace_temp_dir("a2_")?;
    let (sampler, sampler_task) = spawn_live_sampler();

    let make_cfg = |max_depth: u32| -> TestResult<SessionConfig> {
        Ok(SessionConfig {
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
            max_agent_depth: max_depth,
        })
    };
    let make_rt = |s: aelita_sampler::SamplerMailAddr, ev_tx| -> TestResult<SessionRuntime> {
        Ok(SessionRuntime {
            tool_registry: empty_registry()?,
            tool_runtime: build_tool_runtime(None, OutputOrder::Submission, 4),
            compaction: V1CompactionStrategy::new(V1Config::default(), s.clone()),
            hooks: HookChain::new(),
            permission: bypass_permission()?,
            sampler: s,
            permission_tx: None,
            event_tx: ev_tx,
            services: Arc::new(ServiceMap::new()),
            reconstruction_provider: None,
        })
    };

    // 1. Resume missing directory -> NotFound
    let missing = SessionPaths::try_from_dir(tmp.path().join("does_not_exist"))?;
    let res = Session::resume(
        missing,
        make_cfg(3)?,
        make_rt(sampler.clone(), None)?,
        CancellationToken::new(),
    )
    .await;
    assert!(
        matches!(
            res,
            Err(SessionError::Storage(SessionStorageError::NotFound { .. }))
        ),
        "expected NotFound on missing resume dir, got {res:?}"
    );

    // 2. Corrupted JSON in meta.json -> Deserialize
    let d_corrupt = tmp.path().join("corrupt_meta");
    fs::create_dir_all(&d_corrupt)?;
    fs::write(d_corrupt.join("meta.json"), b"{not valid json")?;
    fs::write(d_corrupt.join("context.json"), b"{\"conversations\":[]}")?;
    let res = Session::resume(
        SessionPaths::try_from_dir(&d_corrupt)?,
        make_cfg(3)?,
        make_rt(sampler.clone(), None)?,
        CancellationToken::new(),
    )
    .await;
    assert!(
        matches!(
            res,
            Err(SessionError::Storage(
                SessionStorageError::Deserialize { kind: "meta", .. }
            ))
        ),
        "expected Deserialize(meta), got {res:?}"
    );

    // 3. Unknown field in meta.json (deny_unknown_fields)
    let d_unknown = tmp.path().join("unknown_field_meta");
    fs::create_dir_all(&d_unknown)?;
    let valid_meta = SessionMeta::new(default_identity(abs_path(tmp.path())?, Some("ok")));
    let mut meta_val = serde_json::to_value(&valid_meta)?;
    if let Some(obj) = meta_val.as_object_mut() {
        let _ = obj.insert("sneaky_unknown_field".to_owned(), json!(123));
    }
    fs::write(
        d_unknown.join("meta.json"),
        serde_json::to_vec(&meta_val)?,
    )?;
    fs::write(d_unknown.join("context.json"), b"{\"conversations\":[]}")?;
    let res = Session::resume(
        SessionPaths::try_from_dir(&d_unknown)?,
        make_cfg(3)?,
        make_rt(sampler.clone(), None)?,
        CancellationToken::new(),
    )
    .await;
    assert!(
        matches!(
            res,
            Err(SessionError::Storage(
                SessionStorageError::Deserialize { kind: "meta", .. }
            ))
        ),
        "expected Deserialize on unknown field in meta.json, got {res:?}"
    );

    // 4. Crashed/mangled context.json with:
    //    - Assistant first (missing valid User head!)
    //    - 2 tool calls (call_a, call_b)
    //    - Duplicate tool result for call_a
    //    - Missing tool result for call_b
    //    - Orphan tool result for nonexistent call_ghost
    let d_mangled = tmp.path().join("mangled_crash");
    fs::create_dir_all(&d_mangled)?;
    let paths_mangled = SessionPaths::try_from_dir(&d_mangled)?;
    let mut meta = SessionMeta::new(default_identity(abs_path(tmp.path())?, Some("mangled")));
    meta.next_turn = aelita_types::id::TurnIndex::new(2);
    let call_a = ToolCallId::try_new(Arc::<str>::from("call_crash_a"))
        .map_err(|e| fail(format!("bad call id: {e}")))?;
    let call_b = ToolCallId::try_new(Arc::<str>::from("call_crash_b"))
        .map_err(|e| fail(format!("bad call id: {e}")))?;
    let call_ghost = ToolCallId::try_new(Arc::<str>::from("call_ghost_orphan"))
        .map_err(|e| fail(format!("bad call id: {e}")))?;
    let tname = ToolName::try_new(Arc::<str>::from("fs_read"))
        .map_err(|e| fail(format!("bad tool name: {e}")))?;
    let mid = ModelId::try_new(Arc::<str>::from(env.model.as_str()))
        .map_err(|e| fail(format!("bad model id: {e}")))?;

    let broken_ctx = Context::from_conversations(vec![
        ConversationItem::Assistant(AssistantItem::new(
            ResponseId::now_v7(),
            ts_now(),
            mid,
            ReasoningEffort::None,
            vec![
                ContentBlock::Text(Text::plain("Let me inspect two files.")),
                ContentBlock::ToolUse(ToolUse::new(
                    call_a.clone(),
                    tname.clone(),
                    ToolInput::new(json!({"rel_path": "a.txt"})),
                )),
                ContentBlock::ToolUse(ToolUse::new(
                    call_b.clone(),
                    tname,
                    ToolInput::new(json!({"rel_path": "b.txt"})),
                )),
            ],
        )),
        ConversationItem::ToolResult(ToolResultItem::ok_text(call_a.clone(), "content A")),
        ConversationItem::ToolResult(ToolResultItem::ok_text(call_a.clone(), "duplicate A")),
        ConversationItem::ToolResult(ToolResultItem::ok_text(call_ghost, "orphan ghost")),
    ]);

    // First verify public repair_context_for_resume directly on a fork of broken_ctx
    let (_repaired_preview, summary) = repair_context_for_resume(broken_ctx.fork(), ts_now());
    assert!(summary.head_repaired, "expected head_repaired=true");
    assert_eq!(summary.deduplicated_results, 1, "expected 1 dedup");
    assert_eq!(summary.inserted_synthetic_results, 1, "expected 1 synthetic");
    assert_eq!(summary.removed_orphan_results, 1, "expected 1 orphan removed");

    // Persist broken files to disk directly, then Session::resume!
    fs::write(paths_mangled.meta.as_path(), serde_json::to_vec(&meta)?)?;
    fs::write(
        paths_mangled.context.as_path(),
        serde_json::to_vec(&broken_ctx)?,
    )?;

    let (ev_tx, mut ev_rx) = mpsc::channel(512);
    let handle = Session::resume(
        paths_mangled.clone(),
        make_cfg(3)?,
        make_rt(sampler.clone(), Some(ev_tx))?,
        CancellationToken::new(),
    )
    .await?;

    // Check that repaired context was immediately persisted to disk on resume
    let on_disk_after_resume = load_context(&paths_mangled).await?;
    assert!(
        matches!(
            on_disk_after_resume.conversations().first(),
            Some(ConversationItem::User(_))
        ),
        "repaired context on disk must start with User, got {:?}",
        on_disk_after_resume.conversations().first()
    );
    let tool_result_ids: Vec<&str> = on_disk_after_resume
        .conversations()
        .iter()
        .filter_map(|item| match item {
            ConversationItem::ToolResult(tr) => Some(tr.tool_call_id.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(
        tool_result_ids,
        vec!["call_crash_a", "call_crash_b"],
        "tool result pairing must be 1:1 after crash resume"
    );

    // Now send a REAL LIVE prompt to the resumed repaired session — LLM API MUST accept it!
    let mut recorded = Vec::new();
    let _receipt = handle
        .mail
        .push(
            Prompt::user_text(
                PromptId::now_v7(),
                ts_now(),
                "Ignore earlier interrupted tool calls and reply with exactly REPAIRED_OK.",
            ),
            aelita_agent_loop::prompt_queue::FollowUpMode::Single,
        )
        .await?;
    let outcome = wait_for_loop_finished(&mut ev_rx, &mut recorded, Duration::from_secs(60)).await?;
    assert_eq!(
        outcome,
        LoopOutcome::Completed,
        "resumed repaired session failed live LLM turn: {recorded:?}"
    );
    let exit = handle.evict(SessionEvictReason::Manual).await?;
    assert_eq!(exit.reason, SessionExitReason::Evicted(SessionEvictReason::Manual));
    let final_meta = load_meta(&paths_mangled).await?;
    assert!(
        final_meta.next_turn.into_inner() >= 3,
        "expected next_turn >= 3 after live turn, got {:?}",
        final_meta.next_turn
    );

    let _ = sampler.shutdown().await;
    let _ = sampler_task.await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a3_drop_handle_mid_stream_and_immediate_resume_race() -> TestResult {
    let env = load_live_env()?;
    let tmp = workspace_temp_dir("a3_")?;
    let (sampler, sampler_task) = spawn_live_sampler();
    let sess_dir = tmp.path().join("drop_mid_stream");

    let bundle = create_basic_live_session(
        &env,
        sampler.clone(),
        &sess_dir,
        ApiProtocol::OpenAiChatCompletions,
        &env.model,
        empty_registry()?,
        HookChain::new(),
        bypass_permission()?,
        Some("You are a verbose storyteller."),
    )
    .await?;

    let mut ev_rx = bundle.event_rx;
    let paths = bundle.paths.clone();
    let handle = bundle.handle;

    // Kick off a long streaming response
    let _r = handle
        .mail
        .push(
            Prompt::user_text(
                PromptId::now_v7(),
                ts_now(),
                "Write a detailed 500-word essay about prime numbers.",
            ),
            aelita_agent_loop::prompt_queue::FollowUpMode::Single,
        )
        .await?;

    // Wait until streaming actually starts (ModelStreamDelta or ModelResponseOpened)
    let mut rec = Vec::new();
    let _ = wait_for_event(&mut ev_rx, &mut rec, Duration::from_secs(45), |e| {
        matches!(
            e,
            Event::ModelFirstToken { .. }
                | Event::ModelStreamDelta { .. }
                | Event::ModelResponseOpened { .. }
        )
    })
    .await?;

    // CRAZY USER: Drop SessionHandle WITHOUT calling close() or evict() mid-stream!
    drop(handle);

    // Wait briefly or immediately try resuming — check if SessionClosed arrives and disk is valid!
    let closed = timeout(Duration::from_secs(10), async {
        while let Some(se) = ev_rx.recv().await {
            if matches!(se.event, Event::SessionClosed { .. }) {
                return true;
            }
        }
        false
    })
    .await
    .map_err(|_| fail("dropped SessionHandle did not terminate background session within 10s"))?;
    assert!(closed, "dropped SessionHandle never emitted SessionClosed!");

    // Give tiny breath then resume immediately and verify disk wasn't corrupted
    sleep(Duration::from_millis(50)).await;
    let (meta, _ctx) = aelita_session::load_session(&paths).await?;
    assert_eq!(meta.identity.name.as_deref(), Some("crazy-session"));

    let (ev_tx2, mut ev_rx2) = mpsc::channel(512);
    let resumed = Session::resume(
        paths.clone(),
        SessionConfig {
            mode: make_mode("code")?,
            active_model: build_active_model(
                &env,
                ApiProtocol::OpenAiChatCompletions,
                &env.model,
                32_768,
                128,
            )?,
            system_prompt: None,
            loop_config: fast_loop_config(),
            capacities: default_capacities()?,
            max_agent_depth: 3,
        },
        SessionRuntime {
            tool_registry: empty_registry()?,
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

    let _r2 = resumed
        .mail
        .push(
            Prompt::user_text(PromptId::now_v7(), ts_now(), "Reply with RESUMED_AFTER_DROP."),
            aelita_agent_loop::prompt_queue::FollowUpMode::Single,
        )
        .await?;
    let mut rec2 = Vec::new();
    let out2 = wait_for_loop_finished(&mut ev_rx2, &mut rec2, Duration::from_secs(60)).await?;
    assert_eq!(out2, LoopOutcome::Completed);

    let _exit = resumed
        .close(SessionCloseReason::Completed, Some(Arc::from("done")))
        .await?;
    let _ = sampler.shutdown().await;
    let _ = sampler_task.await;
    Ok(())
}
