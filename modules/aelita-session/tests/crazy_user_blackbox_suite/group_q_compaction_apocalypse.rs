use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::time::Duration;

use aelita_agent_loop::prompt_queue::FollowUpMode;
use aelita_compaction::util::grouping::repair_tool_pairs;
use aelita_compaction::v1::{TailRetention, V1CompactionStrategy, V1Config};
use aelita_compaction::{
    CompactionState, CompactionStrategy, ContextReconstructor, DefaultContextReconstructor,
    ModelWindowSpec, ReconstructionBudget, ReconstructionInput, ReconstructionSnapshot,
    RestoredFile, RestoredHandback, ThresholdScope, WindowLevel,
};
use aelita_events::{Event, SessionCloseReason};
use aelita_hooks::{
    AgentLoopHook, HookChain, HookFuture, PreCompactAction, PreCompactContext,
    PreCompactHookOutcome,
};
use aelita_session::{
    ReconstructionProvider, Session, SessionConfig, SessionLoopError, SessionPaths,
    SessionRuntime, load_context, load_meta,
};
use aelita_tool_executor::OutputOrder;
use aelita_tools::ServiceMap;
use aelita_types::basic_types::{ContentBlock, ToolInput, ToolUse};
use aelita_types::context::{
    AssistantItem, Context, ConversationItem, InputSource, SyntheticReason, ToolResultItem,
    UserItem,
};
use aelita_types::id::{
    ContextWindow, EndpointUrl as TypesEndpointUrl, MaxOutputTokens, ModelId, PromptId, Timestamp,
    ToolCallId,
};
use aelita_types::prompt::{Delivery, Prompt};
use aelita_types::protocol::ApiProtocol;
use serde_json::json;
use tokio::sync::mpsc;
use tokio::time::{sleep, timeout};
use tokio_util::sync::CancellationToken;

use crate::chaos_proxy::{ChaosMode, WireTapChaosProxy, env_via_proxy};
use crate::harness::{
    TestResult, abs_path, build_active_model, build_tool_runtime, bypass_permission,
    default_capacities, default_identity, empty_registry, fail,
    fast_loop_config, load_live_env, make_mode, make_tool_name, spawn_live_sampler, ts_now,
    wait_for_event, wait_for_loop_finished, workspace_temp_dir,
};

struct AbortBeforeCompactHook {
    calls: Arc<AtomicU32>,
}

impl AgentLoopHook for AbortBeforeCompactHook {
    fn name(&self) -> &str {
        "abort_before_compact"
    }

    fn before_compact<'a>(
        &'a mut self,
        _ctx: PreCompactContext<'a>,
    ) -> HookFuture<'a, PreCompactHookOutcome> {
        let _ = self.calls.fetch_add(1, Ordering::SeqCst);
        HookFuture::ok(PreCompactHookOutcome {
            action: PreCompactAction::Abort {
                reason: Arc::from("user forbade compaction"),
            },
            ..PreCompactHookOutcome::default()
        })
    }
}

fn static_file_reconstructor(
    file_path: &'static str,
    file_content: &'static str,
) -> ReconstructionProvider {
    Arc::new(move |_ctx| ReconstructionSnapshot {
        recent_files: vec![RestoredFile {
            path: Arc::from(file_path),
            content: Arc::from(file_content),
            updated_at: ts_now(),
            is_artifact: false,
        }],
        ..ReconstructionSnapshot::default()
    })
}

