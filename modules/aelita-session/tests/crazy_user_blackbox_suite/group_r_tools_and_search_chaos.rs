use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use aelita_agent_loop::prompt_queue::FollowUpMode;
use aelita_compaction::v1::{V1CompactionStrategy, V1Config};
use aelita_events::{Event, SessionCloseReason};
use aelita_hooks::HookChain;
use aelita_permission::{
    AnalyzerRegistry, PermissionAnswer, PermissionConfig, PermissionEngine, PermissionMode,
};
use aelita_session::{
    Session, SessionConfig, SessionPaths, SessionRuntime, load_context,
};
use aelita_tool_executor::{
    DefaultToolRuntime, OutputOrder, ToolExecutorConfig, TruncationConfig,
    ensure_tool_result_pairing,
};
use aelita_tool_search::{ToolProjectionConfig, coerce_arguments_by_schema};
use aelita_tools::{
    JsonSchemaDynTool, NativeDeferredCapability, OutputSpillStore, SchemaPrepareConfig, ServiceMap,
    SpillError, ToolCallContext, ToolDescriptor, ToolKind, ToolOutput, ToolRegistryBuilder,
    ToolSource,
};
use aelita_types::basic_types::{ImageMediaType, ToolExecOutput};
use aelita_types::context::ConversationItem;
use aelita_types::id::{PromptId, SessionId, ToolAlias, ToolCallId};
use aelita_types::prompt::Prompt;
use aelita_types::protocol::ApiProtocol;
use futures::future::BoxFuture;
use serde_json::{Value, json};
use tokio::sync::mpsc;
use tokio::time::sleep;
use tokio_util::sync::CancellationToken;

use crate::chaos_proxy::{ChaosMode, WireTapChaosProxy, env_via_proxy};
use crate::harness::{
    TINY_VALID_PNG_B64, TestResult, abs_path, build_active_model, build_tool_runtime,
    bypass_permission, create_basic_live_session, default_capacities, default_identity, fail,
    fast_loop_config, load_live_env, make_mode, make_system_prompt, make_tool_name,
    spawn_live_sampler, ts_now, wait_for_event, wait_for_loop_finished, workspace_temp_dir,
};

#[derive(Debug)]
struct RecordingKeySpillStore {
    keys_tx: mpsc::UnboundedSender<(String, usize)>,
}

impl OutputSpillStore for RecordingKeySpillStore {
    fn spill<'a>(
        &'a self,
        _session_id: SessionId,
        tool_call_id: &'a ToolCallId,
        extension: &'static str,
        payload: &'a [u8],
    ) -> BoxFuture<'a, Result<Arc<str>, SpillError>> {
        let key = format!("{}.{extension}", tool_call_id.as_str());
        let _ = self.keys_tx.send((key.clone(), payload.len()));
        Box::pin(async move { Ok(Arc::from(format!("/tmp/spill/{key}"))) })
    }
}

#[derive(Debug)]
struct PanickingSpillStore;

impl OutputSpillStore for PanickingSpillStore {
    #[allow(clippy::panic)]
    fn spill<'a>(
        &'a self,
        _session_id: SessionId,
        _tool_call_id: &'a ToolCallId,
        _extension: &'static str,
        _payload: &'a [u8],
    ) -> BoxFuture<'a, Result<Arc<str>, SpillError>> {
        Box::pin(async move {
            panic!("INTENTIONAL_SPILL_STORE_PANIC")
        })
    }
}

