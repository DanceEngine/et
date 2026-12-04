//! L0 确定性测试（三）：同步/异步 panic 隔离、O(1) 订阅位图、UTF-8 1 KiB 截断、异步流式续跑与全部 26 点覆盖。

mod common;

use std::sync::Arc;

use aelita_events::{
    CompactionKind, CompactionTrigger, Event, HookFailureKind, HookPoint, SessionCloseReason,
    SessionOrigin, observation_channel,
};
use aelita_hooks::{
    AfterRequestContext, AfterRequestHookOutcome, AgentLoopHook, BeforeRequestAction,
    BeforeRequestContext, BeforeRequestHookOutcome, ContextHookOutcome, CoreHookPoint,
    DEFAULT_MAX_STOP_CONTINUATIONS, HookChain, HookEntryConfig, HookError, HookFailurePolicy,
    HookFuture, HookHealth, HookPointSet, LoopEndContext, LoopStartContext, LoopStateSnapshot,
    MAX_HOOK_DENIAL_REASON_BYTES, ModelRequestKind, ModelRequestStatus, NotificationContext,
    NotificationKind, ObserveHookOutcome, PostCompactContext, PostToolBatchAction,
    PostToolBatchContext, PostToolBatchHookOutcome, PostToolUseFailureContext, PreToolUseAction,
    PreToolUseContext, PreToolUseHookOutcome, RequestEphemeralInjection, SessionEndContext,
    SessionStartAction, SessionStartContext, SessionStartHookOutcome, SessionStartSource,
    StopHookAction, StopHookOutcome, StreamEventContext, SubagentStartAction,
    SubagentStartContext, SubagentStartHookOutcome, SubagentStopContext, ToolCallDenyContext,
    ToolCallDenyHookOutcome, ToolsUpdateAction, ToolsUpdateContext, ToolsUpdateHookOutcome,
    TurnEndAction, TurnEndClaim, TurnEndContext, TurnEndHookOutcome, TurnStateSnapshot,
    UserPromptSubmitAction, UserPromptSubmitContext, UserPromptSubmitHookOutcome,
    cap_denial_reason, truncate_utf8_bytes,
};
use aelita_tools::{ServiceMap, ToolDescriptor, ToolKind, ToolResultStatus};
use aelita_types::basic_types::{ToolDenialSource, ToolInput};
use aelita_types::context::Context;
use aelita_types::id::{
    ChannelCapacity, DurationMs, ModeName, PromptId, RequestId, SessionId, Timestamp, TokenCount,
    TurnIndex,
};
use aelita_types::prompt::{Prompt, PromptContent};
use aelita_types::protocol::{ApiProtocol, ModelStreamDelta, Usage};
use serde_json::json;
use smallvec::smallvec;
use tokio::task::yield_now;

use common::{
    TestResult, model_id, sample_injection, sample_pre_tool_ctx, sample_stop_ctx, tool_call_id,
    tool_name,
};

struct SyncPanicHook;

impl AgentLoopHook for SyncPanicHook {
    fn name(&self) -> &str {
        "sync_panic"
    }

    #[allow(clippy::panic)]
    fn on_pre_tool_use<'a>(
        &'a mut self,
        _ctx: PreToolUseContext<'a>,
    ) -> HookFuture<'a, PreToolUseHookOutcome> {
        panic!("sync boom");
    }
}

struct AsyncPanicHook;

impl AgentLoopHook for AsyncPanicHook {
    fn name(&self) -> &str {
        "async_panic"
    }

    #[allow(clippy::panic)]
    fn on_pre_tool_use<'a>(
        &'a mut self,
        _ctx: PreToolUseContext<'a>,
    ) -> HookFuture<'a, PreToolUseHookOutcome> {
        HookFuture::pending(async move {
            panic!("async boom");
        })
    }
}

struct HealthySiblingHook;

impl AgentLoopHook for HealthySiblingHook {
    fn name(&self) -> &str {
        "healthy_sibling"
    }

    fn on_pre_tool_use<'a>(
        &'a mut self,
        _ctx: PreToolUseContext<'a>,
    ) -> HookFuture<'a, PreToolUseHookOutcome> {
        HookFuture::ok(PreToolUseHookOutcome {
            action: PreToolUseAction::Proceed,
            additional_context: smallvec![sample_injection("survived")],
            system_message: None,
        })
    }
}

