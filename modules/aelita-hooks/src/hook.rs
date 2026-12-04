//! Aelita 单所有权全生命周期统一 Hook Trait、`HookFuture` 零堆分配快速路径与默认透传实现。

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context as TaskContext, Poll};

use futures::future::BoxFuture;

use crate::error::HookError;
use crate::lifecycle::{
    LoopEndContext, LoopStartContext, SessionEndContext, SessionStartContext,
    SessionStartHookOutcome, StopHookContext, StopHookOutcome, SubagentStartContext,
    SubagentStartHookOutcome, SubagentStopContext, TurnEndContext, TurnEndHookOutcome,
    TurnErrorContext, TurnErrorHookAction, TurnInterruptContext, TurnStartContext,
    TurnStartHookOutcome, UserPromptSubmitContext, UserPromptSubmitHookOutcome,
};
use crate::model::{
    AfterRequestContext, AfterRequestHookOutcome, BeforeRequestContext, BeforeRequestHookOutcome,
    PostCompactContext, PreCompactContext, PreCompactHookOutcome, StreamEventContext,
};
use crate::system::{ConfigChangeContext, ConfigChangeHookOutcome, NotificationContext};
use crate::tool::{
    PermissionRequestHookContext, PermissionRequestHookOutcome, PostToolBatchContext,
    PostToolBatchHookOutcome, PostToolUseContext, PostToolUseFailureContext,
    PostToolUseHookOutcome, PreToolUseContext, PreToolUseHookOutcome, ToolCallDenyContext,
    ToolCallDenyHookOutcome, ToolsUpdateContext, ToolsUpdateHookOutcome,
};
use crate::types::{ContextHookOutcome, HookEntryConfig, HookHealth, ObserveHookOutcome};

/// 面向对象安全 `dyn AgentLoopHook` 的零堆分配快速路径 Future：
/// - 同步/透传/未订阅路径走 `Ready`，**零堆分配**；
/// - 真正异步挂起路径走 `Pending(BoxFuture)`，保持 `Box<dyn AgentLoopHook>` 对象安全。
pub enum HookFuture<'a, T> {
    Ready(Option<Result<T, HookError>>),
    Pending(BoxFuture<'a, Result<T, HookError>>),
}

impl<'a, T> HookFuture<'a, T> {
    #[inline]
    #[must_use]
    pub const fn ready(result: Result<T, HookError>) -> Self {
        Self::Ready(Some(result))
    }

    #[inline]
    #[must_use]
    pub const fn ok(value: T) -> Self {
        Self::Ready(Some(Ok(value)))
    }

    #[inline]
    #[must_use]
    pub const fn err(error: HookError) -> Self {
        Self::Ready(Some(Err(error)))
    }

    #[inline]
    #[must_use]
    pub fn pending<F>(fut: F) -> Self
    where
        F: Future<Output = Result<T, HookError>> + Send + 'a,
    {
        Self::Pending(Box::pin(fut))
    }
}

impl<T: Unpin> Future for HookFuture<'_, T> {
    type Output = Result<T, HookError>;

    #[inline]
    fn poll(self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<Self::Output> {
        match self.get_mut() {
            Self::Ready(slot) => match slot.take() {
                Some(result) => Poll::Ready(result),
                None => Poll::Ready(Err(HookError::ExecutionFailed {
                    detail: Arc::from("HookFuture polled after completion"),
                })),
            },
            Self::Pending(fut) => fut.as_mut().poll(cx),
        }
    }
}

/// 全生命周期单所有权 Hook 契约（`Send` + `&mut self`，零锁，默认零分配透传）。
#[allow(unused_variables)]
pub trait AgentLoopHook: Send {
    /// 用于审计归因与按名注销的稳定非空名称。
    fn name(&self) -> &str;

    /// 核心运行期治理属性（失败策略、`deny_only`、`once`、订阅点集合）。
    fn entry_config(&self) -> HookEntryConfig {
        HookEntryConfig::default()
    }

    /// 单次执行后的健康状态；返回 `HookHealth::Broken` 时，组合链单向剥离改写与上下文注入，仅保留拒绝/阻断。
    fn health(&self) -> HookHealth {
        HookHealth::Healthy
    }

