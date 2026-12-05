//! 单所有权零锁 `HookChain`：O(1) 订阅位图、按点索引、同步优先零分配热路径与故障审计。

#[macro_use]
mod dispatch;
mod lifecycle;
mod model;
mod tool;

use self::dispatch::{DispatchCall, FoldStep, StepInput, SysMsgBuf, dispatch_point};
use crate::constants::DEFAULT_MAX_STOP_CONTINUATIONS;
use crate::error::{HookError, HookErrorSeverity};
use crate::hook::{AgentLoopHook, HookFuture};
use crate::lifecycle::{
    LoopEndContext, LoopStartContext, SessionEndContext, SessionStartContext,
    SessionStartHookOutcome, StopHookContext, StopHookOutcome, SubagentStartAction,
    SubagentStartContext, SubagentStartHookOutcome, SubagentStopContext, TurnEndAction,
    TurnEndContext, TurnEndHookOutcome, TurnErrorContext, TurnErrorHookAction,
    TurnInterruptContext, TurnStartAction, TurnStartContext, TurnStartHookOutcome,
    UserPromptSubmitContext, UserPromptSubmitHookOutcome,
};
use crate::model::{
    AfterRequestContext, AfterRequestHookOutcome, BeforeRequestAction, BeforeRequestContext,
    BeforeRequestHookOutcome, PostCompactContext, PreCompactContext, PreCompactHookOutcome,
    StreamEventContext,
};
use crate::sanitize::{
    self, cap_denial_reason, sanitize_context_outcome, sanitize_observe, validate_entry_config,
};
use crate::stop_guard::{StopGuard, TurnEndClaim};
use crate::system::{ConfigChangeContext, ConfigChangeHookOutcome, NotificationContext};
use crate::tool::{
    PermissionRequestHookContext, PermissionRequestHookOutcome, PostToolBatchAction,
    PostToolBatchContext, PostToolBatchHookOutcome, PostToolUseContext, PostToolUseFailureContext,
    PostToolUseHookOutcome, PreToolUseContext, PreToolUseHookOutcome, ToolCallDenyContext,
    ToolCallDenyHookOutcome, ToolsUpdateAction, ToolsUpdateContext, ToolsUpdateHookOutcome,
};
use crate::types::{
    ContextHookOutcome, CoreHookPoint, HookContextInjection, HookEntryConfig, HookFailurePolicy,
    HookFailureRecord, HookPointSet, ObserveHookOutcome,
};
use aelita_events::{Event, Observation};
use aelita_types::id::{HookName, TurnIndex};
use smallvec::SmallVec;
use std::array::from_fn;
use std::fmt::{self, Debug, Formatter};
use std::sync::Arc;

const DEFAULT_CHAIN_NAME: &str = "hook_chain";
const MAX_RETAINED_FAILURES: usize = 256;