#[tokio::test]
async fn sync_and_async_panics_are_isolated_audited_and_respect_failure_policy() -> TestResult {
    let name = tool_name("bash")?;
    let call_id = tool_call_id("call_panic")?;
    let descriptor = ToolDescriptor::core(name.clone(), "run", ToolKind::Execute);
    let input = ToolInput::new(json!({}));
    let context = Context::new();
    let services = ServiceMap::new();

    let (tx, mut rx) = observation_channel(ChannelCapacity::default());
    let mut chain = HookChain::new().with_observation(tx);
    chain.try_push_for_point(
        Box::new(SyncPanicHook),
        CoreHookPoint::PreToolUse,
        HookEntryConfig {
            once: true,
            ..Default::default()
        },
    )?;
    chain.try_push_for_point(
        Box::new(AsyncPanicHook),
        CoreHookPoint::PreToolUse,
        HookEntryConfig {
            once: true,
            ..Default::default()
        },
    )?;
    chain.try_push(Box::new(HealthySiblingHook))?;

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
    assert!(matches!(outcome.action, PreToolUseAction::Proceed));
    assert_eq!(outcome.additional_context.len(), 1);
    assert_eq!(chain.len(), 3);

    let failures = chain.take_failures();
    assert_eq!(failures.len(), 2);
    assert_eq!(
        failures.first().map(|f| f.kind),
        Some(HookFailureKind::Panic)
    );
    assert_eq!(failures.get(1).map(|f| f.kind), Some(HookFailureKind::Panic));
    assert!(matches!(
        rx.try_recv(),
        Ok(Event::HookFailed {
            hook_point: HookPoint::PreToolUse,
            failure: HookFailureKind::Panic,
            ..
        })
    ));
    assert!(matches!(
        rx.try_recv(),
        Ok(Event::HookFailed {
            hook_point: HookPoint::PreToolUse,
            failure: HookFailureKind::Panic,
            ..
        })
    ));

    let mut block_chain = HookChain::new();
    block_chain.try_push_for_point(
        Box::new(AsyncPanicHook),
        CoreHookPoint::PreToolUse,
        HookEntryConfig {
            failure_policy: HookFailurePolicy::Block,
            ..Default::default()
        },
    )?;
    block_chain.try_push(Box::new(HealthySiblingHook))?;
    let blocked = block_chain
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
    assert!(blocked.additional_context.is_empty());
    Ok(())
}

struct AsyncStreamHook {
    name: &'static str,
    should_panic: bool,
}

impl AgentLoopHook for AsyncStreamHook {
    fn name(&self) -> &str {
        self.name
    }

    #[allow(clippy::panic)]
    fn on_stream_event<'a>(&'a mut self, _ctx: StreamEventContext<'a>) -> HookFuture<'a, ()> {
        let should_panic = self.should_panic;
        HookFuture::pending(async move {
            yield_now().await;
            if should_panic {
                panic!("stream async panic");
            }
            Ok(())
        })
    }
}

