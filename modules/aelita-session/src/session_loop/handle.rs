//! `SessionLoop` 串行入口处理：`handle_mail`、`handle_command`（含 `Fork`）、`handle_owner_command`。

use aelita_agent_loop::LoopControlCommand;
use aelita_agent_loop::prompt_queue::{QueueRecord, QueueRecordKind};
use aelita_types::prompt::PromptContent;

use crate::control::{ControlDisposition, SessionCommand, SessionControlError};
use crate::mail::{MailReceipt, SessionMail, SessionMailError};

use super::state::{LoopDriver, reply_dropped};
use super::types::{
    DeferredControl, Occupancy, OwnerCommand, SessionExitReason, SessionLoopError,
};

/// 单条邮件或命令处理完后，控制循环的下一步走向。
pub(super) enum LoopEffect {
    Continue,
    Exit(SessionExitReason),
    Fail(SessionLoopError),
}

fn has_effective_content(content: &[PromptContent]) -> bool {
    content.iter().any(|part| match part {
        PromptContent::Text(text) => !text.as_str().trim().is_empty(),
        _ => true,
    })
}

/// 受理一条 `SessionMail`：校验非空并同步写入内部 `PromptQueue`，立即回执受理事实。
pub(super) fn handle_mail(state: &mut LoopDriver, mail: SessionMail) {
    let (prompt_id, kind, record, reply) = match mail {
        SessionMail::Push {
            prompt,
            follow_up,
            reply,
        } => {
            if !has_effective_content(&prompt.content) {
                reply_dropped(reply.send(Err(SessionMailError::EmptyContent)), "mail_push");
                return;
            }
            let id = prompt.id;
            (
                id,
                QueueRecordKind::Push,
                QueueRecord::Push { prompt, follow_up },
                reply,
            )
        }
        SessionMail::Replace {
            prompt,
            follow_up,
            reply,
        } => {
            if !has_effective_content(&prompt.content) {
                reply_dropped(
                    reply.send(Err(SessionMailError::EmptyContent)),
                    "mail_replace",
                );
                return;
            }
            let id = prompt.id;
            (
                id,
                QueueRecordKind::Replace,
                QueueRecord::Replace { prompt, follow_up },
                reply,
            )
        }
        SessionMail::Remove { id, at, reply } => (
            id,
            QueueRecordKind::Remove,
            QueueRecord::Remove { id, at },
            reply,
        ),
        SessionMail::Hold { id, at, reply } => (
            id,
            QueueRecordKind::Hold,
            QueueRecord::Hold { id, at },
            reply,
        ),
        SessionMail::Unhold { id, at, reply } => (
            id,
            QueueRecordKind::Unhold,
            QueueRecord::Unhold { id, at },
            reply,
        ),
    };

    let result = match state.config.prompt_tx.send(record) {
        Ok(()) => Ok(MailReceipt {
            prompt_id,
            record: kind,
        }),
        Err(_closed) => Err(SessionMailError::Closed),
    };
    reply_dropped(reply.send(result), "session_mail");
}

/// 串行消化一条 `OwnerCommand`（独占生命周期销毁/淘汰权）。
pub(super) fn handle_owner_command(state: &mut LoopDriver, command: OwnerCommand) -> LoopEffect {
    match command {
        OwnerCommand::Evict { reason, reply } => match &state.occupancy {
            Some(Occupancy::Idle(_)) => {
                state.evict_reply = Some(reply);
                LoopEffect::Exit(SessionExitReason::Evicted(reason))
            }
            Some(Occupancy::Busy(_)) => {
                reply_dropped(reply.send(Err(SessionLoopError::Busy)), "owner_evict");
                LoopEffect::Continue
            }
            None => {
                reply_dropped(
                    reply.send(Err(SessionLoopError::OccupancyLost)),
                    "owner_evict",
                );
                LoopEffect::Fail(SessionLoopError::OccupancyLost)
            }
        },
        OwnerCommand::Close {
            reason,
            message,
            reply,
        } => {
            state.close_reply = Some(reply);
            LoopEffect::Exit(SessionExitReason::Closed { reason, message })
        }
    }
}

