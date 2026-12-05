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
    pub fn pending<F: Future<Output = Result<T, HookError>> + Send + 'a>(fut: F) -> Self {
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

macro_rules! default_hook_methods {
    ($( $method:ident ( $ctx:ident ) -> $out:ty );* $(;)?) => {
        $( fn $method<'a>(&'a mut self, _ctx: $ctx<'a>) -> HookFuture<'a, $out> { HookFuture::ok(<$out>::default()) } )*
    };
}

pub trait AgentLoopHook: Send {
    fn name(&self) -> &str;
    fn entry_config(&self) -> HookEntryConfig {
        HookEntryConfig::default()
    }
    fn health(&self) -> HookHealth {
        HookHealth::Healthy
    }

    default_hook_methods! {
        on_session_start(SessionStartContext) -> SessionStartHookOutcome;
        on_session_end(SessionEndContext) -> ObserveHookOutcome;
        on_user_prompt_submit(UserPromptSubmitContext) -> UserPromptSubmitHookOutcome;
        on_loop_start(LoopStartContext) -> ContextHookOutcome;
        on_loop_end(LoopEndContext) -> ObserveHookOutcome;
        on_turn_start(TurnStartContext) -> TurnStartHookOutcome;
        on_turn_end(TurnEndContext) -> TurnEndHookOutcome;
        on_turn_interrupt(TurnInterruptContext) -> ObserveHookOutcome;
        on_turn_error(TurnErrorContext) -> TurnErrorHookAction;
        before_compact(PreCompactContext) -> PreCompactHookOutcome;
        after_compact(PostCompactContext) -> ContextHookOutcome;
        on_before_request(BeforeRequestContext) -> BeforeRequestHookOutcome;
        on_after_request(AfterRequestContext) -> AfterRequestHookOutcome;
        on_stream_event(StreamEventContext) -> ();
        on_pre_tool_use(PreToolUseContext) -> PreToolUseHookOutcome;
        on_permission_request(PermissionRequestHookContext) -> PermissionRequestHookOutcome;
        on_post_tool_use(PostToolUseContext) -> PostToolUseHookOutcome;
        on_post_tool_use_failure(PostToolUseFailureContext) -> ContextHookOutcome;
        on_tool_call_deny(ToolCallDenyContext) -> ToolCallDenyHookOutcome;
        on_post_tool_batch(PostToolBatchContext) -> PostToolBatchHookOutcome;
        before_stop(StopHookContext) -> StopHookOutcome;
        on_subagent_start(SubagentStartContext) -> SubagentStartHookOutcome;
        on_subagent_stop(SubagentStopContext) -> StopHookOutcome;
        on_tools_update(ToolsUpdateContext) -> ToolsUpdateHookOutcome;
        on_config_change(ConfigChangeContext) -> ConfigChangeHookOutcome;
        on_notification(NotificationContext) -> ObserveHookOutcome;
    }
}

#[derive(Debug, Default, Clone, Copy)]
pub struct NoopAgentLoopHook;
impl AgentLoopHook for NoopAgentLoopHook {
    fn name(&self) -> &str {
        "noop"
    }
}
