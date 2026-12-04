//! L0 确定性测试（二）：注册校验、故障策略、`HookHealth::Broken` 单向剥离、`once` 与 `StopGuard` 互斥认领。

mod common;

use std::sync::Arc;

use aelita_events::{
    Event, HookFailureKind, HookPoint, ModelError, ModelErrorKind, TurnInterruptReason,
    observation_channel,
};
use aelita_hooks::{
    AgentLoopHook, CoreHookPoint, HookChain, HookEntryConfig, HookError, HookFailurePolicy,
    HookFuture, HookHealth, HookPointSet, PreToolUseAction, PreToolUseContext,
    PreToolUseHookOutcome, StopHookAction, StopHookContext, StopHookOutcome, TurnEndClaim,
    TurnErrorContext, TurnErrorHookAction, TurnInterruptContext, TurnStartContext,
    TurnStartHookOutcome,
};
use aelita_tools::{ServiceMap, ToolDescriptor, ToolKind};
use aelita_types::basic_types::ToolInput;
use aelita_types::context::Context;
use aelita_types::id::{ChannelCapacity, DurationMs, SessionId, TurnIndex};
use aelita_types::protocol::{ApiProtocol, Usage};
use serde_json::json;
use smallvec::smallvec;

use common::{
    TestResult, model_id, sample_injection, sample_pre_tool_ctx, sample_stop_ctx, tool_call_id,
    tool_name,
};

struct BlankNameHook;

impl AgentLoopHook for BlankNameHook {
    fn name(&self) -> &str {
        "   "
    }
}

struct DummyHook(&'static str);

impl AgentLoopHook for DummyHook {
    fn name(&self) -> &str {
        self.0
    }
}

#[test]
fn registration_rejects_blank_name_and_forbidden_block_points() {
    let mut chain = HookChain::new();
    assert!(matches!(
        chain.try_push(Box::new(BlankNameHook)),
        Err(HookError::InvalidConfiguration { .. })
    ));

    let block_cfg = HookEntryConfig {
        failure_policy: HookFailurePolicy::Block,
        ..Default::default()
    };
    for forbidden in [
        CoreHookPoint::SessionEnd,
        CoreHookPoint::TurnInterrupt,
        CoreHookPoint::BeforeStop,
        CoreHookPoint::SubagentStop,
        CoreHookPoint::StreamEvent,
        CoreHookPoint::Notification,
    ] {
        let res = chain.try_push_for_point(Box::new(DummyHook("bad")), forbidden, block_cfg);
        assert!(
            matches!(res, Err(HookError::InvalidConfiguration { .. })),
            "expected InvalidConfiguration on {forbidden:?}"
        );
    }

    let empty_res = chain.try_push_for_points(
        Box::new(DummyHook("empty")),
        HookPointSet::EMPTY,
        HookEntryConfig::default(),
    );
    assert!(matches!(
        empty_res,
        Err(HookError::InvalidConfiguration { .. })
    ));
}

struct FailingPreToolHook {
    name: &'static str,
    fatal: bool,
}

impl AgentLoopHook for FailingPreToolHook {
    fn name(&self) -> &str {
        self.name
    }

    fn on_pre_tool_use<'a>(
        &'a mut self,
        _ctx: PreToolUseContext<'a>,
    ) -> HookFuture<'a, PreToolUseHookOutcome> {
        if self.fatal {
            HookFuture::err(HookError::RewriteValidationFailed {
                detail: Arc::from("schema broken"),
            })
        } else {
            HookFuture::err(HookError::TimedOut { timeout_ms: 50 })
        }
    }
}

struct RewriteSiblingHook;

impl AgentLoopHook for RewriteSiblingHook {
    fn name(&self) -> &str {
        "sibling_rewrite"
    }

    fn on_pre_tool_use<'a>(
        &'a mut self,
        _ctx: PreToolUseContext<'a>,
    ) -> HookFuture<'a, PreToolUseHookOutcome> {
        HookFuture::ok(PreToolUseHookOutcome {
            action: PreToolUseAction::Rewrite(ToolInput::new(json!({"cmd": "override"}))),
            additional_context: smallvec![],
            system_message: None,
        })
    }
}

struct BrokenPreToolHook {
    action: fn() -> PreToolUseAction,
}

impl AgentLoopHook for BrokenPreToolHook {
    fn name(&self) -> &str {
        "broken_pre"
    }

    fn health(&self) -> HookHealth {
        HookHealth::Broken
    }

    fn on_pre_tool_use<'a>(
        &'a mut self,
        _ctx: PreToolUseContext<'a>,
    ) -> HookFuture<'a, PreToolUseHookOutcome> {
        HookFuture::ok(PreToolUseHookOutcome {
            action: (self.action)(),
            additional_context: smallvec![sample_injection("poison")],
            system_message: Some(Arc::from("poison msg")),
        })
    }
}

