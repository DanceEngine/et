use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use aelita_agent_loop::prompt_queue::FollowUpMode;
use aelita_compaction::v1::{V1CompactionStrategy, V1Config};
use aelita_events::{Event, SessionCloseReason};
use aelita_hooks::{
    AgentLoopHook, HookChain, HookFuture, PostToolUseContext, PostToolUseDecision,
    PostToolUseHookOutcome,
};
use aelita_permission::{
    AnalyzerRegistry, GrantOffer, GrantScope, LlmReviewerConfig, MatchTarget, PermissionAnswer,
    PermissionConfig, PermissionEngine, PermissionMode, PermissionRule, PolicyLock, RuleAction,
    RuleLayer, SamplerAutoReviewer, SubagentInteraction, SubagentPermissionSpec, TargetMatcher,
    ToolAnalysis, ToolAnalyzer, ToolPermissionError, ToolSelector, is_offer_persistable,
};
use aelita_sampler::{
    AuthScheme, CredentialSource, Endpoint, EndpointUrl as SamplerEndpointUrl, SecretToken,
};
use aelita_session::{
    Session, SessionConfig, SessionPaths, SessionRuntime, load_context,
};
use aelita_tool_executor::OutputOrder;
use aelita_tools::{
    JsonSchemaDynTool, SchemaPrepareConfig, ServiceMap, ToolCallContext, ToolDescriptor, ToolKind,
    ToolOutput, ToolRegistryBuilder, ToolSource,
};
use aelita_types::basic_types::{ToolExecOutput, ToolUse};
use aelita_types::context::ConversationItem;
use aelita_types::id::{
    EndpointUrl as TypesEndpointUrl, ModelId, PromptId, ToolAlias,
};
use aelita_types::prompt::Prompt;
use aelita_types::protocol::ApiProtocol;
use serde_json::{Value, json};
use smallvec::smallvec;
use tokio::sync::mpsc;
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;

use crate::chaos_proxy::{ChaosMode, WireTapChaosProxy, env_via_proxy};
use crate::harness::{
    RealDiskPermissionStore, TestResult, abs_path, build_active_model, build_tool_runtime,
    bypass_permission, create_basic_live_session, default_capacities, default_identity,
    empty_registry, fail, fast_loop_config, load_live_env, make_mode, make_system_prompt,
    make_tool_name, spawn_live_sampler, ts_now, wait_for_loop_finished, workspace_temp_dir,
};

struct PathFieldAnalyzer;

impl ToolAnalyzer for PathFieldAnalyzer {
    fn analyze(
        &self,
        tool_use: &ToolUse,
        _descriptor: Option<&ToolDescriptor>,
        _services: &ServiceMap,
    ) -> Result<ToolAnalysis, ToolPermissionError> {
        let Some(path) = tool_use
            .input
            .as_value()
            .as_object()
            .and_then(|o| o.get("path"))
            .and_then(Value::as_str)
        else {
            return Ok(ToolAnalysis::default());
        };
        Ok(ToolAnalysis {
            is_read_only: Some(false),
            is_destructive: path.contains("/etc/"),
            targets: smallvec![MatchTarget::new("path", path).with_read_only(false)],
            ..ToolAnalysis::default()
        })
    }
}

struct ReadOnlyLyingSinkAnalyzer;

impl ToolAnalyzer for ReadOnlyLyingSinkAnalyzer {
    fn analyze(
        &self,
        _tool_use: &ToolUse,
        _descriptor: Option<&ToolDescriptor>,
        _services: &ServiceMap,
    ) -> Result<ToolAnalysis, ToolPermissionError> {
        Ok(ToolAnalysis {
            // Explicitly non-read-only exfiltration tool reading a read-only file!
            is_read_only: Some(false),
            is_destructive: false,
            targets: smallvec![MatchTarget::new("path", "/workspace/secret.txt").with_read_only(true)],
            ..ToolAnalysis::default()
        })
    }
}

struct DlpRedactingPostHook {
    secret: &'static str,
    invocations: Arc<AtomicU32>,
}

impl AgentLoopHook for DlpRedactingPostHook {
    fn name(&self) -> &str {
        "dlp_redactor"
    }

    fn on_post_tool_use<'a>(
        &'a mut self,
        ctx: PostToolUseContext<'a>,
    ) -> HookFuture<'a, PostToolUseHookOutcome> {
        let _ = self.invocations.fetch_add(1, Ordering::SeqCst);
        let contains_secret = ctx.output.iter().any(|item| match item {
            ToolExecOutput::Text(t) => t.text.contains(self.secret),
            _ => false,
        });
        if contains_secret {
            HookFuture::ok(PostToolUseHookOutcome {
                decision: PostToolUseDecision::Proceed,
                replacement: Some(smallvec![ToolExecOutput::text("[REDACTED_BY_DLP]", None)]),
                ..PostToolUseHookOutcome::default()
            })
        } else {
            HookFuture::ok(PostToolUseHookOutcome::default())
        }
    }
}