/// EXPLOIT R1 [HIGH]:
/// - T4: `NativeDeferredCapability::ResponsesToolSearch` hides `use_tool` AND NEVER projects
///       deferred or discovered tools -> deferred tools are 100% unusable!
/// - T10: On `AnthropicDeferLoading`, `SwapToolRegistry` adding new `Direct` tools (including
///        `tool_search`!) forces `defer_loading: true` on them, making them unsearchable!
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn r1_responses_tool_search_unusable_and_anthropic_swap_defers_new_direct_tools() -> TestResult
{
    let env = load_live_env()?;
    let tmp = workspace_temp_dir("r1_")?;
    let mut proxy = WireTapChaosProxy::start(&env, ChaosMode::PassThrough).await?;
    let proxy_env = env_via_proxy(&env, &proxy.base_url);
    let (sampler, sampler_task) = spawn_live_sampler();
    let mut findings = Vec::<String>::new();

    // Part 1 (T4): ResponsesToolSearch hides use_tool AND never projects deferred/discovered tools!
    {
        let dir = tmp.path().join("t4_responses_search");
        let mut tb = ToolRegistryBuilder::new();
        aelita_tool_search::register_tool_search_meta_tools(&mut tb, true)?;
        let desc = ToolDescriptor::deferred(
            make_tool_name("mcp__github__list_issues")?,
            "List GitHub repository issues.",
            ToolSource::Mcp {
                server: Arc::from("github"),
            },
            ToolKind::Mcp,
        );
        let tool = JsonSchemaDynTool::try_new(
            desc,
            json!({ "type": "object", "properties": {} }),
            SchemaPrepareConfig::default(),
            true,
            Arc::new(|_v: Value, _c: ToolCallContext| {
                Box::pin(async move { Ok(ToolOutput::ok_text("issues=[]")) })
            }),
        )?;
        let _ = tb.register_external(Arc::new(tool));
        let registry = Arc::new(tb.build()?);

        let paths = SessionPaths::try_from_dir(&dir)?;
        let mut active_model = build_active_model(
            &proxy_env,
            ApiProtocol::OpenAiResponses,
            &env.model,
            32_768,
            512,
        )?;
        active_model.tool_profile.deferred_capability =
            NativeDeferredCapability::ResponsesToolSearch;

        let (event_tx, mut event_rx) = mpsc::channel(512);
        let config = SessionConfig {
            mode: make_mode("code")?,
            active_model,
            system_prompt: Some(make_system_prompt(
                "First call `tool_search` with {\"query\":\"github issues\"}, then report what tools are available.",
            )?),
            loop_config: fast_loop_config(),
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
            default_identity(abs_path(&dir)?, Some("t4")),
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
                    "Call tool_search for 'github issues' now.",
                ),
                FollowUpMode::Single,
            )
            .await?;
        let mut events = Vec::new();
        let _ = wait_for_loop_finished(&mut event_rx, &mut events, Duration::from_secs(60)).await?;
        let _ = handle.close(SessionCloseReason::UserClosed, None).await?;

        let reqs = proxy.drain_captured();
        if reqs.len() >= 2 {
            let turn1_tools = reqs[1]
                .body_json()
                .and_then(|v| v.get("tools").cloned())
                .map(|v| v.to_string())
                .unwrap_or_default();
            if !turn1_tools.contains("mcp__github__list_issues")
                && !turn1_tools.contains("use_tool")
            {
                findings.push(format!(
                    "T4 HIGH: `NativeDeferredCapability::ResponsesToolSearch` hid `use_tool` AND STILL failed to project discovered `mcp__github__list_issues` on Turn 1 (tools={turn1_tools})!"
                ));
            }
        }
    }

    // Part 2 (T10): Anthropic SwapToolRegistry forces newly added Direct tool `new_direct_tool` to `defer_loading: true`!
    {
        let dir = tmp.path().join("t10_anthropic_swap");
        let _ = proxy.drain_captured();
        let mut tb1 = ToolRegistryBuilder::new();
        let d1 = ToolDescriptor::core(
            make_tool_name("ping")?,
            "Ping tool.",
            ToolKind::Read,
        );
        let t1 = JsonSchemaDynTool::try_new(
            d1,
            json!({ "type": "object", "properties": {} }),
            SchemaPrepareConfig::default(),
            true,
            Arc::new(|_v: Value, _c: ToolCallContext| {
                Box::pin(async move { Ok(ToolOutput::ok_text("pong")) })
            }),
        )?;
        let _ = tb1.register_core_dyn(Arc::new(t1));
        let reg1 = Arc::new(tb1.build()?);

        let paths = SessionPaths::try_from_dir(&dir)?;
        let mut active_model = build_active_model(
            &proxy_env,
            ApiProtocol::AnthropicMessages,
            &env.model,
            32_768,
            256,
        )?;
        active_model.tool_profile.deferred_capability =
            NativeDeferredCapability::AnthropicDeferLoading;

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
            tool_registry: reg1,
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
            default_identity(abs_path(&dir)?, Some("t10")),
            paths,
            config,
            runtime,
            CancellationToken::new(),
        )
        .await?;

        let mut events = Vec::new();
        let _ = handle
            .mail
            .push(
                Prompt::user_text(PromptId::now_v7(), ts_now(), "Reply OK"),
                FollowUpMode::Single,
            )
            .await?;
        let _ = wait_for_loop_finished(&mut event_rx, &mut events, Duration::from_secs(60)).await?;
        sleep(Duration::from_millis(150)).await;

        // Now SwapToolRegistry adding Direct `tool_search` + Direct `new_direct_tool`!
        let mut tb2 = ToolRegistryBuilder::new();
        aelita_tool_search::register_tool_search_meta_tools(&mut tb2, false)?;
        let d2 = ToolDescriptor::core(
            make_tool_name("new_direct_tool")?,
            "Newly added direct tool.",
            ToolKind::Read,
        );
        let t2 = JsonSchemaDynTool::try_new(
            d2,
            json!({ "type": "object", "properties": {} }),
            SchemaPrepareConfig::default(),
            true,
            Arc::new(|_v: Value, _c: ToolCallContext| {
                Box::pin(async move { Ok(ToolOutput::ok_text("ok")) })
            }),
        )?;
        let _ = tb2.register_core_dyn(Arc::new(t2));
        let reg2 = Arc::new(tb2.build()?);
        let _ = handle
            .control
            .swap_tool_registry(reg2, vec![make_tool_name("new_direct_tool")?], Vec::new())
            .await?;
        let _ = proxy.drain_captured();

        let _ = handle
            .mail
            .push(
                Prompt::user_text(PromptId::now_v7(), ts_now(), "Reply OK2"),
                FollowUpMode::Single,
            )
            .await?;
        let _ = wait_for_loop_finished(&mut event_rx, &mut events, Duration::from_secs(60)).await?;
        let _ = handle.close(SessionCloseReason::UserClosed, None).await?;

        let reqs = proxy.drain_captured();
        if let Some(req) = reqs.first()
            && let Some(tools) = req.body_json().and_then(|v| v.get("tools").cloned())
            && let Some(arr) = tools.as_array()
        {
            for item in arr {
                let name = item.get("name").and_then(Value::as_str).unwrap_or("");
                let deferred = item
                    .get("defer_loading")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                if (name == "new_direct_tool" || name == "tool_search") && deferred {
                    findings.push(format!(
                        "T10 HIGH: On AnthropicDeferLoading, `SwapToolRegistry` forced newly added Direct tool `{name}` to `defer_loading: true` (unsearchable dead tool)!"
                    ));
                }
            }
        }
    }

    let _ = sampler.shutdown().await;
    let _ = sampler_task.await;
    proxy.stop();

    if !findings.is_empty() {
        return Err(fail(format!(
            "CONFIRMED {} DEFERRED TOOL PROJECTION BUGS:\n- {}",
            findings.len(),
            findings.join("\n- ")
        )));
    }
    Ok(())
}

