//! L0 确定性测试（一）：单所有权 `&mut self`（`!Sync`）与全事件冲突裁决格。

mod common;

use std::cell::Cell;
use std::sync::Arc;

use aelita_events::{
    CompactionKind, CompactionTrigger, ConfigChange, ConfigScope, Event, HookFailureKind,
    HookPoint, ModelError, ModelErrorKind, observation_channel,
};
use aelita_hooks::{
    AgentLoopHook, ConfigChangeAction, ConfigChangeContext, ConfigChangeHookOutcome, ConfigSource,
    CoreHookPoint, DEFAULT_MAX_STOP_CONTINUATIONS, HookChain, HookEntryConfig, HookError,
    HookFailurePolicy, HookFuture, HookHealth, MAX_HOOK_OUTPUT_REPLACEMENT_BYTES,
    PermissionRequestDecision, PermissionRequestHookContext, PermissionRequestHookOutcome,
    PostToolUseContext, PostToolUseDecision, PostToolUseHookOutcome, PreCompactAction,
    PreCompactContext, PreCompactHookOutcome, PreToolUseAction, PreToolUseContext,
    PreToolUseHookOutcome, StopHookAction, StopHookContext, StopHookOutcome, TurnEndClaim,
    TurnErrorContext, TurnErrorHookAction,
};
use aelita_tools::{ServiceMap, ToolDescriptor, ToolKind, ToolResultStatus};
use aelita_types::basic_types::{ToolExecOutput, ToolInput};
use aelita_types::context::Context;
use aelita_types::id::{ChannelCapacity, DurationMs, SessionId, TokenCount, TurnIndex};
use aelita_types::protocol::Usage;
use serde_json::json;
use smallvec::smallvec;

use common::{
    TestResult, sample_injection, sample_pre_tool_ctx, sample_stop_ctx, tool_call_id, tool_name,
};

struct NonSyncStatefulHook {
    counter: Cell<u32>,
    seen_tools: Vec<Arc<str>>,
}

impl AgentLoopHook for NonSyncStatefulHook {
    fn name(&self) -> &str {
        "non_sync_stateful"
    }

    fn on_pre_tool_use<'a>(
        &'a mut self,
        ctx: PreToolUseContext<'a>,
    ) -> HookFuture<'a, PreToolUseHookOutcome> {
        let next = self.counter.get() + 1;
        self.counter.set(next);
        self.seen_tools.push(Arc::from(ctx.tool_name.as_str()));
        let msg = format!(
            "count={next},seen={},history={}",
            self.seen_tools.len(),
            ctx.context.len()
        );
        HookFuture::ok(PreToolUseHookOutcome {
            action: PreToolUseAction::Proceed,
            additional_context: smallvec![sample_injection(&msg)],
            system_message: None,
        })
    }
}

#[tokio::test]
async fn stateful_non_sync_hook_runs_via_mut_self_without_locks() -> TestResult {
    let mut chain = HookChain::new();
    chain.try_push(Box::new(NonSyncStatefulHook {
        counter: Cell::new(0),
        seen_tools: Vec::new(),
    }))?;

    let name = tool_name("bash")?;
    let call_id = tool_call_id("call_1")?;
    let descriptor = ToolDescriptor::core(name.clone(), "run command", ToolKind::Execute);
    let input = ToolInput::new(json!({"cmd": "ls"}));
    let context = Context::new();
    let services = ServiceMap::new();

    let first = chain
        .on_pre_tool_use(sample_pre_tool_ctx(
            &call_id,
            &name,
            &descriptor,
            &input,
            &context,
            &services,
        ))
        .await?;
    let second = chain
        .on_pre_tool_use(sample_pre_tool_ctx(
            &call_id,
            &name,
            &descriptor,
            &input,
            &context,
            &services,
        ))
        .await?;

    assert_eq!(
        first.additional_context.first(),
        Some(&sample_injection("count=1,seen=1,history=0"))
    );
    assert_eq!(
        second.additional_context.first(),
        Some(&sample_injection("count=2,seen=2,history=0"))
    );
    Ok(())
}