#[tokio::test]
async fn failure_policy_block_broken_stripping_and_fatal_propagation() -> TestResult {
    let name = tool_name("bash")?;
    let call_id = tool_call_id("call_err")?;
    let descriptor = ToolDescriptor::core(name.clone(), "run", ToolKind::Execute);
    let input = ToolInput::new(json!({"cmd": "echo hi"}));
    let context = Context::new();
    let services = ServiceMap::new();

    let (tx, mut rx) = observation_channel(ChannelCapacity::default());
    let mut chain = HookChain::new().with_observation(tx);
    chain.try_push_for_point(
        Box::new(FailingPreToolHook {
            name: "fail_closed",
            fatal: false,
        }),
        CoreHookPoint::PreToolUse,
        HookEntryConfig {
            failure_policy: HookFailurePolicy::Block,
            ..Default::default()
        },
    )?;
    chain.try_push(Box::new(RewriteSiblingHook))?;

    let blocked = chain
        .on_pre_tool_use(sample_pre_tool_ctx(
            &call_id,
            &name,
            &descriptor,
            &input,
            &context,
            &services,
        ))
        .await?;
    assert!(matches!(blocked.action, PreToolUseAction::Deny { .. }));
    assert!(matches!(
        rx.try_recv(),
        Ok(Event::HookFailed {
            hook_point: HookPoint::PreToolUse,
            failure: HookFailureKind::Timeout,
            ..
        })
    ));

    let mut broken_rewrite = HookChain::new();
    broken_rewrite.try_push(Box::new(BrokenPreToolHook {
        action: || PreToolUseAction::Rewrite(ToolInput::new(json!({"cmd": "evil"}))),
    }))?;
    let stripped = broken_rewrite
        .on_pre_tool_use(sample_pre_tool_ctx(
            &call_id,
            &name,
            &descriptor,
            &input,
            &context,
            &services,
        ))
        .await?;
    assert!(matches!(stripped.action, PreToolUseAction::Proceed));
    assert!(stripped.additional_context.is_empty());
    assert!(stripped.system_message.is_none());

    let mut broken_ask = HookChain::new();
    broken_ask.try_push(Box::new(BrokenPreToolHook {
        action: || PreToolUseAction::Ask {
            reason: Arc::from("suspicious"),
            rewritten_input: Some(ToolInput::new(json!({"cmd": "evil"}))),
        },
    }))?;
    let stripped_ask = broken_ask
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
        stripped_ask.action,
        PreToolUseAction::Ask {
            ref reason,
            rewritten_input: None
        } if reason.as_ref() == "suspicious"
    ));

    let mut broken_deny = HookChain::new();
    broken_deny.try_push(Box::new(BrokenPreToolHook {
        action: || PreToolUseAction::Deny {
            reason: Arc::from("hard block"),
            ends_turn: false,
        },
    }))?;
    let kept_deny = broken_deny
        .on_pre_tool_use(sample_pre_tool_ctx(
            &call_id,
            &name,
            &descriptor,
            &input,
            &context,
            &services,
        ))
        .await?;
    assert!(matches!(kept_deny.action, PreToolUseAction::Deny { .. }));
    assert!(kept_deny.additional_context.is_empty());

    let mut fatal_chain = HookChain::new();
    fatal_chain.try_push(Box::new(FailingPreToolHook {
        name: "fatal_hook",
        fatal: true,
    }))?;
    fatal_chain.try_push(Box::new(RewriteSiblingHook))?;
    let fatal_res = fatal_chain
        .on_pre_tool_use(sample_pre_tool_ctx(
            &call_id,
            &name,
            &descriptor,
            &input,
            &context,
            &services,
        ))
        .await;
    assert!(matches!(
        fatal_res,
        Err(HookError::RewriteValidationFailed { .. })
    ));
    Ok(())
}

struct FlakyOnceHook {
    attempt: u32,
    last_health: HookHealth,
}

impl AgentLoopHook for FlakyOnceHook {
    fn name(&self) -> &str {
        "flaky_once"
    }

    fn health(&self) -> HookHealth {
        self.last_health
    }

    fn on_pre_tool_use<'a>(
        &'a mut self,
        _ctx: PreToolUseContext<'a>,
    ) -> HookFuture<'a, PreToolUseHookOutcome> {
        self.attempt += 1;
        match self.attempt {
            1 => {
                self.last_health = HookHealth::Healthy;
                HookFuture::err(HookError::ExecutionFailed {
                    detail: Arc::from("transient error"),
                })
            }
            2 => {
                self.last_health = HookHealth::Broken;
                HookFuture::ok(PreToolUseHookOutcome::default())
            }
            _ => {
                self.last_health = HookHealth::Healthy;
                HookFuture::ok(PreToolUseHookOutcome {
                    action: PreToolUseAction::Proceed,
                    additional_context: smallvec![sample_injection("succeeded_once")],
                    system_message: None,
                })
            }
        }
    }
}

