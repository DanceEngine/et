//! 单所有权零锁 `HookChain`：O(1) 订阅位图短路、零分配 `HookFuture` 热路径、同步/异步 panic 隔离与故障审计。

#[macro_use]
mod dispatch;
mod lifecycle;
mod model;
mod tool;

use std::any::Any;
use std::fmt::{self, Debug, Formatter};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;

use aelita_events::{Event, Observation};
use aelita_types::id::{HookName, TurnIndex};
use futures::FutureExt;
use futures::future::BoxFuture;
use smallvec::SmallVec;

use crate::constants::DEFAULT_MAX_STOP_CONTINUATIONS;
use crate::error::{HookError, HookErrorSeverity};
use crate::hook::{AgentLoopHook, HookFuture};
use crate::lifecycle::{
    LoopEndContext, LoopStartContext, SessionEndContext, SessionStartContext,
    SessionStartHookOutcome, StopHookAction, StopHookContext, StopHookOutcome,
    SubagentStartContext, SubagentStartHookOutcome, SubagentStopContext, TurnEndContext,
    TurnEndHookOutcome, TurnErrorContext, TurnErrorHookAction, TurnInterruptContext,
    TurnStartContext, TurnStartHookOutcome, UserPromptSubmitContext, UserPromptSubmitHookOutcome,
};
use crate::merge::merge_system_message;
use crate::model::{
    AfterRequestContext, AfterRequestHookOutcome, BeforeRequestContext, BeforeRequestHookOutcome,
    PostCompactContext, PreCompactContext, PreCompactHookOutcome, StreamEventContext,
};
use crate::sanitize::{
    cap_denial_reason, sanitize_context_outcome, sanitize_observe, sanitize_stop,
    validate_entry_config,
};
use crate::stop_guard::{StopGuard, TurnEndClaim};
use crate::system::{ConfigChangeContext, ConfigChangeHookOutcome, NotificationContext};
use crate::tool::{
    PermissionRequestHookContext, PermissionRequestHookOutcome, PostToolBatchContext,
    PostToolBatchHookOutcome, PostToolUseContext, PostToolUseFailureContext,
    PostToolUseHookOutcome, PreToolUseContext, PreToolUseHookOutcome, ToolCallDenyContext,
    ToolCallDenyHookOutcome, ToolsUpdateContext, ToolsUpdateHookOutcome,
};
use crate::types::{
    ContextHookOutcome, CoreHookPoint, HookEntryConfig, HookFailurePolicy, HookFailureRecord,
    HookHealth, HookPointSet, ObserveHookOutcome,
};

const DEFAULT_CHAIN_NAME: &str = "hook_chain";

enum ChainName {
    Static(&'static str),
    Validated(HookName),
}

impl ChainName {
    fn as_str(&self) -> &str {
        match self {
            Self::Static(name) => name,
            Self::Validated(name) => name.as_str(),
        }
    }
}

struct EntryNames<'a>(&'a [HookEntry]);

impl Debug for EntryNames<'_> {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_list()
            .entries(
                self.0
                    .iter()
                    .filter(|entry| !entry.consumed)
                    .map(|entry| entry.name.as_str()),
            )
            .finish()
    }
}

pub(super) struct HookEntry {
    pub(super) name: HookName,
    pub(super) config: HookEntryConfig,
    pub(super) hook: Box<dyn AgentLoopHook>,
    pub(super) consumed: bool,
}

pub(super) enum FailureHandling {
    PropagateFatal(HookError),
    Block { reason: Arc<str>, err: HookError },
    Continue,
}

pub(super) enum SyncOrPending<'a, T> {
    Ready(Result<T, HookError>),
    Pending(BoxFuture<'a, Result<T, HookError>>),
}

