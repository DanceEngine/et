//! `HookChain` 生命周期类扩展点顺序调度与冲突合并实现。

use smallvec::SmallVec;

use super::{HookChain, mark_consumed_if_once};
use crate::error::HookError;
use crate::lifecycle::{
    SessionStartAction, SessionStartContext, SessionStartHookOutcome, SubagentStartAction,
    SubagentStartContext, SubagentStartHookOutcome, TurnEndAction, TurnEndContext,
    TurnEndHookOutcome, TurnErrorContext, TurnErrorHookAction, TurnStartAction, TurnStartContext,
    TurnStartHookOutcome, UserPromptSubmitAction, UserPromptSubmitContext,
    UserPromptSubmitHookOutcome,
};
use crate::merge::{
    merge_system_message, merge_turn_error_action, merge_user_prompt_submit_action,
};
use crate::sanitize::{
    cap_denial_reason, sanitize_session_start, sanitize_subagent_start, sanitize_turn_end,
    sanitize_turn_error, sanitize_turn_start, sanitize_user_prompt_submit,
};
use crate::stop_guard::TurnEndClaim;
use crate::types::CoreHookPoint;

impl HookChain {
    pub(super) async fn exec_session_start(
        &mut self,
        ctx: SessionStartContext<'_>,
    ) -> Result<SessionStartHookOutcome, HookError> {
        let mut action = SessionStartAction::Proceed;
        let mut additional_context = SmallVec::new();
        let mut initial_prompt = None;
        let mut system_message = None;

        for_each_hook_entry!(self, CoreHookPoint::SessionStart, None,
            entry => entry.hook.on_session_start(ctx),
            on_ok(raw, health) => {
                mark_consumed_if_once(entry, health);
                let outcome = sanitize_session_start(raw, health);
                merge_system_message(&mut system_message, outcome.system_message);
                match outcome.action {
                    SessionStartAction::Abort { reason } => {
                        action = SessionStartAction::Abort {
                            reason: cap_denial_reason(reason),
                        };
                        additional_context.clear();
                        initial_prompt = None;
                        break;
                    }
                    SessionStartAction::Proceed => {
                        additional_context.extend(outcome.additional_context);
                        if let Some(prompt) = outcome.initial_prompt {
                            initial_prompt = Some(prompt);
                        }
                    }
                }
            },
            on_block(reason, _err) => {
                action = SessionStartAction::Abort { reason };
                additional_context.clear();
                initial_prompt = None;
                break;
            }
        );

        Ok(SessionStartHookOutcome {
            action,
            additional_context,
            initial_prompt,
            system_message,
        })
    }

    pub(super) async fn exec_user_prompt_submit(
        &mut self,
        ctx: UserPromptSubmitContext<'_>,
    ) -> Result<UserPromptSubmitHookOutcome, HookError> {
        let mut action = UserPromptSubmitAction::Proceed;
        let mut additional_context = SmallVec::new();
        let mut system_message = None;

        for_each_hook_entry!(self, CoreHookPoint::UserPromptSubmit, ctx.turn,
            entry => entry.hook.on_user_prompt_submit(ctx),
            on_ok(raw, health) => {
                mark_consumed_if_once(entry, health);
                let outcome = sanitize_user_prompt_submit(raw, health);
                merge_system_message(&mut system_message, outcome.system_message);
                action = merge_user_prompt_submit_action(action, outcome.action);
                match action {
                    UserPromptSubmitAction::Abort { .. } => {
                        additional_context.clear();
                        break;
                    }
                    UserPromptSubmitAction::Block { .. } => {
                        additional_context.clear();
                    }
                    UserPromptSubmitAction::Proceed => {
                        additional_context.extend(outcome.additional_context);
                    }
                }
            },
            on_block(reason, _err) => {
                action = merge_user_prompt_submit_action(
                    action,
                    UserPromptSubmitAction::Block { reason },
                );
                additional_context.clear();
            }
        );

        Ok(UserPromptSubmitHookOutcome {
            action,
            additional_context,
            system_message,
        })
    }

