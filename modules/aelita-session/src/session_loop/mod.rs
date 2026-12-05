//! L2 核心无锁单所有权 `SessionLoop` 控制循环。
//!
//! 任一时刻 `SessionRunData` 只在一处：空闲时归控制循环持有（`Occupancy::Idle`），
//! 繁忙时整块移入瞬态运行任务（`Occupancy::Busy`）。所有外部邮件、运行控制与所有者命令
//! 经本循环唯一串行仲裁，不依赖任何锁。

mod cancel;
mod diff;
mod handle;
mod run;
mod state;
mod types;
mod usage;

use aelita_compaction::CompactionStrategy;
use aelita_events::{Event, SessionCloseReason, TurnInterruptReason};
use aelita_hooks::AgentLoopHook;
use aelita_tools::ToolRuntime;
use tokio::sync::mpsc::error::TryRecvError;
use tokio::task::JoinError;

use crate::control::SessionCommand;
use crate::mail::SessionMail;

pub use state::SessionLoopState;
pub use types::{
    ActiveRun, ActiveRunKind, DeferredControl, DeferredSetting, ObservationRecord, Occupancy,
    OwnerAddr, OwnerBox, OwnerCommand, ReconstructionProvider, RunCompletion, RunOutcome,
    SessionChannelCapacities, SessionExitReason, SessionLoopConfig, SessionLoopError,
    SessionLoopExit, SessionPermission, SessionRunData, SharedObservationRecord,
};
pub use usage::{UsageOverflowError, UsageTracker};

use self::handle::{LoopEffect, handle_command, handle_mail, handle_owner_command};

/// 将 `select!` 对 `Occupancy` / `ActiveRun` 的借用收成拥有所有权的唤醒值，
/// 使随后的命令处理可合法 `take` 走 `Busy` 执行软取消与 `join`。
enum Wake<R, C, H, P>
where
    R: ToolRuntime + 'static,
    for<'e> R::Executor<'e>: Unpin,
    C: CompactionStrategy + 'static,
    H: AgentLoopHook + 'static,
    P: SessionPermission,
{
    Owner(Option<OwnerCommand>),
    Command(Option<Box<SessionCommand>>),
    Mail(Option<Box<SessionMail>>),
    Observation(Option<Event>),
    Completed(Result<Box<RunCompletion<R, C, H, P>>, JoinError>),
    CloseToken,
}