#[tokio::test]
async fn bitmask_tracking_async_stream_handoff_and_utf8_denial_cap() -> TestResult {
    assert!(matches!(
        HookChain::new().try_with_name("   "),
        Err(HookError::InvalidConfiguration { .. })
    ));
    let mut chain = HookChain::new().try_with_name("custom_chain")?;
    assert_eq!(chain.name(), "custom_chain");
    assert!(!chain.has_subscribers(CoreHookPoint::PreToolUse));
    assert!(!chain.has_subscribers(CoreHookPoint::StreamEvent));

    chain.try_push_for_point(
        Box::new(HealthySiblingHook),
        CoreHookPoint::PreToolUse,
        HookEntryConfig {
            once: true,
            ..Default::default()
        },
    )?;
    assert!(chain.has_subscribers(CoreHookPoint::PreToolUse));

    let name = tool_name("bash")?;
    let call_id = tool_call_id("call_mask")?;
    let descriptor = ToolDescriptor::core(name.clone(), "run", ToolKind::Execute);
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
    assert!(!chain.has_subscribers(CoreHookPoint::PreToolUse));

    chain.try_push_for_points(
        Box::new(HealthySiblingHook),
        HookPointSet::of(CoreHookPoint::PreToolUse).with(CoreHookPoint::PostToolUse),
        HookEntryConfig::default(),
    )?;
    assert!(chain.has_subscribers(CoreHookPoint::PostToolUse));
    assert_eq!(chain.remove_by_name("healthy_sibling"), 1);
    assert!(!chain.has_subscribers(CoreHookPoint::PostToolUse));

    // StreamEvent 同步到异步 Pending 续跑 + panic 隔离 + once 消费
    let mut stream_chain = HookChain::new();
    stream_chain.try_push_for_point(
        Box::new(AsyncStreamHook {
            name: "async_ok_once",
            should_panic: false,
        }),
        CoreHookPoint::StreamEvent,
        HookEntryConfig {
            once: true,
            ..Default::default()
        },
    )?;
    stream_chain.try_push_for_point(
        Box::new(AsyncStreamHook {
            name: "async_panic",
            should_panic: true,
        }),
        CoreHookPoint::StreamEvent,
        HookEntryConfig::default(),
    )?;
    let delta = ModelStreamDelta::Text {
        text: Arc::from("tok"),
    };
    stream_chain
        .on_stream_event(StreamEventContext {
            session_id: SessionId::now_v7(),
            turn: TurnIndex::new(1),
            request_id: RequestId::now_v7(),
            chunk_index: 0,
            delta: &delta,
            subagent: None,
        })
        .await?;
    assert_eq!(stream_chain.len(), 1); // async_ok_once 已消费，async_panic 保留
    assert_eq!(
        stream_chain.take_failures().first().map(|f| f.kind),
        Some(HookFailureKind::Panic)
    );

    // UTF-8 多字节 1 KiB 拒绝原因截断
    let long_zh: Arc<str> = Arc::from("禁".repeat(500));
    let capped = cap_denial_reason(long_zh);
    assert!(capped.len() <= MAX_HOOK_DENIAL_REASON_BYTES);
    assert_eq!(capped.len(), 1023);
    assert_eq!(truncate_utf8_bytes("中", 2), "");
    assert_eq!(truncate_utf8_bytes("中", 3), "中");

    let usage = Usage::default();
    let empty_stop = chain
        .before_stop(sample_stop_ctx(TurnIndex::new(5), &usage, &context, &services))
        .await?;
    assert!(matches!(empty_stop.action, StopHookAction::Allow));
    assert_eq!(chain.stop_guard.claimed_end, Some(TurnEndClaim::Stop));
    Ok(())
}

struct FullCoverageHook {
    name: &'static str,
    health: HookHealth,
    fail_after_compact: bool,
    extra_budget: Option<f64>,
    user_prompt_action: fn() -> UserPromptSubmitAction,
    suggest_retry: bool,
    stream_hits: u32,
}

impl AgentLoopHook for FullCoverageHook {
    fn name(&self) -> &str {
        self.name
    }

    fn health(&self) -> HookHealth {
        self.health
    }

