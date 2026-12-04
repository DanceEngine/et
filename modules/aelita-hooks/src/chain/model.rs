//! `HookChain` 压缩、模型请求与流式增量扩展点调度实现。

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;

use aelita_events::Observation;
use aelita_types::id::HookName;
use futures::future::BoxFuture;
use smallvec::SmallVec;

use super::{
    FailureHandling, HookChain, HookEntry, await_guarded_pending, entry_matches,
    entry_points_mask, handle_entry_error, handle_entry_error_fields, invoke_guarded,
    mark_consumed_if_once, panic_payload_to_arc,
};
use crate::error::HookError;
use crate::hook::{AgentLoopHook, HookFuture};
use crate::merge::{merge_pre_compact_action, merge_system_message};
use crate::model::{
    AfterRequestContext, AfterRequestHookOutcome, BeforeRequestAction, BeforeRequestContext,
    BeforeRequestHookOutcome, PreCompactAction, PreCompactContext, PreCompactHookOutcome,
    StreamEventContext,
};
use crate::sanitize::{
    cap_denial_reason, sanitize_after_request, sanitize_before_compact, sanitize_before_request,
};
use crate::types::{CoreHookPoint, HookEntryConfig, HookFailureRecord, HookPointSet};

enum StreamStep<'a> {
    Ready(Result<(), HookError>),
    Pending(BoxFuture<'a, Result<(), HookError>>),
}

fn invoke_stream_step<'a>(
    hook: &'a mut dyn AgentLoopHook,
    ctx: StreamEventContext<'a>,
) -> StreamStep<'a> {
    match catch_unwind(AssertUnwindSafe(move || {
        let hook = hook;
        hook.on_stream_event(ctx)
    })) {
        Ok(HookFuture::Ready(Some(result))) => StreamStep::Ready(result),
        Ok(HookFuture::Ready(None)) => StreamStep::Ready(Err(HookError::ExecutionFailed {
            detail: Arc::from("HookFuture returned empty Ready slot"),
        })),
        Ok(HookFuture::Pending(fut)) => StreamStep::Pending(fut),
        Err(payload) => StreamStep::Ready(Err(HookError::Panicked {
            detail: panic_payload_to_arc(payload),
        })),
    }
}

fn config_points_mask(config: HookEntryConfig) -> HookPointSet {
    match config.points {
        Some(points) => points,
        None => HookPointSet::ALL,
    }
}

impl HookChain {
    pub(super) async fn exec_before_compact(
        &mut self,
        ctx: PreCompactContext<'_>,
    ) -> Result<PreCompactHookOutcome, HookError> {
        let mut action = PreCompactAction::Proceed;
        let mut system_message = None;

        for_each_hook_entry!(self, CoreHookPoint::BeforeCompact, ctx.turn,
            entry => entry.hook.before_compact(ctx),
            on_ok(raw, health) => {
                mark_consumed_if_once(entry, health);
                let outcome = sanitize_before_compact(raw, health);
                merge_system_message(&mut system_message, outcome.system_message);
                action = merge_pre_compact_action(action, outcome.action);
                if matches!(action, PreCompactAction::Abort { .. }) {
                    break;
                }
            },
            on_block(reason, _err) => {
                action = PreCompactAction::Abort { reason };
                break;
            }
        );

        Ok(PreCompactHookOutcome {
            action,
            system_message,
        })
    }

    pub(super) async fn exec_before_request(
        &mut self,
        ctx: BeforeRequestContext<'_>,
    ) -> Result<BeforeRequestHookOutcome, HookError> {
        let mut action = BeforeRequestAction::Proceed;
        let mut ephemeral_injections = SmallVec::new();
        let mut system_message = None;

        for_each_hook_entry!(self, CoreHookPoint::BeforeRequest, Some(ctx.turn),
            entry => entry.hook.on_before_request(ctx),
            on_ok(raw, health) => {
                mark_consumed_if_once(entry, health);
                let outcome = sanitize_before_request(raw, health);
                merge_system_message(&mut system_message, outcome.system_message);
                match outcome.action {
                    BeforeRequestAction::Abort { reason } => {
                        action = BeforeRequestAction::Abort {
                            reason: cap_denial_reason(reason),
                        };
                        ephemeral_injections.clear();
                        break;
                    }
                    BeforeRequestAction::Proceed => {
                        ephemeral_injections.extend(outcome.ephemeral_injections);
                    }
                }
            },
            on_block(reason, _err) => {
                action = BeforeRequestAction::Abort { reason };
                ephemeral_injections.clear();
                break;
            }
        );

        Ok(BeforeRequestHookOutcome {
            action,
            ephemeral_injections,
            system_message,
        })
    }

    pub(super) async fn exec_after_request(
        &mut self,
        ctx: AfterRequestContext<'_>,
    ) -> Result<AfterRequestHookOutcome, HookError> {
        let mut extra_budget_units: Option<f64> = None;
        let mut system_message = None;
        let mut validation_fatal = None;

        for_each_hook_entry!(self, CoreHookPoint::AfterRequest, Some(ctx.turn),
            entry => entry.hook.on_after_request(ctx),
            on_ok(raw, health) => {
                let outcome = sanitize_after_request(raw, health);
                if let Some(units) = outcome.extra_budget_units {
                    let summed = match extra_budget_units {
                        Some(prev) => prev + units,
                        None => units,
                    };
                    if !units.is_finite() || units < 0.0 || !summed.is_finite() {
                        let invalid = HookError::InvalidOutput {
                            detail: Arc::from(format!("invalid extra_budget_units value: {units}")),
                        };
                        if let FailureHandling::PropagateFatal(fatal) = handle_entry_error(
                            &mut self.failures,
                            self.observation.as_ref(),
                            entry,
                            CoreHookPoint::AfterRequest,
                            Some(ctx.turn),
                            invalid,
                        ) {
                            validation_fatal = Some(fatal);
                            break;
                        }
                        continue;
                    }
                    extra_budget_units = Some(summed);
                }
                mark_consumed_if_once(entry, health);
                merge_system_message(&mut system_message, outcome.system_message);
            },
            on_block(_reason, _err) => {}
        );

        if let Some(err) = validation_fatal {
            return Err(err);
        }
        Ok(AfterRequestHookOutcome {
            extra_budget_units,
            system_message,
        })
    }

