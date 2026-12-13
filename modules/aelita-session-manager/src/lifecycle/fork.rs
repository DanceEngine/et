//! 目标窗口的身份与路径归管理循环所有。只有源会话负责选取历史、独占创建文件。

use std::sync::Arc;

use aelita_events::SessionOrigin;
use aelita_session::{ForkRequest, MailAddr, MailError, SessionCommand};
use aelita_types::id::SessionId;
use tokio::sync::oneshot;

use super::{Completion, Registry, Request, Stage, notify, reply};
use crate::manager::Reply;
use crate::{ForkSession, LifecycleEvent, ManagerError, SessionFactory, SessionRecord};

impl<F: SessionFactory> Registry<F> {
    pub(super) fn fork(&mut self, fork: ForkSession, tx: Reply<Arc<SessionRecord>>) {
        let source = fork.source;
        // 源必须先于目标存在，防止新占位等待自身。目标冲突也不应唤醒休眠的源。
        if !self.entries.contains_key(&source) {
            return reply(tx, Err(ManagerError::UnknownSession(source)));
        }
        let id = fork.request.child_id;
        let record = SessionRecord {
            session_id: id,
            context_path: fork.request.target.clone(),
            origin: SessionOrigin::Forked(source),
            next_turn: fork.next_turn,
            total_usage: fork.total_usage,
        };
        // 和普通打开共用恢复任务。等待邮箱容量和复制回执期间，其他 ID 仍可工作。
        let (open, address) = match self.bind(Arc::new(record), Stage::Forking) {
            Ok(..) => oneshot::channel(),
            Err(error) => return reply(tx, Err(error)),
        };
        self.request(source, Request::Open(open));
        self.jobs.push(Box::pin(async move {
            Completion::Forked(id, tx, copy_window(address, fork.request).await)
        }));
    }

    pub(super) fn forked(
        &mut self,
        id: SessionId,
        tx: Reply<Arc<SessionRecord>>,
        result: Result<(), ManagerError>,
    ) {
        let Some(mut entry) = self.entries.remove(&id) else {
            return reply(tx, Err(ManagerError::UnknownSession(id)));
        };
        match &result {
            Ok(()) => {
                let Stage::Closing(..) = entry.stage else {
                    let record = Arc::clone(&entry.record);
                    self.ready(entry);
                    return reply(tx, Ok(record));
                };
            }
            Err(error) => {
                entry.reject(error, &mut self.pending);
                notify(
                    &self.events,
                    LifecycleEvent::OperationFailed(id, error.clone()),
                );
                if self.shutting_down {
                    self.report.insert(id, Err(error.clone()));
                }
            }
        }
        // 复制中收到 close 时保留占位直到回执到达，保留已经成功写出的窗口。
        self.release(&entry.record);
        match entry.close {
            Some(close) => reply(close, result.clone().map(|()| None)),
            None => {
                // 复制失败或全局关停时没有单独的关闭请求。
            }
        }
        reply(tx, result.map(|()| entry.record));
    }
}

async fn copy_window(
    address: oneshot::Receiver<Result<MailAddr, ManagerError>>,
    request: ForkRequest,
) -> Result<(), ManagerError> {
    let source = address.await.map_err(|error| {
        tracing::error!(%error, "分支源会话的打开回执已关闭");
        ManagerError::ManagerStopped
    })??;
    let id = request.child_id;
    let (send, receive) = oneshot::channel();
    if source
        .control
        .send(SessionCommand::Fork(request, send))
        .await
        .is_err()
    {
        return Err(ManagerError::ForkFailed(Arc::new(MailError::Closed)));
    }
    match receive.await {
        // Session 原样返回请求中的目标路径，管理器已在发送前绑定它。
        Ok(Ok(_path)) => Ok(()),
        Ok(Err(error)) => Err(ManagerError::ForkFailed(Arc::new(error))),
        Err(error) => {
            tracing::warn!(%id, %error, "分支命令缺少回执");
            Err(ManagerError::ForkOutcomeUnknown(id))
        }
    }
}
