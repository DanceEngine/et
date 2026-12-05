//! `Session` 邮箱投递面（`MailAddr<SessionMail>`）数据结构与类型定义。

use aelita_agent_loop::prompt_queue::{FollowUpMode, QueueRecordKind};
use aelita_types::{
    id::{PromptId, Timestamp},
    prompt::Prompt,
};
use thiserror::Error;
use tokio::sync::{mpsc, oneshot};

/// 指向目标 Actor 邮箱的有界 channel 发送端。
pub type MailAddr<C> = mpsc::Sender<C>;

/// 目标 Actor 独占的有界邮箱接收端。
pub type MailBox<C> = mpsc::Receiver<C>;

/// 仅向 `Session` 邮箱投递 Prompt 与队列操作的地址，不含控制权与销毁权。
pub type SessionMailAddr = MailAddr<SessionMail>;

/// `SessionLoop` 独占的 Prompt 邮箱接收端。
pub type SessionMailBox = MailBox<SessionMail>;

/// 单条 `SessionMail` 的受理回执发送端。
pub type MailReply = oneshot::Sender<Result<MailReceipt, SessionMailError>>;

/// `SessionLoop` 受理一条 `SessionMail` 后的回执事实。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MailReceipt {
    pub prompt_id: PromptId,
    pub record: QueueRecordKind,
}

/// 投递至 `Session` 邮箱的 Prompt 与队列操作邮件，与 `PromptQueue` 的 `QueueRecord` 一一对应。
#[derive(Debug)]
pub enum SessionMail {
    /// 追加一条新的 `Prompt`。
    Push {
        prompt: Prompt,
        follow_up: FollowUpMode,
        reply: MailReply,
    },
    /// 原地替换尚未消费的 `Prompt`（更新内容或投递模式并自动解冻）。
    Replace {
        prompt: Prompt,
        follow_up: FollowUpMode,
        reply: MailReply,
    },
    /// 移除尚未消费的排队 `Prompt`。
    Remove {
        id: PromptId,
        at: Timestamp,
        reply: MailReply,
    },
    /// 冻结尚未消费的排队 `Prompt`。
    Hold {
        id: PromptId,
        at: Timestamp,
        reply: MailReply,
    },
    /// 解除冻结，恢复为可领取状态。
    Unhold {
        id: PromptId,
        at: Timestamp,
        reply: MailReply,
    },
}

/// `Session` 邮箱投递与受理错误。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum SessionMailError {
    /// 目标会话邮箱或内部 `PromptQueue` 已关闭。
    #[error("session mail channel is closed")]
    Closed,
    /// 有界邮箱通道已满。
    #[error("session mail channel is full")]
    Full,
    /// `Prompt` 内容为空。
    #[error("prompt content must not be empty")]
    EmptyContent,
}