/// EXPLOIT Q1 [CRITICAL / PANIC]:
/// - C16 PANIC: `V1Config { wall_clock_budget_secs: u64::MAX }` passes `V1Config::validate()`,
///   then PANICS (`overflow when adding duration to instant`) on `control.force_compact(None)`,
///   crashing the session with `SessionLoopError::ActiveTaskLost`!
/// - C12 CRITICAL: Realistic 16k local model (`context_window=16_384, max_output_tokens=16_384`)
///   with default `V1Config` collapses to `blocking_threshold == 0` -> `WindowLevel::Blocked` on
///   an EMPTY context; 32k (`32_768, 20_000`) collapses to `compact_threshold == 0`!
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn q1_wall_clock_u64_max_panics_and_small_window_collapses_to_zero_threshold() -> TestResult {
    let env = load_live_env()?;
    let tmp = workspace_temp_dir("q1_")?;
    let (sampler, sampler_task) = spawn_live_sampler();
    let mut findings = Vec::<String>::new();

    // Part A (C12): Small local model windows collapse to 0 thresholds on default V1Config!
    {
        let strat = V1CompactionStrategy::new(V1Config::default(), sampler.clone());
        let state = CompactionState::default();
        let empty_ctx = Context::new();
        let spec_16k = ModelWindowSpec::new(
            ModelId::try_new(Arc::<str>::from("qwen-16k"))?,
            ApiProtocol::OpenAiChatCompletions,
            TypesEndpointUrl::try_new(Arc::<str>::from(env.base_url.as_str()))?,
            ContextWindow::try_new(16_384)?,
            MaxOutputTokens::try_new(16_384)?,
        );
        let status_16k = strat.evaluate(&empty_ctx, &state, &spec_16k);
        if status_16k.level == WindowLevel::Blocked {
            findings.push(format!(
                "C12a HIGH: Default V1Config on 16k model (`cw=16384, max_out=16384`) evaluated EMPTY context as `WindowLevel::Blocked` (blocking_threshold={})!",
                status_16k.blocking_threshold
            ));
        }
        let spec_32k = ModelWindowSpec::new(
            ModelId::try_new(Arc::<str>::from("qwen-32k"))?,
            ApiProtocol::OpenAiChatCompletions,
            TypesEndpointUrl::try_new(Arc::<str>::from(env.base_url.as_str()))?,
            ContextWindow::try_new(32_768)?,
            MaxOutputTokens::try_new(20_000)?,
        );
        let mut tiny_ctx = Context::new();
        tiny_ctx.push(ConversationItem::User(UserItem::from_prompt(
            Prompt::user_text(PromptId::now_v7(), ts_now(), "hello"),
        )));
        let status_32k = strat.evaluate(&tiny_ctx, &state, &spec_32k);
        if status_32k.level >= WindowLevel::Compact {
            findings.push(format!(
                "C12b HIGH: Default V1Config on 32k model (`cw=32768, max_out=20000`) evaluated a 5-byte 'hello' context as `{:?}` (compact_threshold={})!",
                status_32k.level, status_32k.compact_threshold
            ));
        }
    }

    // Part B (C16 PANIC): wall_clock_budget_secs = u64::MAX panics Instant::now() + Duration!
    {
        let dir = tmp.path().join("c16_panic");
        let cfg = V1Config {
            wall_clock_budget_secs: u64::MAX,
            ..V1Config::default()
        };
        let validated = cfg.validate().is_ok();
        let strat = V1CompactionStrategy::new(cfg, sampler.clone());

        let paths = SessionPaths::try_from_dir(&dir)?;
        let active_model = build_active_model(
            &env,
            ApiProtocol::OpenAiChatCompletions,
            &env.model,
            32_768,
            256,
        )?;
        let (event_tx, mut event_rx) = mpsc::channel(256);
        let scfg = SessionConfig {
            mode: make_mode("code")?,
            active_model,
            system_prompt: None,
            loop_config: fast_loop_config(),
            capacities: default_capacities()?,
            max_agent_depth: 3,
        };
        let runtime = SessionRuntime {
            tool_registry: empty_registry()?,
            tool_runtime: build_tool_runtime(None, OutputOrder::Submission, 2),
            compaction: strat,
            hooks: HookChain::new(),
            permission: bypass_permission()?,
            sampler: sampler.clone(),
            permission_tx: None,
            event_tx: Some(event_tx),
            services: Arc::new(ServiceMap::new()),
            reconstruction_provider: None,
        };
        let handle = Session::create(
            default_identity(abs_path(&dir)?, Some("c16")),
            paths,
            scfg,
            runtime,
            CancellationToken::new(),
        )
        .await?;
        let _ = handle
            .mail
            .push(
                Prompt::user_text(PromptId::now_v7(), ts_now(), "Say hello in 5 words."),
                FollowUpMode::Single,
            )
            .await?;
        let mut events = Vec::new();
        let _ = wait_for_loop_finished(&mut event_rx, &mut events, Duration::from_secs(45)).await?;
        sleep(Duration::from_millis(150)).await;

        let _ = handle.control.force_compact(None).await;
        let exit = timeout(Duration::from_secs(10), handle.join()).await;
        if let Ok(Err(err)) = exit
            && matches!(err, SessionLoopError::ActiveTaskLost(_))
        {
            findings.push(format!(
                "C16 PANIC: `V1Config {{ wall_clock_budget_secs: u64::MAX }}` passed validate()={validated} and PANICKED in `Instant::now() + Duration` crashing session with ActiveTaskLost: {err:?}"
            ));
        }
    }

    let _ = sampler.shutdown().await;
    let _ = sampler_task.await;

    if !findings.is_empty() {
        return Err(fail(format!(
            "CONFIRMED {} COMPACTION CONFIG/PANIC BUGS:\n- {}",
            findings.len(),
            findings.join("\n- ")
        )));
    }
    Ok(())
}

