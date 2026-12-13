//! 管理循环只接收完成通知。启动、退出、等待邮箱容量都不会占用其他会话的请求处理路径。

use std::sync::Arc;

use aelita_session::{
    ActorHandle, IdleState, MailAddr, ResumeOptions, Session, SessionError, SessionExit,
    SessionLaunch, SessionMail,
};
use aelita_types::id::SessionId;
use futures::future::BoxFuture;
use futures::stream::FuturesUnordered;
use tokio::sync::mpsc::{OwnedPermit, Sender};

use crate::manager::Reply;
use crate::{ManagerError, PreparedSession, SessionFactory, SessionRecord, SessionRouter};

pub(super) type Started = Result<(MailAddr, ActorHandle), (ManagerError, Option<Box<IdleState>>)>;
pub(super) type Exited = Result<SessionExit, ManagerError>;
pub(super) type Jobs = FuturesUnordered<BoxFuture<'static, Completion>>;

pub(super) enum Completion {
    Started(SessionId, Started),
    Forked(
        SessionId,
        Reply<Arc<SessionRecord>>,
        Result<(), ManagerError>,
    ),
    Capacity(SessionId, OwnedPermit<SessionMail>),
    Closed(SessionId, Sender<SessionMail>),
    Exited(SessionId, Exited),
}

/// 隔离宿主装配及启动 Hook 的任务失败，管理器仍能回收同 ID 的全部等待者。
pub(super) fn start<T: Send + 'static>(
    launch: impl Future<Output = Result<T, ManagerError>> + Send + 'static,
) -> impl Future<Output = Result<T, ManagerError>> {
    let task = tokio::spawn(launch);
    async move {
        match task.await {
            Ok(outcome) => outcome,
            Err(error) => Err(ManagerError::StartFailed(Arc::new(SessionError::Task(
                error,
            )))),
        }
    }
}

pub(super) async fn restore<F: SessionFactory>(
    factory: Arc<F>,
    record: Arc<SessionRecord>,
    router: SessionRouter,
) -> Result<SessionLaunch<F::Context>, ManagerError> {
    let PreparedSession {
        config,
        runtime,
        answers,
    } = factory
        .prepare(&record, router)
        .await
        .map_err(|error| ManagerError::PrepareFailed(Arc::new(error)))?;
    if config.context_path != record.context_path {
        return Err(ManagerError::PathMismatch(
            record.context_path.clone(),
            config.context_path,
        ));
    }
    let options = ResumeOptions {
        session_id: record.session_id,
        origin: record.origin,
        next_turn: record.next_turn,
        total_usage: record.total_usage,
        answers,
    };
    Session::prepare_resume(options, config, runtime)
        .await
        .map_err(|error| ManagerError::StartFailed(Arc::new(error)))
}

/// 邮箱停止接收早于结束 Hook 完成。这里只通知管理循环收回地址。
pub(super) fn watch(jobs: &Jobs, id: SessionId, input: Sender<SessionMail>) {
    jobs.push(Box::pin(async move {
        input.closed().await;
        Completion::Closed(id, input)
    }));
}

/// 仅预约容量，原邮件仍由管理循环持有，关闭时可原样退回。
pub(super) fn reserve(jobs: &Jobs, id: SessionId, input: Sender<SessionMail>) {
    jobs.push(Box::pin(async move {
        match input.clone().reserve_owned().await {
            Ok(permit) => Completion::Capacity(id, permit),
            Err(error) => {
                tracing::debug!(%id, %error, "目标在等待输入容量时退出");
                Completion::Closed(id, input)
            }
        }
    }));
}

/// 调用处按退出原因选择独占句柄的 close 或 join，始终等待真实结果。
pub(super) fn wait_exit(
    jobs: &Jobs,
    id: SessionId,
    exit: impl Future<Output = Result<SessionExit, SessionError>> + Send + 'static,
) {
    jobs.push(Box::pin(async move {
        let outcome = exit
            .await
            .map_err(|error| ManagerError::ExitFailed(Arc::new(error)));
        Completion::Exited(id, outcome)
    }));
}
