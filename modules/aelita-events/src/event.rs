//! 一个会话的用户可见事件。循环串行，采样与并发工具通过请求标识关联。

use aelita_compaction::CompactionOutcome;
pub use aelita_compaction::{CompactionKind, CompactionTrigger};
use aelita_types::context::{PriorTurnInterrupt, StripImagesOutcome};
use aelita_types::id::{DurationMs, HookName, PromptId, RequestId, SessionId, TurnIndex};
use aelita_types::protocol::{StopReason, Usage};

use crate::error::TurnFailure;
use crate::sampling::{
    ModelCancellationRequested, ModelRequestRetrying, ModelRequestStarted, Sampling,
};
use crate::session::{
    ChangeRejected, ModeChanged, ModelChanged, PermissionMode, PromptAdded, PromptQueueChange,
    PromptRejected, SessionClosed, SessionConfigChanged, SessionEvictReason, SessionForkFailed,
    SessionResumed, SessionStartFailed, SessionStarted,
};
use crate::tool::{
    DeferredCall, DeferredResolved, DynamicToolsChanged, ToolApprovalWithdrawn, ToolCall,
    ToolCallCompleted, ToolCallInterrupted, ToolCallProgress, ToolPermissionDecided,
    ToolPermissionRequested, ToolPosition, ToolProgress, ToolResultCommitted,
};

#[derive(Debug)]
pub struct AgentLoopStarted {
    pub trigger_prompt_id: Option<PromptId>,
    pub start_turn: TurnIndex,
}

/// 同一请求可含多条共享响应 ID 的助手消息，按原始 Message.messages 的下标定位。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AssistantPosition {
    pub request_id: RequestId,
    pub message_index: usize,
}

/// 自然结束时指向实际选中的回复。空队列正常退出时没有最终回复。
#[derive(Debug)]
pub enum LoopOutcome {
    Natural(Option<AssistantPosition>),
    MaxTurnsReached,
    HookStopped(String),
    ToolStopped,
    ModelStopped(Option<StopReason>),
    Deferred,
    Interrupted(TurnInterruptReason),
    Failed(Box<TurnFailure>),
}

#[derive(Debug)]
pub struct AgentLoopFinished {
    pub outcome: LoopOutcome,
    pub turn_count: u32,
    pub total_usage: Usage,
    pub duration_ms: DurationMs,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TurnInterruptReason {
    UserAbort,
    PermissionRejected,
    PermissionCancelled,
    HookAborted,
    Cancelled,
    Preempted(PromptId),
    Unknown,
}

impl From<PriorTurnInterrupt> for TurnInterruptReason {
    fn from(interrupt: PriorTurnInterrupt) -> Self {
        match interrupt {
            PriorTurnInterrupt::MidTurnAbort => Self::UserAbort,
            PriorTurnInterrupt::PermissionRejected => Self::PermissionRejected,
            PriorTurnInterrupt::PermissionCancelled => Self::PermissionCancelled,
            PriorTurnInterrupt::Unknown => Self::Unknown,
        }
    }
}

impl From<TurnInterruptReason> for PriorTurnInterrupt {
    fn from(reason: TurnInterruptReason) -> Self {
        match reason {
            TurnInterruptReason::UserAbort
            | TurnInterruptReason::HookAborted
            | TurnInterruptReason::Preempted(_)
            | TurnInterruptReason::Cancelled => Self::MidTurnAbort,
            TurnInterruptReason::PermissionRejected => Self::PermissionRejected,
            TurnInterruptReason::PermissionCancelled => Self::PermissionCancelled,
            TurnInterruptReason::Unknown => Self::Unknown,
        }
    }
}

#[derive(Debug)]
pub enum TurnOutcome {
    Finished(Option<StopReason>),
    Interrupted(TurnInterruptReason),
    Failed(Box<TurnFailure>),
}

#[derive(Debug)]
pub struct TurnEnded {
    pub turn: TurnIndex,
    pub outcome: TurnOutcome,
    /// 本轮采样和压缩合计。中断或失败时仅包含已报告的用量。
    pub usage: Option<Usage>,
    pub duration_ms: DurationMs,
}

/// 续跑会进入下一轮，与当前轮内换请求重试分开记录。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Continuation {
    ToolResults,
    FollowUp,
    PauseTurn,
    MaxTokens,
    Hook,
}

#[derive(Debug)]
pub struct LoopContinued {
    pub after_turn: TurnIndex,
    pub reason: Continuation,
}

#[derive(Debug)]
pub struct CompactionStarted {
    pub turn: Option<TurnIndex>,
    pub trigger: CompactionTrigger,
}

/// 仅投递压缩结果摘要，替换下来的完整历史由上下文持有。
#[derive(Debug)]
pub struct CompactionCompleted {
    pub kind: CompactionKind,
    pub before_tokens: u64,
    pub after_tokens: u64,
    pub compacted_items: usize,
    pub usage: Usage,
}

impl From<&CompactionOutcome> for CompactionCompleted {
    fn from(outcome: &CompactionOutcome) -> Self {
        Self {
            kind: outcome.kind,
            before_tokens: outcome.before_tokens,
            after_tokens: outcome.after_tokens,
            compacted_items: outcome.replaced_items.len(),
            usage: outcome.usage,
        }
    }
}

#[derive(Debug)]
pub enum CompactionResult {
    Completed(CompactionCompleted),
    Skipped,
    HookAborted(String),
    Cancelled,
    Failed(Box<TurnFailure>),
}

