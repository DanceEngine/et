//! 协作式软取消：保持 `Busy` 占有状态直到活跃任务完整归还，避免 `JoinHandle` 被意外 detach。

use aelita_agent_loop::LoopControlCommand;
use aelita_compaction::CompactionStrategy;
use aelita_events::TurnInterruptReason;
use aelita_hooks::AgentLoopHook;
use aelita_tools::ToolRuntime;

use super::state::SessionLoopState;
use super::types::{Occupancy, SessionLoopError, SessionPermission};

impl<R, C, H, P> SessionLoopState<R, C, H, P>
where
    R: ToolRuntime + 'static,
    for<'e> R::Executor<'e>: Unpin,
    C: CompactionStrategy + 'static,
    H: AgentLoopHook + 'static,
    P: SessionPermission,
{
    /// 协作取消当前活跃运行并等待其经唯一归还路径写回 `Idle`。
    ///
    /// 返回 `Ok(true)` 表示成功中止了一次活跃运行，`Ok(false)` 表示当前本来就处于空闲态。
    pub(super) async fn cancel_active(
        &mut self,
        reason: TurnInterruptReason,
    ) -> Result<bool, SessionLoopError> {
        let Some(Occupancy::Busy(active)) = &self.occupancy else {
            return Ok(false);
        };
        if let Some(control_tx) = &active.control_tx
            && let Err(err) = control_tx.send(LoopControlCommand::Interrupt { reason })
        {
            tracing::debug!(%err, "active loop control channel closed before interrupt");
        }
        active.cancel.cancel();

        let mut publish_failure: Option<SessionLoopError> = None;
        let completion = loop {
            let Some(Occupancy::Busy(active)) = &mut self.occupancy else {
                return Err(SessionLoopError::OccupancyLost);
            };
            tokio::select! {
                biased;
                event = active.obs_rx.recv(), if !active.obs_closed => {
                    match event {
                        Some(event) => {
                            if let Err(err) = self.publish_event(event).await {
                                self.config.close_token.cancel();
                                publish_failure = match publish_failure {
                                    None => Some(err),
                                    Some(SessionLoopError::PersistenceClosed)
                                        if matches!(err, SessionLoopError::PersistenceClosed) =>
                                    {
                                        Some(SessionLoopError::PersistenceClosed)
                                    }
                                    Some(source) => Some(SessionLoopError::Cleanup {
                                        source: Box::new(source),
                                        cleanup: Box::new(err),
                                    }),
                                };
                            }
                        }
                        None => active.obs_closed = true,
                    }
                }
                result = &mut active.handle => break result,
            }
        };

        let Some(Occupancy::Busy(active)) = self.occupancy.take() else {
            return Err(SessionLoopError::OccupancyLost);
        };
        let restore_result = match completion {
            Ok(completion) => self
                .restore_idle(completion, active.obs_rx)
                .await
                .map(|()| true),
            Err(join_err) => Err(SessionLoopError::ActiveTaskLost(join_err)),
        };

        match (publish_failure, restore_result) {
            (
                Some(SessionLoopError::PersistenceClosed),
                Err(SessionLoopError::PersistenceClosed),
            ) => Err(SessionLoopError::PersistenceClosed),
            (Some(source), Err(cleanup)) => Err(SessionLoopError::Cleanup {
                source: Box::new(source),
                cleanup: Box::new(cleanup),
            }),
            (Some(source), Ok(_)) => Err(source),
            (None, result) => result,
        }
    }
}
