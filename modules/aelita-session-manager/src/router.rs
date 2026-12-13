//! 在线只查一次快照。邮箱已失效或尚未上线时，把原始输入交给管理循环。

use std::collections::HashMap;
use std::sync::Arc;

use aelita_agent_loop::{QueueRecord, QueuedPrompt};
use aelita_session::{MailError, MailReply, Receipt, SessionMail};
use aelita_types::id::{PromptId, SessionId};
use arc_swap::ArcSwap;
use thiserror::Error;
use tokio::sync::mpsc::{self, error::TrySendError};
use tokio::sync::oneshot;

use crate::ManagerError;

type Input = mpsc::Sender<SessionMail>;
pub(crate) type Routes = Arc<ArcSwap<HashMap<SessionId, Input>>>;

/// 只有明确未送达时才能取回输入。回执丢失时重发可能造成重复执行。
#[derive(Debug, Error)]
pub enum SendFailure {
    #[error("未送达，{0}")]
    Undelivered(#[source] ManagerError, Box<QueuedPrompt>),
    #[error("目标拒绝输入，{0}")]
    Rejected(#[source] MailError),
    #[error("未收到目标回执，无法确认是否已受理")]
    OutcomeUnknown,
}

#[derive(Debug, Error)]
#[error("向会话 {target} 投递输入 {prompt_id} 失败，{reason}")]
pub struct SendPromptError {
    pub target: SessionId,
    pub prompt_id: PromptId,
    #[source]
    pub reason: SendFailure,
}

/// 发件方可跨多次卸载与恢复持有同一个路由器，只能追加新输入。
#[derive(Clone)]
pub struct SessionRouter {
    pub(crate) online: Routes,
    pub(crate) wake: mpsc::Sender<WakeRequest>,
}

/// 邮件在取得容量后才构造，退信时不必从任意队列操作中反解 Prompt。
pub(crate) struct WakeRequest {
    pub target: SessionId,
    pub input: QueuedPrompt,
    pub reply: MailReply,
    pub handed_off: oneshot::Sender<Result<(), SendFailure>>,
}

impl WakeRequest {
    pub fn reject(self, reason: ManagerError) {
        let error = SendFailure::Undelivered(reason, Box::new(self.input));
        if self.handed_off.send(Err(error)).is_err() {
            tracing::debug!(target_id = %self.target, "发件方已停止等待退信");
        }
    }

    pub fn deliver(self, permit: mpsc::OwnedPermit<SessionMail>) {
        permit.send(SessionMail {
            record: QueueRecord::Push(self.input),
            reply: self.reply,
        });
        if self.handed_off.send(Ok(())).is_err() {
            tracing::debug!(target_id = %self.target, "邮件已交接，发件方已停止等待");
        }
    }
}

impl SessionRouter {
    /// 等待目标会话的受理回执。取消等待不会撤回已经交接的输入。
    pub async fn send_prompt(
        &self,
        target: SessionId,
        input: QueuedPrompt,
    ) -> Result<Receipt, SendPromptError> {
        let prompt_id = input.prompt.id;
        let failed = |reason| SendPromptError {
            target,
            prompt_id,
            reason,
        };
        let (reply, receipt) = oneshot::channel();
        // 只保留目标发送端，等待容量时释放整张路由表的读视图。
        let sender = self.online.load().get(&target).cloned();
        let permit = match &sender {
            Some(tx) => match tx.reserve().await {
                Ok(slot) => Some(slot),
                Err(error) => {
                    tracing::debug!(%target, %prompt_id, %error, "旧邮箱已关闭，按 ID 重新寻址");
                    None
                }
            },
            None => None,
        };
        match permit {
            Some(slot) => slot.send(SessionMail {
                record: QueueRecord::Push(input),
                reply,
            }),
            None => {
                let (handed_off, result) = oneshot::channel();
                let request = WakeRequest {
                    target,
                    input,
                    reply,
                    handed_off,
                };
                match self.wake.try_send(request) {
                    Ok(()) => {
                        // 管理器若在交接后退出，目标仍可能给出确定的受理结果。
                        match result.await {
                            Ok(outcome) => outcome.map_err(failed)?,
                            Err(error) => {
                                tracing::debug!(%target, %prompt_id, %error, "交接通知中断，等待目标回执")
                            }
                        }
                    }
                    Err(TrySendError::Full(request)) => {
                        return Err(failed(SendFailure::Undelivered(
                            ManagerError::WakeQueueFull,
                            Box::new(request.input),
                        )));
                    }
                    Err(TrySendError::Closed(request)) => {
                        return Err(failed(SendFailure::Undelivered(
                            ManagerError::ShuttingDown,
                            Box::new(request.input),
                        )));
                    }
                }
            }
        }
        match receipt.await {
            Ok(Ok(value)) => Ok(value),
            Ok(Err(error)) => Err(failed(SendFailure::Rejected(error))),
            Err(error) => {
                tracing::debug!(%target, %prompt_id, %error, "目标未返回受理结果");
                Err(failed(SendFailure::OutcomeUnknown))
            }
        }
    }
}
