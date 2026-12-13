//! 一个常驻任务串行处理邮件。闲时读写会话，忙时等同一份 AgentLoop 归还所有权。

mod persist;
mod run;
mod state;

use std::time::Duration;

use aelita_events::{Event, SessionCloseReason, SessionClosed, SessionEvictReason};
use aelita_hooks::SessionEndParams;
use tokio::sync::watch;

use self::state::Action;
pub(crate) use self::state::Inbox;
use crate::history::retain_answers;
use crate::session::publish;
use crate::{IdleState, Session, SessionConfig, SessionError, SessionExit, SessionRuntime};

pub(crate) async fn run<C: Send + 'static>(
    mut session: Box<Session>,
    mut config: SessionConfig,
    mut runtime: SessionRuntime<C>,
    mut inbox: Inbox,
    initial: Vec<Event>,
    mut idle_timeout: watch::Receiver<Option<Duration>>,
    idle: Option<Box<IdleState>>,
) -> Result<SessionExit, SessionError> {
    // 在处理首封邮件前接回原队列。宿主补充的边界与旧边界一起按当前窗口校验。
    match idle {
        Some(mut idle) => {
            session.state.prompts = idle.prompts;
            idle.answers.extend(session.answers);
            session.answers = idle.answers;
        }
        None => {
            // 新建和首次加载只使用宿主提供的起点。
        }
    }
    retain_answers(&session.state.context, &mut session.answers);
    let result: Result<Option<SessionEvictReason>, SessionError> = async {
        for event in initial {
            publish(&runtime.events, &inbox.stop, event).await?;
        }
        loop {
            let (terminal, result) = match inbox
                .wait(&mut session, &mut config, &mut runtime, &mut idle_timeout)
                .await?
            {
                Action::Stop(eviction) => break Ok(eviction),
                Action::Fork => (None, Ok(())),
                Action::Run => {
                    let completed =
                        run::execute(&mut session, &mut config, &mut runtime, &mut inbox).await?;
                    inbox.schedule(&session, &mut config, &completed, (runtime.now)());
                    (
                        Some(Event::AgentLoopFinished(completed.finished)),
                        completed.result,
                    )
                }
            };
            // 续跑检查也可能已领取 Fork。先完成复制并回信，再按顺序投递观测事件。
            let forked = match inbox.fork.take() {
                Some(request) => {
                    let result = request.copy(&session.state.context, &session.answers).await;
                    Some(request.finish(result))
                }
                None => None,
            };
            for event in terminal.into_iter().chain(forked) {
                publish(&runtime.events, &inbox.stop, event).await?;
            }
            result?;
        }
    }
    .await;

    let (reason, message) = match &result {
        Ok(None) if inbox.stop.is_cancelled() => (SessionCloseReason::UserClosed, None),
        Ok(_) => (SessionCloseReason::HostShutdown, None),
        Err(error) => (SessionCloseReason::FatalError, Some(error.to_string())),
    };
    let total_usage = session.state.total_usage;
    let event = match &result {
        // 淘汰时已在预约保护下关停邮箱，宿主仍可恢复同一会话。
        Ok(Some(cause)) => Event::SessionEvicted(*cause),
        Ok(None) | Err(_) => {
            inbox.close();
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
            Event::SessionClosed(SessionClosed {
                reason,
                message,
                total_usage,
            })
        }
    };
    let delivered = publish(&runtime.events, &inbox.stop, event).await;
    let eviction = result?;
    delivered?;
    Ok(SessionExit {
        session_id: session.id,
        reason,
        next_turn: session.state.next_turn,
        total_usage,
        idle: eviction.map(|_| {
            Box::new(IdleState {
                prompts: session.state.prompts,
                answers: session.answers,
            })
        }),
    })
}