#[derive(Clone, Copy)]
enum ObserveCall<'a> {
    SessionEnd(SessionEndContext<'a>),
    LoopEnd(LoopEndContext<'a>),
    TurnInterrupt(TurnInterruptContext<'a>),
    Notification(NotificationContext<'a>),
}

#[derive(Clone, Copy)]
enum ContextCall<'a> {
    LoopStart(LoopStartContext<'a>),
    AfterCompact(PostCompactContext<'a>),
    PostToolUseFailure(PostToolUseFailureContext<'a>),
}

#[derive(Clone, Copy)]
enum StopCall<'a> {
    BeforeStop(StopHookContext<'a>),
    SubagentStop(SubagentStopContext<'a>),
}

/// 单所有权零锁 Hook 组合链；自身实现 [`AgentLoopHook`]，可透明传入 `AgentLoop`。
pub struct HookChain {
    name: ChainName,
    pub(super) entries: Vec<HookEntry>,
    pub(super) subscribed_mask: HookPointSet,
    pub(super) needs_purge: bool,
    pub stop_guard: StopGuard,
    pub(super) observation: Option<Observation>,
    pub(super) failures: Vec<HookFailureRecord>,
}

impl Default for HookChain {
    fn default() -> Self {
        Self::new()
    }
}

impl Debug for HookChain {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_struct("HookChain")
            .field("name", &self.name.as_str())
            .field("entries", &EntryNames(&self.entries))
            .field("stop_guard", &self.stop_guard)
            .field("has_observation", &self.observation.is_some())
            .field("failure_count", &self.failures.len())
            .finish()
    }
}

impl HookChain {
    #[must_use]
    pub const fn new() -> Self {
        Self {
            name: ChainName::Static(DEFAULT_CHAIN_NAME),
            entries: Vec::new(),
            subscribed_mask: HookPointSet::EMPTY,
            needs_purge: false,
            stop_guard: StopGuard::new(DEFAULT_MAX_STOP_CONTINUATIONS),
            observation: None,
            failures: Vec::new(),
        }
    }

    pub fn try_with_name(mut self, name: impl Into<Arc<str>>) -> Result<Self, HookError> {
        let validated = HookName::try_new(name.into()).map_err(|err| {
            HookError::InvalidConfiguration {
                detail: Arc::from(format!("invalid hook chain name: {err}")),
            }
        })?;
        self.name = ChainName::Validated(validated);
        Ok(self)
    }

    #[must_use]
    pub fn with_observation(mut self, observation: Observation) -> Self {
        self.observation = Some(observation);
        self
    }

    #[must_use]
    pub fn with_max_stop_continuations(mut self, max_continuations: u32) -> Self {
        self.stop_guard.max_continuations = max_continuations;
        self
    }

    /// O(1) 判断当前链上是否存在订阅该扩展点的活跃 Hook（供热路径零开销跳过上下文构造）。
    #[must_use]
    pub const fn has_subscribers(&self, point: CoreHookPoint) -> bool {
        self.subscribed_mask.contains(point)
    }

    /// 使用 Hook 自声明的 `entry_config()` 注册到链尾。
    pub fn try_push(&mut self, hook: Box<dyn AgentLoopHook>) -> Result<(), HookError> {
        let config = hook.entry_config();
        self.try_push_with_config(hook, config)
    }

    /// 使用显式 [`HookEntryConfig`] 注册到链尾，入口校验 `Block` 策略合法性与名称非空。
    pub fn try_push_with_config(
        &mut self,
        hook: Box<dyn AgentLoopHook>,
        config: HookEntryConfig,
    ) -> Result<(), HookError> {
        validate_entry_config(config)?;
        let name = HookName::try_new(Arc::from(hook.name())).map_err(|err| {
            HookError::InvalidConfiguration {
                detail: Arc::from(format!("invalid hook name: {err}")),
            }
        })?;
        let points_mask = match config.points {
            Some(points) => points,
            None => HookPointSet::ALL,
        };
        self.subscribed_mask = self.subscribed_mask.union(points_mask);
        self.entries.push(HookEntry {
            name,
            config,
            hook,
            consumed: false,
        });
        Ok(())
    }

    /// 绑定到单个扩展点注册；若该点禁止 `HookFailurePolicy::Block` 则立即返回 `Err(HookError::InvalidConfiguration)`。
    pub fn try_push_for_point(
        &mut self,
        hook: Box<dyn AgentLoopHook>,
        point: CoreHookPoint,
        config: HookEntryConfig,
    ) -> Result<(), HookError> {
        self.try_push_for_points(hook, HookPointSet::of(point), config)
    }

    /// 绑定到指定扩展点集合注册；入口统一校验非空与 `Block` 合法性。
    pub fn try_push_for_points(
        &mut self,
        hook: Box<dyn AgentLoopHook>,
        points: HookPointSet,
        mut config: HookEntryConfig,
    ) -> Result<(), HookError> {
        config.points = Some(points);
        self.try_push_with_config(hook, config)
    }

    /// 按稳定名称注销所有匹配 Hook，返回移除条目数。
    pub fn remove_by_name(&mut self, name: &str) -> usize {
        if self.needs_purge {
            self.purge_consumed();
        }
        let before = self.entries.len();
        self.entries.retain(|entry| entry.name.as_str() != name);
        let removed = before.saturating_sub(self.entries.len());
        if removed > 0 {
            self.recompute_subscribed_mask();
        }
        removed
    }

    #[must_use]
    pub fn len(&self) -> usize {
        if self.needs_purge {
            self.entries.iter().filter(|entry| !entry.consumed).count()
        } else {
            self.entries.len()
        }
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    #[must_use]
    pub fn failures(&self) -> &[HookFailureRecord] {
        &self.failures
    }

    /// 取出并清空已累积的结构化故障审计记录。
    pub fn take_failures(&mut self) -> Vec<HookFailureRecord> {
        self.failures.split_off(0)
    }

    pub(super) fn purge_consumed(&mut self) {
        let before = self.entries.len();
        self.entries.retain(|entry| !entry.consumed);
        self.needs_purge = false;
        if self.entries.len() != before {
            self.recompute_subscribed_mask();
        }
    }

    fn recompute_subscribed_mask(&mut self) {
        let mut mask = HookPointSet::EMPTY;
        for entry in &self.entries {
            if !entry.consumed {
                mask = mask.union(entry_points_mask(entry));
            }
        }
        self.subscribed_mask = mask;
    }

    async fn run_observe_point<'a>(
        &'a mut self,
        point: CoreHookPoint,
        turn: Option<TurnIndex>,
        call: ObserveCall<'a>,
    ) -> Result<ObserveHookOutcome, HookError> {
        let mut system_message = None;
        for_each_hook_entry!(self, point, turn, entry => match call {
            ObserveCall::SessionEnd(ctx) => entry.hook.on_session_end(ctx),
            ObserveCall::LoopEnd(ctx) => entry.hook.on_loop_end(ctx),
            ObserveCall::TurnInterrupt(ctx) => entry.hook.on_turn_interrupt(ctx),
            ObserveCall::Notification(ctx) => entry.hook.on_notification(ctx),
        }, on_ok(raw, health) => {
            mark_consumed_if_once(entry, health);
            let outcome = sanitize_observe(raw, health);
            merge_system_message(&mut system_message, outcome.system_message);
        }, on_block(_reason, _err) => {});
        Ok(ObserveHookOutcome { system_message })
    }

    async fn run_context_point<'a>(
        &'a mut self,
        point: CoreHookPoint,
        turn: Option<TurnIndex>,
        call: ContextCall<'a>,
    ) -> Result<ContextHookOutcome, HookError> {
        let mut additional_context = SmallVec::new();
        let mut system_message = None;
        let mut block_err = None;
        for_each_hook_entry!(self, point, turn, entry => match call {
            ContextCall::LoopStart(ctx) => entry.hook.on_loop_start(ctx),
            ContextCall::AfterCompact(ctx) => entry.hook.after_compact(ctx),
            ContextCall::PostToolUseFailure(ctx) => entry.hook.on_post_tool_use_failure(ctx),
        }, on_ok(raw, health) => {
            mark_consumed_if_once(entry, health);
            let outcome = sanitize_context_outcome(raw, health);
            additional_context.extend(outcome.additional_context);
            merge_system_message(&mut system_message, outcome.system_message);
        }, on_block(_reason, err) => {
            block_err = Some(err);
            break;
        });
        if let Some(err) = block_err {
            return Err(err);
        }
        Ok(ContextHookOutcome {
            additional_context,
            system_message,
        })
    }

    async fn run_stop_point<'a>(
        &'a mut self,
        point: CoreHookPoint,
        turn: TurnIndex,
        effective_count: u32,
        effective_max: u32,
        call: StopCall<'a>,
    ) -> Result<StopHookOutcome, HookError> {
        let mut force_stop: Option<Arc<str>> = None;
        let mut feedbacks: SmallVec<[Arc<str>; 2]> = SmallVec::new();
        let mut additional_context = SmallVec::new();
        let mut system_message = None;

        for_each_hook_entry!(self, point, Some(turn), entry => match call {
            StopCall::BeforeStop(ctx) => entry.hook.before_stop(ctx),
            StopCall::SubagentStop(ctx) => entry.hook.on_subagent_stop(ctx),
        }, on_ok(raw, health) => {
            mark_consumed_if_once(entry, health);
            let outcome = sanitize_stop(raw, health);
            merge_system_message(&mut system_message, outcome.system_message);
            match outcome.action {
                StopHookAction::ForceStop { reason } => {
                    force_stop = Some(cap_denial_reason(reason));
                    feedbacks.clear();
                    additional_context.clear();
                    break;
                }
                StopHookAction::Continue { feedback } => {
                    feedbacks.push(feedback);
                    additional_context.extend(outcome.additional_context);
                }
                StopHookAction::Allow => {
                    additional_context.extend(outcome.additional_context);
                }
            }
        }, on_block(_reason, _err) => {});

        let merged_action = if let Some(reason) = force_stop {
            StopHookAction::ForceStop { reason }
        } else if let Some(feedback) = join_owned_arc_strs(feedbacks, "\n\n") {
            StopHookAction::Continue { feedback }
        } else {
            StopHookAction::Allow
        };

        let resolved_action = self.stop_guard.resolve_stop_action_with_limit(
            turn,
            merged_action,
            effective_count,
            effective_max,
        );
        Ok(StopHookOutcome {
            action: resolved_action,
            additional_context,
            system_message,
        })
    }
}

pub(super) fn entry_points_mask(entry: &HookEntry) -> HookPointSet {
    match entry.config.points {
        Some(points) => points,
        None => HookPointSet::ALL,
    }
}

pub(super) fn entry_matches(entry: &HookEntry, point: CoreHookPoint) -> bool {
    !entry.consumed && entry.config.points.is_none_or(|set| set.contains(point))
}

pub(super) fn mark_consumed_if_once(entry: &mut HookEntry, health: HookHealth) {
    if entry.config.once && health == HookHealth::Healthy {
        entry.consumed = true;
    }
}

pub(super) fn invoke_sync_or_pending<'a, T, F>(call: F) -> SyncOrPending<'a, T>
where
    F: FnOnce() -> HookFuture<'a, T>,
{
    match catch_unwind(AssertUnwindSafe(call)) {
        Ok(HookFuture::Ready(Some(result))) => SyncOrPending::Ready(result),
        Ok(HookFuture::Ready(None)) => SyncOrPending::Ready(Err(HookError::ExecutionFailed {
            detail: Arc::from("HookFuture returned empty Ready slot"),
        })),
        Ok(HookFuture::Pending(fut)) => SyncOrPending::Pending(fut),
        Err(payload) => SyncOrPending::Ready(Err(HookError::Panicked {
            detail: panic_payload_to_arc(payload),
        })),
    }
}

pub(super) async fn await_guarded_pending<T>(
    fut: BoxFuture<'_, Result<T, HookError>>,
) -> Result<T, HookError> {
    match AssertUnwindSafe(fut).catch_unwind().await {
        Ok(result) => result,
        Err(payload) => Err(HookError::Panicked {
            detail: panic_payload_to_arc(payload),
        }),
    }
}

pub(super) async fn invoke_guarded<'a, T, F>(call: F) -> Result<T, HookError>
where
    F: FnOnce() -> HookFuture<'a, T>,
{
    match invoke_sync_or_pending(call) {
        SyncOrPending::Ready(result) => result,
        SyncOrPending::Pending(fut) => await_guarded_pending(fut).await,
    }
}

pub(super) fn panic_payload_to_arc(payload: Box<dyn Any + Send>) -> Arc<str> {
    if let Some(msg) = payload.downcast_ref::<&str>() {
        Arc::from(*msg)
    } else if let Some(msg) = payload.downcast_ref::<String>() {
        Arc::from(msg.as_str())
    } else {
        Arc::from("non-string panic payload")
    }
}

fn join_owned_arc_strs(parts: SmallVec<[Arc<str>; 2]>, sep: &str) -> Option<Arc<str>> {
    if parts.is_empty() {
        return None;
    }
    let non_empty_count = parts.iter().filter(|part| !part.is_empty()).count();
    if non_empty_count == 0 {
        return parts.into_iter().next();
    }
    if non_empty_count == 1 {
        return parts.into_iter().find(|part| !part.is_empty());
    }
    let total_len = parts
        .iter()
        .filter(|part| !part.is_empty())
        .map(|part| part.len())
        .sum::<usize>()
        .saturating_add(sep.len().saturating_mul(non_empty_count.saturating_sub(1)));
    let mut joined = String::with_capacity(total_len);
    for (idx, part) in parts.into_iter().filter(|p| !p.is_empty()).enumerate() {
        if idx > 0 {
            joined.push_str(sep);
        }
        joined.push_str(&part);
    }
    Some(Arc::from(joined))
}

fn record_failure(
    failures: &mut Vec<HookFailureRecord>,
    observation: Option<&Observation>,
    hook_name: &HookName,
    point: CoreHookPoint,
    turn: Option<TurnIndex>,
    err: &HookError,
) {
    let kind = err.failure_kind();
    let message: Arc<str> = Arc::from(format!("{err}"));

    if let Some(tx) = observation {
        if let Some(hook_point) = point.to_event_hook_point() {
            let event = Event::HookFailed {
                turn,
                hook_name: hook_name.clone(),
                hook_point,
                failure: kind,
                message: Arc::clone(&message),
            };
            if let Err(send_err) = tx.try_send(event) {
                tracing::warn!(
                    hook = %hook_name,
                    ?point,
                    ?turn,
                    error = %send_err,
                    "failed to emit Event::HookFailed to observation channel"
                );
            }
        } else {
            tracing::warn!(
                hook = %hook_name,
                ?point,
                ?turn,
                ?kind,
                %message,
                "hook failed on point without aelita-events::HookPoint mapping yet"
            );
        }
    } else {
        tracing::warn!(hook = %hook_name, ?point, ?turn, ?kind, %message, "hook failed");
    }

    failures.push(HookFailureRecord {
        hook_name: hook_name.clone(),
        point,
        turn,
        kind,
        message,
    });
}

pub(super) fn handle_entry_error_fields(
    failures: &mut Vec<HookFailureRecord>,
    observation: Option<&Observation>,
    hook_name: &HookName,
    config: HookEntryConfig,
    point: CoreHookPoint,
    turn: Option<TurnIndex>,
    err: HookError,
) -> FailureHandling {
    record_failure(failures, observation, hook_name, point, turn, &err);
    if err.severity() == HookErrorSeverity::Fatal {
        return FailureHandling::PropagateFatal(err);
    }
    if config.failure_policy == HookFailurePolicy::Block && point.supports_failure_block() {
        let reason = cap_denial_reason(Arc::from(format!("hook '{hook_name}' failed: {err}")));
        return FailureHandling::Block { reason, err };
    }
    FailureHandling::Continue
}

pub(super) fn handle_entry_error(
    failures: &mut Vec<HookFailureRecord>,
    observation: Option<&Observation>,
    entry: &HookEntry,
    point: CoreHookPoint,
    turn: Option<TurnIndex>,
    err: HookError,
) -> FailureHandling {
    handle_entry_error_fields(
        failures,
        observation,
        &entry.name,
        entry.config,
        point,
        turn,
        err,
    )
}

impl AgentLoopHook for HookChain {
    fn name(&self) -> &str {
        self.name.as_str()
    }

    fn on_session_start<'a>(
        &'a mut self,
        ctx: SessionStartContext<'a>,
    ) -> HookFuture<'a, SessionStartHookOutcome> {
        if !self.has_subscribers(CoreHookPoint::SessionStart) {
            return HookFuture::ok(SessionStartHookOutcome::default());
        }
        HookFuture::pending(self.exec_session_start(ctx))
    }

    fn on_session_end<'a>(
        &'a mut self,
        ctx: SessionEndContext<'a>,
    ) -> HookFuture<'a, ObserveHookOutcome> {
        if !self.has_subscribers(CoreHookPoint::SessionEnd) {
            return HookFuture::ok(ObserveHookOutcome::default());
        }
        HookFuture::pending(self.run_observe_point(
            CoreHookPoint::SessionEnd,
            None,
            ObserveCall::SessionEnd(ctx),
        ))
    }

    fn on_user_prompt_submit<'a>(
        &'a mut self,
        ctx: UserPromptSubmitContext<'a>,
    ) -> HookFuture<'a, UserPromptSubmitHookOutcome> {
        if !self.has_subscribers(CoreHookPoint::UserPromptSubmit) {
            return HookFuture::ok(UserPromptSubmitHookOutcome::default());
        }
        HookFuture::pending(self.exec_user_prompt_submit(ctx))
    }

    fn on_loop_start<'a>(
        &'a mut self,
        ctx: LoopStartContext<'a>,
    ) -> HookFuture<'a, ContextHookOutcome> {
        self.stop_guard.reset();
        if !self.has_subscribers(CoreHookPoint::LoopStart) {
            return HookFuture::ok(ContextHookOutcome::default());
        }
        HookFuture::pending(self.run_context_point(
            CoreHookPoint::LoopStart,
            Some(ctx.start_turn),
            ContextCall::LoopStart(ctx),
        ))
    }

    fn on_loop_end<'a>(
        &'a mut self,
        ctx: LoopEndContext<'a>,
    ) -> HookFuture<'a, ObserveHookOutcome> {
        if !self.has_subscribers(CoreHookPoint::LoopEnd) {
            return HookFuture::ok(ObserveHookOutcome::default());
        }
        HookFuture::pending(self.run_observe_point(
            CoreHookPoint::LoopEnd,
            None,
            ObserveCall::LoopEnd(ctx),
        ))
    }

    fn on_turn_start<'a>(
        &'a mut self,
        ctx: TurnStartContext<'a>,
    ) -> HookFuture<'a, TurnStartHookOutcome> {
        self.stop_guard.begin_turn(ctx.turn);
        if !self.has_subscribers(CoreHookPoint::TurnStart) {
            return HookFuture::ok(TurnStartHookOutcome::default());
        }
        HookFuture::pending(self.exec_turn_start(ctx))
    }

    fn on_turn_end<'a>(
        &'a mut self,
        ctx: TurnEndContext<'a>,
    ) -> HookFuture<'a, TurnEndHookOutcome> {
        if !self.has_subscribers(CoreHookPoint::TurnEnd) {
            return HookFuture::ok(TurnEndHookOutcome::default());
        }
        HookFuture::pending(self.exec_turn_end(ctx))
    }

    fn on_turn_interrupt<'a>(
        &'a mut self,
        ctx: TurnInterruptContext<'a>,
    ) -> HookFuture<'a, ObserveHookOutcome> {
        if !self
            .stop_guard
            .try_claim_turn_end(ctx.turn, TurnEndClaim::TurnInterrupt)
            || !self.has_subscribers(CoreHookPoint::TurnInterrupt)
        {
            return HookFuture::ok(ObserveHookOutcome::default());
        }
        HookFuture::pending(self.run_observe_point(
            CoreHookPoint::TurnInterrupt,
            Some(ctx.turn),
            ObserveCall::TurnInterrupt(ctx),
        ))
    }

    fn on_turn_error<'a>(
        &'a mut self,
        ctx: TurnErrorContext<'a>,
    ) -> HookFuture<'a, TurnErrorHookAction> {
        if self.stop_guard.is_turn_ended(ctx.turn) {
            return HookFuture::ok(TurnErrorHookAction::Pass);
        }
        self.stop_guard.begin_turn(ctx.turn);
        if !self.has_subscribers(CoreHookPoint::TurnError) {
            let _claimed = self
                .stop_guard
                .try_claim_turn_end(ctx.turn, TurnEndClaim::TurnError);
            return HookFuture::ok(TurnErrorHookAction::Pass);
        }
        HookFuture::pending(self.exec_turn_error(ctx))
    }

    fn before_compact<'a>(
        &'a mut self,
        ctx: PreCompactContext<'a>,
    ) -> HookFuture<'a, PreCompactHookOutcome> {
        if !self.has_subscribers(CoreHookPoint::BeforeCompact) {
            return HookFuture::ok(PreCompactHookOutcome::default());
        }
        HookFuture::pending(self.exec_before_compact(ctx))
    }

    fn after_compact<'a>(
        &'a mut self,
        ctx: PostCompactContext<'a>,
    ) -> HookFuture<'a, ContextHookOutcome> {
        if !self.has_subscribers(CoreHookPoint::AfterCompact) {
            return HookFuture::ok(ContextHookOutcome::default());
        }
        HookFuture::pending(self.run_context_point(
            CoreHookPoint::AfterCompact,
            ctx.turn,
            ContextCall::AfterCompact(ctx),
        ))
    }

    fn on_before_request<'a>(
        &'a mut self,
        ctx: BeforeRequestContext<'a>,
    ) -> HookFuture<'a, BeforeRequestHookOutcome> {
        if !self.has_subscribers(CoreHookPoint::BeforeRequest) {
            return HookFuture::ok(BeforeRequestHookOutcome::default());
        }
        HookFuture::pending(self.exec_before_request(ctx))
    }

    fn on_after_request<'a>(
        &'a mut self,
        ctx: AfterRequestContext<'a>,
    ) -> HookFuture<'a, AfterRequestHookOutcome> {
        if !self.has_subscribers(CoreHookPoint::AfterRequest) {
            return HookFuture::ok(AfterRequestHookOutcome::default());
        }
        HookFuture::pending(self.exec_after_request(ctx))
    }

    fn on_stream_event<'a>(&'a mut self, ctx: StreamEventContext<'a>) -> HookFuture<'a, ()> {
        if !self.has_subscribers(CoreHookPoint::StreamEvent) {
            return HookFuture::ok(());
        }
        self.exec_stream_event_fast(ctx)
    }

    fn on_pre_tool_use<'a>(
        &'a mut self,
        ctx: PreToolUseContext<'a>,
    ) -> HookFuture<'a, PreToolUseHookOutcome> {
        if !self.has_subscribers(CoreHookPoint::PreToolUse) {
            return HookFuture::ok(PreToolUseHookOutcome::default());
        }
        HookFuture::pending(self.exec_pre_tool_use(ctx))
    }

    fn on_permission_request<'a>(
        &'a mut self,
        ctx: PermissionRequestHookContext<'a>,
    ) -> HookFuture<'a, PermissionRequestHookOutcome> {
        if !self.has_subscribers(CoreHookPoint::PermissionRequest) {
            return HookFuture::ok(PermissionRequestHookOutcome::default());
        }
        HookFuture::pending(self.exec_permission_request(ctx))
    }

    fn on_post_tool_use<'a>(
        &'a mut self,
        ctx: PostToolUseContext<'a>,
    ) -> HookFuture<'a, PostToolUseHookOutcome> {
        if !self.has_subscribers(CoreHookPoint::PostToolUse) {
            return HookFuture::ok(PostToolUseHookOutcome::default());
        }
        HookFuture::pending(self.exec_post_tool_use(ctx))
    }

    fn on_post_tool_use_failure<'a>(
        &'a mut self,
        ctx: PostToolUseFailureContext<'a>,
    ) -> HookFuture<'a, ContextHookOutcome> {
        if !self.has_subscribers(CoreHookPoint::PostToolUseFailure) {
            return HookFuture::ok(ContextHookOutcome::default());
        }
        HookFuture::pending(self.run_context_point(
            CoreHookPoint::PostToolUseFailure,
            Some(ctx.turn),
            ContextCall::PostToolUseFailure(ctx),
        ))
    }

    fn on_tool_call_deny<'a>(
        &'a mut self,
        ctx: ToolCallDenyContext<'a>,
    ) -> HookFuture<'a, ToolCallDenyHookOutcome> {
        if !self.has_subscribers(CoreHookPoint::ToolCallDeny) {
            return HookFuture::ok(ToolCallDenyHookOutcome::default());
        }
        HookFuture::pending(self.exec_tool_call_deny(ctx))
    }

    fn on_post_tool_batch<'a>(
        &'a mut self,
        ctx: PostToolBatchContext<'a>,
    ) -> HookFuture<'a, PostToolBatchHookOutcome> {
        if !self.has_subscribers(CoreHookPoint::PostToolBatch) {
            return HookFuture::ok(PostToolBatchHookOutcome::default());
        }
        HookFuture::pending(self.exec_post_tool_batch(ctx))
    }

    fn before_stop<'a>(&'a mut self, ctx: StopHookContext<'a>) -> HookFuture<'a, StopHookOutcome> {
        let turn = ctx.turn_state.turn;
        if self.stop_guard.is_turn_ended(turn) {
            return HookFuture::ok(StopHookOutcome::default());
        }
        self.stop_guard.begin_turn(turn);
        if !self.has_subscribers(CoreHookPoint::BeforeStop) {
            let _claimed = self
                .stop_guard
                .try_claim_turn_end(turn, TurnEndClaim::Stop);
            return HookFuture::ok(StopHookOutcome::default());
        }
        let effective_ctx = StopHookContext {
            stop_hook_active: ctx.stop_hook_active || self.stop_guard.stop_hook_active(),
            continuation_count: ctx.continuation_count.max(self.stop_guard.continuation_count),
            max_continuations: ctx.max_continuations.min(self.stop_guard.max_continuations),
            ..ctx
        };
        HookFuture::pending(self.run_stop_point(
            CoreHookPoint::BeforeStop,
            turn,
            effective_ctx.continuation_count,
            effective_ctx.max_continuations,
            StopCall::BeforeStop(effective_ctx),
        ))
    }

    fn on_subagent_start<'a>(
        &'a mut self,
        ctx: SubagentStartContext<'a>,
    ) -> HookFuture<'a, SubagentStartHookOutcome> {
        if !self.has_subscribers(CoreHookPoint::SubagentStart) {
            return HookFuture::ok(SubagentStartHookOutcome::default());
        }
        HookFuture::pending(self.exec_subagent_start(ctx))
    }

    fn on_subagent_stop<'a>(
        &'a mut self,
        ctx: SubagentStopContext<'a>,
    ) -> HookFuture<'a, StopHookOutcome> {
        let turn = ctx.turn_state.turn;
        if self.stop_guard.is_turn_ended(turn) {
            return HookFuture::ok(StopHookOutcome::default());
        }
        self.stop_guard.begin_turn(turn);
        if !self.has_subscribers(CoreHookPoint::SubagentStop) {
            let _claimed = self
                .stop_guard
                .try_claim_turn_end(turn, TurnEndClaim::Stop);
            return HookFuture::ok(StopHookOutcome::default());
        }
        let effective_ctx = SubagentStopContext {
            stop_hook_active: ctx.stop_hook_active || self.stop_guard.stop_hook_active(),
            continuation_count: ctx.continuation_count.max(self.stop_guard.continuation_count),
            max_continuations: ctx.max_continuations.min(self.stop_guard.max_continuations),
            ..ctx
        };
        HookFuture::pending(self.run_stop_point(
            CoreHookPoint::SubagentStop,
            turn,
            effective_ctx.continuation_count,
            effective_ctx.max_continuations,
            StopCall::SubagentStop(effective_ctx),
        ))
    }

    fn on_tools_update<'a>(
        &'a mut self,
        ctx: ToolsUpdateContext<'a>,
    ) -> HookFuture<'a, ToolsUpdateHookOutcome> {
        if !self.has_subscribers(CoreHookPoint::ToolsUpdate) {
            return HookFuture::ok(ToolsUpdateHookOutcome::default());
        }
        HookFuture::pending(self.exec_tools_update(ctx))
    }

    fn on_config_change<'a>(
        &'a mut self,
        ctx: ConfigChangeContext<'a>,
    ) -> HookFuture<'a, ConfigChangeHookOutcome> {
        if !self.has_subscribers(CoreHookPoint::ConfigChange) {
            return HookFuture::ok(ConfigChangeHookOutcome::default());
        }
        HookFuture::pending(self.exec_config_change(ctx))
    }

    fn on_notification<'a>(
        &'a mut self,
        ctx: NotificationContext<'a>,
    ) -> HookFuture<'a, ObserveHookOutcome> {
        if !self.has_subscribers(CoreHookPoint::Notification) {
            return HookFuture::ok(ObserveHookOutcome::default());
        }
        HookFuture::pending(self.run_observe_point(
            CoreHookPoint::Notification,
            ctx.turn,
            ObserveCall::Notification(ctx),
        ))
    }
}