    fn on_session_start<'a>(
        &'a mut self,
        _ctx: SessionStartContext<'a>,
    ) -> HookFuture<'a, SessionStartHookOutcome> {
        HookFuture::ok(SessionStartHookOutcome {
            action: SessionStartAction::Proceed,
            additional_context: smallvec![sample_injection(self.name)],
            initial_prompt: Some(Prompt::user_text(
                PromptId::now_v7(),
                Timestamp::new(1),
                self.name,
            )),
            system_message: Some(Arc::from(self.name)),
        })
    }

    fn on_session_end<'a>(
        &'a mut self,
        _ctx: SessionEndContext<'a>,
    ) -> HookFuture<'a, ObserveHookOutcome> {
        HookFuture::ok(ObserveHookOutcome {
            system_message: Some(Arc::from("session_end")),
        })
    }

    fn on_user_prompt_submit<'a>(
        &'a mut self,
        _ctx: UserPromptSubmitContext<'a>,
    ) -> HookFuture<'a, UserPromptSubmitHookOutcome> {
        HookFuture::ok(UserPromptSubmitHookOutcome {
            action: (self.user_prompt_action)(),
            additional_context: smallvec![sample_injection("prompt_ctx")],
            system_message: None,
        })
    }

    fn on_loop_start<'a>(
        &'a mut self,
        _ctx: LoopStartContext<'a>,
    ) -> HookFuture<'a, ContextHookOutcome> {
        HookFuture::ok(ContextHookOutcome {
            additional_context: smallvec![sample_injection("loop_start")],
            system_message: None,
        })
    }

    fn on_loop_end<'a>(
        &'a mut self,
        _ctx: LoopEndContext<'a>,
    ) -> HookFuture<'a, ObserveHookOutcome> {
        HookFuture::ok(ObserveHookOutcome {
            system_message: Some(Arc::from("loop_end")),
        })
    }

    fn on_turn_end<'a>(
        &'a mut self,
        _ctx: TurnEndContext<'a>,
    ) -> HookFuture<'a, TurnEndHookOutcome> {
        HookFuture::ok(TurnEndHookOutcome {
            action: TurnEndAction::AbortLoop {
                reason: Arc::from("stop loop"),
            },
            followup_injections: smallvec![sample_injection("cleared")],
            system_message: None,
        })
    }

    fn after_compact<'a>(
        &'a mut self,
        _ctx: PostCompactContext<'a>,
    ) -> HookFuture<'a, ContextHookOutcome> {
        if self.fail_after_compact {
            HookFuture::err(HookError::ExecutionFailed {
                detail: Arc::from("compact audit failed"),
            })
        } else {
            HookFuture::ok(ContextHookOutcome {
                additional_context: smallvec![sample_injection("post_compact")],
                system_message: None,
            })
        }
    }

    fn on_before_request<'a>(
        &'a mut self,
        _ctx: BeforeRequestContext<'a>,
    ) -> HookFuture<'a, BeforeRequestHookOutcome> {
        HookFuture::ok(BeforeRequestHookOutcome {
            action: BeforeRequestAction::Proceed,
            ephemeral_injections: smallvec![RequestEphemeralInjection {
                content: vec![PromptContent::text("ephemeral")],
                tag: None,
            }],
            system_message: None,
        })
    }

    fn on_after_request<'a>(
        &'a mut self,
        _ctx: AfterRequestContext<'a>,
    ) -> HookFuture<'a, AfterRequestHookOutcome> {
        HookFuture::ok(AfterRequestHookOutcome {
            extra_budget_units: self.extra_budget,
            system_message: None,
        })
    }

    fn on_stream_event<'a>(&'a mut self, _ctx: StreamEventContext<'a>) -> HookFuture<'a, ()> {
        self.stream_hits += 1;
        HookFuture::ok(())
    }

    fn on_post_tool_use_failure<'a>(
        &'a mut self,
        _ctx: PostToolUseFailureContext<'a>,
    ) -> HookFuture<'a, ContextHookOutcome> {
        HookFuture::ok(ContextHookOutcome {
            additional_context: smallvec![sample_injection("tool_failed")],
            system_message: None,
        })
    }

    fn on_tool_call_deny<'a>(
        &'a mut self,
        _ctx: ToolCallDenyContext<'a>,
    ) -> HookFuture<'a, ToolCallDenyHookOutcome> {
        HookFuture::ok(ToolCallDenyHookOutcome {
            suggest_retry: self.suggest_retry,
            additional_context: smallvec![sample_injection("deny_note")],
            system_message: None,
        })
    }

    fn on_post_tool_batch<'a>(
        &'a mut self,
        _ctx: PostToolBatchContext<'a>,
    ) -> HookFuture<'a, PostToolBatchHookOutcome> {
        HookFuture::ok(PostToolBatchHookOutcome {
            action: PostToolBatchAction::AbortTurn {
                reason: Arc::from("batch abort"),
            },
            additional_context: smallvec![sample_injection("cleared")],
            system_message: None,
        })
    }

    fn on_subagent_start<'a>(
        &'a mut self,
        _ctx: SubagentStartContext<'a>,
    ) -> HookFuture<'a, SubagentStartHookOutcome> {
        HookFuture::ok(SubagentStartHookOutcome {
            action: SubagentStartAction::Deny {
                reason: Arc::from("subagent limit"),
            },
            additional_context: smallvec![sample_injection("cleared")],
            system_message: None,
        })
    }

    fn on_subagent_stop<'a>(
        &'a mut self,
        _ctx: SubagentStopContext<'a>,
    ) -> HookFuture<'a, StopHookOutcome> {
        HookFuture::ok(StopHookOutcome {
            action: StopHookAction::ForceStop {
                reason: Arc::from("subagent done"),
            },
            additional_context: smallvec![],
            system_message: None,
        })
    }

    fn on_tools_update<'a>(
        &'a mut self,
        _ctx: ToolsUpdateContext<'a>,
    ) -> HookFuture<'a, ToolsUpdateHookOutcome> {
        HookFuture::ok(ToolsUpdateHookOutcome {
            action: ToolsUpdateAction::Reject {
                reason: Arc::from("frozen toolset"),
            },
            system_message: None,
        })
    }

    fn on_notification<'a>(
        &'a mut self,
        _ctx: NotificationContext<'a>,
    ) -> HookFuture<'a, ObserveHookOutcome> {
        HookFuture::ok(ObserveHookOutcome {
            system_message: Some(Arc::from("notified")),
        })
    }
}