enum ChainName {
    Static(&'static str),
    Validated(HookName),
}
impl ChainName {
    fn as_str(&self) -> &str {
        match self {
            Self::Static(s) => s,
            Self::Validated(n) => n.as_str(),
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
                    .filter(|e| !e.consumed)
                    .map(|e| e.name.as_str()),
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

pub struct HookChain {
    name: ChainName,
    pub(super) entries: Vec<HookEntry>,
    pub(super) subscribed_mask: HookPointSet,
    pub(super) point_index: Option<Box<[SmallVec<[u16; 4]>; 26]>>,
    pub(super) needs_purge: bool,
    pub stop_guard: StopGuard,
    explicit_max_continuations: Option<u32>,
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
            point_index: None,
            needs_purge: false,
            stop_guard: StopGuard::new(DEFAULT_MAX_STOP_CONTINUATIONS),
            explicit_max_continuations: None,
            observation: None,
            failures: Vec::new(),
        }
    }

    pub fn try_with_name(mut self, name: impl Into<Arc<str>>) -> Result<Self, HookError> {
        let validated =
            HookName::try_new(name.into()).map_err(|err| HookError::InvalidConfiguration {
                detail: Arc::from(format!("invalid hook chain name: {err}")),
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
        self.explicit_max_continuations = Some(max_continuations);
        self
    }
    #[must_use]
    pub const fn has_subscribers(&self, point: CoreHookPoint) -> bool {
        self.subscribed_mask.contains(point)
    }
    pub fn try_push(&mut self, hook: Box<dyn AgentLoopHook>) -> Result<(), HookError> {
        let cfg = hook.entry_config();
        self.try_push_with_config(hook, cfg)
    }
    pub fn try_push_for_point(
        &mut self,
        hook: Box<dyn AgentLoopHook>,
        point: CoreHookPoint,
        config: HookEntryConfig,
    ) -> Result<(), HookError> {
        self.try_push_for_points(hook, HookPointSet::of(point), config)
    }
    pub fn try_push_for_points(
        &mut self,
        hook: Box<dyn AgentLoopHook>,
        points: HookPointSet,
        mut config: HookEntryConfig,
    ) -> Result<(), HookError> {
        config.points = Some(points);
        self.try_push_with_config(hook, config)
    }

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
        if self.needs_purge {
            self.purge_consumed();
        }
        let entry_idx =
            u16::try_from(self.entries.len()).map_err(|err| HookError::InvalidConfiguration {
                detail: Arc::from(format!("hook chain capacity exceeded: {err}")),
            })?;
        let points_mask = config.points.unwrap_or(HookPointSet::ALL);
        self.subscribed_mask = self.subscribed_mask.union(points_mask);
        self.entries.push(HookEntry {
            name,
            config,
            hook,
            consumed: false,
        });
        let index = self
            .point_index
            .get_or_insert_with(|| Box::new(from_fn(|_| SmallVec::new())));
        for p in CoreHookPoint::ALL {
            if points_mask.contains(p)
                && let Some(b) = index.get_mut(p as usize)
            {
                b.push(entry_idx);
            }
        }
        Ok(())
    }

    pub fn remove_by_name(&mut self, name: &str) -> usize {
        if self.needs_purge {
            self.purge_consumed();
        }
        let before = self.entries.len();
        self.entries.retain(|e| e.name.as_str() != name);
        let removed = before.saturating_sub(self.entries.len());
        if removed > 0 {
            self.rebuild_index();
        }
        removed
    }

    #[must_use]
    pub fn len(&self) -> usize {
        if self.needs_purge {
            self.entries.iter().filter(|e| !e.consumed).count()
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
    pub fn take_failures(&mut self) -> Vec<HookFailureRecord> {
        self.failures.split_off(0)
    }

    pub(super) fn purge_consumed(&mut self) {
        let before = self.entries.len();
        self.entries.retain(|e| !e.consumed);
        self.needs_purge = false;
        if self.entries.len() != before {
            self.rebuild_index();
        }
    }

    fn rebuild_index(&mut self) {
        let mut mask = HookPointSet::EMPTY;
        if let Some(index) = self.point_index.as_deref_mut() {
            for b in index.iter_mut() {
                b.clear();
            }
            for (raw_idx, entry) in self.entries.iter().enumerate() {
                if entry.consumed {
                    continue;
                }
                let em = entry.config.points.unwrap_or(HookPointSet::ALL);
                mask = mask.union(em);
                match u16::try_from(raw_idx) {
                    Ok(idx) => {
                        for p in CoreHookPoint::ALL {
                            if em.contains(p)
                                && let Some(b) = index.get_mut(p as usize)
                            {
                                b.push(idx);
                            }
                        }
                    }
                    Err(err) => tracing::warn!(%err, raw_idx, "hook chain index overflow"),
                }
            }
        } else {
            for entry in &self.entries {
                if !entry.consumed {
                    mask = mask.union(entry.config.points.unwrap_or(HookPointSet::ALL));
                }
            }
        }
        self.subscribed_mask = mask;
    }

    fn exec_observe<'a, Ctx: Copy + Send + 'a>(
        &'a mut self,
        point: CoreHookPoint,
        turn: Option<TurnIndex>,
        ctx: Ctx,
        call: fn(&'a mut dyn AgentLoopHook, Ctx) -> HookFuture<'a, ObserveHookOutcome>,
    ) -> HookFuture<'a, ObserveHookOutcome> {
        dispatch_point(
            self,
            DispatchCall {
                point,
                turn,
                ctx,
                call,
            },
            SysMsgBuf::default(),
            |sys, ev| {
                if let StepInput::Ok(raw, health, _) = ev {
                    sys.push(sanitize_observe(raw, health).system_message);
                }
                Ok(FoldStep::Continue)
            },
            |sys, _| {
                Ok(ObserveHookOutcome {
                    system_message: sys.finish(),
                })
            },
        )
    }

    fn exec_context<'a, Ctx: Copy + Send + 'a>(
        &'a mut self,
        point: CoreHookPoint,
        turn: Option<TurnIndex>,
        ctx: Ctx,
        call: fn(&'a mut dyn AgentLoopHook, Ctx) -> HookFuture<'a, ContextHookOutcome>,
    ) -> HookFuture<'a, ContextHookOutcome> {
        dispatch_point(
            self,
            DispatchCall {
                point,
                turn,
                ctx,
                call,
            },
            (
                SmallVec::<[HookContextInjection; 1]>::new(),
                SysMsgBuf::default(),
            ),
            |acc, ev| match ev {
                StepInput::Ok(raw, health, _) => {
                    let o = sanitize_context_outcome(raw, health);
                    if !o.additional_context.is_empty() {
                        acc.0.extend(o.additional_context);
                    }
                    acc.1.push(o.system_message);
                    Ok(FoldStep::Continue)
                }
                StepInput::Block(_, err) => Err(err),
            },
            |acc, _| {
                Ok(ContextHookOutcome {
                    additional_context: acc.0,
                    system_message: acc.1.finish(),
                })
            },
        )
    }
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
    let (kind, message): (_, Arc<str>) = (err.failure_kind(), Arc::from(format!("{err}")));
    if let Some(tx) = observation {
        if let Some(hook_point) = point.to_event_hook_point() {
            let ev = Event::HookFailed {
                turn,
                hook_name: hook_name.clone(),
                hook_point,
                failure: kind,
                message: Arc::clone(&message),
            };
            if let Err(send_err) = tx.try_send(ev) {
                tracing::warn!(hook = %hook_name, ?point, ?turn, error = %send_err, "failed to emit Event::HookFailed");
            }
        } else {
            tracing::warn!(hook = %hook_name, ?point, ?turn, ?kind, %message, "hook failed on unmapped point");
        }
    } else {
        tracing::warn!(hook = %hook_name, ?point, ?turn, ?kind, %message, "hook failed");
    }
    if failures.len() >= MAX_RETAINED_FAILURES {
        drop(
            failures.drain(
                ..failures
                    .len()
                    .saturating_sub(MAX_RETAINED_FAILURES)
                    .saturating_add(1),
            ),
        );
    }
    failures.push(HookFailureRecord {
        hook_name: hook_name.clone(),
        point,
        turn,
        kind,
        message,
    });
    if err.severity() == HookErrorSeverity::Fatal {
        return FailureHandling::PropagateFatal(err);
    }
    if config.failure_policy == HookFailurePolicy::Block && point.supports_failure_block() {
        return FailureHandling::Block {
            reason: cap_denial_reason(Arc::from(format!("hook '{hook_name}' failed: {err}"))),
            err,
        };
    }
    FailureHandling::Continue
}

macro_rules! delegate_hook_points {
    ($( $method:ident ( $self:ident, $ctx:ident : $ctx_ty:ident ) -> $out:ty : $point:ident $(, pre $pre:block)? => $body:expr );* $(;)?) => {
        $( fn $method<'a>(&'a mut $self, $ctx: $ctx_ty<'a>) -> HookFuture<'a, $out> {
            $( $pre )?
            if !$self.has_subscribers(CoreHookPoint::$point) { return HookFuture::ok(<$out>::default()); }
            $body
        } )*
    };
}

macro_rules! delegate_stop_points {
    ($( $method:ident ( $ctx_ty:ident ) : $point:ident );* $(;)?) => {
        $( fn $method<'a>(&'a mut self, ctx: $ctx_ty<'a>) -> HookFuture<'a, StopHookOutcome> {
            let turn = ctx.turn_state.turn;
            if self.stop_guard.is_turn_ended(turn) { return HookFuture::ok(StopHookOutcome::default()); }
            self.stop_guard.begin_turn(turn);
            if !self.has_subscribers(CoreHookPoint::$point) {
                let _claimed = self.stop_guard.try_claim_turn_end(turn, TurnEndClaim::Stop);
                return HookFuture::ok(StopHookOutcome::default());
            }
            let guard_cap = match self.explicit_max_continuations {
                Some(explicit) => explicit.min(self.stop_guard.max_continuations),
                None if self.stop_guard.max_continuations != DEFAULT_MAX_STOP_CONTINUATIONS => {
                    self.stop_guard.max_continuations
                }
                None => ctx.max_continuations,
            };
            let eff = $ctx_ty {
                stop_hook_active: ctx.stop_hook_active || self.stop_guard.stop_hook_active(),
                continuation_count: ctx.continuation_count.max(self.stop_guard.continuation_count),
                max_continuations: ctx.max_continuations.min(guard_cap),
                ..ctx
            };
            self.exec_stop(CoreHookPoint::$point, turn, (eff.continuation_count, eff.max_continuations), eff, |h, c| h.$method(c))
        } )*
    };
}

impl AgentLoopHook for HookChain {
    fn name(&self) -> &str {
        self.name.as_str()
    }

    delegate_hook_points! {
        on_session_start(self, ctx: SessionStartContext) -> SessionStartHookOutcome: SessionStart => self.exec_session_start(ctx);
        on_session_end(self, ctx: SessionEndContext) -> ObserveHookOutcome: SessionEnd => self.exec_observe(CoreHookPoint::SessionEnd, None, ctx, |h, c| h.on_session_end(c));
        on_user_prompt_submit(self, ctx: UserPromptSubmitContext) -> UserPromptSubmitHookOutcome: UserPromptSubmit => self.exec_user_prompt_submit(ctx);
        on_loop_start(self, ctx: LoopStartContext) -> ContextHookOutcome: LoopStart, pre { self.stop_guard.reset(); } => self.exec_context(CoreHookPoint::LoopStart, Some(ctx.start_turn), ctx, |h, c| h.on_loop_start(c));
        on_loop_end(self, ctx: LoopEndContext) -> ObserveHookOutcome: LoopEnd => self.exec_observe(CoreHookPoint::LoopEnd, None, ctx, |h, c| h.on_loop_end(c));
        on_turn_start(self, ctx: TurnStartContext) -> TurnStartHookOutcome: TurnStart, pre { self.stop_guard.begin_turn(ctx.turn); } => dispatch_abort!(self, TurnStart, Some(ctx.turn), ctx, on_turn_start, TurnStartHookOutcome, TurnStartAction, Proceed, Abort, sanitize_turn_start, vec additional_context, blockable);
        on_turn_end(self, ctx: TurnEndContext) -> TurnEndHookOutcome: TurnEnd => dispatch_abort!(self, TurnEnd, Some(ctx.turn_state.turn), ctx, on_turn_end, TurnEndHookOutcome, TurnEndAction, Proceed, AbortLoop, sanitize_turn_end, vec followup_injections, non_blockable);
        before_compact(self, ctx: PreCompactContext) -> PreCompactHookOutcome: BeforeCompact => self.exec_before_compact(ctx);
        after_compact(self, ctx: PostCompactContext) -> ContextHookOutcome: AfterCompact => self.exec_context(CoreHookPoint::AfterCompact, ctx.turn, ctx, |h, c| h.after_compact(c));
        on_before_request(self, ctx: BeforeRequestContext) -> BeforeRequestHookOutcome: BeforeRequest => dispatch_abort!(self, BeforeRequest, Some(ctx.turn), ctx, on_before_request, BeforeRequestHookOutcome, BeforeRequestAction, Proceed, Abort, sanitize_before_request);
        on_after_request(self, ctx: AfterRequestContext) -> AfterRequestHookOutcome: AfterRequest => self.exec_after_request(ctx);
        on_stream_event(self, ctx: StreamEventContext) -> (): StreamEvent => dispatch_point(self, DispatchCall { point: CoreHookPoint::StreamEvent, turn: Some(ctx.turn), ctx, call: |h, c| h.on_stream_event(c) }, (), |(), _| Ok(FoldStep::Continue), |(), _| Ok(()));
        on_pre_tool_use(self, ctx: PreToolUseContext) -> PreToolUseHookOutcome: PreToolUse => self.exec_pre_tool_use(ctx);
        on_permission_request(self, ctx: PermissionRequestHookContext) -> PermissionRequestHookOutcome: PermissionRequest => self.exec_permission_request(ctx);
        on_post_tool_use(self, ctx: PostToolUseContext) -> PostToolUseHookOutcome: PostToolUse => self.exec_post_tool_use(ctx);
        on_post_tool_use_failure(self, ctx: PostToolUseFailureContext) -> ContextHookOutcome: PostToolUseFailure => self.exec_context(CoreHookPoint::PostToolUseFailure, Some(ctx.turn), ctx, |h, c| h.on_post_tool_use_failure(c));
        on_tool_call_deny(self, ctx: ToolCallDenyContext) -> ToolCallDenyHookOutcome: ToolCallDeny => self.exec_tool_call_deny(ctx);
        on_post_tool_batch(self, ctx: PostToolBatchContext) -> PostToolBatchHookOutcome: PostToolBatch => dispatch_abort!(self, PostToolBatch, Some(ctx.turn), ctx, on_post_tool_batch, PostToolBatchHookOutcome, PostToolBatchAction, Proceed, AbortTurn, sanitize_post_tool_batch, vec additional_context, blockable);
        on_subagent_start(self, ctx: SubagentStartContext) -> SubagentStartHookOutcome: SubagentStart => dispatch_abort!(self, SubagentStart, None, ctx, on_subagent_start, SubagentStartHookOutcome, SubagentStartAction, Proceed, Deny, sanitize_subagent_start, vec additional_context, blockable);
        on_tools_update(self, ctx: ToolsUpdateContext) -> ToolsUpdateHookOutcome: ToolsUpdate => dispatch_abort!(self, ToolsUpdate, ctx.turn, ctx, on_tools_update, ToolsUpdateHookOutcome, ToolsUpdateAction, Allow, Reject, sanitize_tools_update);
        on_config_change(self, ctx: ConfigChangeContext) -> ConfigChangeHookOutcome: ConfigChange => self.exec_config_change(ctx);
        on_notification(self, ctx: NotificationContext) -> ObserveHookOutcome: Notification => self.exec_observe(CoreHookPoint::Notification, ctx.turn, ctx, |h, c| h.on_notification(c));
    }

    delegate_stop_points! { before_stop(StopHookContext): BeforeStop; on_subagent_stop(SubagentStopContext): SubagentStop; }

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
        self.exec_observe(CoreHookPoint::TurnInterrupt, Some(ctx.turn), ctx, |h, c| {
            h.on_turn_interrupt(c)
        })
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
            return HookFuture::ok(TurnErrorHookAction::Pass);
        }
        self.exec_turn_error(ctx)
    }
}