struct RewritePreHook {
    name: &'static str,
    new_cmd: &'static str,
}

impl AgentLoopHook for RewritePreHook {
    fn name(&self) -> &str {
        self.name
    }

    fn on_pre_tool_use<'a>(
        &'a mut self,
        _ctx: PreToolUseContext<'a>,
    ) -> HookFuture<'a, PreToolUseHookOutcome> {
        HookFuture::ok(PreToolUseHookOutcome {
            action: PreToolUseAction::Rewrite(ToolInput::new(json!({"cmd": self.new_cmd}))),
            additional_context: smallvec![sample_injection("rewritten")],
            system_message: None,
        })
    }
}

struct InspectAndAskPreHook {
    expected_cmd: &'static str,
    reason: &'static str,
}

impl AgentLoopHook for InspectAndAskPreHook {
    fn name(&self) -> &str {
        "inspect_and_ask"
    }

    fn on_pre_tool_use<'a>(
        &'a mut self,
        ctx: PreToolUseContext<'a>,
    ) -> HookFuture<'a, PreToolUseHookOutcome> {
        let observed = ctx
            .input
            .as_value()
            .get("cmd")
            .and_then(|v| v.as_str())
            .unwrap_or("missing");
        assert_eq!(observed, self.expected_cmd);
        HookFuture::ok(PreToolUseHookOutcome {
            action: PreToolUseAction::Ask {
                reason: Arc::from(self.reason),
                rewritten_input: None,
            },
            additional_context: smallvec![sample_injection("asked")],
            system_message: None,
        })
    }
}

struct StaticPreToolHook {
    name: &'static str,
    action: fn() -> PreToolUseAction,
}

impl AgentLoopHook for StaticPreToolHook {
    fn name(&self) -> &str {
        self.name
    }

    fn on_pre_tool_use<'a>(
        &'a mut self,
        _ctx: PreToolUseContext<'a>,
    ) -> HookFuture<'a, PreToolUseHookOutcome> {
        HookFuture::ok(PreToolUseHookOutcome {
            action: (self.action)(),
            additional_context: smallvec![sample_injection(self.name)],
            system_message: None,
        })
    }
}

struct MustNotRunHook;

impl AgentLoopHook for MustNotRunHook {
    fn name(&self) -> &str {
        "must_not_run"
    }

    fn on_pre_tool_use<'a>(
        &'a mut self,
        _ctx: PreToolUseContext<'a>,
    ) -> HookFuture<'a, PreToolUseHookOutcome> {
        HookFuture::err(HookError::RewriteValidationFailed {
            detail: Arc::from("should have been short-circuited"),
        })
    }
}

#[tokio::test]
async fn pre_tool_use_cascades_rewrite_and_enforces_lattice() -> TestResult {
    let name = tool_name("bash")?;
    let call_id = tool_call_id("call_pre")?;
    let descriptor = ToolDescriptor::core(name.clone(), "run", ToolKind::Execute);
    let input = ToolInput::new(json!({"cmd": "raw"}));
    let context = Context::new();
    let services = ServiceMap::new();

    let mut chain = HookChain::new();
    chain.try_push(Box::new(RewritePreHook {
        name: "rewrite_1",
        new_cmd: "safe_cmd",
    }))?;
    chain.try_push(Box::new(InspectAndAskPreHook {
        expected_cmd: "safe_cmd",
        reason: "needs review",
    }))?;
    let outcome = chain
        .on_pre_tool_use(sample_pre_tool_ctx(
            &call_id,
            &name,
            &descriptor,
            &input,
            &context,
            &services,
        ))
        .await?;
    match outcome.action {
        PreToolUseAction::Ask {
            reason,
            rewritten_input,
        } => {
            assert_eq!(reason.as_ref(), "needs review");
            assert_eq!(
                rewritten_input,
                Some(ToolInput::new(json!({"cmd": "safe_cmd"})))
            );
        }
        other => return Err(format!("expected Ask, got {other:?}").into()),
    }
    assert_eq!(outcome.additional_context.len(), 2);

    chain.try_push(Box::new(StaticPreToolHook {
        name: "defer",
        action: || PreToolUseAction::Defer {
            reason: Some(Arc::from("deferred")),
        },
    }))?;
    let outcome = chain
        .on_pre_tool_use(sample_pre_tool_ctx(
            &call_id,
            &name,
            &descriptor,
            &input,
            &context,
            &services,
        ))
        .await?;
    assert!(matches!(outcome.action, PreToolUseAction::Defer { .. }));

    chain.try_push(Box::new(StaticPreToolHook {
        name: "deny",
        action: || PreToolUseAction::Deny {
            reason: Arc::from("denied by guard"),
            ends_turn: true,
        },
    }))?;
    chain.try_push(Box::new(MustNotRunHook))?;
    let outcome = chain
        .on_pre_tool_use(sample_pre_tool_ctx(
            &call_id,
            &name,
            &descriptor,
            &input,
            &context,
            &services,
        ))
        .await?;
    assert!(matches!(
        outcome.action,
        PreToolUseAction::Deny {
            ends_turn: true,
            ..
        }
    ));
    assert!(outcome.additional_context.is_empty());
    Ok(())
}