    pub(super) async fn exec_turn_start(
        &mut self,
        ctx: TurnStartContext<'_>,
    ) -> Result<TurnStartHookOutcome, HookError> {
        let mut action = TurnStartAction::Proceed;
        let mut additional_context = SmallVec::new();
        let mut system_message = None;

        for_each_hook_entry!(self, CoreHookPoint::TurnStart, Some(ctx.turn),
            entry => entry.hook.on_turn_start(ctx),
            on_ok(raw, health) => {
                mark_consumed_if_once(entry, health);
                let outcome = sanitize_turn_start(raw, health);
                merge_system_message(&mut system_message, outcome.system_message);
                match outcome.action {
                    TurnStartAction::Abort { reason } => {
                        action = TurnStartAction::Abort {
                            reason: cap_denial_reason(reason),
                        };
                        additional_context.clear();
                        break;
                    }
                    TurnStartAction::Proceed => {
                        additional_context.extend(outcome.additional_context);
                    }
                }
            },
            on_block(reason, _err) => {
                action = TurnStartAction::Abort { reason };
                additional_context.clear();
                break;
            }
        );

        Ok(TurnStartHookOutcome {
            action,
            additional_context,
            system_message,
        })
    }

    pub(super) async fn exec_turn_end(
        &mut self,
        ctx: TurnEndContext<'_>,
    ) -> Result<TurnEndHookOutcome, HookError> {
        let mut action = TurnEndAction::Proceed;
        let mut followup_injections = SmallVec::new();
        let mut system_message = None;

        for_each_hook_entry!(self, CoreHookPoint::TurnEnd, Some(ctx.turn_state.turn),
            entry => entry.hook.on_turn_end(ctx),
            on_ok(raw, health) => {
                mark_consumed_if_once(entry, health);
                let outcome = sanitize_turn_end(raw, health);
                merge_system_message(&mut system_message, outcome.system_message);
                match outcome.action {
                    TurnEndAction::AbortLoop { reason } => {
                        action = TurnEndAction::AbortLoop {
                            reason: cap_denial_reason(reason),
                        };
                        followup_injections.clear();
                        break;
                    }
                    TurnEndAction::Proceed => {
                        followup_injections.extend(outcome.followup_injections);
                    }
                }
            },
            on_block(_reason, _err) => {}
        );

        Ok(TurnEndHookOutcome {
            action,
            followup_injections,
            system_message,
        })
    }

    pub(super) async fn exec_turn_error(
        &mut self,
        ctx: TurnErrorContext<'_>,
    ) -> Result<TurnErrorHookAction, HookError> {
        let mut action = TurnErrorHookAction::Pass;

        for_each_hook_entry!(self, CoreHookPoint::TurnError, Some(ctx.turn),
            entry => entry.hook.on_turn_error(ctx),
            on_ok(raw, health) => {
                mark_consumed_if_once(entry, health);
                let sanitized = sanitize_turn_error(raw, health);
                action = merge_turn_error_action(action, sanitized);
                if matches!(action, TurnErrorHookAction::Abort { .. }) {
                    break;
                }
            },
            on_block(_reason, _err) => {}
        );

        if matches!(
            action,
            TurnErrorHookAction::Pass | TurnErrorHookAction::Abort { .. }
        ) {
            let _claimed = self
                .stop_guard
                .try_claim_turn_end(ctx.turn, TurnEndClaim::TurnError);
        }
        Ok(action)
    }

    pub(super) async fn exec_subagent_start(
        &mut self,
        ctx: SubagentStartContext<'_>,
    ) -> Result<SubagentStartHookOutcome, HookError> {
        let mut action = SubagentStartAction::Proceed;
        let mut additional_context = SmallVec::new();
        let mut system_message = None;

        for_each_hook_entry!(self, CoreHookPoint::SubagentStart, None,
            entry => entry.hook.on_subagent_start(ctx),
            on_ok(raw, health) => {
                mark_consumed_if_once(entry, health);
                let outcome = sanitize_subagent_start(raw, health);
                merge_system_message(&mut system_message, outcome.system_message);
                match outcome.action {
                    SubagentStartAction::Deny { reason } => {
                        action = SubagentStartAction::Deny {
                            reason: cap_denial_reason(reason),
                        };
                        additional_context.clear();
                        break;
                    }
                    SubagentStartAction::Proceed => {
                        additional_context.extend(outcome.additional_context);
                    }
                }
            },
            on_block(reason, _err) => {
                action = SubagentStartAction::Deny { reason };
                additional_context.clear();
                break;
            }
        );

        Ok(SubagentStartHookOutcome {
            action,
            additional_context,
            system_message,
        })
    }
}
