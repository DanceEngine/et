//! `HookChain` 工具、权限与配置变更扩展点调度实现。

use std::sync::Arc;

use aelita_types::basic_types::ToolInput;
use smallvec::SmallVec;

use super::{
    FailureHandling, HookChain, handle_entry_error, mark_consumed_if_once,
};
use crate::error::HookError;
use crate::merge::{merge_post_tool_use_decision, merge_system_message};
use crate::sanitize::{
    cap_denial_reason, sanitize_config_change, sanitize_permission_request,
    sanitize_post_tool_batch, sanitize_post_tool_use, sanitize_pre_tool_use,
    sanitize_tool_call_deny, sanitize_tools_update, validate_post_tool_replacement,
};
use crate::system::{ConfigChangeAction, ConfigChangeContext, ConfigChangeHookOutcome, ConfigSource};
use crate::tool::{
    PermissionRequestDecision, PermissionRequestHookContext, PermissionRequestHookOutcome,
    PostToolBatchAction, PostToolBatchContext, PostToolBatchHookOutcome, PostToolUseContext,
    PostToolUseDecision, PostToolUseHookOutcome, PreToolUseAction, PreToolUseContext,
    PreToolUseHookOutcome, ToolCallDenyContext, ToolCallDenyHookOutcome, ToolsUpdateAction,
    ToolsUpdateContext, ToolsUpdateHookOutcome,
};
use crate::types::CoreHookPoint;

enum PreToolDecision {
    Proceed,
    Rewrite,
    Ask { reason: Arc<str> },
    Defer { reason: Option<Arc<str>> },
    Deny { reason: Arc<str>, ends_turn: bool },
}

impl HookChain {
    pub(super) async fn exec_pre_tool_use(
        &mut self,
        ctx: PreToolUseContext<'_>,
    ) -> Result<PreToolUseHookOutcome, HookError> {
        let mut decision = PreToolDecision::Proceed;
        let mut latest_rewrite: Option<ToolInput> = None;
        let mut additional_context = SmallVec::new();
        let mut system_message = None;

        for_each_hook_entry!(self, CoreHookPoint::PreToolUse, Some(ctx.turn),
            entry => {
                let effective_ctx = match latest_rewrite.as_ref() {
                    Some(input) => PreToolUseContext { input, ..ctx },
                    None => ctx,
                };
                entry.hook.on_pre_tool_use(effective_ctx)
            },
            on_ok(raw, health) => {
                mark_consumed_if_once(entry, health);
                let outcome = sanitize_pre_tool_use(raw, health);
                merge_system_message(&mut system_message, outcome.system_message);
                match outcome.action {
                    PreToolUseAction::Deny { reason, ends_turn } => {
                        decision = PreToolDecision::Deny {
                            reason: cap_denial_reason(reason),
                            ends_turn,
                        };
                        latest_rewrite = None;
                        additional_context.clear();
                        break;
                    }
                    PreToolUseAction::Defer { reason } => {
                        additional_context.extend(outcome.additional_context);
                        if !matches!(decision, PreToolDecision::Defer { .. }) {
                            decision = PreToolDecision::Defer {
                                reason: reason.map(cap_denial_reason),
                            };
                        }
                    }
                    PreToolUseAction::Ask {
                        reason,
                        rewritten_input,
                    } => {
                        additional_context.extend(outcome.additional_context);
                        if let Some(input) = rewritten_input {
                            latest_rewrite = Some(input);
                        }
                        if matches!(decision, PreToolDecision::Proceed | PreToolDecision::Rewrite) {
                            decision = PreToolDecision::Ask {
                                reason: cap_denial_reason(reason),
                            };
                        }
                    }
                    PreToolUseAction::Rewrite(input) => {
                        additional_context.extend(outcome.additional_context);
                        latest_rewrite = Some(input);
                        if matches!(decision, PreToolDecision::Proceed) {
                            decision = PreToolDecision::Rewrite;
                        }
                    }
                    PreToolUseAction::Proceed => {
                        additional_context.extend(outcome.additional_context);
                    }
                }
            },
            on_block(reason, _err) => {
                decision = PreToolDecision::Deny {
                    reason,
                    ends_turn: false,
                };
                latest_rewrite = None;
                additional_context.clear();
                break;
            }
        );

        let action = match decision {
            PreToolDecision::Proceed => PreToolUseAction::Proceed,
            PreToolDecision::Rewrite => match latest_rewrite {
                Some(input) => PreToolUseAction::Rewrite(input),
                None => PreToolUseAction::Proceed,
            },
            PreToolDecision::Ask { reason } => PreToolUseAction::Ask {
                reason,
                rewritten_input: latest_rewrite,
            },
            PreToolDecision::Defer { reason } => PreToolUseAction::Defer { reason },
            PreToolDecision::Deny { reason, ends_turn } => {
                PreToolUseAction::Deny { reason, ends_turn }
            }
        };
        Ok(PreToolUseHookOutcome {
            action,
            additional_context,
            system_message,
        })
    }

