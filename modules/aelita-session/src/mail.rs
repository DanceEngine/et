//! `Session` 邮箱投递面（`MailAddr<SessionMail>`）。

use aelita_agent_loop::prompt_queue::{FollowUpMode, QueueRecordKind};
use aelita_types::{
    id::{PromptId, Timestamp},
    prompt::Prompt,
};
use thiserror::Error;
use tokio::sync::{mpsc, oneshot};

pub type MailAddr<C> = mpsc::Sender<C>;
pub type MailBox<C> = mpsc::Receiver<C>;
pub type SessionMailAddr = MailAddr<SessionMail>;
pub type SessionMailBox = MailBox<SessionMail>;
pub type MailReply = oneshot::Sender<Result<MailReceipt, SessionMailError>>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MailReceipt {
    pub prompt_id: PromptId,
    pub record: QueueRecordKind,
}

#[derive(Debug)]
pub enum SessionMail {
    Push {
        prompt: Prompt,
        follow_up: FollowUpMode,
        reply: MailReply,
    },
    Replace {
        prompt: Prompt,
        follow_up: FollowUpMode,
        reply: MailReply,
    },
    Remove {
        id: PromptId,
        at: Timestamp,
        reply: MailReply,
    },
    Hold {
        id: PromptId,
        at: Timestamp,
        reply: MailReply,
    },
    Unhold {
        id: PromptId,
        at: Timestamp,
        reply: MailReply,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum SessionMailError {
    #[error("session mail channel is closed")]
    Closed,
    #[error("prompt content must not be empty")]
    EmptyContent,
}