    fn on_session_start<'a>(
        &'a mut self,
        ctx: SessionStartContext<'a>,
    ) -> HookFuture<'a, SessionStartHookOutcome> {
        HookFuture::ok(SessionStartHookOutcome::default())
    }

    fn on_session_end<'a>(
        &'a mut self,
        ctx: SessionEndContext<'a>,
    ) -> HookFuture<'a, ObserveHookOutcome> {
        HookFuture::ok(ObserveHookOutcome::default())
    }

    fn on_user_prompt_submit<'a>(
        &'a mut self,
        ctx: UserPromptSubmitContext<'a>,
    ) -> HookFuture<'a, UserPromptSubmitHookOutcome> {
        HookFuture::ok(UserPromptSubmitHookOutcome::default())
    }

    fn on_loop_start<'a>(
        &'a mut self,
        ctx: LoopStartContext<'a>,
    ) -> HookFuture<'a, ContextHookOutcome> {
        HookFuture::ok(ContextHookOutcome::default())
    }

    fn on_loop_end<'a>(
        &'a mut self,
        ctx: LoopEndContext<'a>,
    ) -> HookFuture<'a, ObserveHookOutcome> {
        HookFuture::ok(ObserveHookOutcome::default())
    }

    fn on_turn_start<'a>(
        &'a mut self,
        ctx: TurnStartContext<'a>,
    ) -> HookFuture<'a, TurnStartHookOutcome> {
        HookFuture::ok(TurnStartHookOutcome::default())
    }

    fn on_turn_end<'a>(
        &'a mut self,
        ctx: TurnEndContext<'a>,
    ) -> HookFuture<'a, TurnEndHookOutcome> {
        HookFuture::ok(TurnEndHookOutcome::default())
    }

    fn on_turn_interrupt<'a>(
        &'a mut self,
        ctx: TurnInterruptContext<'a>,
    ) -> HookFuture<'a, ObserveHookOutcome> {
        HookFuture::ok(ObserveHookOutcome::default())
    }

    fn on_turn_error<'a>(
        &'a mut self,
        ctx: TurnErrorContext<'a>,
    ) -> HookFuture<'a, TurnErrorHookAction> {
        HookFuture::ok(TurnErrorHookAction::Pass)
    }

    fn before_compact<'a>(
        &'a mut self,
        ctx: PreCompactContext<'a>,
    ) -> HookFuture<'a, PreCompactHookOutcome> {
        HookFuture::ok(PreCompactHookOutcome::default())
    }

    fn after_compact<'a>(
        &'a mut self,
        ctx: PostCompactContext<'a>,
    ) -> HookFuture<'a, ContextHookOutcome> {
        HookFuture::ok(ContextHookOutcome::default())
    }

    fn on_before_request<'a>(
        &'a mut self,
        ctx: BeforeRequestContext<'a>,
    ) -> HookFuture<'a, BeforeRequestHookOutcome> {
        HookFuture::ok(BeforeRequestHookOutcome::default())
    }

    fn on_after_request<'a>(
        &'a mut self,
        ctx: AfterRequestContext<'a>,
    ) -> HookFuture<'a, AfterRequestHookOutcome> {
        HookFuture::ok(AfterRequestHookOutcome::default())
    }

    fn on_stream_event<'a>(&'a mut self, ctx: StreamEventContext<'a>) -> HookFuture<'a, ()> {
        HookFuture::ok(())
    }

    fn on_pre_tool_use<'a>(
        &'a mut self,
        ctx: PreToolUseContext<'a>,
    ) -> HookFuture<'a, PreToolUseHookOutcome> {
        HookFuture::ok(PreToolUseHookOutcome::default())
    }

    fn on_permission_request<'a>(
        &'a mut self,
        ctx: PermissionRequestHookContext<'a>,
    ) -> HookFuture<'a, PermissionRequestHookOutcome> {
        HookFuture::ok(PermissionRequestHookOutcome::default())
    }

    fn on_post_tool_use<'a>(
        &'a mut self,
        ctx: PostToolUseContext<'a>,
    ) -> HookFuture<'a, PostToolUseHookOutcome> {
        HookFuture::ok(PostToolUseHookOutcome::default())
    }

    fn on_post_tool_use_failure<'a>(
        &'a mut self,
        ctx: PostToolUseFailureContext<'a>,
    ) -> HookFuture<'a, ContextHookOutcome> {
        HookFuture::ok(ContextHookOutcome::default())
    }

    fn on_tool_call_deny<'a>(
        &'a mut self,
        ctx: ToolCallDenyContext<'a>,
    ) -> HookFuture<'a, ToolCallDenyHookOutcome> {
        HookFuture::ok(ToolCallDenyHookOutcome::default())
    }

    fn on_post_tool_batch<'a>(
        &'a mut self,
        ctx: PostToolBatchContext<'a>,
    ) -> HookFuture<'a, PostToolBatchHookOutcome> {
        HookFuture::ok(PostToolBatchHookOutcome::default())
    }

    fn before_stop<'a>(&'a mut self, ctx: StopHookContext<'a>) -> HookFuture<'a, StopHookOutcome> {
        HookFuture::ok(StopHookOutcome::default())
    }

    fn on_subagent_start<'a>(
        &'a mut self,
        ctx: SubagentStartContext<'a>,
    ) -> HookFuture<'a, SubagentStartHookOutcome> {
        HookFuture::ok(SubagentStartHookOutcome::default())
    }

    fn on_subagent_stop<'a>(
        &'a mut self,
        ctx: SubagentStopContext<'a>,
    ) -> HookFuture<'a, StopHookOutcome> {
        HookFuture::ok(StopHookOutcome::default())
    }

    fn on_tools_update<'a>(
        &'a mut self,
        ctx: ToolsUpdateContext<'a>,
    ) -> HookFuture<'a, ToolsUpdateHookOutcome> {
        HookFuture::ok(ToolsUpdateHookOutcome::default())
    }

    fn on_config_change<'a>(
        &'a mut self,
        ctx: ConfigChangeContext<'a>,
    ) -> HookFuture<'a, ConfigChangeHookOutcome> {
        HookFuture::ok(ConfigChangeHookOutcome::default())
    }

    fn on_notification<'a>(
        &'a mut self,
        ctx: NotificationContext<'a>,
    ) -> HookFuture<'a, ObserveHookOutcome> {
        HookFuture::ok(ObserveHookOutcome::default())
    }
}

/// 零开销默认透传实现。
#[derive(Debug, Default, Clone, Copy)]
pub struct NoopAgentLoopHook;

impl AgentLoopHook for NoopAgentLoopHook {
    fn name(&self) -> &str {
        "noop"
    }
}
