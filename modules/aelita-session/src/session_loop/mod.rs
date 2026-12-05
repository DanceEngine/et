//! L2 核心无锁单所有权 `SessionLoop` 控制循环（全具体零泛型）。
//!
//! 任一时刻 `SessionRunData` 只在一处：空闲时归控制循环持有（`Occupancy::Idle`），
//! 繁忙时整块移入瞬态运行任务（`Occupancy::Busy`）。所有外部邮件、运行控制与所有者命令
//! 经本循环唯一串行仲裁，不依赖任何锁。

mod cancel;
mod diff;
mod handle;
mod persist_hook;
mod run;
mod state;
mod types;
mod usage;

use std::sync::Arc;

use aelita_events::{Event, SessionCloseReason, TurnInterruptReason};
use tokio::sync::mpsc::error::TryRecvError;
use tokio::task::JoinError;

use crate::control::SessionCommand;
use crate::mail::SessionMail;

pub(crate) use run::now_timestamp;
pub(crate) use types::{OwnerAddr, OwnerCommand, SessionLoopConfig, SessionRunData};
pub use types::{
    ReconstructionProvider, SessionChannelCapacities, SessionEvent, SessionEventSender,
    SessionExit, SessionExitReason, SessionLoopError,
};
pub use usage::{UsageOverflowError, UsageTracker};

use self::handle::{LoopEffect, handle_command, handle_mail, handle_owner_command};
use self::state::LoopDriver;
use self::types::{Occupancy, RunCompletion};

/// 将 `select!` 对 `Occupancy` / `ActiveRun` 的借用收成拥有所有权的唤醒值，
/// 使随后的命令处理可合法 `take` 走 `Busy` 执行软取消与 `join`。
enum Wake {
    Owner(Option<OwnerCommand>),
    Command(Option<Box<SessionCommand>>),
    Mail(Option<Box<SessionMail>>),
    Observation(Option<Event>),
    Completed(Result<Box<RunCompletion>, JoinError>),
    CloseToken,
}

fn fatal_exit(err: SessionLoopError, last_error: &mut Option<SessionLoopError>) -> SessionExitReason {
    let reason = SessionExitReason::Closed {
        reason: SessionCloseReason::FatalError,
        message: Some(Arc::from(err.to_string())),
    };
    *last_error = Some(err);
    reason
}