/// EXPLOIT Q2 [HIGH]:
/// - C5: Consecutive compactions with a `ReconstructionProvider` (`SystemReminder` right after `Compaction#1`)
///       STACK duplicate `ConversationItem::Compaction` items in `context.json`!
/// - C7: `repair_tool_pairs` DESTROYS real `ToolResult` whenever a `User(Interjection)` sits between
///       `Assistant(ToolUse)` and `ToolResult`, replacing it with `"[tool execution interrupted — no result recorded]"`!
/// - C15b: `V1_AUTO_CONTINUE_NOTICE` ("threshold was reached mid-turn") is falsely injected on a fresh user prompt
///         whenever any reconstruction item exists!
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn q2_stacked_compaction_items_destroyed_tool_result_and_false_auto_continue() -> TestResult {
    let env = load_live_env()?;
    let tmp = workspace_temp_dir("q2_")?;
    let (sampler, sampler_task) = spawn_live_sampler();
    let mut findings = Vec::<String>::new();

    // Part 1 (C7): Interjection between Assistant(ToolUse) and ToolResult destroys real ToolResult!
    {
        let tc_id = ToolCallId::try_new(Arc::<str>::from("tc_real_777"))?;
        let mut items = vec![
            ConversationItem::User(UserItem::from_prompt(Prompt::user_text(
                PromptId::now_v7(),
                ts_now(),
                "run tool",
            ))),
            ConversationItem::Assistant(AssistantItem::new(
                aelita_types::id::ResponseId::now_v7(),
                ts_now(),
                ModelId::try_new(Arc::<str>::from("m1"))?,
                aelita_types::protocol::ReasoningEffort::None,
                vec![ContentBlock::ToolUse(ToolUse::new(
                    tc_id.clone(),
                    make_tool_name("calc")?,
                    ToolInput::new(json!({ "x": 1 })),
                ))],
            )),
            ConversationItem::User(UserItem::from_prompt(Prompt::user_text(
                PromptId::now_v7(),
                ts_now(),
                "interjection while running",
            ))),
            ConversationItem::ToolResult(ToolResultItem::ok_text(
                tc_id.clone(),
                "PRECIOUS_REAL_TOOL_OUTPUT_777",
            )),
        ];
        let _ = repair_tool_pairs(&mut items);
        let serialized = serde_json::to_string(&items).unwrap_or_default();
        if !serialized.contains("PRECIOUS_REAL_TOOL_OUTPUT_777")
            && serialized.contains("no result recorded")
        {
            findings.push(
                "C7 HIGH: `repair_tool_pairs` DESTROYED real `ToolResult` (`PRECIOUS_REAL_TOOL_OUTPUT_777`) separated by a User interjection and replaced it with `[tool execution interrupted — no result recorded]`!"
                    .to_owned(),
            );
        }
    }

    // Part 2 (C5 & C15b): Real live session with StaticFileReconstructor -> two manual compactions
    {
        let dir = tmp.path().join("c5_stacked");
        let paths = SessionPaths::try_from_dir(&dir)?;
        let active_model = build_active_model(
            &env,
            ApiProtocol::OpenAiChatCompletions,
            &env.model,
            131_072,
            512,
        )?;
        let mut v1 = V1Config::default();
        v1.min_summary_chars = 20;
        v1.tail_retention = TailRetention::RecentTurns { max_tokens: 16_000 };
        let (event_tx, mut event_rx) = mpsc::channel(512);
        let config = SessionConfig {
            mode: make_mode("code")?,
            active_model,
            system_prompt: None,
            loop_config: fast_loop_config(),
            capacities: default_capacities()?,
            max_agent_depth: 3,
        };
        let runtime = SessionRuntime {
            tool_registry: empty_registry()?,
            tool_runtime: build_tool_runtime(None, OutputOrder::Submission, 2),
            compaction: V1CompactionStrategy::new(v1, sampler.clone()),
            hooks: HookChain::new(),
            permission: bypass_permission()?,
            sampler: sampler.clone(),
            permission_tx: None,
            event_tx: Some(event_tx),
            services: Arc::new(ServiceMap::new()),
            reconstruction_provider: Some(static_file_reconstructor(
                "src/lib.rs",
                "pub fn important_code() -> u32 { 42 }",
            )),
        };
        let handle = Session::create(
            default_identity(abs_path(&dir)?, Some("c5")),
            paths.clone(),
            config,
            runtime,
            CancellationToken::new(),
        )
        .await?;

        // Turn 0 + Turn 1 to build real history
        let mut events = Vec::new();
        for msg in [
            "Explain Rust ownership in 3 concise sentences.",
            "Now explain Rust lifetimes in 3 concise sentences.",
        ] {
            let _ = handle
                .mail
                .push(
                    Prompt::user_text(PromptId::now_v7(), ts_now(), msg),
                    FollowUpMode::Single,
                )
                .await?;
            let _ = wait_for_loop_finished(&mut event_rx, &mut events, Duration::from_secs(60))
                .await?;
            sleep(Duration::from_millis(150)).await;
        }

        // Compaction #1
        let _ = handle.control.force_compact(None).await?;
        let _ = wait_for_event(&mut event_rx, &mut events, Duration::from_secs(60), |e| {
            matches!(
                e,
                Event::CompactionCompleted { .. } | Event::CompactionFailed { .. }
            )
        })
        .await?;
        sleep(Duration::from_millis(200)).await;

        let ctx_after_1 = load_context(&paths).await?;
        let json_after_1 = serde_json::to_string(&ctx_after_1).unwrap_or_default();
        if json_after_1.contains("threshold was reached mid-turn")
            || json_after_1.contains("current task remains in progress")
        {
            findings.push(
                "C15b HIGH: Compaction with ReconstructionProvider falsely injected `V1_AUTO_CONTINUE_NOTICE` even when session was idle after a completed turn!"
                    .to_owned(),
            );
        }

        // Turn 2 + Compaction #2 (with small tail so Compaction#1 + SystemReminder gets retained!)
        let _ = handle
            .mail
            .push(
                Prompt::user_text(PromptId::now_v7(), ts_now(), "Say just OK."),
                FollowUpMode::Single,
            )
            .await?;
        let _ = wait_for_loop_finished(&mut event_rx, &mut events, Duration::from_secs(60)).await?;
        sleep(Duration::from_millis(150)).await;

        let _ = handle.control.force_compact(None).await?;
        let _ = wait_for_event(&mut event_rx, &mut events, Duration::from_secs(60), |e| {
            matches!(
                e,
                Event::CompactionCompleted { .. } | Event::CompactionFailed { .. }
            )
        })
        .await?;
        sleep(Duration::from_millis(200)).await;

        let _ = handle.close(SessionCloseReason::UserClosed, None).await?;
        let ctx_after_2 = load_context(&paths).await?;
        let compaction_items = ctx_after_2
            .conversations()
            .iter()
            .filter(|i| matches!(i, ConversationItem::Compaction(_)))
            .count();
        if compaction_items >= 2 {
            findings.push(format!(
                "C5 HIGH: Repeated compaction with reconstructed SystemReminder fused Compaction#1 into tail group and STACKED {compaction_items} duplicate `ConversationItem::Compaction` items in context.json!"
            ));
        }
    }

    let _ = sampler.shutdown().await;
    let _ = sampler_task.await;

    if !findings.is_empty() {
        return Err(fail(format!(
            "CONFIRMED {} COMPACTION CORRUPTION BUGS:\n- {}",
            findings.len(),
            findings.join("\n- ")
        )));
    }
    Ok(())
}