/// 串行消化一条 `SessionCommand`（运行控制、配置热更新与分叉，无销毁权）。
pub(super) async fn handle_command(state: &mut LoopDriver, command: SessionCommand) -> LoopEffect {
    if !state.has_active_run()
        && let Err(err) = state.apply_deferred().await
    {
        return fail_with_command(command, err);
    }

    match command {
        SessionCommand::Interrupt { reason, reply } => match state.cancel_active(reason).await {
            Ok(true) => {
                reply_dropped(reply.send(Ok(ControlDisposition::Applied)), "interrupt");
                LoopEffect::Continue
            }
            Ok(false) => {
                reply_dropped(reply.send(Ok(ControlDisposition::NoOp)), "interrupt");
                LoopEffect::Continue
            }
            Err(err) => {
                reply_dropped(
                    reply.send(Err(SessionControlError::ActiveRunUnavailable)),
                    "interrupt",
                );
                LoopEffect::Fail(err)
            }
        },
        SessionCommand::Preempt { prompt_id, reply } => {
            state.pending_preempt = Some(prompt_id);
            let result = match &state.occupancy {
                Some(Occupancy::Idle(_)) => Ok(ControlDisposition::Applied),
                Some(Occupancy::Busy(active)) => match &active.control_tx {
                    Some(control_tx) => {
                        match control_tx.send(LoopControlCommand::Preempt { prompt_id }) {
                            Ok(()) => Ok(ControlDisposition::Forwarded),
                            Err(_closed) => Ok(ControlDisposition::Deferred),
                        }
                    }
                    None => {
                        // 正在执行 `ManualCompaction`：取消压缩并在下一拍由 `AgentLoop` 消费抢占目标。
                        active.cancel.cancel();
                        Ok(ControlDisposition::Deferred)
                    }
                },
                None => Err(SessionControlError::Closed),
            };
            reply_dropped(reply.send(result), "preempt");
            LoopEffect::Continue
        }
        SessionCommand::UpdateInference {
            source,
            patch,
            reply,
        } => {
            let outcome = match &state.occupancy {
                Some(Occupancy::Idle(_)) => match state.apply_idle_inference(source, patch).await {
                    Ok(true) => Ok(ControlDisposition::Applied),
                    Ok(false) => Ok(ControlDisposition::NoOp),
                    Err(err) => {
                        reply_dropped(
                            reply.send(Err(SessionControlError::Closed)),
                            "update_inference",
                        );
                        return LoopEffect::Fail(err);
                    }
                },
                Some(Occupancy::Busy(_)) => {
                    state
                        .deferred
                        .deferred_controls
                        .push_back(DeferredControl::UpdateInference { source, patch });
                    Ok(ControlDisposition::Deferred)
                }
                None => Err(SessionControlError::Closed),
            };
            reply_dropped(reply.send(outcome), "update_inference");
            LoopEffect::Continue
        }
        SessionCommand::SwitchModel {
            source,
            next_model,
            reply,
        } => {
            let outcome = match &state.occupancy {
                Some(Occupancy::Idle(_)) => {
                    match state.apply_idle_switch_model(source, next_model).await {
                        Ok(true) => Ok(ControlDisposition::Applied),
                        Ok(false) => Ok(ControlDisposition::NoOp),
                        Err(err) => {
                            reply_dropped(
                                reply.send(Err(SessionControlError::Closed)),
                                "switch_model",
                            );
                            return LoopEffect::Fail(err);
                        }
                    }
                }
                Some(Occupancy::Busy(_)) => {
                    state
                        .deferred
                        .deferred_controls
                        .push_back(DeferredControl::SwitchModel { source, next_model });
                    Ok(ControlDisposition::Deferred)
                }
                None => Err(SessionControlError::Closed),
            };
            reply_dropped(reply.send(outcome), "switch_model");
            LoopEffect::Continue
        }
        SessionCommand::SwapToolRegistry {
            next_registry,
            activated,
            deactivated,
            reply,
        } => {
            let outcome = match &state.occupancy {
                Some(Occupancy::Idle(_)) => {
                    match state
                        .apply_idle_swap_tools(next_registry, activated, deactivated)
                        .await
                    {
                        Ok(true) => Ok(ControlDisposition::Applied),
                        Ok(false) => Ok(ControlDisposition::NoOp),
                        Err(err) => {
                            reply_dropped(
                                reply.send(Err(SessionControlError::Closed)),
                                "swap_tool_registry",
                            );
                            return LoopEffect::Fail(err);
                        }
                    }
                }
                Some(Occupancy::Busy(_)) => {
                    state
                        .deferred
                        .deferred_controls
                        .push_back(DeferredControl::SwapToolRegistry {
                            next_registry,
                            activated,
                            deactivated,
                        });
                    Ok(ControlDisposition::Deferred)
                }
                None => Err(SessionControlError::Closed),
            };
            reply_dropped(reply.send(outcome), "swap_tool_registry");
            LoopEffect::Continue
        }
        SessionCommand::ForceCompact {
            custom_instructions,
            reply,
        } => {
            let outcome = match state.occupancy.as_ref() {
                Some(Occupancy::Idle(_)) => match state.take_idle() {
                    Some(data) => {
                        state.start_manual_compaction(custom_instructions, data);
                        Ok(ControlDisposition::Applied)
                    }
                    None => Err(SessionControlError::Closed),
                },
                Some(Occupancy::Busy(_)) => {
                    state.deferred.compact_pending = Some(custom_instructions);
                    Ok(ControlDisposition::Deferred)
                }
                None => Err(SessionControlError::Closed),
            };
            reply_dropped(reply.send(outcome), "force_compact");
            LoopEffect::Continue
        }
        SessionCommand::UpdateLoopConfig {
            source,
            config,
            reply,
        } => {
            if let Err(err) = config.validate() {
                reply_dropped(
                    reply.send(Err(SessionControlError::InvalidLoopConfig(err))),
                    "update_loop_config",
                );
                return LoopEffect::Continue;
            }
            let outcome = match &state.occupancy {
                Some(Occupancy::Idle(_)) => match state.apply_idle_loop_config(source, config).await
                {
                    Ok(true) => Ok(ControlDisposition::Applied),
                    Ok(false) => Ok(ControlDisposition::NoOp),
                    Err(err) => {
                        reply_dropped(
                            reply.send(Err(SessionControlError::Closed)),
                            "update_loop_config",
                        );
                        return LoopEffect::Fail(err);
                    }
                },
                Some(Occupancy::Busy(_)) => {
                    state.deferred.loop_config = Some((source, config));
                    Ok(ControlDisposition::Deferred)
                }
                None => Err(SessionControlError::Closed),
            };
            reply_dropped(reply.send(outcome), "update_loop_config");
            LoopEffect::Continue
        }
        SessionCommand::SetPermissionMode { mode, reply } => {
            if let Err(err) = state.policy_lock.check_mode(mode) {
                reply_dropped(
                    reply.send(Err(SessionControlError::Permission(err))),
                    "set_permission_mode",
                );
                return LoopEffect::Continue;
            }
            let outcome = match &state.occupancy {
                Some(Occupancy::Idle(_)) => match state.apply_idle_permission_mode(mode) {
                    Ok(Ok(true)) => Ok(ControlDisposition::Applied),
                    Ok(Ok(false)) => Ok(ControlDisposition::NoOp),
                    Ok(Err(err)) => Err(SessionControlError::Permission(err)),
                    Err(err) => {
                        reply_dropped(
                            reply.send(Err(SessionControlError::Closed)),
                            "set_permission_mode",
                        );
                        return LoopEffect::Fail(err);
                    }
                },
                Some(Occupancy::Busy(_)) => {
                    state.deferred.permission_mode = Some(mode);
                    Ok(ControlDisposition::Deferred)
                }
                None => Err(SessionControlError::Closed),
            };
            reply_dropped(reply.send(outcome), "set_permission_mode");
            LoopEffect::Continue
        }
        SessionCommand::SwitchMode {
            mode,
            reason,
            reply,
        } => {
            let outcome = match &state.occupancy {
                Some(Occupancy::Idle(_)) => {
                    match state.apply_idle_switch_mode(mode, reason).await {
                        Ok(true) => Ok(ControlDisposition::Applied),
                        Ok(false) => Ok(ControlDisposition::NoOp),
                        Err(err) => {
                            reply_dropped(
                                reply.send(Err(SessionControlError::Closed)),
                                "switch_mode",
                            );
                            return LoopEffect::Fail(err);
                        }
                    }
                }
                Some(Occupancy::Busy(_)) => {
                    state.deferred.switch_mode = Some((mode, reason));
                    Ok(ControlDisposition::Deferred)
                }
                None => Err(SessionControlError::Closed),
            };
            reply_dropped(reply.send(outcome), "switch_mode");
            LoopEffect::Continue
        }
        SessionCommand::ResolveDeferred { result, reply } => {
            let outcome = match &state.occupancy {
                Some(Occupancy::Idle(_)) => match state.apply_idle_resolve_deferred(*result).await {
                    Ok(Ok(())) => Ok(ControlDisposition::Applied),
                    Ok(Err(err)) => Err(err),
                    Err(err) => {
                        reply_dropped(
                            reply.send(Err(SessionControlError::Closed)),
                            "resolve_deferred",
                        );
                        return LoopEffect::Fail(err);
                    }
                },
                Some(Occupancy::Busy(_)) => Err(SessionControlError::DeferredBusy),
                None => Err(SessionControlError::Closed),
            };
            reply_dropped(reply.send(outcome), "resolve_deferred");
            LoopEffect::Continue
        }
        SessionCommand::Fork { request, reply } => {
            let outcome = state.handle_fork(*request).await;
            reply_dropped(reply.send(outcome), "fork");
            LoopEffect::Continue
        }
    }
}

fn fail_with_command(command: SessionCommand, err: SessionLoopError) -> LoopEffect {
    match command {
        SessionCommand::Interrupt { reply, .. }
        | SessionCommand::Preempt { reply, .. }
        | SessionCommand::UpdateInference { reply, .. }
        | SessionCommand::SwitchModel { reply, .. }
        | SessionCommand::SwapToolRegistry { reply, .. }
        | SessionCommand::ForceCompact { reply, .. }
        | SessionCommand::UpdateLoopConfig { reply, .. }
        | SessionCommand::SetPermissionMode { reply, .. }
        | SessionCommand::SwitchMode { reply, .. }
        | SessionCommand::ResolveDeferred { reply, .. } => {
            reply_dropped(reply.send(Err(SessionControlError::Closed)), "session_command");
        }
        SessionCommand::Fork { reply, .. } => {
            reply_dropped(reply.send(Err(SessionControlError::Closed)), "fork");
        }
    }
    LoopEffect::Fail(err)
}