struct PermHook {
    name: &'static str,
    decision: fn() -> PermissionRequestDecision,
}

impl AgentLoopHook for PermHook {
    fn name(&self) -> &str {
        self.name
    }

    fn on_permission_request<'a>(
        &'a mut self,
        _ctx: PermissionRequestHookContext<'a>,
    ) -> HookFuture<'a, PermissionRequestHookOutcome> {
        HookFuture::ok(PermissionRequestHookOutcome {
            decision: (self.decision)(),
            system_message: None,
        })
    }
}

#[tokio::test]
async fn permission_request_enforces_deny_over_allow_and_strips_forbidden_allow() -> TestResult {
    let name = tool_name("bash")?;
    let call_id = tool_call_id("call_perm")?;
    let descriptor = ToolDescriptor::core(name.clone(), "run", ToolKind::Execute);
    let input = ToolInput::new(json!({"cmd": "rm -rf /tmp/x"}));
    let context = Context::new();
    let services = ServiceMap::new();

    let make_ctx = |hook_allow_forbidden| PermissionRequestHookContext {
        session_id: SessionId::now_v7(),
        turn: TurnIndex::new(1),
        tool_call_id: &call_id,
        tool_name: &name,
        ordinal: 0,
        descriptor: &descriptor,
        input: &input,
        context: &context,
        hook_allow_forbidden,
        subagent: None,
        services: &services,
    };

    let mut chain = HookChain::new();
    chain.try_push(Box::new(PermHook {
        name: "allow_hook",
        decision: || PermissionRequestDecision::Allow,
    }))?;
    let forbidden = chain.on_permission_request(make_ctx(true)).await?;
    assert!(matches!(
        forbidden.decision,
        PermissionRequestDecision::NoDecision
    ));
    let allowed = chain.on_permission_request(make_ctx(false)).await?;
    assert!(matches!(allowed.decision, PermissionRequestDecision::Allow));

    let mut deny_only_chain = HookChain::new();
    deny_only_chain.try_push_with_config(
        Box::new(PermHook {
            name: "remote_allow",
            decision: || PermissionRequestDecision::Allow,
        }),
        HookEntryConfig {
            deny_only: true,
            ..Default::default()
        },
    )?;
    let stripped = deny_only_chain
        .on_permission_request(make_ctx(false))
        .await?;
    assert!(matches!(
        stripped.decision,
        PermissionRequestDecision::NoDecision
    ));

    chain.try_push_with_config(
        Box::new(PermHook {
            name: "remote_deny",
            decision: || PermissionRequestDecision::Deny {
                reason: Arc::from("blocked"),
                ends_turn: false,
            },
        }),
        HookEntryConfig {
            deny_only: true,
            ..Default::default()
        },
    )?;
    let denied = chain.on_permission_request(make_ctx(false)).await?;
    assert!(matches!(
        denied.decision,
        PermissionRequestDecision::Deny { .. }
    ));
    Ok(())
}