/// 驱动单个在线 `Session` 的唯一串行控制循环。
///
/// 退出时统一执行：若仍繁忙则先软取消并 `join` 归还状态 → 触发 `SessionEvicted` /
/// `on_session_end` + `SessionClosed` → 将完整 `SessionRunData` 与账本快照交还调用方。
pub async fn run_session_loop<R, C, H, P>(
    config: SessionLoopConfig,
    data: Box<SessionRunData<R, C, H, P>>,
) -> Result<SessionLoopExit<R, C, H, P>, SessionLoopError>
where
    R: ToolRuntime + 'static,
    for<'e> R::Executor<'e>: Unpin,
    C: CompactionStrategy + 'static,
    H: AgentLoopHook + 'static,
    P: SessionPermission,
{
    let mut state = SessionLoopState::try_new(config, data)?;
    let mut last_error: Option<SessionLoopError> = None;
    let exit_reason: SessionExitReason;

    tracing::info!(session_id = %state.session_id, "session loop started");

    'control: loop {
        // 步骤 1：有界排空 `owner_rx`、`command_rx`、`mail_rx`（各自不超过对应通道容量）。
        if let Some(effect) = drain_inputs(&mut state).await {
            match effect {
                LoopEffect::Continue => {}
                LoopEffect::Exit(reason) => {
                    exit_reason = reason;
                    break 'control;
                }
                LoopEffect::Fail(err) => {
                    exit_reason = SessionExitReason::Closed {
                        reason: SessionCloseReason::FatalError,
                        message: Some(err.to_string().into()),
                    };
                    last_error = Some(err);
                    break 'control;
                }
            }
        }

        if state.config.close_token.is_cancelled() {
            exit_reason = SessionExitReason::Closed {
                reason: SessionCloseReason::HostShutdown,
                message: None,
            };
            break 'control;
        }
        if state.all_inputs_closed() && !state.has_active_run() {
            exit_reason = SessionExitReason::Closed {
                reason: SessionCloseReason::HostShutdown,
                message: None,
            };
            break 'control;
        }

        // 步骤 2：Idle 顺序契约（同步未消费/延迟配置 → 压缩优先 → 算法 S 归约 → 按需启动 AgentLoop）。
        match state.occupancy.as_ref() {
            None => {
                let err = SessionLoopError::OccupancyLost;
                exit_reason = SessionExitReason::Closed {
                    reason: SessionCloseReason::FatalError,
                    message: Some(err.to_string().into()),
                };
                last_error = Some(err);
                break 'control;
            }
            Some(Occupancy::Idle(_)) => {
                if let Err(err) = state.apply_and_decide().await {
                    exit_reason = SessionExitReason::Closed {
                        reason: SessionCloseReason::FatalError,
                        message: Some(err.to_string().into()),
                    };
                    last_error = Some(err);
                    break 'control;
                }
            }
            Some(Occupancy::Busy(_)) => {}
        }

        if state.all_inputs_closed() && !state.has_active_run() {
            exit_reason = SessionExitReason::Closed {
                reason: SessionCloseReason::HostShutdown,
                message: None,
            };
            break 'control;
        }

        // 步骤 3：按 `Occupancy` 进入 `biased select!`，把结果收成拥有所有权的 `Wake`。
        let wake = match state.occupancy.as_mut() {
            None => {
                let err = SessionLoopError::OccupancyLost;
                exit_reason = SessionExitReason::Closed {
                    reason: SessionCloseReason::FatalError,
                    message: Some(err.to_string().into()),
                };
                last_error = Some(err);
                break 'control;
            }
            Some(Occupancy::Idle(_)) => {
                tokio::select! {
                    biased;
                    _ = state.config.close_token.cancelled() => Wake::<R, C, H, P>::CloseToken,
                    cmd = state.config.owner_rx.recv(), if !state.owner_closed => Wake::Owner(cmd),
                    cmd = state.config.command_rx.recv(), if !state.commands_closed => Wake::Command(cmd.map(Box::new)),
                    mail = state.config.mail_rx.recv(), if !state.mail_closed => Wake::Mail(mail.map(Box::new)),
                }
            }
            Some(Occupancy::Busy(active)) => {
                tokio::select! {
                    biased;
                    cmd = state.config.owner_rx.recv(), if !state.owner_closed => Wake::Owner(cmd),
                    cmd = state.config.command_rx.recv(), if !state.commands_closed => Wake::Command(cmd.map(Box::new)),
                    mail = state.config.mail_rx.recv(), if !state.mail_closed => Wake::Mail(mail.map(Box::new)),
                    ev = active.obs_rx.recv(), if !active.obs_closed => Wake::Observation(ev),
                    completion = &mut active.handle => Wake::Completed(completion),
                    _ = state.config.close_token.cancelled() => Wake::<R, C, H, P>::CloseToken,
                }
            }
        };

        // 步骤 4：处理 `Wake`（此时对 `active` 的借用已结束）。
        match wake {
            Wake::Owner(Some(cmd)) => match handle_owner_command(&mut state, cmd) {
                LoopEffect::Continue => {}
                LoopEffect::Exit(reason) => {
                    exit_reason = reason;
                    break 'control;
                }
                LoopEffect::Fail(err) => {
                    exit_reason = SessionExitReason::Closed {
                        reason: SessionCloseReason::FatalError,
                        message: Some(err.to_string().into()),
                    };
                    last_error = Some(err);
                    break 'control;
                }
            },
            Wake::Owner(None) => state.owner_closed = true,
            Wake::Command(Some(cmd)) => match handle_command(&mut state, *cmd).await {
                LoopEffect::Continue => {}
                LoopEffect::Exit(reason) => {
                    exit_reason = reason;
                    break 'control;
                }
                LoopEffect::Fail(err) => {
                    exit_reason = SessionExitReason::Closed {
                        reason: SessionCloseReason::FatalError,
                        message: Some(err.to_string().into()),
                    };
                    last_error = Some(err);
                    break 'control;
                }
            },
            Wake::Command(None) => state.commands_closed = true,
            Wake::Mail(Some(mail)) => handle_mail(&mut state, *mail),
            Wake::Mail(None) => state.mail_closed = true,
            Wake::Observation(Some(event)) => {
                if let Err(err) = state.publish_event(event).await {
                    exit_reason = SessionExitReason::Closed {
                        reason: SessionCloseReason::FatalError,
                        message: Some(err.to_string().into()),
                    };
                    last_error = Some(err);
                    break 'control;
                }
            }
            Wake::Observation(None) => {
                if let Some(Occupancy::Busy(active)) = &mut state.occupancy {
                    active.obs_closed = true;
                }
            }
            Wake::Completed(Ok(completion)) => {
                let Some(Occupancy::Busy(active)) = state.occupancy.take() else {
                    let err = SessionLoopError::OccupancyLost;
                    exit_reason = SessionExitReason::Closed {
                        reason: SessionCloseReason::FatalError,
                        message: Some(err.to_string().into()),
                    };
                    last_error = Some(err);
                    break 'control;
                };
                if let Err(err) = state.restore_idle(completion, active.obs_rx).await {
                    exit_reason = SessionExitReason::Closed {
                        reason: SessionCloseReason::FatalError,
                        message: Some(err.to_string().into()),
                    };
                    last_error = Some(err);
                    break 'control;
                }
            }
            Wake::Completed(Err(join_err)) => {
                state.occupancy = None;
                let err = SessionLoopError::ActiveTaskLost(join_err);
                exit_reason = SessionExitReason::Closed {
                    reason: SessionCloseReason::FatalError,
                    message: Some(err.to_string().into()),
                };
                last_error = Some(err);
                break 'control;
            }
            Wake::CloseToken => {
                exit_reason = SessionExitReason::Closed {
                    reason: SessionCloseReason::HostShutdown,
                    message: None,
                };
                break 'control;
            }
        }
    }

    // 统一退出收尾：若仍繁忙必须软取消并等待任务归还，禁止丢弃未结束的 `JoinHandle`。
    if let Err(err) = state.cancel_active(TurnInterruptReason::Cancelled).await {
        last_error = combine_loop_error(last_error, err);
    }
    if let Err(err) = state.finish(&exit_reason).await {
        last_error = combine_loop_error(last_error, err);
    }

    let recovered = state.take_idle();
    match (recovered, last_error) {
        (Some(data), None) => Ok(SessionLoopExit {
            data,
            seq: state.seq,
            usage: state.usage.total,
            reason: exit_reason,
        }),
        (None, Some(err)) => Err(err),
        (Some(_data), Some(err)) => Err(err),
        (None, None) => Err(SessionLoopError::OccupancyLost),
    }
}