#[derive(Debug)]
pub struct CompactionEnded {
    pub turn: Option<TurnIndex>,
    pub result: CompactionResult,
    pub duration_ms: DurationMs,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImageStripReason {
    ServerRejectedImage,
    PayloadTooLarge,
}

#[derive(Debug)]
pub struct ImageStripped {
    pub turn: TurnIndex,
    pub reason: ImageStripReason,
    pub removed: StripImagesOutcome,
}

/// 与 Hook 的实际拦截点对应。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HookPoint {
    SessionStart,
    SessionEnd,
    ModeChange,
    ConfigChange,
    ToolsUpdate,
    LoopStart,
    LoopEnd,
    PromptSubmit,
    TurnStart,
    TurnEnd,
    TurnError,
    BeforeCompact,
    AfterCompact,
    PreToolUse,
    PostToolUse,
    ToolDenied,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HookFailureKind {
    Error,
    Panic,
    Timeout,
}

#[derive(Debug)]
pub struct HookFailed {
    pub turn: Option<TurnIndex>,
    pub hook_name: HookName,
    pub hook_point: HookPoint,
    pub failure: HookFailureKind,
    pub message: String,
}

#[derive(Debug)]
pub enum Event {
    SessionInitialized(SessionStarted),
    SessionResumed(SessionResumed),
    SessionStartFailed(SessionStartFailed),
    /// 在父会话上报告创建成功的子会话。
    SessionForked(SessionId),
    SessionForkFailed(SessionForkFailed),
    SessionConfigChanged(SessionConfigChanged),
    ModeChanged(ModeChanged),
    PermissionModeChanged(PermissionMode),
    ModelChanged(ModelChanged),
    ChangeRejected(ChangeRejected),
    SessionEvicted(SessionEvictReason),
    SessionClosed(SessionClosed),

    PromptQueueChanged(PromptQueueChange),
    PromptRejected(PromptRejected),
    PromptAdded(PromptAdded),
    AgentLoopStarted(AgentLoopStarted),
    TurnStarted(TurnIndex),
    TurnEnded(TurnEnded),
    LoopContinued(LoopContinued),
    AgentLoopFinished(AgentLoopFinished),

    ModelRequestStarted(ModelRequestStarted),
    Sampler(Sampling),
    ModelCancellationRequested(ModelCancellationRequested),
    ModelRequestRetrying(ModelRequestRetrying),
    /// 当前请求的助手消息已被采纳并写入上下文。
    AssistantCommitted(RequestId),

    CompactionStarted(CompactionStarted),
    CompactionEnded(CompactionEnded),
    ImageStripped(ImageStripped),

    ToolCallPrepared(ToolCall),
    ToolPermissionRequested(ToolPermissionRequested),
    ToolPermissionDecided(ToolPermissionDecided),
    ToolApprovalWithdrawn(ToolApprovalWithdrawn),
    ToolCallStarted(ToolPosition),
    ToolCallProgress(ToolCallProgress),
    ToolCallCompleted(ToolCallCompleted),
    ToolCallInterrupted(ToolCallInterrupted),
    ToolResultCommitted(ToolResultCommitted),
    /// 采样被放弃，已提前执行的调用结果不进入上下文。
    ToolResultDiscarded(ToolPosition),
    ToolDeferred(DeferredCall),
    DeferredResolved(DeferredResolved),
    DynamicToolsChanged(DynamicToolsChanged),
    HookFailed(HookFailed),
}

impl Event {
    /// 会话转发时须保留的事件。高频展示进度允许合并，直接使用 emit_observation 始终背压发送。
    #[must_use]
    pub const fn is_persistable(&self) -> bool {
        match self {
            Self::Sampler(sample) => sample.requires_delivery(),
            Self::ToolCallProgress(progress) => match &progress.progress {
                ToolProgress::Backgrounded(_) => true,
                ToolProgress::OutputChunk(_) | ToolProgress::Status(_) => false,
            },
            Self::SessionInitialized(_)
            | Self::SessionResumed(_)
            | Self::SessionStartFailed(_)
            | Self::SessionForked(_)
            | Self::SessionForkFailed(_)
            | Self::SessionConfigChanged(_)
            | Self::ModeChanged(_)
            | Self::PermissionModeChanged(_)
            | Self::ModelChanged(_)
            | Self::ChangeRejected(_)
            | Self::SessionEvicted(_)
            | Self::SessionClosed(_)
            | Self::PromptQueueChanged(_)
            | Self::PromptRejected(_)
            | Self::PromptAdded(_)
            | Self::AgentLoopStarted(_)
            | Self::TurnStarted(_)
            | Self::TurnEnded(_)
            | Self::LoopContinued(_)
            | Self::AgentLoopFinished(_)
            | Self::ModelRequestStarted(_)
            | Self::ModelCancellationRequested(_)
            | Self::ModelRequestRetrying(_)
            | Self::AssistantCommitted(_)
            | Self::CompactionStarted(_)
            | Self::CompactionEnded(_)
            | Self::ImageStripped(_)
            | Self::ToolCallPrepared(_)
            | Self::ToolPermissionRequested(_)
            | Self::ToolPermissionDecided(_)
            | Self::ToolApprovalWithdrawn(_)
            | Self::ToolCallStarted(_)
            | Self::ToolCallCompleted(_)
            | Self::ToolCallInterrupted(_)
            | Self::ToolResultCommitted(_)
            | Self::ToolResultDiscarded(_)
            | Self::ToolDeferred(_)
            | Self::DeferredResolved(_)
            | Self::DynamicToolsChanged(_)
            | Self::HookFailed(_) => true,
        }
    }
}