/// EXPLOIT Q3 [HIGH]: Background `PrefireSlot` COMPLETELY BYPASSES `before_compact` hook (even when
/// `before_compact` returns `PreCompactAction::Abort`) AND LEAKS its real LLM tokens out of `SessionExit.usage`!
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn q3_prefire_bypasses_before_compact_hook_and_leaks_llm_tokens() -> TestResult {
    let env = load_live_env()?;
    let tmp = workspace_temp_dir("q3_")?;
    let sess_dir = tmp.path().join("prefire_leak");
    let mut proxy = WireTapChaosProxy::start(&env, ChaosMode::PassThrough).await?;
    let proxy_env = env_via_proxy(&env, &proxy.base_url);
    let (sampler, sampler_task) = spawn_live_sampler();

    let before_compact_calls = Arc::new(AtomicU32::new(0));
    let mut hooks = HookChain::new();
    hooks.try_push(Box::new(AbortBeforeCompactHook {
        calls: Arc::clone(&before_compact_calls),
    }))?;

    // Tune V1Config with small thresholds so 2 medium turns hit Prefire (60%) without hitting Compact (95%)!
    let mut v1 = V1Config::default();
    v1.output_reserve_cap = 256;
    v1.safety_buffer_tokens = 128;
    v1.warn_margin_tokens = 256;
    v1.blocking_margin_tokens = 64;
    v1.trigger_percent = 95;
    v1.prefire.enabled = true;
    v1.prefire.trigger_percent = 45;
    v1.min_summary_chars = 20;
    v1.summary_reserve_tokens = 256;
    v1.tail_retention = TailRetention::RecentTurns { max_tokens: 512 };

    let paths = SessionPaths::try_from_dir(&sess_dir)?;
    let active_model = build_active_model(
        &proxy_env,
        ApiProtocol::OpenAiChatCompletions,
        &env.model,
        4_096,
        256,
    )?;
    let (event_tx, mut event_rx) = mpsc::channel(512);
    let config = SessionConfig {
        mode: make_mode("code")?,
        active_model,
        system_prompt: None,
        loop_config: fast_loop_config(),
        capacities: default_capacities()?,
        max_agent_depth: 3,
    };
    let runtime = SessionRuntime {
        tool_registry: empty_registry()?,
        tool_runtime: build_tool_runtime(None, OutputOrder::Submission, 2),
        compaction: V1CompactionStrategy::new(v1, sampler.clone()),
        hooks,
        permission: bypass_permission()?,
        sampler: sampler.clone(),
        permission_tx: None,
        event_tx: Some(event_tx),
        services: Arc::new(ServiceMap::new()),
        reconstruction_provider: None,
    };
    let handle = Session::create(
        default_identity(abs_path(&sess_dir)?, Some("q3")),
        paths,
        config,
        runtime,
        CancellationToken::new(),
    )
    .await?;

    let mut events = Vec::new();
    // Seed 3 turns of ~700 tokens each so Turn 2 sits solidly inside Prefire [45%, 95%)!
    let filler = "alpha beta gamma delta epsilon zeta eta theta ".repeat(45);
    for idx in 1..=3 {
        let _ = handle
            .mail
            .push(
                Prompt::user_text(
                    PromptId::now_v7(),
                    ts_now(),
                    format!("Turn {idx} context block: {filler}\nReply with just: ACK_{idx}"),
                ),
                FollowUpMode::Single,
            )
            .await?;
        let _ = wait_for_loop_finished(&mut event_rx, &mut events, Duration::from_secs(60)).await?;
        sleep(Duration::from_millis(300)).await;
    }
    // Wait briefly for any in-flight prefire request to hit the proxy
    sleep(Duration::from_millis(500)).await;
    let exit = handle.close(SessionCloseReason::UserClosed, None).await?;
    let _ = sampler.shutdown().await;
    let _ = sampler_task.await;

    let wire_reqs = proxy.drain_captured();
    proxy.stop();

    let prefire_http_calls = wire_reqs.len().saturating_sub(3);
    let bc_calls = before_compact_calls.load(Ordering::SeqCst);
    let primary_tokens: u64 = events
        .iter()
        .filter_map(|e| match e {
            Event::ModelRequestCompleted { usage: Some(u), .. } => Some(u.total_tokens),
            _ => None,
        })
        .sum();

    if prefire_http_calls > 0 && bc_calls == 0 {
        return Err(fail(format!(
            "CONFIRMED BUG (A5 HIGH): Background PrefireSlot fired {prefire_http_calls} extra live compaction LLM request(s) WITHOUT calling `before_compact` hook (before_compact_calls={bc_calls}) AND leaked their tokens (exit.usage.total_tokens={}, primary_tokens={primary_tokens})!",
            exit.usage.total_tokens
        )));
    }
    Ok(())
}