#[tokio::test]
async fn remaining_lifecycle_model_tool_and_system_hook_points() -> TestResult {
    let services = ServiceMap::new();
    let context = Context::new();
    let usage = Usage::default();
    let mode = ModeName::try_new(Arc::from("default"))?;
    let model = model_id("gpt-5.4")?;
    let t_name = tool_name("bash")?;
    let t_call = tool_call_id("c_1")?;
    let descriptor = ToolDescriptor::core(t_name.clone(), "run", ToolKind::Execute);
    let input = ToolInput::new(json!({}));

    let mut chain = HookChain::new();
    chain.try_push(Box::new(FullCoverageHook {
        name: "h1",
        health: HookHealth::Healthy,
        fail_after_compact: false,
        extra_budget: Some(1.5),
        user_prompt_action: || UserPromptSubmitAction::Block {
            reason: Arc::from("blocked"),
        },
        suggest_retry: false,
        stream_hits: 0,
    }))?;
    chain.try_push(Box::new(FullCoverageHook {
        name: "h2",
        health: HookHealth::Healthy,
        fail_after_compact: false,
        extra_budget: Some(f64::NAN),
        user_prompt_action: || UserPromptSubmitAction::Abort {
            reason: Arc::from("aborted"),
        },
        suggest_retry: true,
        stream_hits: 0,
    }))?;

    let ss = chain
        .on_session_start(SessionStartContext {
            session_id: SessionId::now_v7(),
            origin: SessionOrigin::Created,
            source: SessionStartSource::Startup,
            mode: &mode,
            model_id: &model,
            protocol: ApiProtocol::OpenAiResponses,
            subagent: None,
            services: &services,
        })
        .await?;
    assert_eq!(
        ss.initial_prompt.map(|p| p.text_content()),
        Some("h2".to_owned())
    );
    assert_eq!(ss.system_message.as_deref(), Some("h1\nh2"));

    let se = chain
        .on_session_end(SessionEndContext {
            session_id: SessionId::now_v7(),
            reason: SessionCloseReason::Completed,
            message: None,
            services: &services,
        })
        .await?;
    assert_eq!(se.system_message.as_deref(), Some("session_end\nsession_end"));

    let prompt = Prompt::user_text(PromptId::now_v7(), Timestamp::new(1), "hi");
    let ups = chain
        .on_user_prompt_submit(UserPromptSubmitContext {
            session_id: SessionId::now_v7(),
            turn: Some(TurnIndex::new(1)),
            prompt: &prompt,
            context: &context,
            subagent: None,
            services: &services,
        })
        .await?;
    assert!(matches!(ups.action, UserPromptSubmitAction::Abort { .. }));
    assert!(ups.additional_context.is_empty());

    chain.stop_guard.continuation_count = 3;
    let ls = chain
        .on_loop_start(LoopStartContext {
            session_id: SessionId::now_v7(),
            trigger_prompt_id: None,
            start_turn: TurnIndex::new(1),
            model_id: &model,
            protocol: ApiProtocol::OpenAiResponses,
            context: &context,
            subagent: None,
            services: &services,
        })
        .await?;
    assert_eq!(chain.stop_guard.continuation_count, 0);
    assert_eq!(ls.additional_context.len(), 2);

    let loop_snap = LoopStateSnapshot {
        total_usage: &usage,
        turn_count: 1,
        context_compacted: false,
        outcome: None,
        duration_ms: DurationMs::new(10),
    };
    let le = chain
        .on_loop_end(LoopEndContext {
            session_id: SessionId::now_v7(),
            state: loop_snap,
            context: &context,
            error: None,
            message: None,
            subagent: None,
            services: &services,
        })
        .await?;
    assert!(le.system_message.is_some());

    let turn_snap = TurnStateSnapshot {
        turn: TurnIndex::new(1),
        usage: &usage,
        has_tool_use: false,
        context_compacted: false,
        stop_reason: None,
        duration_ms: DurationMs::new(10),
    };
    let te = chain
        .on_turn_end(TurnEndContext {
            session_id: SessionId::now_v7(),
            turn_state: turn_snap,
            loop_state: loop_snap,
            context: &context,
            subagent: None,
            services: &services,
        })
        .await?;
    assert!(matches!(te.action, TurnEndAction::AbortLoop { .. }));
    assert!(te.followup_injections.is_empty());

    let br = chain
        .on_before_request(BeforeRequestContext {
            session_id: SessionId::now_v7(),
            turn: TurnIndex::new(1),
            request_id: RequestId::now_v7(),
            kind: ModelRequestKind::PrimarySampling,
            model_id: &model,
            protocol: ApiProtocol::OpenAiResponses,
            attempt: 1,
            context: &context,
            subagent: None,
            services: &services,
        })
        .await?;
    assert_eq!(br.ephemeral_injections.len(), 2);

    let ar = chain
        .on_after_request(AfterRequestContext {
            session_id: SessionId::now_v7(),
            turn: TurnIndex::new(1),
            request_id: RequestId::now_v7(),
            kind: ModelRequestKind::PrimarySampling,
            status: ModelRequestStatus::Completed,
            response_id: None,
            model_id: &model,
            protocol: ApiProtocol::OpenAiResponses,
            attempt: 1,
            stop_reason: None,
            usage: Some(&usage),
            error: None,
            duration_ms: DurationMs::new(10),
            subagent: None,
            services: &services,
        })
        .await?;
    assert_eq!(ar.extra_budget_units, Some(1.5));
    assert_eq!(chain.take_failures().len(), 1);

    let delta = ModelStreamDelta::Text {
        text: Arc::from("tok"),
    };
    chain
        .on_stream_event(StreamEventContext {
            session_id: SessionId::now_v7(),
            turn: TurnIndex::new(1),
            request_id: RequestId::now_v7(),
            chunk_index: 0,
            delta: &delta,
            subagent: None,
        })
        .await?;

    let ptf = chain
        .on_post_tool_use_failure(PostToolUseFailureContext {
            session_id: SessionId::now_v7(),
            turn: TurnIndex::new(1),
            tool_call_id: &t_call,
            tool_name: &t_name,
            ordinal: 0,
            descriptor: &descriptor,
            input: &input,
            status: ToolResultStatus::Error,
            error_message: "boom",
            is_interrupt: false,
            duration_ms: DurationMs::new(5),
            subagent: None,
            services: &services,
        })
        .await?;
    assert_eq!(ptf.additional_context.len(), 2);

    let deny_out = chain
        .on_tool_call_deny(ToolCallDenyContext {
            session_id: SessionId::now_v7(),
            turn: TurnIndex::new(1),
            tool_call_id: &t_call,
            tool_name: &t_name,
            ordinal: 0,
            descriptor: &descriptor,
            input: &input,
            source: ToolDenialSource::Hook,
            reason: "blocked",
            subagent: None,
            services: &services,
        })
        .await?;
    assert!(deny_out.suggest_retry);

    let batch = chain
        .on_post_tool_batch(PostToolBatchContext {
            session_id: SessionId::now_v7(),
            turn: TurnIndex::new(1),
            tools: &[],
            context: &context,
            subagent: None,
            services: &services,
        })
        .await?;
    assert!(matches!(batch.action, PostToolBatchAction::AbortTurn { .. }));

    let sub_start = chain
        .on_subagent_start(SubagentStartContext {
            parent_session_id: SessionId::now_v7(),
            agent_session_id: SessionId::now_v7(),
            agent_type: "research",
            mode: &mode,
            model_id: &model,
            services: &services,
        })
        .await?;
    assert!(matches!(sub_start.action, SubagentStartAction::Deny { .. }));

    let sub_stop = chain
        .on_subagent_stop(SubagentStopContext {
            parent_session_id: SessionId::now_v7(),
            agent_session_id: SessionId::now_v7(),
            agent_type: "research",
            turn_state: turn_snap,
            loop_state: loop_snap,
            context: &context,
            stop_hook_active: false,
            continuation_count: 0,
            max_continuations: DEFAULT_MAX_STOP_CONTINUATIONS,
            last_assistant_text: None,
            services: &services,
        })
        .await?;
    assert!(matches!(sub_stop.action, StopHookAction::ForceStop { .. }));

    let tu = chain
        .on_tools_update(ToolsUpdateContext {
            session_id: SessionId::now_v7(),
            turn: Some(TurnIndex::new(1)),
            revision: 1,
            activated: &[],
            deactivated: &[],
            services: &services,
        })
        .await?;
    assert!(matches!(tu.action, ToolsUpdateAction::Reject { .. }));

    let kind = NotificationKind::IdlePrompt;
    let notif = chain
        .on_notification(NotificationContext {
            session_id: SessionId::now_v7(),
            turn: None,
            kind: &kind,
            title: None,
            message: "idle",
            subagent: None,
            services: &services,
        })
        .await?;
    assert_eq!(notif.system_message.as_deref(), Some("notified\nnotified"));

    let mut compact_block_chain = HookChain::new();
    compact_block_chain.try_push_for_point(
        Box::new(FullCoverageHook {
            name: "ac_fail",
            health: HookHealth::Healthy,
            fail_after_compact: true,
            extra_budget: None,
            user_prompt_action: || UserPromptSubmitAction::Proceed,
            suggest_retry: false,
            stream_hits: 0,
        }),
        CoreHookPoint::AfterCompact,
        HookEntryConfig {
            failure_policy: HookFailurePolicy::Block,
            ..Default::default()
        },
    )?;
    let ac_res = compact_block_chain
        .after_compact(PostCompactContext {
            session_id: SessionId::now_v7(),
            turn: Some(TurnIndex::new(1)),
            trigger: CompactionTrigger::Manual,
            strategy: CompactionKind::Summary,
            before_tokens: TokenCount::new(100),
            after_tokens: TokenCount::new(40),
            compacted_items: 2,
            duration_ms: DurationMs::new(10),
            summary: None,
            context: &context,
            subagent: None,
            services: &services,
        })
        .await;
    assert!(matches!(ac_res, Err(HookError::ExecutionFailed { .. })));

    let mut broken_deny_chain = HookChain::new();
    broken_deny_chain.try_push(Box::new(FullCoverageHook {
        name: "broken_deny_hook",
        health: HookHealth::Broken,
        fail_after_compact: false,
        extra_budget: None,
        user_prompt_action: || UserPromptSubmitAction::Proceed,
        suggest_retry: true,
        stream_hits: 0,
    }))?;
    let stripped_deny = broken_deny_chain
        .on_tool_call_deny(ToolCallDenyContext {
            session_id: SessionId::now_v7(),
            turn: TurnIndex::new(1),
            tool_call_id: &t_call,
            tool_name: &t_name,
            ordinal: 0,
            descriptor: &descriptor,
            input: &input,
            source: ToolDenialSource::Hook,
            reason: "blocked",
            subagent: None,
            services: &services,
        })
        .await?;
    assert!(!stripped_deny.suggest_retry);
    assert!(stripped_deny.additional_context.is_empty());
    Ok(())
}
