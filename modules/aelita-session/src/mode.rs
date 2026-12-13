//! 模式只处理业务进度和下一步建议。会话负责控制顺序、准入与暂停。

use aelita_agent_loop::QueuedPrompt;
use aelita_compaction::CompactionTools;
use aelita_events::AgentLoopFinished;
use aelita_hooks::{ContextInjection, PostToolAction, PostToolParams};
use aelita_types::context::Context;
use aelita_types::id::{DurationMs, ModeName, PromptId, SessionId, Timestamp};
use aelita_types::protocol::Usage;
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
    /// 宿主明确要求设置并启动任务。首条建议仍须经过普通队列和准入检查。
    Start(Value),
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

#[derive(Debug, Clone)]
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
    /// 本次运行是否由扩展发起。人工插话仍通过 admitted 单独报告。
    pub automatic: bool,
    pub paused: bool,
    pub now: Timestamp,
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

    /// 恢复前由扩展检查任务是否仍可推进。
    fn resume(&mut self) -> Result<(), String> {
        Ok(())
    }

    fn pause(&mut self) {}

    /// 显式启动、恢复或活动任务参数变更后，按最新进度重新提议一次。
    fn on_idle(&self, _now: Timestamp) -> Option<QueuedPrompt> {
        None
    }

    /// 扩展内部也可以结束自动调度，例如模型确认用户要求暂停。
    fn paused(&self) -> bool {
        false
    }

    /// 只补充本次请求可见的工具。执行绑定和权限仍由宿主的工具目录提供。
    fn tools(&self) -> Option<&CompactionTools> {
        None
    }

    /// 在已有的下一轮请求中追加指令，不单独发起采样。
    fn before_turn(&mut self, _context: &Context) -> Option<ContextInjection> {
        None
    }

    fn after_compact(&self) -> Option<ContextInjection> {
        None
    }

    /// 宿主放行后，按模型调用顺序提交工具结果。执行失败仍以原错误配对。
    fn on_tool_result(&mut self, _params: PostToolParams<'_>) -> PostToolAction {
        PostToolAction::Proceed
    }

    /// 首次提交工具前结算模型报告的用量，轮末按累计值补足压缩和失败用量。
    fn on_usage(&mut self, _previous: Usage, _current: Usage, _elapsed: DurationMs) {}

    /// 已完成采样但没有最终文本时，扩展可根据实际活动和停止条件续跑。
    fn continue_without_answer(&self) -> bool {
        false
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
        now: Timestamp,
    ) -> Result<(ModeStatus, Option<QueuedPrompt>), MailError> {
        if request.target != self.name {
            return Err(MailError::ModeChanged);
        }
        let extension = self.extension.as_mut().ok_or(MailError::NoExtension)?;
        let candidate = match request.action {
            ModeAction::Apply(payload) => {
                extension
                    .control(id, context, payload)
                    .map_err(MailError::ModeRejected)?;
                // 调额等变更不能解除暂停，也不能让活动任务丢失下一步。
                match reason {
                    None => extension.on_idle(now),
                    Some(_) => None,
                }
            }
            ModeAction::Start(payload) => {
                extension
                    .control(id, context, payload)
                    .map_err(MailError::ModeRejected)?;
                *reason = None;
                extension.on_idle(now)
            }
            ModeAction::Pause => {
                extension.pause();
                *reason = Some(ModeStop::Paused);
                None
            }
            ModeAction::Resume => {
                extension.resume().map_err(MailError::ModeRejected)?;
                *reason = None;
                extension.on_idle(now)
            }
            ModeAction::Cancel => {
                extension.cancel();
                *reason = Some(ModeStop::Cancelled);
                None
            }
            ModeAction::Query => None,
        };
        Ok((self.status(reason.as_ref()), candidate))
    }
}
