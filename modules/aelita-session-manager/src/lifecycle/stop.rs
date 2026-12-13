//! 主动停止和自然退出共用同一份句柄。旧实例退出前保留 ID 与路径占位。

use std::sync::Arc;

use aelita_session::SessionExit;
use aelita_types::id::SessionId;
use futures::StreamExt;
use tokio::sync::mpsc::Receiver;

use super::jobs::{self, Exited};
use super::{Registry, Stage, reply};
use crate::manager::Reply;
use crate::router::WakeRequest;
use crate::{ManagerError, SessionFactory, ShutdownReport};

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

        let (next, request_close) = match action {
            Stop::Unload(tx) => {
                let Stage::Active(instance) = &entry.stage else {
                    self.entries.insert(id, entry);
                    return reply(tx, Err(ManagerError::CannotUnload(id)));
                };
                if !instance.published || !entry.pending.is_empty() {
                    self.entries.insert(id, entry);
                    return reply(tx, Err(ManagerError::CannotUnload(id)));
                }
                entry.unload = Some(tx);
                (Stage::Unloading, true)
            }
            Stop::Natural => {
                entry.reject(&ManagerError::Undelivered, &mut self.pending);
                (Stage::Unloading, false)
            }
            Stop::Close(tx) => {
                match entry.stage {
                    Stage::Closing => {
                        self.entries.insert(id, entry);
                        return reply(tx, Err(ManagerError::Closing(id)));
                    }
                    Stage::Dormant | Stage::Failed(..) => {
                        self.paths.remove(&entry.record.context_path);
                        return reply(tx, Ok(None));
                    }
                    Stage::Creating | Stage::Resuming | Stage::Active(..) | Stage::Unloading => {
                        entry.close = Some(tx);
                        entry.reject(&ManagerError::Closing(id), &mut self.pending);
                    }
                }
                (Stage::Closing, true)
            }
            Stop::Shutdown => {
                entry.reject(&ManagerError::ShuttingDown, &mut self.pending);
                (Stage::Closing, true)
            }
        };

        match entry.stage {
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
            }
            Stage::Creating | Stage::Resuming | Stage::Unloading | Stage::Closing => {
                // 已有在途任务。更改结束意图，等待原任务归还结果。
            }
            Stage::Dormant => return,
            Stage::Failed(error) => {
                self.report.insert(id, Err(error));
                return;
            }
        }
        entry.stage = next;
        self.entries.insert(id, entry);
    }

    pub(super) fn exited(&mut self, id: SessionId, result: Exited) {
        let Some(mut entry) = self.entries.remove(&id) else {
            return;
        };
        match entry.unload.take() {
            Some(tx) => reply(tx, result.clone()),
            None => {
                // 自然退出或直接关闭时没有卸载调用者。
            }
        }
        match entry.stage {
            Stage::Closing => {
                self.paths.remove(&entry.record.context_path);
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
                        if entry.pending.is_empty() && entry.opens.is_empty() {
                            entry.stage = Stage::Dormant;
                        } else {
                            Self::resume(&self.jobs, &self.factory, &self.router, &mut entry);
                        }
                    }
                    Err(error) => {
                        entry.reject(&error, &mut self.pending);
                        entry.stage = Stage::Failed(error);
                    }
                }
                self.entries.insert(id, entry);
            }
            Stage::Dormant
            | Stage::Creating
            | Stage::Resuming
            | Stage::Active(..)
            | Stage::Failed(..) => {
                tracing::error!(%id, "收到了没有对应退出请求的运行结果");
                self.entries.insert(id, entry);
            }
        }
    }

    pub(super) async fn shutdown(mut self, mut incoming: Receiver<WakeRequest>) -> ShutdownReport {
        self.shutting_down = true;
        incoming.close();
        self.router.online.clear();
        while let Some(request) = incoming.recv().await {
            request.reject(ManagerError::ShuttingDown);
        }
        // 休眠登记没有待回收的实例。直接释放，避免再复制这些 ID 并逐个查表。
        self.entries.retain(|_, entry| {
            let Stage::Dormant = entry.stage else {
                return true;
            };
            false
        });
        let ids: Vec<_> = self.entries.keys().copied().collect();
        for id in ids {
            self.stop(id, Stop::Shutdown);
        }
        while let Some(done) = self.jobs.next().await {
            self.complete(done);
        }
        self.report
    }
}