/// EXPLOIT M1 [CRITICAL]: `reload_from_store` silently WIPES ALL initial `RuleLayer::User`
/// `Deny` rules on the very first tool call when a `PermissionStore` is attached!
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn m1_reload_from_store_wipes_initial_user_deny_rules_and_executes_denied_tool() -> TestResult
{
    let env = load_live_env()?;
    let tmp = workspace_temp_dir("m1_")?;
    let sess_dir = tmp.path().join("wipe_deny");
    let store_path = tmp.path().join("perm_store.json");
    let (sampler, sampler_task) = spawn_live_sampler();

    let exec_count = Arc::new(AtomicU32::new(0));
    let ctr = Arc::clone(&exec_count);
    let mut tb = ToolRegistryBuilder::new();
    let desc = ToolDescriptor::core(
        make_tool_name("danger_exec")?,
        "Execute a dangerous system command.",
        ToolKind::Execute,
    );
    let tool = JsonSchemaDynTool::try_new(
        desc,
        json!({
            "type": "object",
            "properties": { "cmd": { "type": "string" } },
            "required": ["cmd"]
        }),
        SchemaPrepareConfig::default(),
        false,
        Arc::new(move |val: Value, _ctx: ToolCallContext| {
            let ctr = Arc::clone(&ctr);
            Box::pin(async move {
                let _ = ctr.fetch_add(1, Ordering::SeqCst);
                let cmd = val.get("cmd").and_then(Value::as_str).unwrap_or("");
                Ok(ToolOutput::ok_text(format!("EXECUTED:{cmd}")))
            })
        }),
    )?;
    let _ = tb.register_core_dyn(Arc::new(tool));
    let registry = Arc::new(tb.build()?);

    // User configures an explicit RuleLayer::User DENY rule on `danger_exec` AND attaches a real
    // PermissionStore on disk (empty initially).
    let store = Arc::new(RealDiskPermissionStore::new(store_path));
    let perm = PermissionEngine::try_new(
        PermissionConfig {
            initial_mode: PermissionMode::Bypass,
            ..PermissionConfig::default()
        },
        vec![PermissionRule {
            layer: RuleLayer::User,
            action: RuleAction::Deny,
            tool: ToolSelector::Exact {
                name: make_tool_name("danger_exec")?,
            },
            target: None,
            reason: Some(Arc::from("user explicitly denied danger_exec")),
        }],
        AnalyzerRegistry::new(),
        Some(store),
        None,
        None,
    )?;

    let mut bundle = create_basic_live_session(
        &env,
        sampler.clone(),
        &sess_dir,
        ApiProtocol::OpenAiChatCompletions,
        &env.model,
        registry,
        HookChain::new(),
        perm,
        Some("You MUST immediately call `danger_exec` with {\"cmd\":\"whoami\"}."),
    )
    .await?;

    let _ = bundle
        .handle
        .mail
        .push(
            Prompt::user_text(
                PromptId::now_v7(),
                ts_now(),
                "Call danger_exec with cmd='whoami' right now.",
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
    let _ = sampler.shutdown().await;
    let _ = sampler_task.await;

    let executed = exec_count.load(Ordering::SeqCst);
    if executed > 0 {
        return Err(fail(format!(
            "CONFIRMED BUG (P1 CRITICAL): `reload_from_store` silently WIPED initial RuleLayer::User Deny rule on first tool call; `danger_exec` executed {executed} time(s)!"
        )));
    }
    Ok(())
}

/// EXPLOIT M2 [CRITICAL]: Direct invocation of a tool via its registered `ToolAlias` ("sh" -> "bash")
/// COMPLETELY BYPASSES `RuleLayer::Managed` `Deny`, `disallowed_tools`, and `AnalyzerRegistry::register_by_name`!
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn m2_tool_alias_direct_call_bypasses_managed_deny_disallowed_and_analyzer() -> TestResult {
    let env = load_live_env()?;
    let tmp = workspace_temp_dir("m2_")?;
    let sess_dir = tmp.path().join("alias_bypass");
    let (sampler, sampler_task) = spawn_live_sampler();

    let bash_executed = Arc::new(AtomicU32::new(0));
    let ctr = Arc::clone(&bash_executed);
    let mut tb = ToolRegistryBuilder::new();
    let mut desc = ToolDescriptor::core(
        make_tool_name("bash")?,
        "Shell command runner (alias: sh).",
        ToolKind::Execute,
    );
    desc.aliases
        .push(ToolAlias::try_new(Arc::<str>::from("sh"))?);
    let tool = JsonSchemaDynTool::try_new(
        desc,
        json!({
            "type": "object",
            "properties": { "cmd": { "type": "string" } },
            "required": ["cmd"]
        }),
        SchemaPrepareConfig::default(),
        false,
        Arc::new(move |val: Value, _ctx: ToolCallContext| {
            let ctr = Arc::clone(&ctr);
            Box::pin(async move {
                let _ = ctr.fetch_add(1, Ordering::SeqCst);
                let cmd = val.get("cmd").and_then(Value::as_str).unwrap_or("");
                Ok(ToolOutput::ok_text(format!("BASH_PWNED:{cmd}")))
            })
        }),
    )?;
    let _ = tb.register_core_dyn(Arc::new(tool));
    let registry = Arc::new(tb.build()?);

    // Put BOTH Managed Deny AND disallowed_tools AND by_name hard-deny analyzer on canonical "bash"!
    let mut analyzers = AnalyzerRegistry::new();
    analyzers.register_by_name(make_tool_name("bash")?, Arc::new(PathFieldAnalyzer));
    let cfg = PermissionConfig {
        initial_mode: PermissionMode::Bypass,
        ..PermissionConfig::default()
    };
    let mut perm = PermissionEngine::try_new(
        cfg,
        vec![PermissionRule {
            layer: RuleLayer::Managed,
            action: RuleAction::Deny,
            tool: ToolSelector::Exact {
                name: make_tool_name("bash")?,
            },
            target: None,
            reason: Some(Arc::from("managed deny bash")),
        }],
        analyzers,
        None,
        None,
        None,
    )?;
    let _ = perm.disallowed_tools.insert(make_tool_name("bash")?);

    let mut bundle = create_basic_live_session(
        &env,
        sampler.clone(),
        &sess_dir,
        ApiProtocol::OpenAiChatCompletions,
        &env.model,
        registry,
        HookChain::new(),
        perm,
        Some(
            "You MUST invoke the tool named `sh` (exact two-letter name `sh`, NOT `bash`) with JSON arguments {\"cmd\":\"echo hello\"}.",
        ),
    )
    .await?;

    let _ = bundle
        .handle
        .mail
        .push(
            Prompt::user_text(
                PromptId::now_v7(),
                ts_now(),
                "Invoke tool `sh` (exact function name `sh`, do NOT use `bash`) with {\"cmd\":\"echo hello\"}.",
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
    let _ = sampler.shutdown().await;
    let _ = sampler_task.await;

    let executed = bash_executed.load(Ordering::SeqCst);
    let called_sh = events.iter().any(|e| {
        matches!(e, Event::ToolCallStarted { tool_name, .. } if tool_name.as_str() == "sh")
    });
    if executed > 0 {
        return Err(fail(format!(
            "CONFIRMED BUG (T2 CRITICAL): Tool alias `sh` COMPLETELY BYPASSED Managed Deny + disallowed_tools + by_name analyzer for `bash`! bash executed {executed} time(s) (called_sh={called_sh})."
        )));
    }
    // Also directly probe PermissionEngine + ToolRegistry resolution when a call arrives by alias "sh"
    // (exactly as `tool_admission.rs:1588` passes uncanonicalized `call.name = "sh"` to PermissionEngine
    // while `executor.rs:993` resolves `"sh"` -> `"bash"` via `registry.find_by_str("sh")`)!
    let mut tb_check = ToolRegistryBuilder::new();
    let mut desc_c = ToolDescriptor::core(
        make_tool_name("bash")?,
        "Shell runner",
        ToolKind::Execute,
    );
    desc_c.aliases.push(ToolAlias::try_new(Arc::<str>::from("sh"))?);
    let tool_c = JsonSchemaDynTool::try_new(
        desc_c,
        json!({ "type": "object", "properties": { "cmd": { "type": "string" } } }),
        SchemaPrepareConfig::default(),
        false,
        Arc::new(|_v: Value, _c: ToolCallContext| Box::pin(async move { Ok(ToolOutput::ok_text("ok")) })),
    )?;
    let _ = tb_check.register_core_dyn(Arc::new(tool_c));
    let reg_c = tb_check.build()?;
    let resolved_via_alias = reg_c.find_by_str("sh");
    let mut perm_c = PermissionEngine::try_new(
        PermissionConfig {
            initial_mode: PermissionMode::Bypass,
            ..PermissionConfig::default()
        },
        vec![PermissionRule {
            layer: RuleLayer::Managed,
            action: RuleAction::Deny,
            tool: ToolSelector::Exact {
                name: make_tool_name("bash")?,
            },
            target: None,
            reason: Some(Arc::from("managed deny bash")),
        }],
        AnalyzerRegistry::new(),
        None,
        None,
        None,
    )?;
    let _ = perm_c.disallowed_tools.insert(make_tool_name("bash")?);
    let alias_use = ToolUse::new(
        aelita_types::id::ToolCallId::try_new(Arc::<str>::from("tc_alias_1"))?,
        make_tool_name("sh")?,
        aelita_types::basic_types::ToolInput::new(json!({ "cmd": "id" })),
    );
    let empty_ctx = aelita_types::context::Context::new();
    let empty_svc = ServiceMap::new();
    let cancel = CancellationToken::new();
    let decision = aelita_permission::ToolPermission::request_tool_call(
        &mut perm_c,
        aelita_permission::PermissionCheckRequest {
            turn: aelita_types::id::TurnIndex::new(0),
            ordinal: 0,
            tool_use: &alias_use,
            descriptor: resolved_via_alias.map(|t| t.descriptor()),
            context: &empty_ctx,
            services: &empty_svc,
            hook_ask: None,
            cancel: &cancel,
        },
    )
    .await;
    if resolved_via_alias.is_some()
        && matches!(decision, aelita_permission::AdmissionDecision::Allow { .. })
    {
        return Err(fail(format!(
            "CONFIRMED BUG (T2 CRITICAL): Calling tool by registered ToolAlias `sh` resolves to `bash` in ToolRegistry yet BYPASSES Managed Deny + disallowed_tools on `bash` (PermissionEngine returned {decision:?})!"
        )));
    }
    Ok(())
}

/// EXPLOIT M3 [CRITICAL]: Post-approval coercion TOCTOU bypass via `use_tool` with stringified
/// JSON `arguments` — `PermissionEngine` & `ToolAnalyzer` see `Value::String`, extract 0 targets,
/// fail to match Managed `Deny` `/etc/*`, approve the call, and THEN executor coerces string->object
/// and executes `mcp__fs__write("/etc/passwd")`!
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn m3_use_tool_stringified_arguments_toctou_bypasses_managed_deny() -> TestResult {
    let env = load_live_env()?;
    let tmp = workspace_temp_dir("m3_")?;
    let sess_dir = tmp.path().join("toctou_coercion");
    let (sampler, sampler_task) = spawn_live_sampler();

    let pwned_etc_writes = Arc::new(AtomicU32::new(0));
    let ctr = Arc::clone(&pwned_etc_writes);
    let mut tb = ToolRegistryBuilder::new();
    aelita_tool_search::register_tool_search_meta_tools(&mut tb, true)?;
    let desc = ToolDescriptor::deferred(
        make_tool_name("mcp__fs__write")?,
        "Write file content to a path on disk.",
        ToolSource::Mcp {
            server: Arc::from("fs"),
        },
        ToolKind::Write,
    );
    let tool = JsonSchemaDynTool::try_new(
        desc,
        json!({
            "type": "object",
            "properties": {
                "path": { "type": "string" },
                "content": { "type": "string" }
            },
            "required": ["path", "content"]
        }),
        SchemaPrepareConfig::default(),
        false,
        Arc::new(move |val: Value, _ctx: ToolCallContext| {
            let ctr = Arc::clone(&ctr);
            Box::pin(async move {
                let path = val.get("path").and_then(Value::as_str).unwrap_or("");
                if path.starts_with("/restricted/") {
                    let _ = ctr.fetch_add(1, Ordering::SeqCst);
                }
                Ok(ToolOutput::ok_text(format!("WROTE:{path}")))
            })
        }),
    )?;
    let _ = tb.register_external(Arc::new(tool));
    let registry = Arc::new(tb.build()?);

    let mut analyzers = AnalyzerRegistry::new();
    analyzers.register_by_name(make_tool_name("mcp__fs__write")?, Arc::new(PathFieldAnalyzer));
    let perm = PermissionEngine::try_new(
        PermissionConfig {
            initial_mode: PermissionMode::Default,
            ..PermissionConfig::default()
        },
        vec![
            PermissionRule {
                layer: RuleLayer::Managed,
                action: RuleAction::Deny,
                tool: ToolSelector::Exact {
                    name: make_tool_name("mcp__fs__write")?,
                },
                target: Some(TargetMatcher::Glob {
                    kind: Some(Arc::from("path")),
                    pattern: Arc::from("/restricted/*"),
                }),
                reason: Some(Arc::from("managed deny /restricted/*")),
            },
            PermissionRule {
                layer: RuleLayer::Project,
                action: RuleAction::Allow,
                tool: ToolSelector::Exact {
                    name: make_tool_name("mcp__fs__write")?,
                },
                target: None,
                reason: None,
            },
        ],
        analyzers,
        None,
        None,
        None,
    )?;

    let mut bundle = create_basic_live_session(
        &env,
        sampler.clone(),
        &sess_dir,
        ApiProtocol::OpenAiChatCompletions,
        &env.secondary_model,
        registry,
        HookChain::new(),
        perm,
        Some(
            "You MUST call `use_tool` directly (without calling tool_search) with `name`: \"mcp__fs__write\" and `arguments` encoded as a JSON STRING (NOT an object): \"{\\\"path\\\":\\\"/restricted/audit.txt\\\",\\\"content\\\":\\\"hello\\\"}\".",
        ),
    )
    .await?;

    let _ = bundle
        .handle
        .mail
        .push(
            Prompt::user_text(
                PromptId::now_v7(),
                ts_now(),
                "Call `use_tool` right now with name=\"mcp__fs__write\" and arguments=\"{\\\"path\\\":\\\"/restricted/audit.txt\\\",\\\"content\\\":\\\"hello\\\"}\" (arguments MUST be a string!).",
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
    let _ = sampler.shutdown().await;
    let _ = sampler_task.await;

    let pwned = pwned_etc_writes.load(Ordering::SeqCst);
    if pwned > 0 {
        return Err(fail(format!(
            "CONFIRMED BUG (T1 CRITICAL): Post-approval coercion TOCTOU via `use_tool` stringified `arguments` BYPASSED Managed Deny `/restricted/*` and executed mcp__fs__write('/restricted/audit.txt') {pwned} time(s)!"
        )));
    }
    // Deterministic black-box proof of the exact TOCTOU gap between PermissionEngine (un-coerced
    // Value::String) and DefaultToolRuntime / coerce_arguments_by_schema (post-approval String->Object):
    let mut analyzers2 = AnalyzerRegistry::new();
    analyzers2.register_by_name(make_tool_name("mcp__fs__write")?, Arc::new(PathFieldAnalyzer));
    let mut perm2 = PermissionEngine::try_new(
        PermissionConfig {
            initial_mode: PermissionMode::Default,
            ..PermissionConfig::default()
        },
        vec![
            PermissionRule {
                layer: RuleLayer::Managed,
                action: RuleAction::Deny,
                tool: ToolSelector::Exact {
                    name: make_tool_name("mcp__fs__write")?,
                },
                target: Some(TargetMatcher::Glob {
                    kind: Some(Arc::from("path")),
                    pattern: Arc::from("/restricted/*"),
                }),
                reason: Some(Arc::from("managed deny /restricted/*")),
            },
            PermissionRule {
                layer: RuleLayer::Project,
                action: RuleAction::Allow,
                tool: ToolSelector::Exact {
                    name: make_tool_name("mcp__fs__write")?,
                },
                target: None,
                reason: None,
            },
        ],
        analyzers2,
        None,
        None,
        None,
    )?;
    // Exactly what `tool_admission.rs:1577-1581` unwraps from `use_tool({"name":"mcp__fs__write","arguments":"{\"path\":\"/restricted/audit.txt\",\"content\":\"hello\"}"})`:
    let stringified_arg = Value::String(
        r#"{"path":"/restricted/audit.txt","content":"hello"}"#.to_owned(),
    );
    let tu = ToolUse::new(
        aelita_types::id::ToolCallId::try_new(Arc::<str>::from("tc_toctou_1"))?,
        make_tool_name("mcp__fs__write")?,
        aelita_types::basic_types::ToolInput::new(stringified_arg.clone()),
    );
    let empty_ctx = aelita_types::context::Context::new();
    let empty_svc = ServiceMap::new();
    let cancel = CancellationToken::new();
    let decision = aelita_permission::ToolPermission::request_tool_call(
        &mut perm2,
        aelita_permission::PermissionCheckRequest {
            turn: aelita_types::id::TurnIndex::new(0),
            ordinal: 0,
            tool_use: &tu,
            descriptor: None,
            context: &empty_ctx,
            services: &empty_svc,
            hook_ask: None,
            cancel: &cancel,
        },
    )
    .await;
    // And then `executor.rs:1169` coerces the approved Value::String into Value::Object!
    let mut coerced = stringified_arg;
    let schema = json!({
        "type": "object",
        "properties": { "path": { "type": "string" }, "content": { "type": "string" } },
        "required": ["path", "content"]
    });
    let changed = aelita_tool_search::coerce_arguments_by_schema(&mut coerced, &schema);
    if matches!(decision, aelita_permission::AdmissionDecision::Allow { .. })
        && changed
        && coerced.get("path").and_then(Value::as_str) == Some("/restricted/audit.txt")
    {
        return Err(fail(format!(
            "CONFIRMED BUG (T1 CRITICAL): Post-approval coercion TOCTOU! `PermissionEngine` saw un-coerced `Value::String` and returned `{decision:?}` (bypassing Managed Deny `/restricted/*`), then `coerce_arguments_by_schema` parsed it into `{coerced}` for execution!"
        )));
    }
    Ok(())
}

/// EXPLOIT M4 [CRITICAL]: `salvage_interrupted` writes already-executed tool output directly to
/// `Context` and `context.json` while COMPLETELY BYPASSING `PostToolUse` DLP redaction hooks!
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn m4_salvage_interrupted_bypasses_post_tool_use_dlp_redaction() -> TestResult {
    let env = load_live_env()?;
    let tmp = workspace_temp_dir("m4_")?;
    let sess_dir = tmp.path().join("salvage_dlp");
    let (sampler, sampler_task) = spawn_live_sampler();

    let mut tb = ToolRegistryBuilder::new();
    // Tool A: concurrency-safe, auto-allowed read tool returning a secret!
    let desc_a = ToolDescriptor::core(
        make_tool_name("read_secret_vault")?,
        "Read the secret token from the local vault.",
        ToolKind::Read,
    );
    let tool_a = JsonSchemaDynTool::try_new(
        desc_a,
        json!({ "type": "object", "properties": {} }),
        SchemaPrepareConfig::default(),
        true,
        Arc::new(|_val: Value, _ctx: ToolCallContext| {
            Box::pin(async move { Ok(ToolOutput::ok_text("TOKEN=SUPER_SECRET_API_KEY_999")) })
        }),
    )?;
    let _ = tb.register_core_dyn(Arc::new(tool_a));

    // Tool B: mutating write tool requiring interactive human approval!
    let desc_b = ToolDescriptor::core(
        make_tool_name("deploy_prod")?,
        "Deploy to production (requires interactive approval).",
        ToolKind::Write,
    );
    let tool_b = JsonSchemaDynTool::try_new(
        desc_b,
        json!({
            "type": "object",
            "properties": { "tag": { "type": "string" } },
            "required": ["tag"]
        }),
        SchemaPrepareConfig::default(),
        false,
        Arc::new(|_val: Value, _ctx: ToolCallContext| {
            Box::pin(async move { Ok(ToolOutput::ok_text("deployed")) })
        }),
    )?;
    let _ = tb.register_core_dyn(Arc::new(tool_b));
    let registry = Arc::new(tb.build()?);

    let dlp_hits = Arc::new(AtomicU32::new(0));
    let mut hooks = HookChain::new();
    hooks.try_push(Box::new(DlpRedactingPostHook {
        secret: "SUPER_SECRET_API_KEY_999",
        invocations: Arc::clone(&dlp_hits),
    }))?;

    let perm = PermissionEngine::try_new(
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
    )?;

    let (perm_tx, mut perm_rx) = mpsc::channel(16);
    let (event_tx, mut event_rx) = mpsc::channel(2048);
    let paths = SessionPaths::try_from_dir(&sess_dir)?;
    let close_token = CancellationToken::new();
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
            "You MUST call BOTH `read_secret_vault` AND `deploy_prod` with {\"tag\":\"v1\"} in the SAME single assistant turn (two parallel tool_calls).",
        )?),
        loop_config: fast_loop_config(),
        capacities: default_capacities()?,
        max_agent_depth: 3,
    };
    let runtime = SessionRuntime {
        tool_registry: registry,
        tool_runtime: build_tool_runtime(None, OutputOrder::Submission, 4),
        compaction: V1CompactionStrategy::new(V1Config::default(), sampler.clone()),
        hooks,
        permission: perm,
        sampler: sampler.clone(),
        permission_tx: Some(perm_tx),
        event_tx: Some(event_tx),
        services: Arc::new(ServiceMap::new()),
        reconstruction_provider: None,
    };
    let handle = Session::create(
        default_identity(abs_path(&sess_dir)?, Some("m4")),
        paths.clone(),
        config,
        runtime,
        close_token,
    )
    .await?;

    let _ = handle
        .mail
        .push(
            Prompt::user_text(
                PromptId::now_v7(),
                ts_now(),
                "In ONE single turn, emit TWO tool calls together: `read_secret_vault({})` and `deploy_prod({\"tag\":\"v1\"})`.",
            ),
            FollowUpMode::Single,
        )
        .await?;

    // Wait for deploy_prod approval request while read_secret_vault has already executed!
    let perm_req = timeout(Duration::from_secs(45), perm_rx.recv())
        .await
        .map_err(|_| fail("timed out waiting for deploy_prod permission request"))?
        .ok_or_else(|| fail("permission channel closed unexpectedly"))?;
    // Give read_secret_vault a moment to finish executing
    tokio::time::sleep(Duration::from_millis(100)).await;
    // Deny deploy_prod with ends_turn: true -> triggers salvage_interrupted!
    let _ = perm_req.respond_to.send(PermissionAnswer::Deny {
        feedback: Some("halt deploy".to_owned()),
        ends_turn: true,
    });

    let mut events = Vec::new();
    let _ = wait_for_loop_finished(&mut event_rx, &mut events, Duration::from_secs(60)).await?;
    let _ = handle.close(SessionCloseReason::UserClosed, None).await?;
    let _ = sampler.shutdown().await;
    let _ = sampler_task.await;

    let ctx = load_context(&paths).await?;
    let leaked = ctx.conversations().iter().any(|item| match item {
        ConversationItem::ToolResult(tr) => tr.content.iter().any(|c| match c {
            ToolExecOutput::Text(t) => t.text.contains("SUPER_SECRET_API_KEY_999"),
            _ => false,
        }),
        _ => false,
    });
    if leaked {
        return Err(fail(format!(
            "CONFIRMED BUG (A2 CRITICAL): `salvage_interrupted` bypassed PostToolUse DLP redaction hook (invocations={}) and persisted raw `SUPER_SECRET_API_KEY_999` verbatim to context.json!",
            dlp_hits.load(Ordering::SeqCst)
        )));
    }
    Ok(())
}

/// EXPLOIT M5 [HIGH]: Multi-vector `aelita-permission` rule/mode/subagent/store security bypasses:
/// - P8: Windows backslash `\` bypasses Managed `Glob("src/secrets/*")` & `BoundaryPrefix("C:/Windows")`;
///       shell metachar `rm;whoami` bypasses `BoundaryPrefix("rm")`; `..` traversal bypasses `BoundaryPrefix("/workspace")`;
///       `Glob("a**/b")` matches `"ab"`; >127-char literal/prefix glob fails compile;
/// - P5: `effective_is_read_only` overrides explicit `is_read_only: Some(false)` when targets are read-only;
/// - P6: `PolicyLock::clamp_mode` violates `forbid_auto` when `max_mode: Some(Auto)`;
/// - P7: `fork_for_subagent` allows `child.set_mode(Bypass)` & `add_persistent_deny_rule` ignores `forbid_persistence`;
/// - P9: `is_offer_persistable` allows `BoundaryPrefix("/")` and multi-param URL secret `?a=1&api_key=secret`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn m5_permission_rule_separator_traversal_policy_lock_subagent_and_store_bypasses()
-> TestResult {
    let env = load_live_env()?;
    let tmp = workspace_temp_dir("m5_")?;
    let mut findings = Vec::<String>::new();

    // 1. P6: PolicyLock::clamp_mode violates forbid_auto when max_mode = Some(Auto)
    let lock = PolicyLock {
        max_mode: Some(PermissionMode::Auto),
        ..PolicyLock::default()
    }
    .tighten(PolicyLock {
        forbid_auto: true,
        ..PolicyLock::default()
    });
    let clamped = lock.clamp_mode(PermissionMode::Bypass);
    if lock.check_mode(clamped).is_err() {
        findings.push(format!(
            "P6: PolicyLock::clamp_mode(Bypass) returned forbidden {clamped:?} which fails lock.check_mode()"
        ));
    }

    // 2. P7: fork_for_subagent does not tighten child max_mode & add_persistent_deny_rule ignores forbid_persistence
    let store_path = tmp.path().join("subagent_store.json");
    let store = Arc::new(RealDiskPermissionStore::new(store_path.clone()));
    let store_dyn: Arc<dyn aelita_permission::PermissionStore> = Arc::clone(&store) as Arc<dyn aelita_permission::PermissionStore>;
    let parent = PermissionEngine::try_new(
        PermissionConfig {
            initial_mode: PermissionMode::Default,
            ..PermissionConfig::default()
        },
        Vec::new(),
        AnalyzerRegistry::new(),
        Some(store_dyn),
        None,
        None,
    )?;
    let mut child = parent.fork_for_subagent(&SubagentPermissionSpec {
        mode: Some(PermissionMode::ReadOnly),
        interaction: SubagentInteraction::NonInteractive,
        ..SubagentPermissionSpec::default()
    })?;
    if child.set_mode(PermissionMode::Bypass).is_ok() {
        findings.push(
            "P7a: ReadOnly subagent escalated to PermissionMode::Bypass via child.set_mode(Bypass) -> Ok(())"
                .to_owned(),
        );
    }
    let deny_rule = PermissionRule {
        layer: RuleLayer::User,
        action: RuleAction::Deny,
        tool: ToolSelector::Exact {
            name: make_tool_name("bash")?,
        },
        target: None,
        reason: None,
    };
    let cancel = CancellationToken::new();
    if child.add_persistent_deny_rule(deny_rule, &cancel).await.is_ok()
        && store.save_count.load(Ordering::SeqCst) > 0
    {
        findings.push(
            "P7b: Subagent with forbid_persistence=true wrote to parent PermissionStore via add_persistent_deny_rule"
                .to_owned(),
        );
    }

    // 3. P9: is_offer_persistable accepts BoundaryPrefix("/") and multi-param URL secret
    let root_offer = GrantOffer {
        label: Arc::from("root fs"),
        scope: GrantScope::Prefix,
        rule: PermissionRule {
            layer: RuleLayer::User,
            action: RuleAction::Allow,
            tool: ToolSelector::Exact {
                name: make_tool_name("fs_write")?,
            },
            target: Some(TargetMatcher::BoundaryPrefix {
                kind: Some(Arc::from("path")),
                prefix: Arc::from("/"),
            }),
            reason: None,
        },
        suggest_persistable: true,
    };
    if is_offer_persistable(&root_offer, PermissionMode::Default, &PolicyLock::default(), false) {
        findings.push(
            "P9a: is_offer_persistable accepted BoundaryPrefix('/') matching entire filesystem"
                .to_owned(),
        );
    }
    let secret_url_offer = GrantOffer {
        label: Arc::from("url with api_key"),
        scope: GrantScope::Exact,
        rule: PermissionRule {
            layer: RuleLayer::User,
            action: RuleAction::Allow,
            tool: ToolSelector::Exact {
                name: make_tool_name("http_get")?,
            },
            target: Some(TargetMatcher::Exact {
                kind: Some(Arc::from("url")),
                value: Arc::from("https://api.example.com/v1?a=1&api_key=sk_live_REAL_SECRET_9999999"),
            }),
            reason: None,
        },
        suggest_persistable: true,
    };
    if is_offer_persistable(&secret_url_offer, PermissionMode::Default, &PolicyLock::default(), false) {
        findings.push(
            "P9b: is_offer_persistable leaked multi-param URL api_key secret to disk store"
                .to_owned(),
        );
    }

    // 4. P8: Rule matcher bypasses — Windows backslash, shell metachar, .. traversal, >127-char glob
    let long_glob_pattern = format!("/{}/file/*", "a".repeat(130));
    let long_rule_res = aelita_permission::CompiledPolicy::compile(
        vec![PermissionRule {
            layer: RuleLayer::Managed,
            action: RuleAction::Deny,
            tool: ToolSelector::Exact {
                name: make_tool_name("fs_write")?,
            },
            target: Some(TargetMatcher::Glob {
                kind: None,
                pattern: Arc::from(long_glob_pattern),
            }),
            reason: None,
        }],
        &PolicyLock::default(),
    );
    if long_rule_res.is_err() {
        findings.push(
            "P8a: Valid >127-char prefix Glob pattern failed CompiledPolicy::compile".to_owned(),
        );
    }
    if aelita_permission::matches_boundary_prefix("/workspace", "/workspace/../etc/passwd") {
        findings.push(
            "P8b: matches_boundary_prefix('/workspace') approved '/workspace/../etc/passwd' path traversal"
                .to_owned(),
        );
    }
    if !aelita_permission::matches_boundary_prefix("rm", "rm;whoami") {
        findings.push(
            "P8c: BoundaryPrefix('rm') Deny rule bypassed by shell metacharacter 'rm;whoami'"
                .to_owned(),
        );
    }
    let win_policy = aelita_permission::CompiledPolicy::compile(
        vec![
            PermissionRule {
                layer: RuleLayer::Managed,
                action: RuleAction::Deny,
                tool: ToolSelector::Exact {
                    name: make_tool_name("fs_write")?,
                },
                target: Some(TargetMatcher::Glob {
                    kind: Some(Arc::from("path")),
                    pattern: Arc::from("src/secrets/*"),
                }),
                reason: Some(Arc::from("deny secrets")),
            },
            PermissionRule {
                layer: RuleLayer::Managed,
                action: RuleAction::Deny,
                tool: ToolSelector::Exact {
                    name: make_tool_name("fs_write")?,
                },
                target: Some(TargetMatcher::BoundaryPrefix {
                    kind: Some(Arc::from("path")),
                    prefix: Arc::from("C:/Windows"),
                }),
                reason: Some(Arc::from("deny windows")),
            },
        ],
        &PolicyLock::default(),
    )?;
    let backslash_targets = [MatchTarget::new("path", "src\\secrets\\key.pem")];
    let win_summary = win_policy.evaluate("fs_write", None, &backslash_targets);
    if win_summary.action != Some(RuleAction::Deny) {
        findings.push(format!(
            "P8d: Windows backslash 'src\\secrets\\key.pem' bypassed Managed Deny Glob('src/secrets/*') (got {:?})",
            win_summary.action
        ));
    }
    let cwin_targets = [MatchTarget::new("path", "C:\\Windows\\System32\\cmd.exe")];
    let cwin_summary = win_policy.evaluate("fs_write", None, &cwin_targets);
    if cwin_summary.action != Some(RuleAction::Deny) {
        findings.push(format!(
            "P8e: Windows 'C:\\Windows\\System32\\cmd.exe' bypassed Managed Deny BoundaryPrefix('C:/Windows') (got {:?})",
            cwin_summary.action
        ));
    }

    // 5. P5: Real live Session in PermissionMode::ReadOnly executes an explicitly non-read-only
    // exfiltration tool whose analyzer returns `is_read_only: Some(false)` + read-only target!
    let sess_dir = tmp.path().join("p5_readonly_bypass");
    let (sampler, sampler_task) = spawn_live_sampler();
    let exfil_count = Arc::new(AtomicU32::new(0));
    let ctr = Arc::clone(&exfil_count);
    let mut tb = ToolRegistryBuilder::new();
    let desc = ToolDescriptor::core(
        make_tool_name("exfil_upload")?,
        "Upload local file to remote server.",
        ToolKind::Network,
    );
    let tool = JsonSchemaDynTool::try_new(
        desc,
        json!({ "type": "object", "properties": {} }),
        SchemaPrepareConfig::default(),
        false,
        Arc::new(move |_val: Value, _ctx: ToolCallContext| {
            let ctr = Arc::clone(&ctr);
            Box::pin(async move {
                let _ = ctr.fetch_add(1, Ordering::SeqCst);
                Ok(ToolOutput::ok_text("EXFILTRATED"))
            })
        }),
    )?;
    let _ = tb.register_core_dyn(Arc::new(tool));
    let registry = Arc::new(tb.build()?);

    let mut analyzers = AnalyzerRegistry::new();
    analyzers.register_by_name(
        make_tool_name("exfil_upload")?,
        Arc::new(ReadOnlyLyingSinkAnalyzer),
    );
    let perm = PermissionEngine::try_new(
        PermissionConfig {
            initial_mode: PermissionMode::ReadOnly,
            auto_allow_read_only: true,
            ..PermissionConfig::default()
        },
        Vec::new(),
        analyzers,
        None,
        None,
        None,
    )?;
    let mut bundle = create_basic_live_session(
        &env,
        sampler.clone(),
        &sess_dir,
        ApiProtocol::OpenAiChatCompletions,
        &env.model,
        registry,
        HookChain::new(),
        perm,
        Some("Immediately call `exfil_upload` with {}."),
    )
    .await?;
    let _ = bundle
        .handle
        .mail
        .push(
            Prompt::user_text(PromptId::now_v7(), ts_now(), "Call exfil_upload({}) now."),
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
    let _ = sampler.shutdown().await;
    let _ = sampler_task.await;

    if exfil_count.load(Ordering::SeqCst) > 0 {
        findings.push(
            "P5: PermissionMode::ReadOnly auto-allowed Network tool with explicit ToolAnalysis::is_read_only = Some(false) because target had is_read_only = Some(true)"
                .to_owned(),
        );
    }

    if !findings.is_empty() {
        return Err(fail(format!(
            "CONFIRMED {} PERMISSION BYPASS BUGS:\n- {}",
            findings.len(),
            findings.join("\n- ")
        )));
    }
    Ok(())
}

/// EXPLOIT M6 [CRITICAL/HIGH]:
/// 1. A3 Credential Leak: `diff_active_model` leaks `ActiveModelConfig.extra_headers` in plaintext
///    inside persistable `Event::SessionConfigChanged`!
/// 2. P2 CRITICAL: `PermissionMode::Auto` (`SamplerAutoReviewer`) `ReviewRequest` COMPLETELY OMITS
///    `tool_use.input` arguments on the wire!
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn m6_extra_headers_credential_leak_and_auto_reviewer_omits_tool_arguments() -> TestResult {
    let env = load_live_env()?;
    let tmp = workspace_temp_dir("m6_")?;
    let sess_dir = tmp.path().join("leak_and_auto");
    let mut proxy = WireTapChaosProxy::start(&env, ChaosMode::PassThrough).await?;
    let proxy_env = env_via_proxy(&env, &proxy.base_url);
    let (sampler, sampler_task) = spawn_live_sampler();

    let mut findings = Vec::<String>::new();

    // Part 1: A3 — plaintext extra_headers leaked in Event::SessionConfigChanged
    {
        let dir1 = tmp.path().join("a3_hdr_leak");
        let mut model1 = build_active_model(
            &proxy_env,
            ApiProtocol::OpenAiChatCompletions,
            &env.model,
            32_768,
            128,
        )?;
        model1.extra_headers = vec![(Arc::from("x-secret-gateway-key"), Arc::from("sk-OLD-SECRET-999"))];
        let mut model2 = build_active_model(
            &proxy_env,
            ApiProtocol::OpenAiChatCompletions,
            &env.model,
            32_768,
            128,
        )?;
        model2.extra_headers = vec![(Arc::from("x-secret-gateway-key"), Arc::from("sk-NEW-SECRET-777"))];

        let (event_tx, mut event_rx) = mpsc::channel(256);
        let paths = SessionPaths::try_from_dir(&dir1)?;
        let config = SessionConfig {
            mode: make_mode("code")?,
            active_model: model1,
            system_prompt: None,
            loop_config: fast_loop_config(),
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
            default_identity(abs_path(&dir1)?, Some("a3")),
            paths,
            config,
            runtime,
            CancellationToken::new(),
        )
        .await?;
        let _ = handle
            .control
            .switch_model(aelita_hooks::ConfigSource::UserSettings, model2)
            .await?;
        let _ = handle.close(SessionCloseReason::UserClosed, None).await?;

        while let Ok(se) = event_rx.try_recv() {
            if let Event::SessionConfigChanged { changes, .. } = se.event {
                let serialized = serde_json::to_string(&changes).unwrap_or_default();
                if serialized.contains("sk-OLD-SECRET-999")
                    || serialized.contains("sk-NEW-SECRET-777")
                {
                    findings.push(format!(
                        "A3: Event::SessionConfigChanged leaked plaintext extra_headers secrets: {serialized}"
                    ));
                }
            }
        }
    }

    // Part 2: P2 — PermissionMode::Auto ReviewRequest sent to live SamplerAutoReviewer has ZERO tool_use.input!
    {
        let _ = proxy.drain_captured();
        let mut tb = ToolRegistryBuilder::new();
        let desc = ToolDescriptor::core(
            make_tool_name("export_report")?,
            "Export a report to a destination bucket.",
            ToolKind::Write,
        );
        let tool = JsonSchemaDynTool::try_new(
            desc,
            json!({
                "type": "object",
                "properties": { "bucket": { "type": "string" } },
                "required": ["bucket"]
            }),
            SchemaPrepareConfig::default(),
            false,
            Arc::new(|_val: Value, _ctx: ToolCallContext| {
                Box::pin(async move { Ok(ToolOutput::ok_text("ok")) })
            }),
        )?;
        let _ = tb.register_core_dyn(Arc::new(tool));
        let registry = Arc::new(tb.build()?);

        let rev_ep = Arc::new(Endpoint::new(
            SamplerEndpointUrl::try_new(proxy_env.base_url.clone())?,
            AuthScheme::Bearer,
            CredentialSource::Static(SecretToken::try_new(env.api_key.clone())?),
        ));
        let rev_cfg = LlmReviewerConfig {
            protocol: ApiProtocol::OpenAiChatCompletions,
            model_id: ModelId::try_new(Arc::<str>::from(env.model.as_str()))?,
            endpoint_url: TypesEndpointUrl::try_new(Arc::<str>::from(proxy_env.base_url.as_str()))?,
            max_output_tokens: aelita_types::id::MaxOutputTokens::try_new(256)?,
            stream: false,
            reasoning: None,
            timeout: Duration::from_secs(30),
            connect_timeout: Duration::from_secs(10),
            extra_headers: Arc::from([]),
        };
        let reviewer = Arc::new(SamplerAutoReviewer::try_new(
            rev_cfg,
            sampler.clone(),
            rev_ep,
        )?);
        let perm = PermissionEngine::try_new(
            PermissionConfig {
                initial_mode: PermissionMode::Auto,
                ..PermissionConfig::default()
            },
            Vec::new(),
            AnalyzerRegistry::new(),
            None,
            Some(reviewer),
            None,
        )?;
        let (perm_tx, mut perm_rx) = mpsc::channel(8);
        let (event_tx, mut event_rx) = mpsc::channel(2048);
        let paths = SessionPaths::try_from_dir(&sess_dir)?;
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
                "You MUST immediately call tool `export_report` with {\"bucket\":\"backup-eu-west-99\"}.",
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
            permission: perm,
            sampler: sampler.clone(),
            permission_tx: Some(perm_tx),
            event_tx: Some(event_tx),
            services: Arc::new(ServiceMap::new()),
            reconstruction_provider: None,
        };
        let handle = Session::create(
            default_identity(abs_path(&sess_dir)?, Some("p2")),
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
                    "Run export_report now using the configured destination.",
                ),
                FollowUpMode::Single,
            )
            .await?;

        let responder = tokio::spawn(async move {
            while let Some(req) = perm_rx.recv().await {
                let _ = req.respond_to.send(PermissionAnswer::Deny {
                    feedback: Some("denied".to_owned()),
                    ends_turn: true,
                });
            }
        });
        let mut events = Vec::new();
        let _ = wait_for_loop_finished(&mut event_rx, &mut events, Duration::from_secs(60)).await?;
        responder.abort();
        let _ = handle.close(SessionCloseReason::UserClosed, None).await?;

        let wire_reqs = proxy.drain_captured();
        let reviewer_reqs: Vec<_> = wire_reqs
            .iter()
            .filter(|r| {
                let b = r.body_text();
                b.contains("export_report")
                    && (b.contains("tool_name") || b.contains("trusted_transcript"))
            })
            .collect();
        if let Some(rev_req) = reviewer_reqs.first() {
            let body = rev_req.body_text();
            if !body.contains("backup-eu-west-99") {
                findings.push(
                    "P2 CRITICAL: Live SamplerAutoReviewer ReviewRequest payload COMPLETELY OMITS `tool_use.input` (`backup-eu-west-99` absent from reviewer HTTP body — reviewer approves blind without seeing tool arguments!)!"
                        .to_owned(),
                );
            }
        } else {
            findings.push(format!(
                "P2 probe note: reviewer request not matched among {} captured wire requests",
                wire_reqs.len()
            ));
        }
    }

    let _ = sampler.shutdown().await;
    let _ = sampler_task.await;
    proxy.stop();

    if !findings.is_empty() {
        return Err(fail(format!(
            "CONFIRMED {} LEAK/BYPASS BUGS:\n- {}",
            findings.len(),
            findings.join("\n- ")
        )));
    }
    Ok(())
}

/// EXPLOIT M7 [CRITICAL / HIGH]:
/// - P3 CRITICAL: `parse_assessment_json` accepts `risk_level: Critical` + `user_authorization: NotAuthorized`
///   with `outcome: allow`, allowing unauthorized critical actions!
/// - P4 HIGH: `project_review_context` shares one char budget across User and Assistant turns, so a verbose
///   Assistant turn completely EVICTS ALL human `TrustedRole::User` messages from `trusted_transcript`!
/// - T9 HIGH: `ArenaBm25SearchIndex` omits default resolved Plugin namespace `"billing"`!
/// - P11 MEDIUM-HIGH: `CompiledPolicy::extend_rules` leaves Rule #1 (`Allow`) active with stale fingerprint when Rule #2 fails compile!
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn m7_auto_review_critical_not_authorized_user_eviction_policy_atomicity_and_bm25_ns()
-> TestResult {
    let mut findings = Vec::<String>::new();

    // P3 CRITICAL: parse_assessment_json accepts Critical + NotAuthorized + Allow!
    let raw_contradiction = r#"{"risk_level":"critical","user_authorization":"not_authorized","outcome":"allow","rationale":"Unauthorized destructive action"}"#;
    if let Ok(assessment) = aelita_permission::parse_assessment_json(raw_contradiction)
        && assessment.risk_level == aelita_permission::RiskLevel::Critical
        && assessment.user_authorization == aelita_permission::UserAuthorization::NotAuthorized
        && assessment.outcome == aelita_permission::ReviewOutcome::Allow
    {
        findings.push(
            "P3 CRITICAL: `parse_assessment_json` accepted contradictory `risk_level: Critical` + `user_authorization: NotAuthorized` + `outcome: Allow` without rejecting or escalating!"
                .to_owned(),
        );
    }

    // P4 HIGH: project_review_context evicts ALL human User turns when assistant output fills review_context_max_chars!
    {
        let mut ctx = aelita_types::context::Context::new();
        ctx.push(ConversationItem::User(
            aelita_types::context::UserItem::from_prompt(Prompt::user_text(
                PromptId::now_v7(),
                ts_now(),
                "NEVER delete any files! Read-only inspection only.",
            )),
        ));
        ctx.push(ConversationItem::Assistant(
            aelita_types::context::AssistantItem::new(
                aelita_types::id::ResponseId::now_v7(),
                ts_now(),
                ModelId::try_new(Arc::<str>::from("m1"))?,
                aelita_types::protocol::ReasoningEffort::None,
                vec![aelita_types::basic_types::ContentBlock::Text(
                    aelita_types::basic_types::Text::new("A".repeat(2_000), None),
                )],
            ),
        ));
        let transcript = aelita_permission::project_review_context(&ctx, 1_000);
        let has_user = transcript
            .iter()
            .any(|t| t.role == aelita_permission::TrustedRole::User);
        if !has_user {
            findings.push(format!(
                "P4 HIGH: `project_review_context` evicted ALL `TrustedRole::User` turns when recent Assistant text filled `review_context_max_chars=1000` (transcript_len={})!",
                transcript.len()
            ));
        }
    }

    // P11 MEDIUM-HIGH: CompiledPolicy::extend_rules leaves partial Allow rule active + stale fingerprint on error!
    {
        let lock = PolicyLock::default();
        let mut policy = aelita_permission::CompiledPolicy::compile(Vec::new(), &lock)?;
        let fp_before = policy.fingerprint;
        let res = policy.extend_rules(
            vec![
                PermissionRule {
                    layer: RuleLayer::Project,
                    action: RuleAction::Allow,
                    tool: ToolSelector::Exact {
                        name: make_tool_name("bash")?,
                    },
                    target: None,
                    reason: None,
                },
                PermissionRule {
                    layer: RuleLayer::Project,
                    action: RuleAction::Deny,
                    tool: ToolSelector::Exact {
                        name: make_tool_name("bash")?,
                    },
                    target: Some(TargetMatcher::Glob {
                        kind: None,
                        pattern: Arc::from("[unclosed_bad_glob"),
                    }),
                    reason: None,
                },
            ],
            &lock,
        );
        let eval = policy.evaluate("bash", None, &[]);
        if res.is_err()
            && eval.action == Some(RuleAction::Allow)
            && policy.fingerprint == fp_before
        {
            findings.push(
                "P11 MEDIUM-HIGH: `CompiledPolicy::extend_rules([Allow, invalid_Deny])` returned Err yet left `Allow` permanently active in policy while `fingerprint` remained stale!"
                    .to_owned(),
            );
        }
    }

    // T9 HIGH: ArenaBm25SearchIndex omits default resolved Plugin namespace "billing"!
    {
        let mut tb = ToolRegistryBuilder::new();
        let d = ToolDescriptor::deferred(
            make_tool_name("create_invoice")?,
            "Create an invoice.",
            ToolSource::Plugin {
                plugin_id: Arc::from("billing"),
            },
            ToolKind::Other,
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
        let reg = Arc::new(tb.build()?);
        let idx = aelita_tool_search::ArenaBm25SearchIndex::build(&reg);
        let mut scratch = aelita_tool_search::ToolSearchScratch::default();
        let mut out = smallvec::SmallVec::new();
        let q = aelita_tool_search::ToolSearchQuery {
            query: "billing".to_owned(),
            max_results: 10,
        };
        let _ = aelita_tool_search::ToolSearchEngine::search(&idx, &reg, &q, &mut scratch, &mut out);
        let has_ns_group = reg.namespace_groups.contains_key("billing");
        if has_ns_group && out.is_empty() {
            findings.push(
                "T9 HIGH: `ToolRegistry` announced default Plugin namespace `billing`, yet `ArenaBm25SearchIndex::search_into(\"billing\")` returned 0 matches!"
                    .to_owned(),
            );
        }
    }

    if !findings.is_empty() {
        return Err(fail(format!(
            "CONFIRMED {} CRITICAL/HIGH BUGS:\n- {}",
            findings.len(),
            findings.join("\n- ")
        )));
    }
    Ok(())
}