/// 驱动单个在线 `Session` 的唯一串行控制循环。
///
/// 首帧发送 `startup_events`；运行期在 Turn 末与必要收敛点同步原子落盘；
/// 退出时统一执行：软取消活跃运行 → 终态钩子与必要落盘 → 发布终态事件 → 返回轻量 `SessionExit`。
pub(crate) async fn run_session_loop(
    config: SessionLoopConfig,
    startup_events: Vec<Event>,
    data: Box<SessionRunData>,
) -> Result<SessionExit, SessionLoopError> {
    let mut state = LoopDriver::try_new(config, data)?;
    let mut last_error: Option<SessionLoopError> = None;

    tracing::info!(session_id = %state.session_id, "session loop started");

    // 首帧发射启动阶段预采集的事件（`SessionInitialized` / `SessionResumed` / `HookFailed` / `PromptInjected`）。
    let mut startup_exit: Option<SessionExitReason> = None;
    for event in startup_events {
        if let Err(err) = state.publish_event(event).await {
            startup_exit = Some(fatal_exit(err, &mut last_error));
            break;
        }
    }

    let exit_reason = if let Some(reason) = startup_exit {
        reason
    } else {
        'control: loop {
            // 步骤 1：有界排空 `owner_rx`、`command_rx`、`mail_rx`（各自不超过对应通道容量）。
            if let Some(effect) = drain_inputs(&mut state).await {
                match effect {
                    LoopEffect::Continue => {}
                    LoopEffect::Exit(reason) => break 'control reason,
                    LoopEffect::Fail(err) => break 'control fatal_exit(err, &mut last_error),
                }
            }

            if state.config.close_token.is_cancelled() {
                break 'control SessionExitReason::Closed {
                    reason: SessionCloseReason::HostShutdown,
                    message: None,
                };
            }
            if state.all_inputs_closed() && !state.has_active_run() {
                break 'control SessionExitReason::Closed {
                    reason: SessionCloseReason::HostShutdown,
                    message: None,
                };
            }

            // 步骤 2：Idle 顺序契约（同步未消费/延迟配置 → 压缩优先 → 算法 S 归约 → 按需启动 AgentLoop）。
            match state.occupancy.as_ref() {
                None => {
                    break 'control fatal_exit(SessionLoopError::OccupancyLost, &mut last_error);
                }
                Some(Occupancy::Idle(_)) => {
                    if let Err(err) = state.apply_and_decide().await {
                        break 'control fatal_exit(err, &mut last_error);
                    }
                }
                Some(Occupancy::Busy(_)) => {}
            }

            if state.all_inputs_closed() && !state.has_active_run() {
                break 'control SessionExitReason::Closed {
                    reason: SessionCloseReason::HostShutdown,
                    message: None,
                };
            }

            // 步骤 3：按 `Occupancy` 进入 `biased select!`，把结果收成拥有所有权的 `Wake`。
            let wake = match state.occupancy.as_mut() {
                None => {
                    break 'control fatal_exit(SessionLoopError::OccupancyLost, &mut last_error);
                }
                Some(Occupancy::Idle(_)) => {
                    tokio::select! {
                        biased;
                        _ = state.config.close_token.cancelled() => Wake::CloseToken,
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
                        _ = state.config.close_token.cancelled() => Wake::CloseToken,
                    }
                }
            };

            // 步骤 4：处理 `Wake`（此时对 `active` 的借用已结束）。
            match wake {
                Wake::Owner(Some(cmd)) => match handle_owner_command(&mut state, cmd) {
                    LoopEffect::Continue => {}
                    LoopEffect::Exit(reason) => break 'control reason,
                    LoopEffect::Fail(err) => break 'control fatal_exit(err, &mut last_error),
                },
                Wake::Owner(None) => state.owner_closed = true,
                Wake::Command(Some(cmd)) => match handle_command(&mut state, *cmd).await {
                    LoopEffect::Continue => {}
                    LoopEffect::Exit(reason) => break 'control reason,
                    LoopEffect::Fail(err) => break 'control fatal_exit(err, &mut last_error),
                },
                Wake::Command(None) => state.commands_closed = true,
                Wake::Mail(Some(mail)) => handle_mail(&mut state, *mail),
                Wake::Mail(None) => state.mail_closed = true,
                Wake::Observation(Some(event)) => {
                    if let Err(err) = state.publish_event(event).await {
                        break 'control fatal_exit(err, &mut last_error);
                    }
                }
                Wake::Observation(None) => {
                    if let Some(Occupancy::Busy(active)) = &mut state.occupancy {
                        active.obs_closed = true;
                    }
                }
                Wake::Completed(Ok(completion)) => {
                    let Some(Occupancy::Busy(active)) = state.occupancy.take() else {
                        break 'control fatal_exit(SessionLoopError::OccupancyLost, &mut last_error);
                    };
                    if let Err(err) = state.restore_idle(completion, active.obs_rx).await {
                        break 'control fatal_exit(err, &mut last_error);
                    }
                }
                Wake::Completed(Err(join_err)) => {
                    state.occupancy = None;
                    break 'control fatal_exit(
                        SessionLoopError::ActiveTaskLost(join_err),
                        &mut last_error,
                    );
                }
                Wake::CloseToken => {
                    break 'control SessionExitReason::Closed {
                        reason: SessionCloseReason::HostShutdown,
                        message: None,
                    };
                }
            }
        }
    };

    // 统一退出收尾：若仍繁忙必须软取消并等待任务归还，禁止丢弃未结束的 `JoinHandle`。
    if let Err(err) = state.cancel_active(TurnInterruptReason::Cancelled).await {
        last_error = combine_loop_error(last_error, err);
    }
    let prior_storage_failure = matches!(last_error, Some(SessionLoopError::Storage(_)));
    if let Err(err) = state.finish(&exit_reason, prior_storage_failure).await {
        last_error = combine_loop_error(last_error, err);
    }

    let recovered = state.take_idle();
    match (recovered, last_error) {
        (Some(data), None) => {
            // 先释放 `SessionRunData` 中对 `Arc<SessionPaths>` 的引用，使 `try_unwrap` 零拷贝取出 `SessionPaths`。
            drop(data);
            let paths = Arc::unwrap_or_clone(state.paths);
            Ok(SessionExit {
                paths,
                reason: exit_reason,
                usage: state.usage.total,
            })
        }
        (None, Some(err)) | (Some(_), Some(err)) => Err(err),
        (None, None) => Err(SessionLoopError::OccupancyLost),
    }
}

fn combine_loop_error(
    existing: Option<SessionLoopError>,
    next: SessionLoopError,
) -> Option<SessionLoopError> {
    match existing {
        None => Some(next),
        Some(SessionLoopError::EventChannelClosed)
            if matches!(next, SessionLoopError::EventChannelClosed) =>
        {
            Some(SessionLoopError::EventChannelClosed)
        }
        Some(source) => Some(SessionLoopError::Cleanup {
            source: Box::new(source),
            cleanup: Box::new(next),
        }),
    }
}

async fn drain_inputs(state: &mut LoopDriver) -> Option<LoopEffect> {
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