    /// 高频流式观测热路径：全部同步 Hook 直接栈上零分配完成；仅遇首个异步 `Pending` Hook 时无缝切入异步续跑。
    pub(super) fn exec_stream_event_fast<'a>(
        &'a mut self,
        ctx: StreamEventContext<'a>,
    ) -> HookFuture<'a, ()> {
        if self.needs_purge {
            self.purge_consumed();
        }
        let mut active_prefix_mask = HookPointSet::EMPTY;
        let mut any_consumed = false;
        let mut fatal_err = None;
        let mut slice = self.entries.as_mut_slice();
        let failures = &mut self.failures;
        let observation = self.observation.as_ref();
        let subscribed_mask = &mut self.subscribed_mask;
        let needs_purge = &mut self.needs_purge;

        while let Some((entry, rest)) = slice.split_first_mut() {
            let HookEntry {
                name,
                config,
                hook,
                consumed,
            } = entry;
            let cfg = *config;
            let mask = config_points_mask(cfg);
            let matches = !*consumed && mask.contains(CoreHookPoint::StreamEvent);
            if !matches {
                if !*consumed {
                    active_prefix_mask = active_prefix_mask.union(mask);
                }
                slice = rest;
                continue;
            }
            match invoke_stream_step(hook.as_mut(), ctx) {
                StreamStep::Ready(Ok(())) => {
                    if cfg.once {
                        *consumed = true;
                        any_consumed = true;
                    } else {
                        active_prefix_mask = active_prefix_mask.union(mask);
                    }
                    slice = rest;
                }
                StreamStep::Ready(Err(err)) => {
                    active_prefix_mask = active_prefix_mask.union(mask);
                    if let FailureHandling::PropagateFatal(fatal) = handle_entry_error_fields(
                        failures,
                        observation,
                        name,
                        cfg,
                        CoreHookPoint::StreamEvent,
                        Some(ctx.turn),
                        err,
                    ) {
                        fatal_err = Some(fatal);
                        for trailing in rest {
                            if !trailing.consumed {
                                active_prefix_mask =
                                    active_prefix_mask.union(entry_points_mask(trailing));
                            }
                        }
                        break;
                    }
                    slice = rest;
                }
                StreamStep::Pending(fut) => {
                    return HookFuture::pending(finish_stream_event_pending(
                        active_prefix_mask,
                        any_consumed,
                        name,
                        cfg,
                        consumed,
                        rest,
                        fut,
                        failures,
                        observation,
                        subscribed_mask,
                        needs_purge,
                        ctx,
                    ));
                }
            }
        }
        if any_consumed {
            *subscribed_mask = active_prefix_mask;
            *needs_purge = true;
        }
        match fatal_err {
            Some(err) => HookFuture::err(err),
            None => HookFuture::ok(()),
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn finish_stream_event_pending<'a>(
    mut active_mask: HookPointSet,
    mut any_consumed: bool,
    current_name: &'a HookName,
    current_config: HookEntryConfig,
    current_consumed: &'a mut bool,
    rest: &'a mut [HookEntry],
    pending_fut: BoxFuture<'a, Result<(), HookError>>,
    failures: &'a mut Vec<HookFailureRecord>,
    observation: Option<&'a Observation>,
    subscribed_mask: &'a mut HookPointSet,
    needs_purge: &'a mut bool,
    ctx: StreamEventContext<'a>,
) -> Result<(), HookError> {
    let mut fatal_err = None;
    let current_mask = config_points_mask(current_config);

    match await_guarded_pending(pending_fut).await {
        Ok(()) => {
            if current_config.once {
                *current_consumed = true;
                any_consumed = true;
            } else {
                active_mask = active_mask.union(current_mask);
            }
        }
        Err(err) => {
            active_mask = active_mask.union(current_mask);
            if let FailureHandling::PropagateFatal(fatal) = handle_entry_error_fields(
                failures,
                observation,
                current_name,
                current_config,
                CoreHookPoint::StreamEvent,
                Some(ctx.turn),
                err,
            ) {
                fatal_err = Some(fatal);
            }
        }
    }

    for entry in rest {
        if fatal_err.is_some() || !entry_matches(entry, CoreHookPoint::StreamEvent) {
            if !entry.consumed {
                active_mask = active_mask.union(entry_points_mask(entry));
            }
            continue;
        }
        match invoke_guarded(|| entry.hook.on_stream_event(ctx)).await {
            Ok(()) => {
                let health = entry.hook.health();
                mark_consumed_if_once(entry, health);
                if entry.consumed {
                    any_consumed = true;
                } else {
                    active_mask = active_mask.union(entry_points_mask(entry));
                }
            }
            Err(err) => {
                active_mask = active_mask.union(entry_points_mask(entry));
                if let FailureHandling::PropagateFatal(fatal) = handle_entry_error(
                    failures,
                    observation,
                    entry,
                    CoreHookPoint::StreamEvent,
                    Some(ctx.turn),
                    err,
                ) {
                    fatal_err = Some(fatal);
                }
            }
        }
    }

    if any_consumed {
        *subscribed_mask = active_mask;
        *needs_purge = true;
    }
    match fatal_err {
        Some(err) => Err(err),
        None => Ok(()),
    }
}
