//! L2 核心无锁单所有权 `SessionLoop` 控制循环（全具体零泛型、零无谓装箱、批量观测排空）。

mod diff;
mod persist_hook;
mod run;
mod state;
mod types;
mod usage;

use std::future::pending;
use std::sync::Arc;

use aelita_events::{Event, ObservationReceiver, SessionCloseReason, TurnInterruptReason};
use tokio::sync::mpsc::error::TryRecvError;
use tokio::task::JoinError;

use crate::control::SessionCommand;
use crate::mail::SessionMail;

pub(crate) use run::{apply_hook_injections, now_timestamp};
pub(crate) use state::has_effective_content;
pub(crate) use types::{OwnerAddr, OwnerCommand, SessionLoopConfig, SessionRunData};
pub use types::{
    ReconstructionProvider, SessionChannelCapacities, SessionEvent, SessionEventSender,
    SessionExit, SessionExitReason, SessionLoopError,
};
pub use usage::{UsageOverflowError, UsageTracker};

use self::state::{LoopDriver, LoopEffect, merge_error};
use self::types::{Occupancy, RunCompletion};

const OBS_BATCH_LIMIT: usize = 32;
const HOST_SHUTDOWN: SessionExitReason = SessionExitReason::Closed {
    reason: SessionCloseReason::HostShutdown,
    message: None,
};

enum Wake {
    Owner(Option<OwnerCommand>),
    Command(Option<SessionCommand>),
    Mail(Option<SessionMail>),
    Observation(Option<Event>),
    Completed(Result<Box<RunCompletion>, JoinError>),
    CloseToken,
}

fn skip_final_persist(err: Option<&SessionLoopError>) -> bool {
    match err {
        Some(SessionLoopError::Storage(_) | SessionLoopError::UsageOverflow(_)) => true,
        Some(SessionLoopError::Cleanup { source, cleanup }) => {
            skip_final_persist(Some(source)) || skip_final_persist(Some(cleanup))
        }
        _ => false,
    }
}

fn fatal_exit(
    err: SessionLoopError,
    last_error: &mut Option<SessionLoopError>,
) -> SessionExitReason {
    let reason = SessionExitReason::Closed {
        reason: SessionCloseReason::FatalError,
        message: Some(Arc::from(err.to_string())),
    };
    *last_error = Some(err);
    reason
}

async fn recv_opt_obs(obs: Option<&mut ObservationReceiver>) -> Option<Event> {
    match obs {
        Some(rx) => rx.recv().await,
        None => pending().await,
    }
}

