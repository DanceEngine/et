//! 主动停止和自然退出共用同一份句柄。旧实例退出前保留 ID 与路径占位。

use std::sync::Arc;

use aelita_session::SessionExit;
use aelita_types::id::SessionId;
use futures::StreamExt;
use tokio::sync::mpsc::Receiver;
use tokio::time::timeout_at;

use super::jobs::{self, Exited};
use super::{Registry, Stage, notify, reply};
use crate::manager::{Reply, ShutdownLimit};
use crate::router::WakeRequest;
use crate::{LifecycleEvent, ManagerError, SessionFactory, ShutdownPhase, ShutdownReport};

pub(super) enum Stop {
    Natural,
    Unload(Reply<Arc<SessionExit>>),
    Close(Reply<Option<Arc<SessionExit>>>),
    Shutdown,
}

impl<F: SessionFactory> Registry<F> {
    pub(super) fn stop(&mut self, id: SessionId, action: Stop) {
        let Some(mut entry) = self.entries.remove(&id) else {
            return match action {
                Stop::Close(tx) => reply(tx, Err(ManagerError::UnknownSession(id))),
                Stop::Unload(tx) => reply(tx, Err(ManagerError::UnknownSession(id))),
                Stop::Natural | Stop::Shutdown => {
                    // 已回收的实例没有可等待的句柄。
                }
            };
        };

        let request_close = match action {
            Stop::Unload(tx) => {
                if entry.published().is_none() || !entry.pending.is_empty() {
                    self.entries.insert(id, entry);
                    return reply(tx, Err(ManagerError::CannotUnload(id)));
                }
                entry.unload = Some(tx);
                true
            }
            Stop::Natural => {
                // 自动卸载可能与交接相遇。保留尚未交给旧实例的邮件，等退出结果决定唤醒或退信。
                if entry.idle_timeout.is_none() {
                    entry.reject(&ManagerError::Undelivered, &mut self.pending);
                }
                false
            }
            Stop::Close(tx) => {
                match entry.stage {
                    Stage::Closing(..) => {
                        self.entries.insert(id, entry);
                        return reply(tx, Err(ManagerError::Closing(id)));
                    }
                    Stage::Dormant | Stage::Failed(..) => {
                        self.release(&entry.record);
                        return reply(tx, Ok(None));
                    }
                    Stage::Forking
                    | Stage::Creating
                    | Stage::Resuming
                    | Stage::Active(..)
                    | Stage::Unloading => {
                        entry.close = Some(tx);
                        entry.reject(&ManagerError::Closing(id), &mut self.pending);
                    }
                }
                true
            }
            Stop::Shutdown => {
                entry.reject(&ManagerError::ShuttingDown, &mut self.pending);
                true
            }
        };

        let phase = match entry.stage {
            Stage::Active(instance) => {
                if instance.published && !self.shutting_down {
                    self.router.online.remove(id);
                }
                // 只有自然退出需要 join，其他操作都主动通知 Session 收尾。
                if request_close {
                    jobs::wait_exit(&self.jobs, id, instance.handle.close());
                } else {
                    jobs::wait_exit(&self.jobs, id, instance.handle.join());
                }
                ShutdownPhase::Exiting
            }
            Stage::Creating | Stage::Resuming => ShutdownPhase::Starting,
            Stage::Forking => ShutdownPhase::Forking,
            Stage::Unloading => ShutdownPhase::Exiting,
            Stage::Closing(..) => {
                // 关停接管已经在关闭的目标，沿用原有任务、阶段和关闭回执。
                self.entries.insert(id, entry);
                return;
            }
            Stage::Dormant => return self.release(&entry.record),
            Stage::Failed(error) => {
                self.release(&entry.record);
                self.report.insert(id, Err(error));
                return;
            }
        };
        entry.stage = if self.shutting_down || entry.close.is_some() {
            Stage::Closing(phase)
        } else {
            Stage::Unloading
        };
        entry.announce(&self.events);
        self.entries.insert(id, entry);
    }

