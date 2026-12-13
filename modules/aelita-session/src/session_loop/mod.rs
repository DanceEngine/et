//! 一个常驻任务串行处理邮件。闲时读写会话，忙时等同一份 AgentLoop 归还所有权。

mod run;
mod state;

use aelita_events::{Event, SessionCloseReason, SessionClosed};
use aelita_hooks::SessionEndParams;
use tokio::task::spawn_blocking;

use self::state::Action;
pub(crate) use self::state::Inbox;
use crate::session::publish;
use crate::storage::{self, WriteMode};
use crate::{Session, SessionConfig, SessionError, SessionExit, SessionRuntime};

pub(crate) async fn run<C: Send + 'static>(
    mut session: Box<Session>,
    mut config: SessionConfig,
    mut runtime: SessionRuntime<C>,
    mut inbox: Inbox,
    initial: Vec<Event>,
) -> Result<SessionExit, SessionError> {
    let result = 'actor: {
        for event in initial {
            let sent = publish(&runtime.events, &inbox.stop, event).await;
            if sent.is_err() {
                break 'actor sent;
            }
        }
        loop {
            let (event, result) = match inbox.wait(&session, &mut config, &mut runtime).await {
                Err(error) => break Err(error),
                Ok(Action::Stop) => break Ok(()),
                Ok(Action::Fork(request)) => {
                    // 空闲时转交内存窗口，写入失败也要取回原会话。
                    let event;
                    (session, event) = spawn_blocking(move || {
                        let (parent, stored) = storage::fork(session, request.id, &request.target);
                        (parent, request.finish(stored))
                    })
                    .await?;
                    (event, Ok(()))
                }
                Ok(Action::Run) => {
                    // 运行失败或取消时也要提交已写入工作窗口的内容。
                    let execution =
                        run::execute(&mut session, &mut config, &mut runtime, &mut inbox).await;
                    let stored;
                    (session, stored) =
                        storage::save(config.context_path.clone(), session, WriteMode::Update)
                            .await?;
                    let completed = match stored.map_err(SessionError::from).and(execution) {
                        Ok(completed) => completed,
                        Err(error) => break Err(error),
                    };
                    if !completed.cancelled {
                        inbox.schedule(&session, &mut config, &completed.finished);
                    }
                    (
                        Event::AgentLoopFinished(completed.finished),
                        completed.result,
                    )
                }
            };
            let result = publish(&runtime.events, &inbox.stop, event)
                .await
                .and(result);
            if result.is_err() {
                break result;
            }
        }
    };

    inbox.close();
    let (reason, message) = match &result {
        Ok(()) if inbox.stop.is_cancelled() => (SessionCloseReason::UserClosed, None),
        Ok(()) => (SessionCloseReason::HostShutdown, None),
        Err(error) => (SessionCloseReason::FatalError, Some(error.to_string())),
    };
    let total_usage = session.state.total_usage;
    runtime
        .hooks
        .on_session_end(SessionEndParams {
            session_id: session.id,
            reason,
            message: message.as_deref(),
            total_usage,
            context: &session.state.context,
        })
        .await;
    let closed = Event::SessionClosed(SessionClosed {
        reason,
        message,
        total_usage,
    });
    let delivered = publish(&runtime.events, &inbox.stop, closed).await;
    result?;
    delivered?;
    Ok(SessionExit {
        session_id: session.id,
        reason,
        next_turn: session.state.next_turn,
        total_usage,
    })
}