pub(crate) async fn run_session_loop(
    config: SessionLoopConfig,
    startup_events: Vec<Event>,
    data: Box<SessionRunData>,
) -> Result<SessionExit, SessionLoopError> {
    let mut state = LoopDriver::try_new(config, data)?;
    let mut last_error: Option<SessionLoopError> = None;

    let mut startup_exit = None;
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
            if !state.has_active_run() {
                if let Some(effect) = drain_idle_inputs(&mut state).await {
                    match effect {
                        LoopEffect::Continue => {}
                        LoopEffect::Exit(reason) => break 'control reason,
                        LoopEffect::Fail(err) => break 'control fatal_exit(err, &mut last_error),
                    }
                }
                if state.config.close_token.is_cancelled() {
                    break 'control HOST_SHUTDOWN;
                }
                if !state.has_active_run() {
                    if state.all_inputs_closed() {
                        break 'control HOST_SHUTDOWN;
                    }
                    if let Err(err) = state.apply_and_decide().await {
                        break 'control fatal_exit(err, &mut last_error);
                    }
                    if state.all_inputs_closed() && !state.has_active_run() {
                        break 'control HOST_SHUTDOWN;
                    }
                }
            } else if state.config.close_token.is_cancelled() {
                break 'control HOST_SHUTDOWN;
            }

            let wake = match state.occupancy.as_mut() {
                None => {
                    break 'control fatal_exit(SessionLoopError::OccupancyLost, &mut last_error);
                }
                Some(Occupancy::Idle(_)) => tokio::select! {
                    biased;
                    _ = state.config.close_token.cancelled() => Wake::CloseToken,
                    cmd = state.config.owner_rx.recv(), if !state.owner_closed => Wake::Owner(cmd),
                    cmd = state.config.command_rx.recv(), if !state.commands_closed => Wake::Command(cmd),
                    mail = state.config.mail_rx.recv(), if !state.mail_closed => Wake::Mail(mail),
                },
                Some(Occupancy::Busy(active)) => tokio::select! {
                    biased;
                    cmd = state.config.owner_rx.recv(), if !state.owner_closed => Wake::Owner(cmd),
                    cmd = state.config.command_rx.recv(), if !state.commands_closed => Wake::Command(cmd),
                    mail = state.config.mail_rx.recv(), if !state.mail_closed => Wake::Mail(mail),
                    ev = recv_opt_obs(active.obs_rx.as_mut()), if active.obs_rx.is_some() => Wake::Observation(ev),
                    comp = &mut active.handle => Wake::Completed(comp),
                    _ = state.config.close_token.cancelled() => Wake::CloseToken,
                },
            };

            match wake {
                Wake::Owner(Some(cmd)) => match state.handle_owner_command(cmd) {
                    LoopEffect::Continue => {}
                    LoopEffect::Exit(reason) => break 'control reason,
                    LoopEffect::Fail(err) => break 'control fatal_exit(err, &mut last_error),
                },
                Wake::Owner(None) => state.owner_closed = true,
                Wake::Command(Some(cmd)) => match state.handle_command(cmd).await {
                    LoopEffect::Continue => {}
                    LoopEffect::Exit(reason) => break 'control reason,
                    LoopEffect::Fail(err) => break 'control fatal_exit(err, &mut last_error),
                },
                Wake::Command(None) => state.commands_closed = true,
                Wake::Mail(Some(mail)) => {
                    state.handle_mail(mail);
                    let limit = state.config.capacities.mail.into_inner().saturating_sub(1);
                    drain_mail(&mut state, limit);
                }
                Wake::Mail(None) => state.mail_closed = true,
                Wake::Observation(Some(first)) => {
                    if let Err(err) = state.publish_event(first).await {
                        break 'control fatal_exit(err, &mut last_error);
                    }
                    for _ in 1..OBS_BATCH_LIMIT {
                        let next = match &mut state.occupancy {
                            Some(Occupancy::Busy(a)) => {
                                match a.obs_rx.as_mut().map(|rx| rx.try_recv()) {
                                    Some(Ok(ev)) => Some(ev),
                                    Some(Err(TryRecvError::Disconnected)) => {
                                        a.obs_rx = None;
                                        break;
                                    }
                                    _ => break,
                                }
                            }
                            _ => break,
                        };
                        if let Some(ev) = next
                            && let Err(err) = state.publish_event(ev).await
                        {
                            break 'control fatal_exit(err, &mut last_error);
                        }
                    }
                }
                Wake::Observation(None) => {
                    if let Some(Occupancy::Busy(a)) = &mut state.occupancy {
                        a.obs_rx = None;
                    }
                }
                Wake::Completed(Ok(comp)) => {
                    let Some(Occupancy::Busy(active)) = state.occupancy.take() else {
                        break 'control fatal_exit(
                            SessionLoopError::OccupancyLost,
                            &mut last_error,
                        );
                    };
                    if let Err(err) = state.restore_idle(comp, active.obs_rx).await {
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
                Wake::CloseToken => break 'control HOST_SHUTDOWN,
            }
        }
    };

    if let Err(err) = state.cancel_active(TurnInterruptReason::Cancelled).await {
        last_error = merge_error(last_error, err);
    }
    let skip_persist = skip_final_persist(last_error.as_ref());
    if let Err(err) = state.finish(&exit_reason, skip_persist).await {
        last_error = merge_error(last_error, err);
    }

    match (state.take_idle(), last_error) {
        (Some(data), None) => {
            drop(data);
            Ok(SessionExit {
                paths: Arc::unwrap_or_clone(state.paths),
                reason: exit_reason,
                usage: state.usage.total,
            })
        }
        (_, Some(err)) => Err(err),
        (None, None) => Err(SessionLoopError::OccupancyLost),
    }
}

fn drain_mail(state: &mut LoopDriver, limit: usize) {
    if state.mail_closed {
        return;
    }
    for _ in 0..limit {
        match state.config.mail_rx.try_recv() {
            Ok(mail) => state.handle_mail(mail),
            Err(TryRecvError::Empty) => break,
            Err(TryRecvError::Disconnected) => {
                state.mail_closed = true;
                break;
            }
        }
    }
}

async fn drain_idle_inputs(state: &mut LoopDriver) -> Option<LoopEffect> {
    macro_rules! drain_ctrl {
        ($closed:ident, $rx:ident, $cap:ident, |$cmd:ident| $handle:expr) => {
            if !state.$closed {
                for _ in 0..state.config.capacities.$cap.into_inner() {
                    match state.config.$rx.try_recv() {
                        Ok($cmd) => match $handle {
                            LoopEffect::Continue => {}
                            effect => return Some(effect),
                        },
                        Err(TryRecvError::Empty) => break,
                        Err(TryRecvError::Disconnected) => {
                            state.$closed = true;
                            break;
                        }
                    }
                }
            }
        };
    }
    drain_ctrl!(owner_closed, owner_rx, owner, |cmd| state
        .handle_owner_command(cmd));
    drain_ctrl!(commands_closed, command_rx, commands, |cmd| state
        .handle_command(cmd)
        .await);
    let mail_cap = state.config.capacities.mail.into_inner();
    drain_mail(state, mail_cap);
    None
}