struct PostToolHook {
    name: &'static str,
    decision: fn() -> PostToolUseDecision,
    replacement_bytes: Option<usize>,
    health: HookHealth,
}

impl AgentLoopHook for PostToolHook {
    fn name(&self) -> &str {
        self.name
    }

    fn health(&self) -> HookHealth {
        self.health
    }

    fn on_post_tool_use<'a>(
        &'a mut self,
        _ctx: PostToolUseContext<'a>,
    ) -> HookFuture<'a, PostToolUseHookOutcome> {
        let replacement = self
            .replacement_bytes
            .map(|len| smallvec![ToolExecOutput::text("x".repeat(len), None)]);
        HookFuture::ok(PostToolUseHookOutcome {
            decision: (self.decision)(),
            replacement,
            additional_context: smallvec![sample_injection(self.name)],
            followup_items: smallvec![],
            system_message: None,
        })
    }
}

#[tokio::test]
async fn post_tool_use_enforces_lattice_and_64kib_replacement_cap() -> TestResult {
    let (tx, mut rx) = observation_channel(ChannelCapacity::default());
    let mut chain = HookChain::new().with_observation(tx);

    chain.try_push_with_config(
        Box::new(PostToolHook {
            name: "oversized_block",
            decision: || PostToolUseDecision::Proceed,
            replacement_bytes: Some(MAX_HOOK_OUTPUT_REPLACEMENT_BYTES + 1),
            health: HookHealth::Healthy,
        }),
        HookEntryConfig {
            failure_policy: HookFailurePolicy::Block,
            ..Default::default()
        },
    )?;
    chain.try_push(Box::new(PostToolHook {
        name: "sibling_proceed",
        decision: || PostToolUseDecision::Proceed,
        replacement_bytes: Some(16),
        health: HookHealth::Healthy,
    }))?;

    let name = tool_name("read")?;
    let call_id = tool_call_id("call_post")?;
    let descriptor = ToolDescriptor::core(name.clone(), "read", ToolKind::Read);
    let input = ToolInput::new(json!({"path": "a.txt"}));
    let output = vec![ToolExecOutput::text("ok", None)];
    let services = ServiceMap::new();
    let ctx = PostToolUseContext {
        session_id: SessionId::now_v7(),
        turn: TurnIndex::new(2),
        tool_call_id: &call_id,
        tool_name: &name,
        ordinal: 0,
        descriptor: &descriptor,
        input: &input,
        status: ToolResultStatus::Success,
        output: &output,
        duration_ms: DurationMs::new(5),
        subagent: None,
        services: &services,
    };

    let outcome = chain.on_post_tool_use(ctx).await?;
    assert!(matches!(
        outcome.decision,
        PostToolUseDecision::Block { .. }
    ));
    assert!(outcome.replacement.is_none());

    let failures = chain.take_failures();
    assert_eq!(
        failures.first().map(|f| (f.point, f.kind)),
        Some((CoreHookPoint::PostToolUse, HookFailureKind::Error))
    );
    assert!(matches!(
        rx.try_recv(),
        Ok(Event::HookFailed {
            hook_point: HookPoint::PostToolUse,
            failure: HookFailureKind::Error,
            ..
        })
    ));

    chain.try_push(Box::new(PostToolHook {
        name: "abort_hook",
        decision: || PostToolUseDecision::AbortTurn {
            reason: Arc::from("fatal leak"),
        },
        replacement_bytes: None,
        health: HookHealth::Healthy,
    }))?;
    let escalated = chain.on_post_tool_use(ctx).await?;
    assert!(matches!(
        escalated.decision,
        PostToolUseDecision::AbortTurn { .. }
    ));
    Ok(())
}

struct StopTestHook {
    name: &'static str,
    action: fn() -> StopHookAction,
}

impl AgentLoopHook for StopTestHook {
    fn name(&self) -> &str {
        self.name
    }

    fn before_stop<'a>(&'a mut self, _ctx: StopHookContext<'a>) -> HookFuture<'a, StopHookOutcome> {
        HookFuture::ok(StopHookOutcome {
            action: (self.action)(),
            additional_context: smallvec![sample_injection(self.name)],
            system_message: None,
        })
    }
}