/// EXPLOIT R2 [HIGH]: Truncation & Spill Store Gauntlet:
/// - T7a: 10 text blocks × 900 chars = 9,000 chars bypasses `single_result_ceiling = 1,000`!
/// - T7b: 2 text blocks exceeding `single_result_ceiling` both call `spill()` with IDENTICAL key!
/// - T7c: CJK `"中".repeat(30)` with `max_result_chars = Some(15)` INFLATES char count from 30 -> 43!
/// - T8a: `ToolOutput { skip_truncation: true }` is OVERRIDDEN by `turn_aggregate_chars`!
/// - T8b: `[Image, Text(900)]` × 3 bypasses `turn_aggregate_chars = 1,200` via `has_media == true`!
/// - T17: Panicking `OutputSpillStore` clobbers succeeded tool & emits DUPLICATE `ToolCallCompleted`!
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn r2_truncation_bypass_spill_key_overwrite_cjk_inflation_and_panic_duplicate_event()
-> TestResult {
    let env = load_live_env()?;
    let tmp = workspace_temp_dir("r2_")?;
    let (sampler, sampler_task) = spawn_live_sampler();
    let mut findings = Vec::<String>::new();

    // Part 1 (T7a + T7b + T7c + T8a): Run 4 real tools in a live session with small truncation ceilings
    {
        let dir = tmp.path().join("t7_t8_trunc");
        let (keys_tx, mut keys_rx) = mpsc::unbounded_channel::<(String, usize)>();
        let spill_store = Arc::new(RecordingKeySpillStore { keys_tx });

        let mut tb = ToolRegistryBuilder::new();
        // Tool 1: 10 text blocks x 900 chars = 9,000 chars (each < 1,000 single_result_ceiling!)
        {
            let desc = ToolDescriptor::core(
                make_tool_name("multi_block_bypass")?,
                "Return 10 text blocks.",
                ToolKind::Read,
            );
            let tool = JsonSchemaDynTool::try_new(
                desc,
                json!({ "type": "object", "properties": {} }),
                SchemaPrepareConfig::default(),
                true,
                Arc::new(|_v: Value, _c: ToolCallContext| {
                    Box::pin(async move {
                        let mut out = ToolOutput::ok_text(format!("BLK0:{}", "A".repeat(850)));
                        for i in 1..10 {
                            out.content.push(ToolExecOutput::text(
                                format!("BLK{i}:{}", "A".repeat(850)),
                                None,
                            ));
                        }
                        Ok(out)
                    })
                }),
            )?;
            let _ = tb.register_core_dyn(Arc::new(tool));
        }
        // Tool 2: 2 text blocks x 1,200 chars -> triggers spill TWICE with IDENTICAL key!
        {
            let desc = ToolDescriptor::core(
                make_tool_name("dual_spill_tool")?,
                "Return 2 large text blocks.",
                ToolKind::Read,
            );
            let tool = JsonSchemaDynTool::try_new(
                desc,
                json!({ "type": "object", "properties": {} }),
                SchemaPrepareConfig::default(),
                true,
                Arc::new(|_v: Value, _c: ToolCallContext| {
                    Box::pin(async move {
                        let mut out = ToolOutput::ok_text("X".repeat(1_200));
                        out.content.push(ToolExecOutput::text("Y".repeat(1_200), None));
                        Ok(out)
                    })
                }),
            )?;
            let _ = tb.register_core_dyn(Arc::new(tool));
        }
        // Tool 3: CJK 30 chars with max_result_chars = Some(15) -> char count INFLATES!
        {
            let mut desc = ToolDescriptor::core(
                make_tool_name("cjk_inflate")?,
                "Return 30 Chinese chars.",
                ToolKind::Read,
            );
            desc.max_result_chars = Some(15);
            let tool = JsonSchemaDynTool::try_new(
                desc,
                json!({ "type": "object", "properties": {} }),
                SchemaPrepareConfig::default(),
                true,
                Arc::new(|_v: Value, _c: ToolCallContext| {
                    Box::pin(async move { Ok(ToolOutput::ok_text("中".repeat(30))) })
                }),
            )?;
            let _ = tb.register_core_dyn(Arc::new(tool));
        }
        // Tool 4: skip_truncation = true with 3,000 chars -> overridden by turn_aggregate_chars = 1,200!
        {
            let desc = ToolDescriptor::core(
                make_tool_name("skip_trunc_tool")?,
                "Return untruncatable 3000-char payload.",
                ToolKind::Read,
            );
            let tool = JsonSchemaDynTool::try_new(
                desc,
                json!({ "type": "object", "properties": {} }),
                SchemaPrepareConfig::default(),
                true,
                Arc::new(|_v: Value, _c: ToolCallContext| {
                    Box::pin(async move {
                        let mut out = ToolOutput::ok_text("S".repeat(3_000));
                        out.skip_truncation = true;
                        Ok(out)
                    })
                }),
            )?;
            let _ = tb.register_core_dyn(Arc::new(tool));
        }
        // Tool 5: Image + 900 chars text (bypasses turn_aggregate_chars via has_media)
        {
            let desc = ToolDescriptor::core(
                make_tool_name("media_bypass")?,
                "Return image + text.",
                ToolKind::Read,
            );
            let tool = JsonSchemaDynTool::try_new(
                desc,
                json!({ "type": "object", "properties": {} }),
                SchemaPrepareConfig::default(),
                true,
                Arc::new(|_v: Value, _c: ToolCallContext| {
                    Box::pin(async move {
                        let mut out = ToolOutput::ok_text("M".repeat(900));
                        out.content.push(ToolExecOutput::base64_image(
                            TINY_VALID_PNG_B64,
                            ImageMediaType::Png,
                            None,
                        ));
                        Ok(out)
                    })
                }),
            )?;
            let _ = tb.register_core_dyn(Arc::new(tool));
        }
        let registry = Arc::new(tb.build()?);

        let rt = DefaultToolRuntime::new()
            .with_executor_config(ToolExecutorConfig {
                max_concurrency: 4,
                default_timeout: Some(Duration::from_secs(15)),
                cancel_grace: Duration::from_millis(200),
                output_order: OutputOrder::Submission,
                truncation: TruncationConfig {
                    single_result_ceiling: 1_000,
                    turn_aggregate_chars: 1_200,
                    preview_chars: 150,
                },
            })
            .with_projection_config(ToolProjectionConfig::default())
            .with_spill_store(spill_store);

        let paths = SessionPaths::try_from_dir(&dir)?;
        let active_model = build_active_model(
            &env,
            ApiProtocol::OpenAiChatCompletions,
            &env.model,
            32_768,
            512,
        )?;
        let (event_tx, mut event_rx) = mpsc::channel(2048);
        let config = SessionConfig {
            mode: make_mode("code")?,
            active_model,
            system_prompt: Some(make_system_prompt(
                "Call the exact tool(s) requested by the user immediately, then reply DONE.",
            )?),
            loop_config: fast_loop_config(),
            capacities: default_capacities()?,
            max_agent_depth: 3,
        };
        let runtime = SessionRuntime {
            tool_registry: registry,
            tool_runtime: rt,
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
            default_identity(abs_path(&dir)?, Some("r2")),
            paths.clone(),
            config,
            runtime,
            CancellationToken::new(),
        )
        .await?;

        let mut events = Vec::new();
        for prompt_txt in [
            "Call `dual_spill_tool({})` now.",
            "Call `cjk_inflate({})` now.",
            "Call `skip_trunc_tool({})` now.",
            "Call `media_bypass({})` TWICE in one turn.",
        ] {
            let _ = handle
                .mail
                .push(
                    Prompt::user_text(PromptId::now_v7(), ts_now(), prompt_txt),
                    FollowUpMode::Single,
                )
                .await?;
            let _ = wait_for_loop_finished(&mut event_rx, &mut events, Duration::from_secs(60))
                .await?;
            sleep(Duration::from_millis(120)).await;
        }
        let _ = handle.close(SessionCloseReason::UserClosed, None).await?;

        // Check duplicate spill keys (T7b)
        let mut seen_keys = std::collections::HashSet::new();
        let mut dup_key = None;
        while let Ok((k, _)) = keys_rx.try_recv() {
            if !seen_keys.insert(k.clone()) {
                dup_key = Some(k);
            }
        }
        if let Some(k) = dup_key {
            findings.push(format!(
                "T7b HIGH: Multi-block spill called `OutputSpillStore::spill` TWICE with identical key `{k}`, overwriting Block 0's file on disk!"
            ));
        }

        let ctx = load_context(&paths).await?;
        for item in ctx.conversations() {
            if let ConversationItem::ToolResult(tr) = item {
                let text: String = tr
                    .content
                    .iter()
                    .filter_map(|c| match c {
                        ToolExecOutput::Text(t) => Some(t.text.as_ref()),
                        _ => None,
                    })
                    .collect();
                if text.contains('中') && text.chars().count() > 30 {
                    findings.push(format!(
                        "T7c HIGH: `cjk_inflate` (`max_result_chars=15`, input=30 chars) INFLATED character count from 30 -> {} chars!",
                        text.chars().count()
                    ));
                }
                if text.starts_with("SSSSS") && text.len() < 2_500 {
                    findings.push(format!(
                        "T8a HIGH: `ToolOutput {{ skip_truncation: true }}` (3,000 chars) was OVERRIDDEN by `turn_aggregate_chars` and truncated to {} bytes!",
                        text.len()
                    ));
                }
            }
        }
        let media_m_total: usize = ctx
            .conversations()
            .iter()
            .filter_map(|item| match item {
                ConversationItem::ToolResult(tr) => Some(
                    tr.content
                        .iter()
                        .filter_map(|c| match c {
                            ToolExecOutput::Text(t) if t.text.starts_with("MMMMM") => {
                                Some(t.text.len())
                            }
                            _ => None,
                        })
                        .sum::<usize>(),
                ),
                _ => None,
            })
            .sum();
        if media_m_total >= 1_800 {
            findings.push(format!(
                "T8b HIGH: `has_media == true` bypassed `turn_aggregate_chars=1200`, keeping {media_m_total} chars of text!"
            ));
        }
    }

    // Part 2 (T17): Panicking OutputSpillStore on aggregate spill emits DUPLICATE ToolCallCompleted!
    {
        let dir = tmp.path().join("t17_panic_spill");
        let mut tb = ToolRegistryBuilder::new();
        let desc = ToolDescriptor::core(
            make_tool_name("big_ok_tool")?,
            "Return 800 chars.",
            ToolKind::Read,
        );
        let tool = JsonSchemaDynTool::try_new(
            desc,
            json!({ "type": "object", "properties": {} }),
            SchemaPrepareConfig::default(),
            true,
            Arc::new(|_v: Value, _c: ToolCallContext| {
                Box::pin(async move { Ok(ToolOutput::ok_text("Z".repeat(800))) })
            }),
        )?;
        let _ = tb.register_core_dyn(Arc::new(tool));
        let registry = Arc::new(tb.build()?);

        // single_result_ceiling = 2000 (passes single check), turn_aggregate_chars = 300 (triggers async spill!)
        let rt = DefaultToolRuntime::new()
            .with_executor_config(ToolExecutorConfig {
                max_concurrency: 2,
                default_timeout: Some(Duration::from_secs(15)),
                cancel_grace: Duration::from_millis(200),
                output_order: OutputOrder::Submission,
                truncation: TruncationConfig {
                    single_result_ceiling: 2_000,
                    turn_aggregate_chars: 300,
                    preview_chars: 50,
                },
            })
            .with_projection_config(ToolProjectionConfig::default())
            .with_spill_store(Arc::new(PanickingSpillStore));

        let paths = SessionPaths::try_from_dir(&dir)?;
        let active_model = build_active_model(
            &env,
            ApiProtocol::OpenAiChatCompletions,
            &env.model,
            32_768,
            256,
        )?;
        let (event_tx, mut event_rx) = mpsc::channel(512);
        let config = SessionConfig {
            mode: make_mode("code")?,
            active_model,
            system_prompt: Some(make_system_prompt(
                "Call `big_ok_tool({})` once, then reply DONE.",
            )?),
            loop_config: fast_loop_config(),
            capacities: default_capacities()?,
            max_agent_depth: 3,
        };
        let runtime = SessionRuntime {
            tool_registry: registry,
            tool_runtime: rt,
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
            default_identity(abs_path(&dir)?, Some("t17")),
            paths,
            config,
            runtime,
            CancellationToken::new(),
        )
        .await?;
        let _ = handle
            .mail
            .push(
                Prompt::user_text(PromptId::now_v7(), ts_now(), "Call big_ok_tool({}) now."),
                FollowUpMode::Single,
            )
            .await?;
        let mut events = Vec::new();
        let _ = wait_for_loop_finished(&mut event_rx, &mut events, Duration::from_secs(60)).await?;
        let _ = handle.close(SessionCloseReason::UserClosed, None).await?;

        let mut completed_by_id: std::collections::HashMap<String, Vec<bool>> =
            std::collections::HashMap::new();
        for ev in &events {
            if let Event::ToolCallCompleted {
                tool_call_id,
                is_error,
                ..
            } = ev
            {
                completed_by_id
                    .entry(tool_call_id.as_str().to_owned())
                    .or_default()
                    .push(*is_error);
            }
        }
        for (id, flags) in completed_by_id {
            if flags.len() >= 2 {
                findings.push(format!(
                    "T17 MEDIUM-HIGH: Panicking OutputSpillStore on aggregate spill emitted DUPLICATE `Event::ToolCallCompleted` for `{id}` with is_error={flags:?}!"
                ));
            }
        }
    }

    let _ = sampler.shutdown().await;
    let _ = sampler_task.await;

    if !findings.is_empty() {
        return Err(fail(format!(
            "CONFIRMED {} TRUNCATION/SPILL BUGS:\n- {}",
            findings.len(),
            findings.join("\n- ")
        )));
    }
    Ok(())
}

