//! `HookChain` 工具、权限与配置变更扩展点调度实现。

use super::dispatch::{
    DispatchCall, DispatchState, EntryCursor, FoldStep, PendingEntry, StepInput, SyncOrPending,
    SysMsgBuf, dispatch_point, invoke_hook_step, prepare_dispatch,
};
use super::{HookChain, HookEntry};
use crate::error::HookError;
use crate::hook::HookFuture;
use crate::sanitize::{
    cap_denial_reason, sanitize_config_change, sanitize_permission_request, sanitize_post_tool_use,
    sanitize_pre_tool_use, sanitize_tool_call_deny, validate_post_tool_replacement,
};
use crate::system::{
    ConfigChangeAction, ConfigChangeContext, ConfigChangeHookOutcome, ConfigSource,
};
use crate::tool::{
    PermissionRequestDecision, PermissionRequestHookContext, PermissionRequestHookOutcome,
    PostToolUseContext, PostToolUseDecision, PostToolUseHookOutcome, PreToolUseAction,
    PreToolUseContext, PreToolUseHookOutcome, ToolCallDenyContext, ToolCallDenyHookOutcome,
};
use crate::types::{CoreHookPoint, HookContextInjection};
use aelita_types::basic_types::{ToolExecOutput, ToolInput};
use aelita_types::context::UserItem;
use smallvec::SmallVec;
use std::sync::Arc;

#[derive(Default)]
enum PreToolDecision {
    #[default]
    Proceed,
    Rewrite,
    Ask {
        reason: Arc<str>,
    },
    Defer {
        reason: Option<Arc<str>>,
    },
    Deny {
        reason: Arc<str>,
        ends_turn: bool,
    },
}
#[derive(Default)]
struct PreToolAcc {
    decision: PreToolDecision,
    latest_rewrite: Option<ToolInput>,
    additional_context: SmallVec<[HookContextInjection; 1]>,
    sys: SysMsgBuf,
}

impl PreToolAcc {
    fn step(&mut self, ev: StepInput<PreToolUseHookOutcome>) -> Result<FoldStep, HookError> {
        match ev {
            StepInput::Ok(raw, health, _) => {
                let o = sanitize_pre_tool_use(raw, health);
                self.sys.push(o.system_message);
                match o.action {
                    PreToolUseAction::Deny { reason, ends_turn } => {
                        self.decision = PreToolDecision::Deny {
                            reason: cap_denial_reason(reason),
                            ends_turn,
                        };
                        self.latest_rewrite = None;
                        self.additional_context.clear();
                        return Ok(FoldStep::Break);
                    }
                    PreToolUseAction::Defer { reason } => {
                        if !matches!(self.decision, PreToolDecision::Defer { .. }) {
                            self.decision = PreToolDecision::Defer {
                                reason: reason.map(cap_denial_reason),
                            };
                        }
                    }
                    PreToolUseAction::Ask {
                        reason,
                        rewritten_input,
                    } => {
                        if let Some(input) = rewritten_input {
                            self.latest_rewrite = Some(input);
                        }
                        if matches!(
                            self.decision,
                            PreToolDecision::Proceed | PreToolDecision::Rewrite
                        ) {
                            self.decision = PreToolDecision::Ask {
                                reason: cap_denial_reason(reason),
                            };
                        }
                    }
                    PreToolUseAction::Rewrite(input) => {
                        self.latest_rewrite = Some(input);
                        if matches!(self.decision, PreToolDecision::Proceed) {
                            self.decision = PreToolDecision::Rewrite;
                        }
                    }
                    PreToolUseAction::Proceed => {}
                }
                if !o.additional_context.is_empty() {
                    self.additional_context.extend(o.additional_context);
                }
                Ok(FoldStep::Continue)
            }
            StepInput::Block(reason, _) => {
                self.decision = PreToolDecision::Deny {
                    reason,
                    ends_turn: false,
                };
                self.latest_rewrite = None;
                self.additional_context.clear();
                Ok(FoldStep::Break)
            }
        }
    }

    fn finish(self) -> PreToolUseHookOutcome {
        let action = match self.decision {
            PreToolDecision::Proceed => PreToolUseAction::Proceed,
            PreToolDecision::Rewrite => match self.latest_rewrite {
                Some(input) => PreToolUseAction::Rewrite(input),
                None => PreToolUseAction::Proceed,
            },
            PreToolDecision::Ask { reason } => PreToolUseAction::Ask {
                reason,
                rewritten_input: self.latest_rewrite,
            },
            PreToolDecision::Defer { reason } => PreToolUseAction::Defer { reason },
            PreToolDecision::Deny { reason, ends_turn } => {
                PreToolUseAction::Deny { reason, ends_turn }
            }
        };
        PreToolUseHookOutcome {
            action,
            additional_context: self.additional_context,
            system_message: self.sys.finish(),
        }
    }
}