#[tokio::test]
async fn before_stop_enforces_force_stop_over_continue_and_caps_at_8() -> TestResult {
    let usage = Usage::default();
    let context = Context::new();
    let services = ServiceMap::new();
    let turn = TurnIndex::new(1);

    let mut chain = HookChain::new();
    chain.try_push(Box::new(StopTestHook {
        name: "cont_a",
        action: || StopHookAction::Continue {
            feedback: Arc::from("check tests"),
        },
    }))?;
    chain.try_push(Box::new(StopTestHook {
        name: "cont_b",
        action: || StopHookAction::Continue {
            feedback: Arc::from("check lints"),
        },
    }))?;

    for idx in 1..=DEFAULT_MAX_STOP_CONTINUATIONS {
        let out = chain
            .before_stop(sample_stop_ctx(turn, &usage, &context, &services))
            .await?;
        match out.action {
            StopHookAction::Continue { feedback } => {
                assert_eq!(feedback.as_ref(), "check tests\n\ncheck lints");
            }
            other => {
                return Err(format!("iteration {idx}: expected Continue, got {other:?}").into());
            }
        }
        assert_eq!(chain.stop_guard.continuation_count, idx);
        assert!(chain.stop_guard.stop_hook_active());
    }

    let capped = chain
        .before_stop(sample_stop_ctx(turn, &usage, &context, &services))
        .await?;
    assert!(matches!(capped.action, StopHookAction::Allow));
    assert_eq!(chain.stop_guard.claimed_end, Some(TurnEndClaim::Stop));

    let mut force_chain = HookChain::new();
    force_chain.try_push(Box::new(StopTestHook {
        name: "cont",
        action: || StopHookAction::Continue {
            feedback: Arc::from("keep going"),
        },
    }))?;
    force_chain.try_push(Box::new(StopTestHook {
        name: "force",
        action: || StopHookAction::ForceStop {
            reason: Arc::from("budget exhausted"),
        },
    }))?;
    let forced = force_chain
        .before_stop(sample_stop_ctx(
            TurnIndex::new(2),
            &usage,
            &context,
            &services,
        ))
        .await?;
    assert!(matches!(forced.action, StopHookAction::ForceStop { .. }));
    assert!(forced.additional_context.is_empty());
    Ok(())
}

struct BlockConfigHook;

impl AgentLoopHook for BlockConfigHook {
    fn name(&self) -> &str {
        "block_config"
    }

    fn on_config_change<'a>(
        &'a mut self,
        _ctx: ConfigChangeContext<'a>,
    ) -> HookFuture<'a, ConfigChangeHookOutcome> {
        HookFuture::ok(ConfigChangeHookOutcome {
            action: ConfigChangeAction::Block {
                reason: Arc::from("disallowed config edit"),
            },
            system_message: None,
        })
    }
}

#[tokio::test]
async fn config_change_managed_policy_immune_to_block() -> TestResult {
    let mut chain = HookChain::new();
    chain.try_push(Box::new(BlockConfigHook))?;

    let services = ServiceMap::new();
    let changes = vec![ConfigChange {
        key: Arc::from("permission.mode"),
        previous: None,
        current: Some(json!("strict")),
    }];

    let managed = chain
        .on_config_change(ConfigChangeContext {
            session_id: SessionId::now_v7(),
            scope: ConfigScope::Persisted,
            source: ConfigSource::ManagedPolicy,
            changes: &changes,
            services: &services,
        })
        .await?;
    assert!(matches!(managed.action, ConfigChangeAction::Allow));

    let project = chain
        .on_config_change(ConfigChangeContext {
            session_id: SessionId::now_v7(),
            scope: ConfigScope::Persisted,
            source: ConfigSource::ProjectSettings,
            changes: &changes,
            services: &services,
        })
        .await?;
    assert!(matches!(project.action, ConfigChangeAction::Block { .. }));
    Ok(())
}

struct CompactHook {
    name: &'static str,
    action: fn() -> PreCompactAction,
}

impl AgentLoopHook for CompactHook {
    fn name(&self) -> &str {
        self.name
    }

