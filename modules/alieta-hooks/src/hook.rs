//! Aelita 全生命周期统一 Hook Trait 与零开销默认实现。

use std::fmt::Debug;
use std::future::ready;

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
    PostToolBatchHookOutcome, PostToolUseContext, PostToolUseFailureContext, PostToolUseHookOutcome,
    PreToolUseContext, PreToolUseHookOutcome, ToolCallDenyContext, ToolCallDenyHookOutcome,
    ToolsUpdateContext, ToolsUpdateHookOutcome,
};
use crate::types::{ContextHookOutcome, HookMetadata, ObserveHookOutcome};

/// 全生命周期统一 Hook 契约（`&self + Send + Sync`，默认全透传）。
#[allow(unused_variables)]
pub trait AgentLoopHook: Send + Sync + Debug {
    fn name(&self) -> &str;

    fn metadata(&self) -> HookMetadata {
        HookMetadata::default()
    }

    fn on_session_start<'a>(
        &'a self,
        ctx: SessionStartContext<'a>,
    ) -> BoxFuture<'a, Result<SessionStartHookOutcome, HookError>> {
        Box::pin(ready(Ok(SessionStartHookOutcome::default())))
    }

    fn on_session_end<'a>(
        &'a self,
        ctx: SessionEndContext<'a>,
    ) -> BoxFuture<'a, Result<ObserveHookOutcome, HookError>> {
        Box::pin(ready(Ok(ObserveHookOutcome::default())))
    }

    fn on_user_prompt_submit<'a>(
        &'a self,
        ctx: UserPromptSubmitContext<'a>,
    ) -> BoxFuture<'a, Result<UserPromptSubmitHookOutcome, HookError>> {
        Box::pin(ready(Ok(UserPromptSubmitHookOutcome::default())))
    }

    fn on_loop_start<'a>(
        &'a self,
        ctx: LoopStartContext<'a>,
    ) -> BoxFuture<'a, Result<ContextHookOutcome, HookError>> {
        Box::pin(ready(Ok(ContextHookOutcome::default())))
    }

    fn on_loop_end<'a>(
        &'a self,
        ctx: LoopEndContext<'a>,
    ) -> BoxFuture<'a, Result<ObserveHookOutcome, HookError>> {
        Box::pin(ready(Ok(ObserveHookOutcome::default())))
    }

    fn on_turn_start<'a>(
        &'a self,
        ctx: TurnStartContext<'a>,
    ) -> BoxFuture<'a, Result<TurnStartHookOutcome, HookError>> {
        Box::pin(ready(Ok(TurnStartHookOutcome::default())))
    }

    fn on_turn_end<'a>(
        &'a self,
        ctx: TurnEndContext<'a>,
    ) -> BoxFuture<'a, Result<TurnEndHookOutcome, HookError>> {
        Box::pin(ready(Ok(TurnEndHookOutcome::default())))
    }

    fn on_turn_interrupt<'a>(
        &'a self,
        ctx: TurnInterruptContext<'a>,
    ) -> BoxFuture<'a, Result<ObserveHookOutcome, HookError>> {
        Box::pin(ready(Ok(ObserveHookOutcome::default())))
    }

    fn on_turn_error<'a>(
        &'a self,
        ctx: TurnErrorContext<'a>,
    ) -> BoxFuture<'a, Result<TurnErrorHookAction, HookError>> {
        Box::pin(ready(Ok(TurnErrorHookAction::Pass)))
    }

    fn before_compact<'a>(
        &'a self,
        ctx: PreCompactContext<'a>,
    ) -> BoxFuture<'a, Result<PreCompactHookOutcome, HookError>> {
        Box::pin(ready(Ok(PreCompactHookOutcome::default())))
    }

    fn after_compact<'a>(
        &'a self,
        ctx: PostCompactContext<'a>,
    ) -> BoxFuture<'a, Result<ContextHookOutcome, HookError>> {
        Box::pin(ready(Ok(ContextHookOutcome::default())))
    }

    fn on_before_request<'a>(
        &'a self,
        ctx: BeforeRequestContext<'a>,
    ) -> BoxFuture<'a, Result<BeforeRequestHookOutcome, HookError>> {
        Box::pin(ready(Ok(BeforeRequestHookOutcome::default())))
    }

    fn on_after_request<'a>(
        &'a self,
        ctx: AfterRequestContext<'a>,
    ) -> BoxFuture<'a, Result<AfterRequestHookOutcome, HookError>> {
        Box::pin(ready(Ok(AfterRequestHookOutcome::default())))
    }

    fn on_stream_event<'a>(
        &'a self,
        ctx: StreamEventContext<'a>,
    ) -> BoxFuture<'a, Result<(), HookError>> {
        Box::pin(ready(Ok(())))
    }

    fn on_pre_tool_use<'a>(
        &'a self,
        ctx: PreToolUseContext<'a>,
    ) -> BoxFuture<'a, Result<PreToolUseHookOutcome, HookError>> {
        Box::pin(ready(Ok(PreToolUseHookOutcome::default())))
    }

    fn on_permission_request<'a>(
        &'a self,
        ctx: PermissionRequestHookContext<'a>,
    ) -> BoxFuture<'a, Result<PermissionRequestHookOutcome, HookError>> {
        Box::pin(ready(Ok(PermissionRequestHookOutcome::default())))
    }

    fn on_post_tool_use<'a>(
        &'a self,
        ctx: PostToolUseContext<'a>,
    ) -> BoxFuture<'a, Result<PostToolUseHookOutcome, HookError>> {
        Box::pin(ready(Ok(PostToolUseHookOutcome::default())))
    }

    fn on_post_tool_use_failure<'a>(
        &'a self,
        ctx: PostToolUseFailureContext<'a>,
    ) -> BoxFuture<'a, Result<ContextHookOutcome, HookError>> {
        Box::pin(ready(Ok(ContextHookOutcome::default())))
    }

    fn on_tool_call_deny<'a>(
        &'a self,
        ctx: ToolCallDenyContext<'a>,
    ) -> BoxFuture<'a, Result<ToolCallDenyHookOutcome, HookError>> {
        Box::pin(ready(Ok(ToolCallDenyHookOutcome::default())))
    }

    fn on_post_tool_batch<'a>(
        &'a self,
        ctx: PostToolBatchContext<'a>,
    ) -> BoxFuture<'a, Result<PostToolBatchHookOutcome, HookError>> {
        Box::pin(ready(Ok(PostToolBatchHookOutcome::default())))
    }

    fn before_stop<'a>(
        &'a self,
        ctx: StopHookContext<'a>,
    ) -> BoxFuture<'a, Result<StopHookOutcome, HookError>> {
        Box::pin(ready(Ok(StopHookOutcome::default())))
    }

    fn on_subagent_start<'a>(
        &'a self,
        ctx: SubagentStartContext<'a>,
    ) -> BoxFuture<'a, Result<SubagentStartHookOutcome, HookError>> {
        Box::pin(ready(Ok(SubagentStartHookOutcome::default())))
    }

    fn on_subagent_stop<'a>(
        &'a self,
        ctx: SubagentStopContext<'a>,
    ) -> BoxFuture<'a, Result<StopHookOutcome, HookError>> {
        Box::pin(ready(Ok(StopHookOutcome::default())))
    }

    fn on_tools_update<'a>(
        &'a self,
        ctx: ToolsUpdateContext<'a>,
    ) -> BoxFuture<'a, Result<ToolsUpdateHookOutcome, HookError>> {
        Box::pin(ready(Ok(ToolsUpdateHookOutcome::default())))
    }

    fn on_config_change<'a>(
        &'a self,
        ctx: ConfigChangeContext<'a>,
    ) -> BoxFuture<'a, Result<ConfigChangeHookOutcome, HookError>> {
        Box::pin(ready(Ok(ConfigChangeHookOutcome::default())))
    }

    fn on_notification<'a>(
        &'a self,
        ctx: NotificationContext<'a>,
    ) -> BoxFuture<'a, Result<ObserveHookOutcome, HookError>> {
        Box::pin(ready(Ok(ObserveHookOutcome::default())))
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
