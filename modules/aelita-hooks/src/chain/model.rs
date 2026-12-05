//! `HookChain` 压缩与模型请求扩展点调度实现。

use std::sync::Arc;

use super::HookChain;
use super::dispatch::{DispatchCall, FoldStep, StepInput, SysMsgBuf, dispatch_point};
use crate::error::HookError;
use crate::hook::HookFuture;
use crate::model::{
    AfterRequestContext, AfterRequestHookOutcome, PreCompactAction, PreCompactContext,
    PreCompactHookOutcome,
};
use crate::sanitize::{cap_denial_reason, sanitize_after_request, sanitize_before_compact};
use crate::types::CoreHookPoint;

impl HookChain {
    pub(super) fn exec_before_compact<'a>(
        &'a mut self,
        ctx: PreCompactContext<'a>,
    ) -> HookFuture<'a, PreCompactHookOutcome> {
        let init = (
            Option::<Arc<str>>::None,
            Option::<Arc<str>>::None,
            false,
            SysMsgBuf::default(),
            SysMsgBuf::default(),
        );
        dispatch_point(
            self,
            DispatchCall {
                point: CoreHookPoint::BeforeCompact,
                turn: ctx.turn,
                ctx,
                call: |h, c| h.before_compact(c),
            },
            init,
            |acc, ev| match ev {
                StepInput::Ok(raw, health, _) => {
                    let o = sanitize_before_compact(raw, health);
                    acc.4.push(o.system_message);
                    match o.action {
                        PreCompactAction::Abort { reason } => {
                            acc.0 = Some(cap_denial_reason(reason));
                            Ok(FoldStep::Break)
                        }
                        PreCompactAction::Skip { reason } => {
                            if acc.1.is_none() {
                                acc.1 = Some(cap_denial_reason(reason));
                            }
                            Ok(FoldStep::Continue)
                        }
                        PreCompactAction::ProceedWithInstructions { instructions } => {
                            if acc.1.is_none() {
                                acc.2 = true;
                                acc.3.push(Some(instructions));
                            }
                            Ok(FoldStep::Continue)
                        }
                        PreCompactAction::Proceed => Ok(FoldStep::Continue),
                    }
                }
                StepInput::Block(reason, _) => {
                    acc.0 = Some(reason);
                    Ok(FoldStep::Break)
                }
            },
            |acc, _| {
                let action = if let Some(reason) = acc.0 {
                    PreCompactAction::Abort { reason }
                } else if let Some(reason) = acc.1 {
                    PreCompactAction::Skip { reason }
                } else if acc.2 {
                    PreCompactAction::ProceedWithInstructions {
                        instructions: match acc.3.finish() {
                            Some(s) => s,
                            None => Arc::from(""),
                        },
                    }
                } else {
                    PreCompactAction::Proceed
                };
                Ok(PreCompactHookOutcome {
                    action,
                    system_message: acc.4.finish(),
                })
            },
        )
    }

    pub(super) fn exec_after_request<'a>(
        &'a mut self,
        ctx: AfterRequestContext<'a>,
    ) -> HookFuture<'a, AfterRequestHookOutcome> {
        dispatch_point(
            self,
            DispatchCall {
                point: CoreHookPoint::AfterRequest,
                turn: Some(ctx.turn),
                ctx,
                call: |h, c| h.on_after_request(c),
            },
            (Option::<f64>::None, SysMsgBuf::default()),
            |acc, ev| {
                let StepInput::Ok(raw, health, _) = ev else {
                    return Ok(FoldStep::Continue);
                };
                let o = sanitize_after_request(raw, health);
                if let Some(units) = o.extra_budget_units {
                    let summed = match acc.0 {
                        Some(prev) => prev + units,
                        None => units,
                    };
                    if !units.is_finite() || units < 0.0 || !summed.is_finite() {
                        return Err(HookError::InvalidOutput {
                            detail: Arc::from(format!("invalid extra_budget_units value: {units}")),
                        });
                    }
                    acc.0 = Some(summed);
                }
                acc.1.push(o.system_message);
                Ok(FoldStep::Continue)
            },
            |acc, _| {
                Ok(AfterRequestHookOutcome {
                    extra_budget_units: acc.0,
                    system_message: acc.1.finish(),
                })
            },
        )
    }
}