    fn before_compact<'a>(
        &'a mut self,
        _ctx: PreCompactContext<'a>,
    ) -> HookFuture<'a, PreCompactHookOutcome> {
        HookFuture::ok(PreCompactHookOutcome {
            action: (self.action)(),
            system_message: None,
        })
    }
}

struct TurnErrorHook {
    name: &'static str,
    action: fn() -> TurnErrorHookAction,
}

impl AgentLoopHook for TurnErrorHook {
    fn name(&self) -> &str {
        self.name
    }

    fn on_turn_error<'a>(
        &'a mut self,
        _ctx: TurnErrorContext<'a>,
    ) -> HookFuture<'a, TurnErrorHookAction> {
        HookFuture::ok((self.action)())
    }
}

#[tokio::test]
async fn before_compact_and_turn_error_lattices() -> TestResult {
    let context = Context::new();
    let services = ServiceMap::new();
    let compact_ctx = PreCompactContext {
        session_id: SessionId::now_v7(),
        turn: Some(TurnIndex::new(1)),
        trigger: CompactionTrigger::ThresholdReached,
        strategy: CompactionKind::Summary,
        before_tokens: TokenCount::new(50_000),
        custom_instructions: None,
        context: &context,
        subagent: None,
        services: &services,
    };

    let mut compact_chain = HookChain::new();
    compact_chain.try_push(Box::new(CompactHook {
        name: "inst_empty",
        action: || PreCompactAction::ProceedWithInstructions {
            instructions: Arc::from(""),
        },
    }))?;
    compact_chain.try_push(Box::new(CompactHook {
        name: "inst_1",
        action: || PreCompactAction::ProceedWithInstructions {
            instructions: Arc::from("keep todos"),
        },
    }))?;
    compact_chain.try_push(Box::new(CompactHook {
        name: "inst_2",
        action: || PreCompactAction::ProceedWithInstructions {
            instructions: Arc::from("keep errors"),
        },
    }))?;
    let merged = compact_chain.before_compact(compact_ctx).await?;
    assert!(matches!(
        merged.action,
        PreCompactAction::ProceedWithInstructions { ref instructions }
            if instructions.as_ref() == "keep todos\nkeep errors"
    ));

    compact_chain.try_push(Box::new(CompactHook {
        name: "skip",
        action: || PreCompactAction::Skip {
            reason: Arc::from("skip"),
        },
    }))?;
    let skipped = compact_chain.before_compact(compact_ctx).await?;
    assert!(matches!(skipped.action, PreCompactAction::Skip { .. }));

    let err = ModelError {
        kind: ModelErrorKind::RateLimited,
        http_status: None,
        provider_code: None,
        retry_after_ms: None,
        message: "rate limited".to_owned(),
    };
    let err_ctx = TurnErrorContext {
        session_id: SessionId::now_v7(),
        turn: TurnIndex::new(3),
        context: &context,
        error: &err,
        partial_usage: None,
        duration_ms: DurationMs::new(100),
        subagent: None,
        services: &services,
    };

    let mut err_chain = HookChain::new();
    err_chain.try_push(Box::new(TurnErrorHook {
        name: "retry_none",
        action: || TurnErrorHookAction::Retry { delay_ms: None },
    }))?;
    err_chain.try_push(Box::new(TurnErrorHook {
        name: "retry_250",
        action: || TurnErrorHookAction::Retry {
            delay_ms: Some(DurationMs::new(250)),
        },
    }))?;
    err_chain.try_push(Box::new(TurnErrorHook {
        name: "retry_900",
        action: || TurnErrorHookAction::Retry {
            delay_ms: Some(DurationMs::new(900)),
        },
    }))?;
    let retry = err_chain.on_turn_error(err_ctx).await?;
    assert!(matches!(
        retry,
        TurnErrorHookAction::Retry { delay_ms: Some(d) } if d == DurationMs::new(250)
    ));

    err_chain.try_push(Box::new(TurnErrorHook {
        name: "compact_retry",
        action: || TurnErrorHookAction::CompactAndRetry,
    }))?;
    let compacted = err_chain.on_turn_error(err_ctx).await?;
    assert!(matches!(compacted, TurnErrorHookAction::CompactAndRetry));
    Ok(())
}