async fn finish_pre_tool_use<'a>(
    first: Option<PendingEntry<'a, PreToolUseHookOutcome>>,
    mut cursor: EntryCursor<'a>,
    mut state: DispatchState<'a>,
    mut acc: PreToolAcc,
    ctx: PreToolUseContext<'a>,
) -> Result<PreToolUseHookOutcome, HookError> {
    let mut keep = match first {
        Some(p) => {
            let res = p.call.await_with_health().await;
            state.apply(
                res,
                &mut acc,
                &mut PreToolAcc::step,
                (p.name, p.cfg, p.consumed, p.idx),
            )
        }
        None => true,
    };
    while keep {
        let Some((
            HookEntry {
                name,
                config,
                hook,
                consumed,
            },
            raw_idx,
            next,
        )) = cursor.pop()
        else {
            break;
        };
        cursor = next;
        let res = {
            let eff = match acc.latest_rewrite.as_ref() {
                Some(input) => PreToolUseContext {
                    input,
                    raw_arguments: None,
                    ..ctx
                },
                None => ctx,
            };
            match invoke_hook_step(&mut **hook, eff, |h, c| h.on_pre_tool_use(c)) {
                SyncOrPending::Ready(r) => r,
                SyncOrPending::Pending(p) => p.await_with_health().await,
            }
        };
        keep = state.apply(
            res,
            &mut acc,
            &mut PreToolAcc::step,
            (name, *config, consumed, raw_idx),
        );
    }
    state.finalize(acc, |a, _| Ok(a.finish()))
}