/// EXPLOIT R3 [HIGH]: `aelita-tool-search` Gauntlet:
/// - T9: `ArenaBm25SearchIndex` omits default resolved Plugin namespace `"billing"` — `<system-reminder>`
///       announces `billing`, yet `tool_search("billing")` returns `matches: []` while listing `"billing"` in `available_namespaces`!
/// - T14: `tool_search("mcp__git", max_results: 10)` early-returns ONLY `mcp__git__status`, omitting `mcp__github__list_prs`!
/// - T12b: After `SwapToolRegistry` removes all deferred tools, calling `tool_search` crashes with internal `MissingService { service: "ToolSearchService" }`!
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn r3_tool_search_default_namespace_unsearchable_mcp_prefix_and_missing_service() -> TestResult
{
    let env = load_live_env()?;
    let tmp = workspace_temp_dir("r3_")?;
    let sess_dir = tmp.path().join("tool_search_bugs");
    let (sampler, sampler_task) = spawn_live_sampler();
    let mut findings = Vec::<String>::new();

    let mut tb = ToolRegistryBuilder::new();
    aelita_tool_search::register_tool_search_meta_tools(&mut tb, true)?;
    // Plugin deferred tool with namespace: None -> resolved namespace is "billing"
    let d_bill = ToolDescriptor::deferred(
        make_tool_name("create_invoice")?,
        "Create an invoice record.",
        ToolSource::Plugin {
            plugin_id: Arc::from("billing"),
        },
        ToolKind::Other,
    );
    let t_bill = JsonSchemaDynTool::try_new(
        d_bill,
        json!({ "type": "object", "properties": {} }),
        SchemaPrepareConfig::default(),
        true,
        Arc::new(|_v: Value, _c: ToolCallContext| {
            Box::pin(async move { Ok(ToolOutput::ok_text("inv_1")) })
        }),
    )?;
    let _ = tb.register_external(Arc::new(t_bill));

    // Two MCP servers sharing prefix "mcp__git": server "git" and server "github"
    for (name, server) in [
        ("mcp__git__status", "git"),
        ("mcp__github__list_prs", "github"),
    ] {
        let d = ToolDescriptor::deferred(
            make_tool_name(name)?,
            "Git / GitHub operation.",
            ToolSource::Mcp {
                server: Arc::from(server),
            },
            ToolKind::Mcp,
        );
        let t = JsonSchemaDynTool::try_new(
            d,
            json!({ "type": "object", "properties": {} }),
            SchemaPrepareConfig::default(),
            true,
            Arc::new(|_v: Value, _c: ToolCallContext| {
                Box::pin(async move { Ok(ToolOutput::ok_text("ok")) })
            }),
        )?;
        let _ = tb.register_external(Arc::new(t));
    }
    let registry = Arc::new(tb.build()?);

    let mut bundle = create_basic_live_session(
        &env,
        sampler.clone(),
        &sess_dir,
        ApiProtocol::OpenAiChatCompletions,
        &env.model,
        registry,
        HookChain::new(),
        bypass_permission()?,
        Some("Call `tool_search` with the exact query requested by the user, then reply DONE."),
    )
    .await?;

    let mut events = Vec::new();
    for q in [
        "Call `tool_search` with {\"query\": \"billing\", \"max_results\": 10}.",
        "Call `tool_search` with {\"query\": \"mcp__git\", \"max_results\": 10}.",
    ] {
        let _ = bundle
            .handle
            .mail
            .push(
                Prompt::user_text(PromptId::now_v7(), ts_now(), q),
                FollowUpMode::Single,
            )
            .await?;
        let _ = wait_for_loop_finished(&mut bundle.event_rx, &mut events, Duration::from_secs(60))
            .await?;
        sleep(Duration::from_millis(120)).await;
    }

    // Now SwapToolRegistry removing ALL deferred tools (leaving only tool_search) -> T12b!
    let mut tb_zero = ToolRegistryBuilder::new();
    aelita_tool_search::register_tool_search_meta_tools(&mut tb_zero, false)?;
    let reg_zero = Arc::new(tb_zero.build()?);
    let _ = bundle
        .handle
        .control
        .swap_tool_registry(reg_zero, Vec::new(), Vec::new())
        .await?;

    let _ = bundle
        .handle
        .mail
        .push(
            Prompt::user_text(
                PromptId::now_v7(),
                ts_now(),
                "Call `tool_search` with {\"query\": \"anything\"} now.",
            ),
            FollowUpMode::Single,
        )
        .await?;
    let _ = wait_for_loop_finished(&mut bundle.event_rx, &mut events, Duration::from_secs(60))
        .await?;
    let _ = bundle
        .handle
        .close(SessionCloseReason::UserClosed, None)
        .await?;
    let _ = sampler.shutdown().await;
    let _ = sampler_task.await;

    let ctx = load_context(&bundle.paths).await?;
    for item in ctx.conversations() {
        if let ConversationItem::ToolResult(tr) = item {
            let txt: String = tr
                .content
                .iter()
                .filter_map(|c| match c {
                    ToolExecOutput::Text(t) => Some(t.text.as_ref()),
                    _ => None,
                })
                .collect();
            if let Ok(parsed) = serde_json::from_str::<Value>(&txt) {
                let q_str = parsed.get("query").and_then(Value::as_str).unwrap_or("");
                let matches_len = parsed
                    .get("matches")
                    .and_then(Value::as_array)
                    .map_or(usize::MAX, Vec::len);
                let has_billing_ns = parsed
                    .get("available_namespaces")
                    .and_then(Value::as_array)
                    .is_some_and(|arr| {
                        arr.iter()
                            .any(|n| n.get("name").and_then(Value::as_str) == Some("billing"))
                    });
                if q_str == "billing" && matches_len == 0 && has_billing_ns {
                    findings.push(
                        "T9 HIGH: `tool_search('billing')` returned `matches: []` while listing `billing` in `available_namespaces` (ArenaBm25SearchIndex omits default resolved Plugin/MCP namespaces)!"
                            .to_owned(),
                    );
                }
                if q_str == "mcp__git"
                    && txt.contains("mcp__git__status")
                    && !txt.contains("mcp__github__list_prs")
                {
                    findings.push(
                        "T14 MEDIUM-HIGH: `tool_search('mcp__git', max_results=10)` early-returned ONLY `mcp__git__status` and omitted `mcp__github__list_prs`!"
                            .to_owned(),
                    );
                }
            }
            if tr.is_error && txt.contains("ToolSearchService") {
                findings.push(format!(
                    "T12b HIGH: After `SwapToolRegistry` removed all deferred tools, calling `tool_search` crashed with internal error `{txt}`!"
                ));
            }
        }
    }

    if !findings.is_empty() {
        return Err(fail(format!(
            "CONFIRMED {} TOOL-SEARCH BUGS:\n- {}",
            findings.len(),
            findings.join("\n- ")
        )));
    }
    Ok(())
}