fn combine_loop_error(
    existing: Option<SessionLoopError>,
    next: SessionLoopError,
) -> Option<SessionLoopError> {
    match existing {
        None => Some(next),
        Some(SessionLoopError::PersistenceClosed)
            if matches!(next, SessionLoopError::PersistenceClosed) =>
        {
            Some(SessionLoopError::PersistenceClosed)
        }
        Some(source) => Some(SessionLoopError::Cleanup {
            source: Box::new(source),
            cleanup: Box::new(next),
        }),
    }
}

async fn drain_inputs<R, C, H, P>(state: &mut SessionLoopState<R, C, H, P>) -> Option<LoopEffect>
where
    R: ToolRuntime + 'static,
    for<'e> R::Executor<'e>: Unpin,
    C: CompactionStrategy + 'static,
    H: AgentLoopHook + 'static,
    P: SessionPermission,
{
    let owner_cap = state.config.capacities.owner.into_inner();
    if !state.owner_closed {
        for _ in 0..owner_cap {
            match state.config.owner_rx.try_recv() {
                Ok(cmd) => match handle_owner_command(state, cmd) {
                    LoopEffect::Continue => {}
                    effect => return Some(effect),
                },
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    state.owner_closed = true;
                    break;
                }
            }
        }
    }

    let cmd_cap = state.config.capacities.commands.into_inner();
    if !state.commands_closed {
        for _ in 0..cmd_cap {
            match state.config.command_rx.try_recv() {
                Ok(cmd) => match handle_command(state, cmd).await {
                    LoopEffect::Continue => {}
                    effect => return Some(effect),
                },
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    state.commands_closed = true;
                    break;
                }
            }
        }
    }

    let mail_cap = state.config.capacities.mail.into_inner();
    if !state.mail_closed {
        for _ in 0..mail_cap {
            match state.config.mail_rx.try_recv() {
                Ok(mail) => handle_mail(state, mail),
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    state.mail_closed = true;
                    break;
                }
            }
        }
    }

    None
}