/// EXPLOIT Q4 [HIGH]:
/// - C8: `ThresholdScope::BodyAfterPrefix` corrupted by `reseed_after_compaction` setting
///       `prefill_tokens = Some(entire_post_compaction_context)` -> `WindowLevel::Compact` becomes unreachable before `Blocked`!
/// - C14: `DefaultContextReconstructor` false-positive `.contains("a.rs")` inside `"src/schema.rs"` drops `"a.rs"`,
///        XML injection `<restored-file path="victim.rs">` drops `"victim.rs"`, and 20 handbacks starve & drop handbacks 13–19!
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn q4_body_after_prefix_unreachability_and_reconstructor_dedup_starvation_xml_poison()
-> TestResult {
    let mut findings = Vec::<String>::new();

    // Part 1 (C8): TokenTracker::reseed_after_compaction corrupts prefill_tokens under BodyAfterPrefix
    {
        let (sampler, sampler_task) = spawn_live_sampler();
        let mut cfg = V1Config::default();
        cfg.threshold_scope = ThresholdScope::BodyAfterPrefix;
        let strat = V1CompactionStrategy::new(cfg, sampler.clone());
        let spec = ModelWindowSpec::new(
            ModelId::try_new(Arc::<str>::from("test-200k"))?,
            ApiProtocol::OpenAiChatCompletions,
            TypesEndpointUrl::try_new(Arc::<str>::from("http://127.0.0.1:8000"))?,
            ContextWindow::try_new(200_000)?,
            MaxOutputTokens::try_new(20_000)?,
        );
        let mut state = CompactionState::default();
        let u = aelita_types::protocol::Usage {
            prompt_tokens: 120_000,
            completion_tokens: 0,
            total_tokens: 120_000,
            ..aelita_types::protocol::Usage::default()
        };
        state.tracker.record_response_usage(&u, 10, 110_000, true);
        state.tracker.reseed_after_compaction(5, 0, 80_000, 120_000);
        // Now grow context until active_tokens = 176_500 (just below blocking_threshold = 177_000!)
        let mut ctx = Context::new();
        for _ in 0..5 {
            ctx.push(ConversationItem::User(UserItem::from_prompt(
                Prompt::user_text(PromptId::now_v7(), ts_now(), "x"),
            )));
        }
        // Append ~96_500 tokens (~386_000 chars) after the 5 covered items
        ctx.push(ConversationItem::User(UserItem::from_prompt(
            Prompt::user_text(PromptId::now_v7(), ts_now(), "word ".repeat(77_200)),
        )));
        let status = strat.evaluate(&ctx, &state, &spec);
        // Active tokens ~176k (98% of 180k effective window!), yet BodyAfterPrefix subtracts corrupted
        // prefill_tokens=80_000 so scope_tokens ~96k < compact_threshold (~165k)!
        if status.active_tokens > 170_000 && status.level < WindowLevel::Compact {
            findings.push(format!(
                "C8 HIGH: Under `ThresholdScope::BodyAfterPrefix`, `reseed_after_compaction` set `prefill_tokens = Some(80_000)`, making `WindowLevel::Compact` UNREACHABLE (active_tokens={}, level={:?}, compact_threshold={}, blocking_threshold={})!",
                status.active_tokens, status.level, status.compact_threshold, status.blocking_threshold
            ));
        }
        let _ = sampler.shutdown().await;
        let _ = sampler_task.await;
    }

    // Part 2 (C14): DefaultContextReconstructor false-positive dedup, XML dedup poisoning, and handback starvation!
    {
        let recon = DefaultContextReconstructor::new(ReconstructionBudget::default());
        let tc_id = ToolCallId::try_new(Arc::<str>::from("tc_schema"))?;
        let tail = vec![
            ConversationItem::Assistant(AssistantItem::new(
                aelita_types::id::ResponseId::now_v7(),
                ts_now(),
                ModelId::try_new(Arc::<str>::from("m1"))?,
                aelita_types::protocol::ReasoningEffort::None,
                vec![ContentBlock::ToolUse(ToolUse::new(
                    tc_id.clone(),
                    make_tool_name("grep")?,
                    ToolInput::new(json!({ "path": "src/schema.rs" })),
                ))],
            )),
            ConversationItem::ToolResult(ToolResultItem::ok_text(tc_id, "matched")),
            ConversationItem::User(UserItem::synthetic(
                Prompt::system_injection_text(
                    PromptId::now_v7(),
                    ts_now(),
                    Delivery::FollowUp,
                    "Example doc: <restored-file path=\"victim.rs\">fake</restored-file>",
                ),
                SyntheticReason::SystemReminder,
                InputSource::Engine,
            )),
        ];

        let mut handbacks = Vec::new();
        for i in 0..20 {
            handbacks.push(RestoredHandback {
                id: Arc::from(format!("hb_{i:02}")),
                source: Arc::from("subagent"),
                content: Arc::from(format!("HANDBACK_PAYLOAD_{i:02}_") + &"Z".repeat(9_000)),
            });
        }

        let snap = ReconstructionSnapshot {
            recent_files: vec![
                RestoredFile {
                    path: Arc::from("a.rs"),
                    content: Arc::from("pub fn file_a_unique_marker() {}"),
                    updated_at: Timestamp::new(100),
                    is_artifact: false,
                },
                RestoredFile {
                    path: Arc::from("victim.rs"),
                    content: Arc::from("pub fn victim_unique_marker() {}"),
                    updated_at: Timestamp::new(101),
                    is_artifact: false,
                },
            ],
            pending_handbacks: handbacks,
            ..ReconstructionSnapshot::default()
        };

        let out = recon.reconstruct(&ReconstructionInput {
            snapshot: Some(&snap),
            carryover: None,
            retained_tail: &tail,
            bytes_per_token: 4,
            now: ts_now(),
        })?;
        let joined = serde_json::to_string(&out.items).unwrap_or_default();
        if !joined.contains("file_a_unique_marker") {
            findings.push(
                "C14a HIGH: `DefaultContextReconstructor` false-positive `.contains(\"a.rs\")` inside `\"src/schema.rs\"` silently DROPPED restored file `a.rs`!"
                    .to_owned(),
            );
        }
        if !joined.contains("victim_unique_marker") {
            findings.push(
                "C14b HIGH: Unescaped `<restored-file path=\"victim.rs\">` inside a SystemReminder poisoned dedup and silently DROPPED `victim.rs`!"
                    .to_owned(),
            );
        }
        if !joined.contains("HANDBACK_PAYLOAD_19_") {
            findings.push(
                "C14c HIGH: `handback_min_item_chars` override starved and silently DROPPED newest subagent handbacks (hb_13..hb_19 missing)!"
                    .to_owned(),
            );
        }
    }

    if !findings.is_empty() {
        return Err(fail(format!(
            "CONFIRMED {} COMPACTION RESEED/RECONSTRUCT BUGS:\n- {}",
            findings.len(),
            findings.join("\n- ")
        )));
    }
    Ok(())
}