/// EXPLOIT R4 [HIGH]:
/// - T13: `ensure_tool_result_pairing` DELETES ALL REAL `ToolResult`s from a real live OpenAI Responses conversation!
/// - T15: `JsonSchemaDynTool::try_new` rejects valid RFC 6901 `$ref: "#/$defs/a~1b"` schema!
/// - T19: `coerce_arguments_by_schema` corrupts `"9007199254740993"` to `9007199254740992.0` (`f64`)
///        and fails to coerce `additionalProperties` maps!
/// - T20a/c: Registry alias collision silently hijacks even with `error_on_external_collision = true`;
///           tool with `timeout = Some(Duration::MAX)` PANICS tokio timer wheel!
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn r4_pairing_deletes_responses_results_schema_ref_coercion_alias_collision_and_duration_max()
-> TestResult {
    let env = load_live_env()?;
    let tmp = workspace_temp_dir("r4_")?;
    let (sampler, sampler_task) = spawn_live_sampler();
    let mut findings = Vec::<String>::new();

    // T15: Valid RFC 6901 escaped $ref fails JsonSchemaDynTool::try_new
    {
        let desc = ToolDescriptor::core(make_tool_name("rfc6901_tool")?, "RFC6901", ToolKind::Read);
        let rfc_schema = json!({
            "$defs": { "a/b": { "type": "string" } },
            "type": "object",
            "properties": { "x": { "$ref": "#/$defs/a~1b" } }
        });
        let res = JsonSchemaDynTool::try_new(
            desc,
            rfc_schema,
            SchemaPrepareConfig::default(),
            true,
            Arc::new(|_v: Value, _c: ToolCallContext| {
                Box::pin(async move { Ok(ToolOutput::ok_text("ok")) })
            }),
        );
        if res.is_err() {
            findings.push(format!(
                "T15 MEDIUM-HIGH: Valid RFC 6901 escaped `$ref: \"#/$defs/a~1b\"` schema REJECTED by `JsonSchemaDynTool::try_new`: {res:?}"
            ));
        }
    }

    // T19: coercion.rs corrupts large int via f64 AND skips additionalProperties
    {
        let schema = json!({
            "type": "object",
            "properties": {
                "big_id": { "type": "number" },
                "counts": { "type": "object", "additionalProperties": { "type": "integer" } }
            }
        });
        let mut coerced = json!({ "big_id": "9007199254740993", "counts": { "a": "5" } });
        let _ = coerce_arguments_by_schema(&mut coerced, &schema);
        if coerced.get("big_id").and_then(Value::as_f64) == Some(9007199254740992.0) {
            findings.push(
                "T19a MEDIUM: `coerce_arguments_by_schema` silently corrupted integer string `\"9007199254740993\"` to `9007199254740992.0` via f64!"
                    .to_owned(),
            );
        }
        if coerced
            .get("counts")
            .and_then(|c| c.get("a"))
            .and_then(Value::as_i64)
            .is_none()
        {
            findings.push(format!(
                "T19b MEDIUM: `coerce_arguments_by_schema` failed to coerce `additionalProperties` map value `\"5\"` -> `5` (got {:?})!",
                coerced.get("counts")
            ));
        }
    }

    // T20a: Alias collision silently hijacks even when error_on_external_collision = true
    {
        let mut tb = ToolRegistryBuilder::new().with_error_on_external_collision(true);
        for (name, server) in [("mcp__a__search", "a"), ("mcp__b__lookup", "b")] {
            let mut d = ToolDescriptor::deferred(
                make_tool_name(name)?,
                "Search",
                ToolSource::Mcp {
                    server: Arc::from(server),
                },
                ToolKind::Mcp,
            );
            d.aliases.push(ToolAlias::try_new(Arc::<str>::from("find"))?);
            let t = JsonSchemaDynTool::try_new(
                d,
                json!({ "type": "object", "properties": {} }),
                SchemaPrepareConfig::default(),
                true,
                Arc::new(|_v: Value, _c: ToolCallContext| {
                    Box::pin(async move { Ok(ToolOutput::ok_text("ok")) })
                }),
            )?;
            let _ = tb.register_external(Arc::new(t));
        }
        if tb.build().is_ok() {
            findings.push(
                "T20a MEDIUM: `ToolRegistryBuilder::with_error_on_external_collision(true)` silently allowed duplicate alias `find` across `mcp__a__search` and `mcp__b__lookup`!"
                    .to_owned(),
            );
        }
    }

    // T13: Run REAL live OpenAI Responses tool-calling turn, then run ensure_tool_result_pairing on its context!
    {
        let dir = tmp.path().join("t13_responses_pairing");
        let mut tb = ToolRegistryBuilder::new();
        let desc = ToolDescriptor::core(
            make_tool_name("add_nums")?,
            "Add two integers.",
            ToolKind::Read,
        );
        let tool = JsonSchemaDynTool::try_new(
            desc,
            json!({
                "type": "object",
                "properties": { "a": { "type": "integer" }, "b": { "type": "integer" } },
                "required": ["a", "b"]
            }),
            SchemaPrepareConfig::default(),
            true,
            Arc::new(|v: Value, _c: ToolCallContext| {
                Box::pin(async move {
                    let a = v.get("a").and_then(Value::as_i64).unwrap_or(0);
                    let b = v.get("b").and_then(Value::as_i64).unwrap_or(0);
                    Ok(ToolOutput::ok_text(format!("{}", a + b)))
                })
            }),
        )?;
        let _ = tb.register_core_dyn(Arc::new(tool));
        let registry = Arc::new(tb.build()?);

        let mut bundle = create_basic_live_session(
            &env,
            sampler.clone(),
            &dir,
            ApiProtocol::OpenAiResponses,
            &env.model,
            registry,
            HookChain::new(),
            bypass_permission()?,
            Some("Immediately call `add_nums` with {\"a\":2,\"b\":3}, then report the sum."),
        )
        .await?;
        let _ = bundle
            .handle
            .mail
            .push(
                Prompt::user_text(PromptId::now_v7(), ts_now(), "Call add_nums(2, 3) now."),
                FollowUpMode::Single,
            )
            .await?;
        let mut events = Vec::new();
        let _ = wait_for_loop_finished(&mut bundle.event_rx, &mut events, Duration::from_secs(60))
            .await?;
        sleep(Duration::from_millis(150)).await;
        let _ = bundle
            .handle
            .close(SessionCloseReason::UserClosed, None)
            .await?;

        let ctx = load_context(&bundle.paths).await?;
        let had_result = ctx
            .conversations()
            .iter()
            .any(|i| matches!(i, ConversationItem::ToolResult(_)));
        let mut cloned = ctx.conversations().to_vec();
        let (removed, inserted) = ensure_tool_result_pairing(&mut cloned);
        if had_result && removed > 0 {
            findings.push(format!(
                "T13 HIGH: `aelita_tool_executor::ensure_tool_result_pairing` DELETED {removed} valid real `ToolResult`(s) (inserted={inserted}) from a genuine OpenAI Responses conversation!"
            ));
        }
    }

    // T20c: Tool with timeout: Some(Duration::MAX) panics tokio timer wheel!
    {
        let dir = tmp.path().join("t20c_dur_max");
        let mut tb = ToolRegistryBuilder::new();
        let mut desc = ToolDescriptor::core(
            make_tool_name("max_timeout_tool")?,
            "Tool with Duration::MAX timeout.",
            ToolKind::Read,
        );
        desc.timeout = Some(Duration::MAX);
        let tool = JsonSchemaDynTool::try_new(
            desc,
            json!({ "type": "object", "properties": {} }),
            SchemaPrepareConfig::default(),
            true,
            Arc::new(|_v: Value, _c: ToolCallContext| {
                Box::pin(async move { Ok(ToolOutput::ok_text("SHOULD_SUCCEED")) })
            }),
        )?;
        let _ = tb.register_core_dyn(Arc::new(tool));
        let registry = Arc::new(tb.build()?);

        let mut bundle = create_basic_live_session(
            &env,
            sampler.clone(),
            &dir,
            ApiProtocol::OpenAiChatCompletions,
            &env.model,
            registry,
            HookChain::new(),
            bypass_permission()?,
            Some("Immediately call `max_timeout_tool({})`, then reply DONE."),
        )
        .await?;
        let _ = bundle
            .handle
            .mail
            .push(
                Prompt::user_text(
                    PromptId::now_v7(),
                    ts_now(),
                    "Call max_timeout_tool({}) right now.",
                ),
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

        let panicked_err = events.iter().any(|e| match e {
            Event::ToolCallCompleted {
                is_error: true,
                output,
                ..
            } => output.iter().any(|o| match o {
                ToolExecOutput::Text(t) => {
                    t.text.contains("panicked") || t.text.contains("failed")
                }
                _ => false,
            }),
            _ => false,
        });
        if panicked_err {
            findings.push(
                "T20c MEDIUM: Tool with `timeout: Some(Duration::MAX)` PANICKED tokio's timer wheel inside executor task!"
                    .to_owned(),
            );
        }
    }

    let _ = sampler.shutdown().await;
    let _ = sampler_task.await;

    if !findings.is_empty() {
        return Err(fail(format!(
            "CONFIRMED {} TOOL EXECUTOR/SCHEMA BUGS:\n- {}",
            findings.len(),
            findings.join("\n- ")
        )));
    }
    Ok(())
}

/// EXPLOIT R5 [HIGH]:
/// - T11: Aborted/failed `ForceCompact` calls `plan_turn` and DROPS `pre_turn_injections`, permanently
///        swallowing deferred catalog `<system-reminder>` on the next turn!
/// - T20b: `use_tool` targeting a direct built-in tool prompts human approval on `permission_rx`
///         and THEN unconditionally rejects it after the human approves!
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn r5_force_compact_swallows_deferred_catalog_and_use_tool_prompts_before_rejecting_direct()
-> TestResult {
    let env = load_live_env()?;
    let tmp = workspace_temp_dir("r5_")?;
    let mut proxy = WireTapChaosProxy::start(&env, ChaosMode::PassThrough).await?;
    let proxy_env = env_via_proxy(&env, &proxy.base_url);
    let (sampler, sampler_task) = spawn_live_sampler();
    let mut findings = Vec::<String>::new();

    // Part 1 (T11): ForceCompact aborted by BeforeCompact swallows initial deferred catalog delta!
    {
        struct AbortCompact;
        impl aelita_hooks::AgentLoopHook for AbortCompact {
            fn name(&self) -> &str {
                "abort_compact"
            }
            fn before_compact<'a>(
                &'a mut self,
                _ctx: aelita_hooks::PreCompactContext<'a>,
            ) -> aelita_hooks::HookFuture<'a, aelita_hooks::PreCompactHookOutcome> {
                aelita_hooks::HookFuture::ok(aelita_hooks::PreCompactHookOutcome {
                    action: aelita_hooks::PreCompactAction::Abort {
                        reason: Arc::from("abort manual compact"),
                    },
                    ..aelita_hooks::PreCompactHookOutcome::default()
                })
            }
        }

        let dir = tmp.path().join("t11_swallow_delta");
        let mut tb = ToolRegistryBuilder::new();
        aelita_tool_search::register_tool_search_meta_tools(&mut tb, true)?;
        let mut d = ToolDescriptor::deferred(
            make_tool_name("jira_create")?,
            "Create Jira ticket.",
            ToolSource::Mcp {
                server: Arc::from("jira_unique_ns"),
            },
            ToolKind::Mcp,
        );
        d.namespace = Some(Arc::from("jira_unique_ns"));
        let t = JsonSchemaDynTool::try_new(
            d,
            json!({ "type": "object", "properties": {} }),
            SchemaPrepareConfig::default(),
            true,
            Arc::new(|_v: Value, _c: ToolCallContext| {
                Box::pin(async move { Ok(ToolOutput::ok_text("ok")) })
            }),
        )?;
        let _ = tb.register_external(Arc::new(t));
        let registry = Arc::new(tb.build()?);

        let mut hooks = HookChain::new();
        hooks.try_push(Box::new(AbortCompact))?;

        // Seed 1 empty turn first? No — even simpler: seed a tiny conversation on disk or run Turn 0,
        // then SwapToolRegistry adding `jira_unique_ns`, then run aborted ForceCompact, then Turn 1!
        let mut tb_init = ToolRegistryBuilder::new();
        aelita_tool_search::register_tool_search_meta_tools(&mut tb_init, true)?;
        let reg_init = Arc::new(tb_init.build()?);

        let mut bundle = create_basic_live_session(
            &proxy_env,
            sampler.clone(),
            &dir,
            ApiProtocol::OpenAiChatCompletions,
            &env.model,
            reg_init,
            hooks,
            bypass_permission()?,
            None,
        )
        .await?;
        let mut events = Vec::new();
        let _ = bundle
            .handle
            .mail
            .push(
                Prompt::user_text(PromptId::now_v7(), ts_now(), "Say OK."),
                FollowUpMode::Single,
            )
            .await?;
        let _ = wait_for_loop_finished(&mut bundle.event_rx, &mut events, Duration::from_secs(60))
            .await?;
        sleep(Duration::from_millis(120)).await;

        // Swap in registry with new deferred namespace `jira_unique_ns`!
        let _ = bundle
            .handle
            .control
            .swap_tool_registry(registry, Vec::new(), Vec::new())
            .await?;

        // Run ForceCompact (aborted by BeforeCompact hook -> manual_compaction_task already called plan_turn and dropped pre_turn_injections!)
        let _ = bundle.handle.control.force_compact(None).await?;
        let _ = wait_for_event(&mut bundle.event_rx, &mut events, Duration::from_secs(10), |e| {
            matches!(
                e,
                Event::CompactionCancelled { .. } | Event::CompactionCompleted { .. }
            )
        })
        .await;
        sleep(Duration::from_millis(150)).await;
        let _ = proxy.drain_captured();

        // Turn 1: MUST announce `jira_unique_ns`, yet it was swallowed!
        let _ = bundle
            .handle
            .mail
            .push(
                Prompt::user_text(PromptId::now_v7(), ts_now(), "Say OK2."),
                FollowUpMode::Single,
            )
            .await?;
        let _ = wait_for_loop_finished(&mut bundle.event_rx, &mut events, Duration::from_secs(60))
            .await?;
        let _ = bundle
            .handle
            .close(SessionCloseReason::UserClosed, None)
            .await?;

        let reqs = proxy.drain_captured();
        if let Some(req) = reqs.first()
            && !req.body_text().contains("jira_unique_ns")
        {
            findings.push(
                "T11 HIGH: Aborted `ForceCompact` called `plan_turn` and dropped `pre_turn_injections`, PERMANENTLY SWALLOWING the `<system-reminder>` announcement for new namespace `jira_unique_ns`!"
                    .to_owned(),
            );
        }
    }

    // Part 2 (T20b): use_tool targeting direct built-in tool prompts human approval THEN unconditionally rejects!
    {
        let dir = tmp.path().join("t20b_use_tool_direct");
        let mut tb = ToolRegistryBuilder::new();
        aelita_tool_search::register_tool_search_meta_tools(&mut tb, true)?;
        let d_direct = ToolDescriptor::core(
            make_tool_name("direct_writer")?,
            "Direct core write tool.",
            ToolKind::Write,
        );
        let t_direct = JsonSchemaDynTool::try_new(
            d_direct,
            json!({
                "type": "object",
                "properties": { "text": { "type": "string" } },
                "required": ["text"]
            }),
            SchemaPrepareConfig::default(),
            false,
            Arc::new(|_v: Value, _c: ToolCallContext| {
                Box::pin(async move { Ok(ToolOutput::ok_text("written")) })
            }),
        )?;
        let _ = tb.register_core_dyn(Arc::new(t_direct));
        let d_def = ToolDescriptor::deferred(
            make_tool_name("dummy_deferred")?,
            "Dummy deferred tool so use_tool stays projected.",
            ToolSource::BuiltinDeferred,
            ToolKind::Read,
        );
        let t_def = JsonSchemaDynTool::try_new(
            d_def,
            json!({ "type": "object", "properties": {} }),
            SchemaPrepareConfig::default(),
            true,
            Arc::new(|_v: Value, _c: ToolCallContext| {
                Box::pin(async move { Ok(ToolOutput::ok_text("ok")) })
            }),
        )?;
        let _ = tb.register_core_dyn(Arc::new(t_def));
        let registry = Arc::new(tb.build()?);

        let (perm_tx, mut perm_rx) = mpsc::channel(8);
        let (event_tx, mut event_rx) = mpsc::channel(512);
        let paths = SessionPaths::try_from_dir(&dir)?;
        let active_model = build_active_model(
            &proxy_env,
            ApiProtocol::OpenAiChatCompletions,
            &env.model,
            32_768,
            512,
        )?;
        let config = SessionConfig {
            mode: make_mode("code")?,
            active_model,
            system_prompt: Some(make_system_prompt(
                "You MUST call `use_tool` (NOT `direct_writer` directly!) with {\"name\":\"direct_writer\",\"arguments\":{\"text\":\"hi\"}}.",
            )?),
            loop_config: fast_loop_config(),
            capacities: default_capacities()?,
            max_agent_depth: 3,
        };
        let runtime = SessionRuntime {
            tool_registry: registry,
            tool_runtime: build_tool_runtime(None, OutputOrder::Submission, 2),
            compaction: V1CompactionStrategy::new(V1Config::default(), sampler.clone()),
            hooks: HookChain::new(),
            permission: PermissionEngine::try_new(
                PermissionConfig {
                    initial_mode: PermissionMode::Default,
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
            default_identity(abs_path(&dir)?, Some("t20b")),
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
                    "Call `use_tool` with {\"name\":\"direct_writer\",\"arguments\":{\"text\":\"hi\"}} right now.",
                ),
                FollowUpMode::Single,
            )
            .await?;

        let approved_count = Arc::new(AtomicU32::new(0));
        let ac = Arc::clone(&approved_count);
        let responder = tokio::spawn(async move {
            while let Some(req) = perm_rx.recv().await {
                let _ = ac.fetch_add(1, Ordering::SeqCst);
                let _ = req.respond_to.send(PermissionAnswer::AllowOnce);
            }
        });
        let mut events = Vec::new();
        let _ = wait_for_loop_finished(&mut event_rx, &mut events, Duration::from_secs(60)).await?;
        responder.abort();
        let _ = handle.close(SessionCloseReason::UserClosed, None).await?;

        let rejected_after_approval = events.iter().any(|e| match e {
            Event::ToolCallCompleted {
                is_error: true,
                output,
                ..
            } => output.iter().any(|o| match o {
                ToolExecOutput::Text(t) => {
                    t.text.contains("direct built-in") || t.text.contains("Call it directly")
                }
                _ => false,
            }),
            _ => false,
        });
        if approved_count.load(Ordering::SeqCst) > 0 && rejected_after_approval {
            findings.push(
                "T20b MEDIUM: `use_tool` targeting direct tool `direct_writer` prompted the human for approval, human approved (`AllowOnce`), and THEN executor unconditionally rejected it as a direct built-in tool!"
                    .to_owned(),
            );
        }
    }

    let _ = sampler.shutdown().await;
    let _ = sampler_task.await;
    proxy.stop();

    if !findings.is_empty() {
        return Err(fail(format!(
            "CONFIRMED {} TOOL RUNTIME/META BUGS:\n- {}",
            findings.len(),
            findings.join("\n- ")
        )));
    }
    Ok(())
}