impl HookChain {
    pub(super) fn exec_pre_tool_use<'a>(
        &'a mut self,
        ctx: PreToolUseContext<'a>,
    ) -> HookFuture<'a, PreToolUseHookOutcome> {
        let mut acc = PreToolAcc::default();
        let (mut cursor, mut state) =
            match prepare_dispatch(self, CoreHookPoint::PreToolUse, Some(ctx.turn)) {
                Ok(parts) => parts,
                Err(_) => return HookFuture::ok(acc.finish()),
            };
        while !cursor.is_empty() {
            if acc.latest_rewrite.is_some() {
                return HookFuture::pending(finish_pre_tool_use(None, cursor, state, acc, ctx));
            }
            let Some((
                HookEntry {
                    name,
                    config,
                    hook,
                    consumed,
                },
                raw_idx,
                next,
            )) = cursor.pop()
            else {
                break;
            };
            cursor = next;
            let cfg = *config;
            match invoke_hook_step(&mut **hook, ctx, |h, c| h.on_pre_tool_use(c)) {
                SyncOrPending::Ready(res) => {
                    if !state.apply(
                        res,
                        &mut acc,
                        &mut PreToolAcc::step,
                        (name, cfg, consumed, raw_idx),
                    ) {
                        break;
                    }
                }
                SyncOrPending::Pending(call) => {
                    let first = PendingEntry {
                        call,
                        name,
                        cfg,
                        consumed,
                        idx: raw_idx,
                    };
                    return HookFuture::pending(finish_pre_tool_use(
                        Some(first),
                        cursor,
                        state,
                        acc,
                        ctx,
                    ));
                }
            }
        }
        HookFuture::ready(state.finalize(acc, |a, _| Ok(a.finish())))
    }

    pub(super) fn exec_permission_request<'a>(
        &'a mut self,
        ctx: PermissionRequestHookContext<'a>,
    ) -> HookFuture<'a, PermissionRequestHookOutcome> {
        let forbidden = ctx.hook_allow_forbidden;
        dispatch_point(
            self,
            DispatchCall {
                point: CoreHookPoint::PermissionRequest,
                turn: Some(ctx.turn),
                ctx,
                call: |h, c| h.on_permission_request(c),
            },
            (PermissionRequestDecision::NoDecision, SysMsgBuf::default()),
            move |acc, ev| match ev {
                StepInput::Ok(raw, health, cfg) => {
                    let o = sanitize_permission_request(raw, health, forbidden || cfg.deny_only);
                    acc.1.push(o.system_message);
                    match o.decision {
                        PermissionRequestDecision::Deny { reason, ends_turn } => {
                            acc.0 = PermissionRequestDecision::Deny { reason, ends_turn };
                            Ok(FoldStep::Break)
                        }
                        PermissionRequestDecision::Allow => {
                            if matches!(acc.0, PermissionRequestDecision::NoDecision) {
                                acc.0 = PermissionRequestDecision::Allow;
                            }
                            Ok(FoldStep::Continue)
                        }
                        PermissionRequestDecision::NoDecision => Ok(FoldStep::Continue),
                    }
                }
                StepInput::Block(reason, _) => {
                    acc.0 = PermissionRequestDecision::Deny {
                        reason,
                        ends_turn: false,
                    };
                    Ok(FoldStep::Break)
                }
            },
            |acc, _| {
                Ok(PermissionRequestHookOutcome {
                    decision: acc.0,
                    system_message: acc.1.finish(),
                })
            },
        )
    }

    pub(super) fn exec_post_tool_use<'a>(
        &'a mut self,
        ctx: PostToolUseContext<'a>,
    ) -> HookFuture<'a, PostToolUseHookOutcome> {
        let init = (
            PostToolUseDecision::Proceed,
            Option::<SmallVec<[ToolExecOutput; 2]>>::None,
            SmallVec::<[HookContextInjection; 1]>::new(),
            SmallVec::<[UserItem; 1]>::new(),
            SysMsgBuf::default(),
            false,
        );
        dispatch_point(
            self,
            DispatchCall {
                point: CoreHookPoint::PostToolUse,
                turn: Some(ctx.turn),
                ctx,
                call: |h, c| h.on_post_tool_use(c),
            },
            init,
            |acc, ev| match ev {
                StepInput::Ok(raw, health, _) => {
                    let o = sanitize_post_tool_use(raw, health);
                    if let Some(ref rep) = o.replacement {
                        validate_post_tool_replacement(rep)?;
                    }
                    acc.4.push(o.system_message);
                    match o.decision {
                        PostToolUseDecision::AbortTurn { reason } => {
                            acc.0 = PostToolUseDecision::AbortTurn {
                                reason: cap_denial_reason(reason),
                            };
                            acc.1 = None;
                            acc.2.clear();
                            acc.3.clear();
                            return Ok(FoldStep::Break);
                        }
                        PostToolUseDecision::Block { reason } => {
                            if matches!(acc.0, PostToolUseDecision::Proceed) {
                                acc.0 = PostToolUseDecision::Block {
                                    reason: cap_denial_reason(reason),
                                };
                            }
                        }
                        PostToolUseDecision::Proceed => {}
                    }
                    if !acc.5 && o.replacement.is_some() {
                        acc.1 = o.replacement;
                    }
                    if !o.additional_context.is_empty() {
                        acc.2.extend(o.additional_context);
                    }
                    if !o.followup_items.is_empty() {
                        acc.3.extend(o.followup_items);
                    }
                    Ok(FoldStep::Continue)
                }
                StepInput::Block(reason, _) => {
                    acc.5 = true;
                    acc.1 = None;
                    if matches!(acc.0, PostToolUseDecision::Proceed) {
                        acc.0 = PostToolUseDecision::Block { reason };
                    }
                    Ok(FoldStep::Continue)
                }
            },
            |acc, _| {
                Ok(PostToolUseHookOutcome {
                    decision: acc.0,
                    replacement: acc.1,
                    additional_context: acc.2,
                    followup_items: acc.3,
                    system_message: acc.4.finish(),
                })
            },
        )
    }

    pub(super) fn exec_tool_call_deny<'a>(
        &'a mut self,
        ctx: ToolCallDenyContext<'a>,
    ) -> HookFuture<'a, ToolCallDenyHookOutcome> {
        dispatch_point(
            self,
            DispatchCall {
                point: CoreHookPoint::ToolCallDeny,
                turn: Some(ctx.turn),
                ctx,
                call: |h, c| h.on_tool_call_deny(c),
            },
            (
                false,
                SmallVec::<[HookContextInjection; 1]>::new(),
                SysMsgBuf::default(),
            ),
            |acc, ev| {
                let StepInput::Ok(raw, health, _) = ev else {
                    return Ok(FoldStep::Continue);
                };
                let o = sanitize_tool_call_deny(raw, health);
                acc.0 |= o.suggest_retry;
                if !o.additional_context.is_empty() {
                    acc.1.extend(o.additional_context);
                }
                acc.2.push(o.system_message);
                Ok(FoldStep::Continue)
            },
            |acc, _| {
                Ok(ToolCallDenyHookOutcome {
                    suggest_retry: acc.0,
                    additional_context: acc.1,
                    system_message: acc.2.finish(),
                })
            },
        )
    }

    pub(super) fn exec_config_change<'a>(
        &'a mut self,
        ctx: ConfigChangeContext<'a>,
    ) -> HookFuture<'a, ConfigChangeHookOutcome> {
        let source = ctx.source;
        dispatch_point(
            self,
            DispatchCall {
                point: CoreHookPoint::ConfigChange,
                turn: None,
                ctx,
                call: |h, c| h.on_config_change(c),
            },
            (ConfigChangeAction::Allow, SysMsgBuf::default()),
            move |acc, ev| match ev {
                StepInput::Ok(raw, health, _) => {
                    let o = sanitize_config_change(raw, health, source);
                    acc.1.push(o.system_message);
                    if let ConfigChangeAction::Block { reason } = o.action {
                        acc.0 = ConfigChangeAction::Block { reason };
                        return Ok(FoldStep::Break);
                    }
                    Ok(FoldStep::Continue)
                }
                StepInput::Block(reason, _) if source != ConfigSource::ManagedPolicy => {
                    acc.0 = ConfigChangeAction::Block { reason };
                    Ok(FoldStep::Break)
                }
                StepInput::Block(..) => Ok(FoldStep::Continue),
            },
            |acc, _| {
                Ok(ConfigChangeHookOutcome {
                    action: acc.0,
                    system_message: acc.1.finish(),
                })
            },
        )
    }
}
