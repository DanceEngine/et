//! `HookChain` 生命周期类扩展点调度实现。

use std::sync::Arc;

use aelita_types::id::TurnIndex;
use aelita_types::prompt::Prompt;
use smallvec::SmallVec;

use super::HookChain;
use super::dispatch::{DispatchCall, FoldStep, StepInput, SysMsgBuf, dispatch_point};
use crate::hook::{AgentLoopHook, HookFuture};
use crate::lifecycle::{
    SessionStartAction, SessionStartContext, SessionStartHookOutcome, StopHookAction,
    StopHookOutcome, TurnErrorContext, TurnErrorHookAction, UserPromptSubmitAction,
    UserPromptSubmitContext, UserPromptSubmitHookOutcome,
};
use crate::sanitize::{
    cap_denial_reason, sanitize_session_start, sanitize_stop, sanitize_turn_error,
    sanitize_user_prompt_submit,
};
use crate::stop_guard::TurnEndClaim;
use crate::types::{CoreHookPoint, HookContextInjection};

impl HookChain {
    pub(super) fn exec_session_start<'a>(
        &'a mut self,
        ctx: SessionStartContext<'a>,
    ) -> HookFuture<'a, SessionStartHookOutcome> {
        let init = (
            SessionStartAction::Proceed,
            SmallVec::<[HookContextInjection; 1]>::new(),
            Option::<Prompt>::None,
            SysMsgBuf::default(),
        );
        dispatch_point(
            self,
            DispatchCall {
                point: CoreHookPoint::SessionStart,
                turn: None,
                ctx,
                call: |h, c| h.on_session_start(c),
            },
            init,
            |acc, ev| match ev {
                StepInput::Ok(raw, health, _) => {
                    let o = sanitize_session_start(raw, health);
                    acc.3.push(o.system_message);
                    match o.action {
                        SessionStartAction::Abort { reason } => {
                            acc.0 = SessionStartAction::Abort {
                                reason: cap_denial_reason(reason),
                            };
                            acc.1.clear();
                            acc.2 = None;
                            Ok(FoldStep::Break)
                        }
                        SessionStartAction::Proceed => {
                            if !o.additional_context.is_empty() {
                                acc.1.extend(o.additional_context);
                            }
                            if let Some(p) = o.initial_prompt {
                                acc.2 = Some(p);
                            }
                            Ok(FoldStep::Continue)
                        }
                    }
                }
                StepInput::Block(reason, _) => {
                    acc.0 = SessionStartAction::Abort { reason };
                    acc.1.clear();
                    acc.2 = None;
                    Ok(FoldStep::Break)
                }
            },
            |acc, _| {
                Ok(SessionStartHookOutcome {
                    action: acc.0,
                    additional_context: acc.1,
                    initial_prompt: acc.2,
                    system_message: acc.3.finish(),
                })
            },
        )
    }

    pub(super) fn exec_user_prompt_submit<'a>(
        &'a mut self,
        ctx: UserPromptSubmitContext<'a>,
    ) -> HookFuture<'a, UserPromptSubmitHookOutcome> {
        let init = (
            UserPromptSubmitAction::Proceed,
            SmallVec::<[HookContextInjection; 1]>::new(),
            SysMsgBuf::default(),
        );
        dispatch_point(
            self,
            DispatchCall {
                point: CoreHookPoint::UserPromptSubmit,
                turn: ctx.turn,
                ctx,
                call: |h, c| h.on_user_prompt_submit(c),
            },
            init,
            |acc, ev| match ev {
                StepInput::Ok(raw, health, _) => {
                    let o = sanitize_user_prompt_submit(raw, health);
                    acc.2.push(o.system_message);
                    match o.action {
                        UserPromptSubmitAction::Abort { reason } => {
                            acc.0 = UserPromptSubmitAction::Abort {
                                reason: cap_denial_reason(reason),
                            };
                            acc.1.clear();
                            Ok(FoldStep::Break)
                        }
                        UserPromptSubmitAction::Block { reason } => {
                            if matches!(acc.0, UserPromptSubmitAction::Proceed) {
                                acc.0 = UserPromptSubmitAction::Block {
                                    reason: cap_denial_reason(reason),
                                };
                            }
                            acc.1.clear();
                            Ok(FoldStep::Continue)
                        }
                        UserPromptSubmitAction::Proceed => {
                            if matches!(acc.0, UserPromptSubmitAction::Proceed)
                                && !o.additional_context.is_empty()
                            {
                                acc.1.extend(o.additional_context);
                            }
                            Ok(FoldStep::Continue)
                        }
                    }
                }
                StepInput::Block(reason, _) => {
                    if matches!(acc.0, UserPromptSubmitAction::Proceed) {
                        acc.0 = UserPromptSubmitAction::Block { reason };
                    }
                    acc.1.clear();
                    Ok(FoldStep::Continue)
                }
            },
            |acc, _| {
                Ok(UserPromptSubmitHookOutcome {
                    action: acc.0,
                    additional_context: acc.1,
                    system_message: acc.2.finish(),
                })
            },
        )
    }

    pub(super) fn exec_turn_error<'a>(
        &'a mut self,
        ctx: TurnErrorContext<'a>,
    ) -> HookFuture<'a, TurnErrorHookAction> {
        let turn = ctx.turn;
        dispatch_point(
            self,
            DispatchCall {
                point: CoreHookPoint::TurnError,
                turn: Some(turn),
                ctx,
                call: |h, c| h.on_turn_error(c),
            },
            TurnErrorHookAction::Pass,
            |acc, ev| {
                let StepInput::Ok(raw, health, _) = ev else {
                    return Ok(FoldStep::Continue);
                };
                match (acc, sanitize_turn_error(raw, health)) {
                    (TurnErrorHookAction::Abort { .. }, _) => return Ok(FoldStep::Break),
                    (slot, TurnErrorHookAction::Abort { reason }) => {
                        *slot = TurnErrorHookAction::Abort {
                            reason: cap_denial_reason(reason),
                        };
                        return Ok(FoldStep::Break);
                    }
                    (TurnErrorHookAction::CompactAndRetry, _) => {}
                    (slot, TurnErrorHookAction::CompactAndRetry) => {
                        *slot = TurnErrorHookAction::CompactAndRetry
                    }
                    (
                        TurnErrorHookAction::Retry { delay_ms: l },
                        TurnErrorHookAction::Retry { delay_ms: r },
                    ) => {
                        if l.is_none() {
                            *l = r;
                        }
                    }
                    (
                        slot @ TurnErrorHookAction::Pass,
                        retry @ TurnErrorHookAction::Retry { .. },
                    ) => *slot = retry,
                    (_, TurnErrorHookAction::Pass) => {}
                }
                Ok(FoldStep::Continue)
            },
            move |action, sg| {
                if matches!(
                    action,
                    TurnErrorHookAction::Pass | TurnErrorHookAction::Abort { .. }
                ) {
                    let _claimed = sg.try_claim_turn_end(turn, TurnEndClaim::TurnError);
                }
                Ok(action)
            },
        )
    }

    pub(super) fn exec_stop<'a, Ctx: Copy + Send + 'a>(
        &'a mut self,
        point: CoreHookPoint,
        turn: TurnIndex,
        limits: (u32, u32),
        ctx: Ctx,
        call: fn(&'a mut dyn AgentLoopHook, Ctx) -> HookFuture<'a, StopHookOutcome>,
    ) -> HookFuture<'a, StopHookOutcome> {
        let init = (
            Option::<Arc<str>>::None,
            false,
            SysMsgBuf::default(),
            SmallVec::<[HookContextInjection; 1]>::new(),
            SysMsgBuf::default(),
        );
        dispatch_point(
            self,
            DispatchCall {
                point,
                turn: Some(turn),
                ctx,
                call,
            },
            init,
            |acc, ev| {
                let StepInput::Ok(raw, health, _) = ev else {
                    return Ok(FoldStep::Continue);
                };
                let o = sanitize_stop(raw, health);
                acc.4.push(o.system_message);
                match o.action {
                    StopHookAction::ForceStop { reason } => {
                        acc.0 = Some(cap_denial_reason(reason));
                        acc.3.clear();
                        return Ok(FoldStep::Break);
                    }
                    StopHookAction::Continue { feedback } => {
                        acc.1 = true;
                        acc.2.push_sep(Some(feedback), "\n\n");
                    }
                    StopHookAction::Allow => {}
                }
                if !o.additional_context.is_empty() {
                    acc.3.extend(o.additional_context);
                }
                Ok(FoldStep::Continue)
            },
            move |mut acc, sg| {
                let merged = if let Some(reason) = acc.0 {
                    StopHookAction::ForceStop { reason }
                } else if acc.1 {
                    StopHookAction::Continue {
                        feedback: match acc.2.finish() {
                            Some(s) => s,
                            None => Arc::from(""),
                        },
                    }
                } else {
                    StopHookAction::Allow
                };
                let was_continue = matches!(merged, StopHookAction::Continue { .. });
                let action = sg.resolve_stop_action_with_limit(turn, merged, limits.0, limits.1);
                if was_continue && matches!(action, StopHookAction::Allow) {
                    acc.3.clear();
                }
                Ok(StopHookOutcome {
                    action,
                    additional_context: acc.3,
                    system_message: acc.4.finish(),
                })
            },
        )
    }
}