    pub(super) fn exited(&mut self, id: SessionId, result: Exited) {
        let Some(mut entry) = self.entries.remove(&id) else {
            return;
        };
        // 退出回执可由多方共享，队列与回答边界只归原登记持有。
        let result = result.map(|mut exit| {
            entry.idle = exit.idle.take();
            Arc::new(exit)
        });
        match entry.unload.take() {
            Some(tx) => reply(tx, result.clone()),
            None => {
                // 自然退出或直接关闭时没有卸载调用者。
            }
        }
        match entry.stage {
            Stage::Closing(..) => {
                match &result {
                    Err(error) => notify(
                        &self.events,
                        LifecycleEvent::OperationFailed(id, error.clone()),
                    ),
                    Ok(..) => {
                        // 关闭成功后直接撤销登记。
                    }
                }
                self.release(&entry.record);
                match entry.close {
                    Some(tx) => reply(tx, result.clone().map(Some)),
                    None => {
                        // 全局关停的结果统一放入退出报告。
                    }
                }
                if self.shutting_down {
                    self.report.insert(id, result);
                }
            }
            Stage::Unloading => {
                match result {
                    Ok(exit) => {
                        // 空闲卸载复用原记录。进度变化且外部还保留快照时，才复制窗口路径。
                        if entry.record.next_turn != exit.next_turn
                            || entry.record.total_usage != exit.total_usage
                        {
                            let record = Arc::make_mut(&mut entry.record);
                            record.next_turn = exit.next_turn;
                            record.total_usage = exit.total_usage;
                        }
                        self.ready(entry);
                    }
                    Err(error) => {
                        entry.reject(&error, &mut self.pending);
                        entry.stage = Stage::Failed(error);
                        entry.announce(&self.events);
                        self.entries.insert(id, entry);
                    }
                }
            }
            Stage::Dormant
            | Stage::Forking
            | Stage::Creating
            | Stage::Resuming
            | Stage::Active(..)
            | Stage::Failed(..) => {
                tracing::error!(%id, "收到了没有对应退出请求的运行结果");
                self.entries.insert(id, entry);
            }
        }
    }

    pub(super) async fn shutdown(
        mut self,
        mut incoming: Receiver<WakeRequest>,
        limit: Option<ShutdownLimit>,
    ) -> ShutdownReport {
        self.shutting_down = true;
        incoming.close();
        self.router.online.clear();
        while let Some(request) = incoming.recv().await {
            request.reject(ManagerError::ShuttingDown);
        }
        // 休眠登记没有待回收的实例。直接释放，避免再复制这些 ID 并逐个查表。
        self.entries.retain(|id, entry| {
            let Stage::Dormant = entry.stage else {
                return true;
            };
            self.paths.remove(&entry.record.context_path);
            notify(&self.events, LifecycleEvent::Removed(*id));
            false
        });
        let ids: Vec<_> = self.entries.keys().copied().collect();
        for id in ids {
            self.stop(id, Stop::Shutdown);
        }
        match limit {
            None => self.finish().await,
            Some(limit) => {
                if timeout_at(limit.deadline, self.finish()).await.is_err() {
                    self.send_progress(limit);
                    self.finish().await;
                }
            }
        }
        self.report
    }

    /// 期限只中断本次等待。启动、复制和回收任务仍在原集合中，由本循环继续处理。
    async fn finish(&mut self) {
        while let Some(done) = self.jobs.next().await {
            self.complete(done);
        }
    }

    fn send_progress(&self, limit: ShutdownLimit) {
        if self.entries.is_empty() {
            return;
        }
        let pending = self
            .entries
            .iter()
            .filter_map(|(id, entry)| {
                let Stage::Closing(phase) = entry.stage else {
                    return None;
                };
                Some((*id, phase))
            })
            .collect();
        if limit.progress.send((self.report.clone(), pending)).is_err() {
            tracing::debug!("宿主已停止等待关停进度");
        }
    }
}