    pub(super) async fn exec_permission_request(
        &mut self,
        ctx: PermissionRequestHookContext<'_>,
    ) -> Result<PermissionRequestHookOutcome, HookError> {
        let mut decision = PermissionRequestDecision::NoDecision;
        let mut system_message = None;

        for_each_hook_entry!(self, CoreHookPoint::PermissionRequest, Some(ctx.turn),
            entry => entry.hook.on_permission_request(ctx),
            on_ok(raw, health) => {
                mark_consumed_if_once(entry, health);
                let strip_allow = ctx.hook_allow_forbidden || entry.config.deny_only;
                let outcome = sanitize_permission_request(raw, health, strip_allow);
                merge_system_message(&mut system_message, outcome.system_message);
                match outcome.decision {
                    PermissionRequestDecision::Deny { reason, ends_turn } => {
                        decision = PermissionRequestDecision::Deny { reason, ends_turn };
                        break;
                    }
                    PermissionRequestDecision::Allow => {
                        if matches!(decision, PermissionRequestDecision::NoDecision) {
                            decision = PermissionRequestDecision::Allow;
                        }
                    }
                    PermissionRequestDecision::NoDecision => {}
                }
            },
            on_block(reason, _err) => {
                decision = PermissionRequestDecision::Deny {
                    reason,
                    ends_turn: false,
                };
                break;
            }
        );

        Ok(PermissionRequestHookOutcome {
            decision,
            system_message,
        })
    }

    pub(super) async fn exec_post_tool_use(
        &mut self,
        ctx: PostToolUseContext<'_>,
    ) -> Result<PostToolUseHookOutcome, HookError> {
        let mut decision = PostToolUseDecision::Proceed;
        let mut replacement = None;
        let mut additional_context = SmallVec::new();
        let mut followup_items = SmallVec::new();
        let mut system_message = None;
        let mut failure_blocked = false;
        let mut validation_fatal = None;

        for_each_hook_entry!(self, CoreHookPoint::PostToolUse, Some(ctx.turn),
            entry => entry.hook.on_post_tool_use(ctx),
            on_ok(raw, health) => {
                let outcome = sanitize_post_tool_use(raw, health);
                if let Some(ref rep) = outcome.replacement
                    && let Err(invalid_err) = validate_post_tool_replacement(rep)
                {
                    match handle_entry_error(
                        &mut self.failures,
                        self.observation.as_ref(),
                        entry,
                        CoreHookPoint::PostToolUse,
                        Some(ctx.turn),
                        invalid_err,
                    ) {
                        FailureHandling::PropagateFatal(fatal) => {
                            validation_fatal = Some(fatal);
                            break;
                        }
                        FailureHandling::Block { reason, .. } => {
                            failure_blocked = true;
                            replacement = None;
                            decision = merge_post_tool_use_decision(
                                decision,
                                PostToolUseDecision::Block { reason },
                            );
                        }
                        FailureHandling::Continue => {}
                    }
                    continue;
                }
                mark_consumed_if_once(entry, health);
                decision = merge_post_tool_use_decision(decision, outcome.decision);
                if !failure_blocked && outcome.replacement.is_some() {
                    replacement = outcome.replacement;
                }
                additional_context.extend(outcome.additional_context);
                followup_items.extend(outcome.followup_items);
                merge_system_message(&mut system_message, outcome.system_message);
            },
            on_block(reason, _err) => {
                failure_blocked = true;
                replacement = None;
                decision = merge_post_tool_use_decision(
                    decision,
                    PostToolUseDecision::Block { reason },
                );
            }
        );

        if let Some(err) = validation_fatal {
            return Err(err);
        }
        Ok(PostToolUseHookOutcome {
            decision,
            replacement,
            additional_context,
            followup_items,
            system_message,
        })
    }