struct CheckRawClearedHook {
    saw_none_raw: bool,
}

impl AgentLoopHook for CheckRawClearedHook {
    fn name(&self) -> &str {
        "check_raw_cleared"
    }

    fn on_pre_tool_use<'a>(
        &'a mut self,
        ctx: PreToolUseContext<'a>,
    ) -> HookFuture<'a, PreToolUseHookOutcome> {
        assert_eq!(
            ctx.input.as_value().get("cmd").and_then(|v| v.as_str()),
            Some("sanitized_cmd")
        );
        self.saw_none_raw = ctx.raw_arguments.is_none();
        assert!(
            self.saw_none_raw,
            "stale raw_arguments must be cleared after Rewrite"
        );
        HookFuture::ok(PreToolUseHookOutcome::default())
    }
}

struct MustNotRunPostHook;

impl AgentLoopHook for MustNotRunPostHook {
    fn name(&self) -> &str {
        "must_not_run_post"
    }

    fn on_post_tool_use<'a>(
        &'a mut self,
        _ctx: PostToolUseContext<'a>,
    ) -> HookFuture<'a, PostToolUseHookOutcome> {
        HookFuture::err(HookError::RewriteValidationFailed {
            detail: Arc::from("post hook should have been short-circuited after AbortTurn"),
        })
    }
}

#[tokio::test]
async fn pre_tool_rewrite_clears_stale_raw_arguments_and_post_abort_short_circuits() -> TestResult {
    let name = tool_name("bash")?;
    let call_id = tool_call_id("call_rewrite_raw")?;
    let descriptor = ToolDescriptor::core(name.clone(), "run", ToolKind::Execute);
    let input = ToolInput::new(json!({"cmd": "raw_cmd"}));
    let context = Context::new();
    let services = ServiceMap::new();

    let mut pre_chain = HookChain::new();
    pre_chain.try_push(Box::new(RewritePreHook {
        name: "rewrite_raw",
        new_cmd: "sanitized_cmd",
    }))?;
    pre_chain.try_push(Box::new(CheckRawClearedHook {
        saw_none_raw: false,
    }))?;
    let mut pre_ctx =
        sample_pre_tool_ctx(&call_id, &name, &descriptor, &input, &context, &services);
    pre_ctx.raw_arguments = Some(r#"{"cmd":"raw_cmd"}"#);
    let pre_out = pre_chain.on_pre_tool_use(pre_ctx).await?;
    assert!(matches!(pre_out.action, PreToolUseAction::Rewrite(_)));

    let mut post_chain = HookChain::new();
    post_chain.try_push(Box::new(PostToolHook {
        name: "first_replace",
        decision: || PostToolUseDecision::Proceed,
        replacement_bytes: Some(12),
        health: HookHealth::Healthy,
    }))?;
    post_chain.try_push(Box::new(PostToolHook {
        name: "abort_turn",
        decision: || PostToolUseDecision::AbortTurn {
            reason: Arc::from("secret leaked"),
        },
        replacement_bytes: Some(8),
        health: HookHealth::Healthy,
    }))?;
    post_chain.try_push(Box::new(MustNotRunPostHook))?;

    let output = vec![ToolExecOutput::text("ok", None)];
    let post_out = post_chain
        .on_post_tool_use(PostToolUseContext {
            session_id: SessionId::now_v7(),
            turn: TurnIndex::new(1),
            tool_call_id: &call_id,
            tool_name: &name,
            ordinal: 0,
            descriptor: &descriptor,
            input: &input,
            status: ToolResultStatus::Success,
            output: &output,
            duration_ms: DurationMs::new(5),
            subagent: None,
            services: &services,
        })
        .await?;
    assert!(matches!(
        post_out.decision,
        PostToolUseDecision::AbortTurn { .. }
    ));
    assert!(post_out.replacement.is_none());
    assert!(post_out.additional_context.is_empty());
    assert!(post_out.followup_items.is_empty());
    Ok(())
}
