//! 零侵入包装 `HookChain` 实现 Turn 级与压缩后原子落盘（Fail-Closed，不修改 `aelita-agent-loop`）。

use std::sync::Arc;

use aelita_hooks::{
    AfterRequestContext, AfterRequestHookOutcome, AgentLoopHook, BeforeRequestContext,
    BeforeRequestHookOutcome, ConfigChangeContext, ConfigChangeHookOutcome, ContextHookOutcome,
    HookChain, HookEntryConfig, HookError, HookErrorSeverity, HookFuture, HookHealth,
    LoopEndContext, LoopStartContext, NotificationContext, ObserveHookOutcome,
    PermissionRequestHookContext, PermissionRequestHookOutcome, PostCompactContext,
    PostToolBatchContext, PostToolBatchHookOutcome, PostToolUseContext, PostToolUseFailureContext,
    PostToolUseHookOutcome, PreCompactContext, PreCompactHookOutcome, PreToolUseContext,
    PreToolUseHookOutcome, SessionEndContext, SessionStartContext, SessionStartHookOutcome,
    StopHookContext, StopHookOutcome, StreamEventContext, SubagentStartContext,
    SubagentStartHookOutcome, SubagentStopContext, ToolCallDenyContext, ToolCallDenyHookOutcome,
    ToolsUpdateContext, ToolsUpdateHookOutcome, TurnEndAction, TurnEndContext, TurnEndHookOutcome,
    TurnErrorContext, TurnErrorHookAction, TurnInterruptContext, TurnStartContext,
    TurnStartHookOutcome, UserPromptSubmitContext, UserPromptSubmitHookOutcome,
};
use aelita_types::id::TurnIndex;
use aelita_types::protocol::Usage;

use crate::data::SessionMeta;
use crate::paths::SessionPaths;
use crate::storage::{SessionStorageError, save_context_atomic, save_session_atomic};

use super::types::PersistedSnapshot;
use super::usage::UsageTracker;

/// 每次 `AgentLoop` 运行期独占包装内层 `HookChain`，零拷贝原地更新 `SessionMeta` 并在 Turn 末与压缩后原子落盘。
pub(super) struct SessionPersistHook {
    inner: HookChain,
    paths: Arc<SessionPaths>,
    meta: SessionMeta,
    base_usage: Usage,
    persist_error: Option<SessionStorageError>,
    usage_overflow: bool,
    last_persisted: Option<PersistedSnapshot>,
}

impl SessionPersistHook {
    #[must_use]
    pub(super) const fn new(
        inner: HookChain,
        paths: Arc<SessionPaths>,
        meta: SessionMeta,
    ) -> Self {
        let base_usage = meta.usage;
        Self {
            inner,
            paths,
            meta,
            base_usage,
            persist_error: None,
            usage_overflow: false,
            last_persisted: None,
        }
    }

    /// 运行结束后按值归还全部所有权与锁存错误（零克隆、零 `mem::take`）。
    #[must_use]
    pub(super) fn into_parts(
        self,
    ) -> (
        HookChain,
        Arc<SessionPaths>,
        SessionMeta,
        Option<SessionStorageError>,
        bool,
        Option<PersistedSnapshot>,
    ) {
        (
            self.inner,
            self.paths,
            self.meta,
            self.persist_error,
            self.usage_overflow,
            self.last_persisted,
        )
    }
}

macro_rules! delegate_hook_methods {
    ($( $method:ident ( $ctx:ident ) -> $out:ty );* $(;)?) => {
        $(
            fn $method<'a>(&'a mut self, ctx: $ctx<'a>) -> HookFuture<'a, $out> {
                self.inner.$method(ctx)
            }
        )*
    };
}

impl AgentLoopHook for SessionPersistHook {
    fn name(&self) -> &str {
        self.inner.name()
    }

    fn entry_config(&self) -> HookEntryConfig {
        self.inner.entry_config()
    }

    fn health(&self) -> HookHealth {
        self.inner.health()
    }

    delegate_hook_methods! {
        on_session_start(SessionStartContext) -> SessionStartHookOutcome;
        on_session_end(SessionEndContext) -> ObserveHookOutcome;
        on_user_prompt_submit(UserPromptSubmitContext) -> UserPromptSubmitHookOutcome;
        on_loop_start(LoopStartContext) -> ContextHookOutcome;
        on_loop_end(LoopEndContext) -> ObserveHookOutcome;
        on_turn_start(TurnStartContext) -> TurnStartHookOutcome;
        on_turn_interrupt(TurnInterruptContext) -> ObserveHookOutcome;
        on_turn_error(TurnErrorContext) -> TurnErrorHookAction;
        before_compact(PreCompactContext) -> PreCompactHookOutcome;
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

    fn after_compact<'a>(
        &'a mut self,
        ctx: PostCompactContext<'a>,
    ) -> HookFuture<'a, ContextHookOutcome> {
        HookFuture::pending(async move {
            let inner_res = self.inner.after_compact(ctx).await;
            if let Err(err) = &inner_res
                && err.severity() == HookErrorSeverity::Fatal
            {
                return inner_res;
            }
            self.last_persisted = None;
            if let Err(storage_err) = save_context_atomic(&self.paths, ctx.context).await {
                let detail: Arc<str> = Arc::from(format!(
                    "fail-closed post-compaction persistence error: {storage_err}"
                ));
                self.persist_error = Some(storage_err);
                return Err(HookError::InvalidConfiguration { detail });
            }
            inner_res
        })
    }

    fn on_turn_end<'a>(
        &'a mut self,
        ctx: TurnEndContext<'a>,
    ) -> HookFuture<'a, TurnEndHookOutcome> {
        HookFuture::pending(async move {
            let inner_res = self.inner.on_turn_end(ctx).await;
            if let Err(err) = &inner_res
                && err.severity() == HookErrorSeverity::Fatal
            {
                return inner_res;
            }

            let mut tracker = UsageTracker::from_initial(self.base_usage);
            if tracker.merge(ctx.loop_state.total_usage).is_err() {
                self.usage_overflow = true;
                self.last_persisted = None;
                return Ok(TurnEndHookOutcome {
                    action: TurnEndAction::AbortLoop {
                        reason: Arc::from("session lifetime usage exceeded u64 counter range"),
                    },
                    ..TurnEndHookOutcome::default()
                });
            }

            let next_turn = TurnIndex::new(ctx.turn_state.turn.into_inner().saturating_add(1));
            self.meta.usage = tracker.total;
            self.meta.next_turn = next_turn;

            if let Err(storage_err) =
                save_session_atomic(&self.paths, &self.meta, ctx.context).await
            {
                let reason: Arc<str> = Arc::from(format!(
                    "fail-closed turn-end persistence error: {storage_err}"
                ));
                self.persist_error = Some(storage_err);
                self.last_persisted = None;
                return Ok(TurnEndHookOutcome {
                    action: TurnEndAction::AbortLoop { reason },
                    ..TurnEndHookOutcome::default()
                });
            }

            self.last_persisted = Some(PersistedSnapshot {
                usage: self.meta.usage,
                next_turn: self.meta.next_turn,
                context_len: ctx.context.len(),
            });
            inner_res
        })
    }
}