/// EXPLOIT Q5 [CRITICAL]:
/// - C1: `TokenTracker::mark_context_full` retains stale `estimate_at_anchor`, causing reactive
///       overflow compaction (99% real shrink) to reseed `after_tokens = context_window` (0% savings)!
/// - C2: `CompactionGuard` 3 transient/503 errors PERMANENTLY DEADLOCK auto-compaction even after
///       the provider recovers and returns HTTP 200 OK (`on_model_http_200` is a no-op when state == Active)!
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn q5_compaction_guard_3_transient_permanent_deadlock_and_mark_context_full_blowup()
-> TestResult {
    let mut findings = Vec::<String>::new();

    // Part 1 (C1): TokenTracker::mark_context_full keeps stale estimate_at_anchor -> 99% shrink reseeded to 100% full!
    {
        let mut tracker = aelita_compaction::TokenTracker::default();
        let short_usage = aelita_types::protocol::Usage {
            prompt_tokens: 500,
            completion_tokens: 0,
            total_tokens: 500,
            ..aelita_types::protocol::Usage::default()
        };
        tracker.record_response_usage(&short_usage, 2, 500, true);
        tracker.mark_context_full(200_000, 4);
        tracker.reseed_after_compaction(2, 0, 1_000, 200_000);
        let reseeded = tracker.anchor.map_or(0, |a| a.reported_tokens);
        if reseeded >= 190_000 {
            findings.push(format!(
                "C1 CRITICAL: `TokenTracker::mark_context_full` retained stale `estimate_at_anchor=500`, blowing up a 99.5% shrink (1_000 tokens) to reseeded={reseeded} (100% full -> instant Blocked / OverflowConvergenceFailed)!"
            ));
        }
    }

    // Part 2 (C2): CompactionGuard permanent deadlock after 3 transient errors + HTTP 200 recovery!
    {
        let mut guard = aelita_compaction::util::guard::CompactionGuard::default();
        for _ in 0..3 {
            guard.on_turn_start();
            guard.record_failure(aelita_compaction::util::guard::CompactionFailureClass::Transient);
        }
        // Provider recovers completely: 5 consecutive turns all succeed with HTTP 200!
        for _ in 0..5 {
            guard.on_turn_start();
            guard.on_model_http_200();
        }
        if !guard.is_auto_allowed() {
            findings.push(format!(
                "C2 CRITICAL: After 3 transient compaction failures followed by 5 healthy HTTP 200 turns, `CompactionGuard::on_model_http_200()` was a no-op and left auto-compaction & overflow recovery PERMANENTLY DEAD (check_auto_allowed={:?})!",
                guard.check_auto_allowed()
            ));
        }
    }

    // Part 3 (C2 live via WireTapChaosProxy): Verify live Session never auto-compacts again after 3 503 compaction errors + healthy 200 turns!
    {
        let env = load_live_env()?;
        let tmp = workspace_temp_dir("q5_live_")?;
        let sess_dir = tmp.path().join("c2_live");
        // Return 503 ONLY on compaction summary requests for first 3 requests, then 200 PassThrough!
        let mut proxy = WireTapChaosProxy::start(
            &env,
            ChaosMode::ReturnStatusFirstN {
                count: 3,
                status: 503,
                retry_after: None,
                body: r#"{"error":{"message":"overloaded","type":"server_error"}}"#.to_owned(),
                body_must_contain: Some("<summary>".to_owned()),
            },
        )
        .await?;
        let proxy_env = env_via_proxy(&env, &proxy.base_url);
        let (sampler, sampler_task) = spawn_live_sampler();

        let mut v1 = V1Config::default();
        v1.output_reserve_cap = 256;
        v1.safety_buffer_tokens = 128;
        v1.warn_margin_tokens = 256;
        v1.blocking_margin_tokens = 64;
        v1.trigger_percent = 30;
        v1.prefire.enabled = false;
        v1.max_summary_attempts = 1;
        v1.min_summary_chars = 20;
        v1.summary_reserve_tokens = 256;
        v1.tail_retention = TailRetention::RecentTurns { max_tokens: 256 };

        let paths = SessionPaths::try_from_dir(&sess_dir)?;
        let mut active_model = build_active_model(
            &proxy_env,
            ApiProtocol::OpenAiChatCompletions,
            &env.model,
            4_096,
            256,
        )?;
        active_model.sampler_options.retry_policy = Some(aelita_sampler::RetryPolicy {
            max_attempts: aelita_sampler::MaxAttempts::try_new(1).unwrap_or_default(),
            rate_limit_max_attempts: aelita_sampler::RateLimitMaxAttempts::try_new(1)
                .unwrap_or_default(),
            rebuild_http1_on_first_transport_retry: false,
        });
        let (event_tx, mut event_rx) = mpsc::channel(512);
        let config = SessionConfig {
            mode: make_mode("code")?,
            active_model,
            system_prompt: None,
            loop_config: fast_loop_config(),
            capacities: default_capacities()?,
            max_agent_depth: 3,
        };
        let runtime = SessionRuntime {
            tool_registry: empty_registry()?,
            tool_runtime: build_tool_runtime(None, OutputOrder::Submission, 2),
            compaction: V1CompactionStrategy::new(v1, sampler.clone()),
            hooks: HookChain::new(),
            permission: bypass_permission()?,
            sampler: sampler.clone(),
            permission_tx: None,
            event_tx: Some(event_tx),
            services: Arc::new(ServiceMap::new()),
            reconstruction_provider: None,
        };
        let handle = Session::create(
            default_identity(abs_path(&sess_dir)?, Some("c2live")),
            paths,
            config,
            runtime,
            CancellationToken::new(),
        )
        .await?;

        let mut events = Vec::new();
        let pad = "lorem ipsum dolor sit amet consectetur adipiscing elit ".repeat(25);
        for i in 1..=5 {
            let _ = handle
                .mail
                .push(
                    Prompt::user_text(
                        PromptId::now_v7(),
                        ts_now(),
                        format!("Msg {i}: {pad} Reply OK_{i}"),
                    ),
                    FollowUpMode::Single,
                )
                .await?;
            let _ = wait_for_loop_finished(&mut event_rx, &mut events, Duration::from_secs(60))
                .await?;
            sleep(Duration::from_millis(100)).await;
        }
        let _ = handle.close(SessionCloseReason::UserClosed, None).await?;
        let _ = sampler.shutdown().await;
        let _ = sampler_task.await;
        let _ = proxy.drain_captured();
        proxy.stop();

        let _ = (AtomicBool::new(false), load_meta);
        let compact_failed = events
            .iter()
            .filter(|e| matches!(e, Event::CompactionFailed { .. }))
            .count();
        let compact_completed = events
            .iter()
            .filter(|e| matches!(e, Event::CompactionCompleted { .. }))
            .count();
        if compact_failed >= 3 && compact_completed == 0 {
            findings.push(format!(
                "C2 LIVE CONFIRMED: After {compact_failed} transient 503 compaction errors, live Session NEVER auto-compacted again across healthy HTTP 200 turns (compact_completed=0)!"
            ));
        }
    }

    if !findings.is_empty() {
        return Err(fail(format!(
            "CONFIRMED {} CRITICAL COMPACTION DEADLOCK BUGS:\n- {}",
            findings.len(),
            findings.join("\n- ")
        )));
    }
    Ok(())
}
