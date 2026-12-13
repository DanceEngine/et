//! 在线发信只读目标分片，邮箱失效或会话尚未上线时才走管理循环。

use std::array;
use std::collections::HashMap;
use std::sync::Arc;

use aelita_agent_loop::{QueueRecord, QueuedPrompt};
use aelita_session::{MailError, Receipt, SessionMail};
use aelita_types::id::{PromptId, SessionId};
use arc_swap::ArcSwapOption;
use thiserror::Error;
use tokio::sync::mpsc::{self, OwnedPermit, error::TrySendError};
use tokio::sync::oneshot;

use crate::ManagerError;

type Input = mpsc::Sender<SessionMail>;
type TargetReceipt = oneshot::Receiver<Result<Receipt, MailError>>;
type Shard = ArcSwapOption<HashMap<SessionId, Input>>;

// 只为有在线会话的分片分配地址表。单写者按分片发布，读者不持有其他分片。
const SHARDS: usize = 64;
pub(crate) struct Routes {
    shards: [Shard; SHARDS],
}

impl Routes {
    pub fn new() -> Self {
        Self {
            shards: array::from_fn(|_| Shard::empty()),
        }
    }

    #[expect(
        clippy::indexing_slicing,
        reason = "以固定数组长度取余，索引始终在分片范围内"
    )]
    fn shard(&self, id: SessionId) -> &Shard {
        // UUID v7 的高位是时间戳。低位用于选分片，分片内依然比较完整 ID。
        &self.shards[id.into_inner().as_u128() as usize % SHARDS]
    }

    pub fn publish(&self, id: SessionId, input: &Input) {
        let shard = self.shard(id);
        let mut next = match shard.load().as_deref() {
            Some(current) => current.clone(),
            None => HashMap::new(),
        };
        next.insert(id, input.clone());
        shard.store(Some(Arc::new(next)));
    }

    pub fn remove(&self, id: SessionId) {
        let shard = self.shard(id);
        let next = match shard.load().as_deref() {
            Some(current) if current.len() > 1 => {
                let mut next = current.clone();
                next.remove(&id);
                Some(Arc::new(next))
            }
            Some(_) | None => None,
        };
        shard.store(next);
    }

    pub fn clear(&self) {
        for shard in &self.shards {
            if shard.load().is_some() {
                shard.store(None);
            }
        }
    }
}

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
    pub(crate) online: Arc<Routes>,
    pub(crate) wake: mpsc::Sender<WakeRequest>,
}

/// 唤醒入口只带一条交接通知。取得槽位后才创建目标回执，退信无需分配它。
pub(crate) struct WakeRequest {
    pub target: SessionId,
    input: QueuedPrompt,
    handed_off: oneshot::Sender<Result<TargetReceipt, SendFailure>>,
}

impl WakeRequest {
    pub fn reject(self, reason: ManagerError) {
        let error = SendFailure::Undelivered(reason, Box::new(self.input));
        if self.handed_off.send(Err(error)).is_err() {
            tracing::debug!(target_id = %self.target, "发件方已停止等待退信");
        }
    }

    pub fn deliver(self, permit: OwnedPermit<SessionMail>) {
        let receipt = post(permit, self.input);
        if self.handed_off.send(Ok(receipt)).is_err() {
            tracing::debug!(target_id = %self.target, "邮件已交接，发件方已停止等待");
        }
    }
}

/// 在线直投与恢复后的投递共用同一条目标受理路径。
fn post(permit: OwnedPermit<SessionMail>, input: QueuedPrompt) -> TargetReceipt {
    let (reply, receipt) = oneshot::channel();
    permit.send(SessionMail {
        record: QueueRecord::Push(input),
        reply,
    });
    receipt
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
        // 关停先关闭唤醒入口，再逐片撤下地址。等待容量期间只保留目标发送端。
        if self.wake.is_closed() {
            return Err(failed(SendFailure::Undelivered(
                ManagerError::ShuttingDown,
                Box::new(input),
            )));
        }
        let sender = self
            .online
            .shard(target)
            .load()
            .as_deref()
            .and_then(|routes| routes.get(&target))
            .cloned();
        let permit = match sender {
            Some(tx) => match tx.reserve_owned().await {
                Ok(slot) => Some(slot),
                Err(error) => {
                    tracing::debug!(%target, %prompt_id, %error, "旧邮箱已关闭，按 ID 重新寻址");
                    None
                }
            },
            None => None,
        };

        let receipt = match permit {
            Some(slot) => post(slot, input),
            None => {
                let slot = match self.wake.try_reserve() {
                    Ok(slot) => slot,
                    Err(error) => {
                        let reason = match error {
                            TrySendError::Full(()) => ManagerError::WakeQueueFull,
                            TrySendError::Closed(()) => ManagerError::ShuttingDown,
                        };
                        return Err(failed(SendFailure::Undelivered(reason, Box::new(input))));
                    }
                };
                let (handed_off, result) = oneshot::channel();
                slot.send(WakeRequest {
                    target,
                    input,
                    handed_off,
                });
                match result.await {
                    Ok(outcome) => outcome.map_err(failed)?,
                    Err(error) => {
                        tracing::debug!(%target, %prompt_id, %error, "交接通知中断");
                        return Err(failed(SendFailure::OutcomeUnknown));
                    }
                }
            }
        };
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