    pub(super) async fn exec_tool_call_deny(
        &mut self,
        ctx: ToolCallDenyContext<'_>,
    ) -> Result<ToolCallDenyHookOutcome, HookError> {
        let mut suggest_retry = false;
        let mut additional_context = SmallVec::new();
        let mut system_message = None;

        for_each_hook_entry!(self, CoreHookPoint::ToolCallDeny, Some(ctx.turn),
            entry => entry.hook.on_tool_call_deny(ctx),
            on_ok(raw, health) => {
                mark_consumed_if_once(entry, health);
                let outcome = sanitize_tool_call_deny(raw, health);
                suggest_retry |= outcome.suggest_retry;
                additional_context.extend(outcome.additional_context);
                merge_system_message(&mut system_message, outcome.system_message);
            },
            on_block(_reason, _err) => {}
        );

        Ok(ToolCallDenyHookOutcome {
            suggest_retry,
            additional_context,
            system_message,
        })
    }

    pub(super) async fn exec_post_tool_batch(
        &mut self,
        ctx: PostToolBatchContext<'_>,
    ) -> Result<PostToolBatchHookOutcome, HookError> {
        let mut action = PostToolBatchAction::Proceed;
        let mut additional_context = SmallVec::new();
        let mut system_message = None;

        for_each_hook_entry!(self, CoreHookPoint::PostToolBatch, Some(ctx.turn),
            entry => entry.hook.on_post_tool_batch(ctx),
            on_ok(raw, health) => {
                mark_consumed_if_once(entry, health);
                let outcome = sanitize_post_tool_batch(raw, health);
                merge_system_message(&mut system_message, outcome.system_message);
                match outcome.action {
                    PostToolBatchAction::AbortTurn { reason } => {
                        action = PostToolBatchAction::AbortTurn {
                            reason: cap_denial_reason(reason),
                        };
                        additional_context.clear();
                        break;
                    }
                    PostToolBatchAction::Proceed => {
                        additional_context.extend(outcome.additional_context);
                    }
                }
            },
            on_block(reason, _err) => {
                action = PostToolBatchAction::AbortTurn { reason };
                additional_context.clear();
                break;
            }
        );

        Ok(PostToolBatchHookOutcome {
            action,
            additional_context,
            system_message,
        })
    }

    pub(super) async fn exec_tools_update(
        &mut self,
        ctx: ToolsUpdateContext<'_>,
    ) -> Result<ToolsUpdateHookOutcome, HookError> {
        let mut action = ToolsUpdateAction::Allow;
        let mut system_message = None;

        for_each_hook_entry!(self, CoreHookPoint::ToolsUpdate, ctx.turn,
            entry => entry.hook.on_tools_update(ctx),
            on_ok(raw, health) => {
                mark_consumed_if_once(entry, health);
                let outcome = sanitize_tools_update(raw, health);
                merge_system_message(&mut system_message, outcome.system_message);
                if let ToolsUpdateAction::Reject { reason } = outcome.action {
                    action = ToolsUpdateAction::Reject {
                        reason: cap_denial_reason(reason),
                    };
                    break;
                }
            },
            on_block(reason, _err) => {
                action = ToolsUpdateAction::Reject { reason };
                break;
            }
        );

        Ok(ToolsUpdateHookOutcome {
            action,
            system_message,
        })
    }

    pub(super) async fn exec_config_change(
        &mut self,
        ctx: ConfigChangeContext<'_>,
    ) -> Result<ConfigChangeHookOutcome, HookError> {
        let mut action = ConfigChangeAction::Allow;
        let mut system_message = None;

        for_each_hook_entry!(self, CoreHookPoint::ConfigChange, None,
            entry => entry.hook.on_config_change(ctx),
            on_ok(raw, health) => {
                mark_consumed_if_once(entry, health);
                let outcome = sanitize_config_change(raw, health, ctx.source);
                merge_system_message(&mut system_message, outcome.system_message);
                if let ConfigChangeAction::Block { reason } = outcome.action {
                    action = ConfigChangeAction::Block { reason };
                    break;
                }
            },
            on_block(reason, _err) => {
                if ctx.source != ConfigSource::ManagedPolicy {
                    action = ConfigChangeAction::Block { reason };
                    break;
                }
            }
        );

        Ok(ConfigChangeHookOutcome {
            action,
            system_message,
        })
    }
}
