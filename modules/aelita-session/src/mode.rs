//! 模式只处理业务进度和下一步建议。会话负责控制顺序、准入与暂停。

use aelita_agent_loop::QueuedPrompt;
use aelita_events::AgentLoopFinished;
use aelita_types::context::Context;
use aelita_types::id::{ModeName, PromptId, SessionId};
use serde_json::Value;

use crate::{HistoryTail, MailError};

/// 基础模式只处理外部输入。扩展模式还可以在一次回答完成后提交下一条任务。
pub struct SessionMode {
    pub name: ModeName,
    pub extension: Option<Box<dyn ModeExtension>>,
}

#[derive(Debug)]
pub struct ModeRequest {
    pub target: ModeName,
    pub action: ModeAction,
}

#[derive(Debug)]
pub enum ModeAction {
    Query,
    Apply(Value),
    Pause,
    Resume,
    Cancel,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ModeStop {
    Paused,
    Cancelled,
    Interrupted,
    Restored,
    Rewound,
    Rejected,
    Failed(String),
    Limit,
    Stopped,
}

#[derive(Debug)]
pub struct ModeStatus {
    pub name: ModeName,
    pub has_extension: bool,
    pub paused: bool,
    pub reason: Option<ModeStop>,
    pub detail: Option<Value>,
}

#[derive(Clone, Copy)]
pub struct ModeInput<'a> {
    pub session_id: SessionId,
    pub context: &'a Context,
    pub trigger_prompt_id: Option<PromptId>,
    /// 仅列出实际进入本次窗口的输入，收到排队回执还不能视为已执行。
    pub admitted: &'a [PromptId],
    pub finished: &'a AgentLoopFinished,
    pub cancelled: bool,
}

pub struct ModeRewind<'a> {
    pub previous: HistoryTail,
    pub current: HistoryTail,
    pub context: &'a Context,
}

/// 扩展持有业务状态。建议阶段只读，实际进度由已提交的结果驱动。
pub trait ModeExtension: Send {
    fn status(&self) -> Option<Value> {
        None
    }

    /// 拒绝时保留原进度。只有业务载荷交给扩展解码。
    fn control(
        &mut self,
        _id: SessionId,
        _context: &Context,
        _payload: Value,
    ) -> Result<(), String> {
        Err("当前模式没有业务命令".into())
    }

    fn cancel(&mut self);
    fn on_result(&mut self, input: ModeInput<'_>);
    fn on_rewind(&mut self, input: ModeRewind<'_>);
    fn next_prompt(&self, input: ModeInput<'_>) -> Result<Option<QueuedPrompt>, String>;
}

impl SessionMode {
    pub(crate) fn status(&self, reason: Option<&ModeStop>) -> ModeStatus {
        ModeStatus {
            name: self.name.clone(),
            has_extension: self.extension.is_some(),
            paused: reason.is_some(),
            reason: reason.cloned(),
            detail: self
                .extension
                .as_ref()
                .and_then(|extension| extension.status()),
        }
    }

    pub(crate) fn apply(
        &mut self,
        request: ModeRequest,
        reason: &mut Option<ModeStop>,
        id: SessionId,
        context: &Context,
    ) -> Result<ModeStatus, MailError> {
        if request.target != self.name {
            return Err(MailError::ModeChanged);
        }
        let extension = self.extension.as_mut().ok_or(MailError::NoExtension)?;
        match request.action {
            ModeAction::Apply(payload) => extension
                .control(id, context, payload)
                .map_err(MailError::ModeRejected)?,
            ModeAction::Pause => *reason = Some(ModeStop::Paused),
            ModeAction::Resume => *reason = None,
            ModeAction::Cancel => {
                extension.cancel();
                *reason = Some(ModeStop::Cancelled);
            }
            ModeAction::Query => {}
        }
        Ok(self.status(reason.as_ref()))
    }
}