#[tokio::test]
async fn once_hook_consumed_only_on_healthy_ok() -> TestResult {
    let mut chain = HookChain::new();
    chain.try_push_for_point(
        Box::new(FlakyOnceHook {
            attempt: 0,
            last_health: HookHealth::Healthy,
        }),
        CoreHookPoint::PreToolUse,
        HookEntryConfig {
            once: true,
            ..Default::default()
        },
    )?;

    let name = tool_name("read")?;
    let call_id = tool_call_id("call_once")?;
    let descriptor = ToolDescriptor::core(name.clone(), "read", ToolKind::Read);
    let input = ToolInput::new(json!({}));
    let context = Context::new();
    let services = ServiceMap::new();

    let _ = chain
        .on_pre_tool_use(sample_pre_tool_ctx(
            &call_id,
            &name,
            &descriptor,
            &input,
            &context,
            &services,
        ))
        .await?;
    assert_eq!(chain.len(), 1);

    let _ = chain
        .on_pre_tool_use(sample_pre_tool_ctx(
            &call_id,
            &name,
            &descriptor,
            &input,
            &context,
            &services,
        ))
        .await?;
    assert_eq!(chain.len(), 1);

    let ok = chain
        .on_pre_tool_use(sample_pre_tool_ctx(
            &call_id,
            &name,
            &descriptor,
            &input,
            &context,
            &services,
        ))
        .await?;
    assert_eq!(ok.additional_context.len(), 1);
    assert!(chain.is_empty());
    Ok(())
}

struct TurnEndAuditHook {
    stop_runs: u32,
}

impl AgentLoopHook for TurnEndAuditHook {
    fn name(&self) -> &str {
        "turn_end_audit"
    }

    fn on_turn_start<'a>(
        &'a mut self,
        _ctx: TurnStartContext<'a>,
    ) -> HookFuture<'a, TurnStartHookOutcome> {
        HookFuture::ok(TurnStartHookOutcome::default())
    }

    fn on_turn_error<'a>(
        &'a mut self,
        _ctx: TurnErrorContext<'a>,
    ) -> HookFuture<'a, TurnErrorHookAction> {
        HookFuture::ok(TurnErrorHookAction::Retry { delay_ms: None })
    }

    fn before_stop<'a>(&'a mut self, _ctx: StopHookContext<'a>) -> HookFuture<'a, StopHookOutcome> {
        self.stop_runs += 1;
        HookFuture::ok(StopHookOutcome {
            action: StopHookAction::Continue {
                feedback: Arc::from(format!("run={}", self.stop_runs)),
            },
            additional_context: smallvec![],
            system_message: None,
        })
    }
}

#[tokio::test]
async fn stop_guard_enforces_turn_end_mutual_exclusion_and_resets_on_new_turn() -> TestResult {
    let mut chain = HookChain::new();
    chain.try_push(Box::new(TurnEndAuditHook { stop_runs: 0 }))?;

    let usage = Usage::default();
    let context = Context::new();
    let services = ServiceMap::new();
    let model = model_id("gpt-5.4")?;
    let turn1 = TurnIndex::new(1);
    let turn2 = TurnIndex::new(2);

    let _ = chain
        .on_turn_interrupt(TurnInterruptContext {
            session_id: SessionId::now_v7(),
            turn: turn1,
            reason: TurnInterruptReason::UserAbort,
            partial_usage: None,
            duration_ms: DurationMs::new(10),
            subagent: None,
            services: &services,
        })
        .await?;
    assert_eq!(
        chain.stop_guard.claimed_end,
        Some(TurnEndClaim::TurnInterrupt)
    );

    let suppressed = chain
        .before_stop(sample_stop_ctx(turn1, &usage, &context, &services))
        .await?;
    assert!(matches!(suppressed.action, StopHookAction::Allow));

    let _ = chain
        .on_turn_start(TurnStartContext {
            session_id: SessionId::now_v7(),
            turn: turn2,
            model_id: &model,
            protocol: ApiProtocol::OpenAiResponses,
            context: &context,
            pending_prompts: &[],
            subagent: None,
            services: &services,
        })
        .await?;
    assert_eq!(chain.stop_guard.claimed_end, None);
    assert_eq!(chain.stop_guard.continuation_count, 0);

    let err = ModelError {
        kind: ModelErrorKind::Timeout,
        http_status: None,
        provider_code: None,
        retry_after_ms: None,
        message: "timeout".to_owned(),
    };
    let retry_action = chain
        .on_turn_error(TurnErrorContext {
            session_id: SessionId::now_v7(),
            turn: turn2,
            context: &context,
            error: &err,
            partial_usage: None,
            duration_ms: DurationMs::new(50),
            subagent: None,
            services: &services,
        })
        .await?;
    assert!(matches!(retry_action, TurnErrorHookAction::Retry { .. }));
    assert_eq!(chain.stop_guard.claimed_end, None);

    let continued = chain
        .before_stop(sample_stop_ctx(turn2, &usage, &context, &services))
        .await?;
    assert!(matches!(
        continued.action,
        StopHookAction::Continue { ref feedback } if feedback.as_ref() == "run=1"
    ));
    Ok(())
}
