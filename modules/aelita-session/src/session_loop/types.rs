//! `SessionLoop` 所有权载体、占有状态机、所有者命令、配置与错误类型。

use std::collections::VecDeque;
use std::sync::Arc;

use aelita_agent_loop::prompt_queue::{PromptPendingQueue, PromptQueueReceiver, PromptQueueSender};
use aelita_agent_loop::{
    ActiveModelConfig, AgentLoopConfig, DeferredSuspension, InferencePatch, LoopControlCommand,
    LoopControlSender, LoopEnd, LoopError, LoopState,
};
use aelita_compaction::{
    CompactionError, CompactionOutcome, CompactionState, CompactionStrategy, ReconstructionSnapshot,
};
use aelita_events::{Event, ObservationReceiver, SessionCloseReason, SessionEvictReason};
use aelita_hooks::{AgentLoopHook, ConfigSource, HookError, StopGuard};
use aelita_permission::{
    PermissionEngine, PermissionMode, PermissionRequestSender, PolicyLock, ToolPermission,
    ToolPermissionError,
};
use aelita_sampler::SamplerMailAddr;
use aelita_tools::{ServiceMap, ToolRegistry, ToolRuntime, ToolSessionState};
use aelita_types::context::Context;
use aelita_types::id::{ChannelCapacity, ModeName, SessionId, ToolName};
use aelita_types::prompt::SystemPrompt;
use aelita_types::protocol::Usage;
use thiserror::Error;
use tokio::sync::{broadcast, mpsc, oneshot};
use tokio::task::{JoinError, JoinHandle};
use tokio_util::sync::CancellationToken;

use crate::control::ControlBox;
use crate::mail::{MailAddr, MailBox, SessionMailBox};

use super::usage::UsageOverflowError;

/// 支持在 `SessionLoop` 边界切换权限模式的权限引擎契约。
pub trait SessionPermission: ToolPermission + Send + 'static {
    /// 返回只读策略锁快照，供繁忙态同步预校验权限模式变更。
    fn policy_lock(&self) -> PolicyLock {
        PolicyLock::default()
    }

    /// 切换权限模式；返回 `Ok(true)` 表示模式发生变化，`Ok(false)` 表示原本已是该模式。
    fn set_permission_mode(&mut self, mode: PermissionMode) -> Result<bool, ToolPermissionError>;
}

impl SessionPermission for PermissionEngine {
    fn policy_lock(&self) -> PolicyLock {
        self.config.policy_lock
    }

    fn set_permission_mode(&mut self, mode: PermissionMode) -> Result<bool, ToolPermissionError> {
        if self.mode == mode {
            return Ok(false);
        }
        self.set_mode(mode)?;
        Ok(true)
    }
}

/// 单点定序后的对外可观测事件记录（携带 `session_id` 与会话内单调递增 `seq`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObservationRecord {
    pub session_id: SessionId,
    pub seq: u64,
    pub event: Event,
}

/// 扇出至持久化任务与广播订阅者共享的不可变观测记录。
pub type SharedObservationRecord = Arc<ObservationRecord>;

/// `SessionLoop` 全部有界通道的显式容量配置（无内置策略默认值）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SessionChannelCapacities {
    pub mail: ChannelCapacity,
    pub commands: ChannelCapacity,
    pub owner: ChannelCapacity,
    pub observation: ChannelCapacity,
    pub broadcast: ChannelCapacity,
}

/// 仅限 `OwnerHandle` 发送的会话生命周期销毁/淘汰命令。
#[derive(Debug)]
pub enum OwnerCommand {
    /// 空闲会话退内存淘汰；繁忙时拒绝（返回 `SessionLoopError::Busy`）。
    Evict {
        reason: SessionEvictReason,
        reply: oneshot::Sender<Result<(), SessionLoopError>>,
    },
    /// 永久关闭会话；若存在活跃运行则先协作取消并归还状态。
    Close {
        reason: SessionCloseReason,
        message: Option<Arc<str>>,
        reply: oneshot::Sender<()>,
    },
}

/// `OwnerHandle` 独占的所有者命令发送端。
pub type OwnerAddr = MailAddr<OwnerCommand>;

/// `SessionLoop` 独占的所有者命令接收端。
pub type OwnerBox = MailBox<OwnerCommand>;

/// 压缩回退重建快照提供方类型别名。
pub type ReconstructionProvider = Arc<dyn Fn(&Context) -> ReconstructionSnapshot + Send + Sync>;

/// 一次运行所需的全部可移动所有权（空闲归控制循环，繁忙整体 `move` 进运行任务；故意不派生 `Clone`）。
pub struct SessionRunData<R, C, H, P>
where
    R: ToolRuntime + 'static,
    for<'e> R::Executor<'e>: Unpin,
    C: CompactionStrategy + 'static,
    H: AgentLoopHook + 'static,
    P: SessionPermission,
{
    pub session_id: SessionId,
    pub mode: ModeName,
    pub context: Context,
    pub system_prompt: Option<Arc<SystemPrompt>>,
    pub active_model: ActiveModelConfig,
    pub loop_config: AgentLoopConfig,
    pub prompt_rx: PromptQueueReceiver,
    pub pending_queue: PromptPendingQueue,
    pub tool_state: ToolSessionState,
    pub compaction_state: CompactionState,
    pub stop_guard: StopGuard,
    pub loop_state: LoopState,
    pub deferred_call: Option<DeferredSuspension>,
    pub tool_runtime: R,
    pub compaction: C,
    pub hooks: H,
    pub permission: P,
    pub sampler: SamplerMailAddr,
    pub permission_tx: Option<PermissionRequestSender>,
    pub services: Arc<ServiceMap>,
    pub reconstruction_provider: Option<ReconstructionProvider>,
}

/// 单次活跃运行的任务形态。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActiveRunKind {
    AgentLoop,
    ManualCompaction,
}

/// 单次活跃运行返回的结果分类。
#[derive(Debug)]
pub enum RunOutcome {
    AgentLoop(Result<LoopEnd, LoopError>),
    ManualCompaction(Result<CompactionOutcome, CompactionError>),
    ManualCompactionSkipped,
    ManualCompactionHookAborted(Arc<str>),
    ManualCompactionHookFatal(HookError),
}

/// 活跃运行任务归还的全部所有权与运行结局。
pub struct RunCompletion<R, C, H, P>
where
    R: ToolRuntime + 'static,
    for<'e> R::Executor<'e>: Unpin,
    C: CompactionStrategy + 'static,
    H: AgentLoopHook + 'static,
    P: SessionPermission,
{
    pub data: Box<SessionRunData<R, C, H, P>>,
    pub outcome: RunOutcome,
    pub usage_delta: Usage,
    pub unconsumed_controls: VecDeque<LoopControlCommand>,
}

/// 控制循环在繁忙态持有的瞬态运行句柄与控制通道。
pub struct ActiveRun<R, C, H, P>
where
    R: ToolRuntime + 'static,
    for<'e> R::Executor<'e>: Unpin,
    C: CompactionStrategy + 'static,
    H: AgentLoopHook + 'static,
    P: SessionPermission,
{
    pub kind: ActiveRunKind,
    pub handle: JoinHandle<Box<RunCompletion<R, C, H, P>>>,
    pub cancel: CancellationToken,
    pub control_tx: Option<LoopControlSender>,
    pub obs_rx: ObservationReceiver,
    pub obs_closed: bool,
}

/// 执行数据占有状态机：`Idle` 与 `Busy` 严格互斥，同一时刻状态只在一处。
pub enum Occupancy<R, C, H, P>
where
    R: ToolRuntime + 'static,
    for<'e> R::Executor<'e>: Unpin,
    C: CompactionStrategy + 'static,
    H: AgentLoopHook + 'static,
    P: SessionPermission,
{
    Idle(Box<SessionRunData<R, C, H, P>>),
    Busy(ActiveRun<R, C, H, P>),
}

/// 繁忙期间暂存的模型、推理参数或工具表切换动作（不包含事件层 diff 类型）。
#[derive(Debug)]
pub enum DeferredControl {
    UpdateInference {
        source: ConfigSource,
        patch: Box<InferencePatch>,
    },
    SwitchModel {
        source: ConfigSource,
        next_model: Box<ActiveModelConfig>,
    },
    SwapToolRegistry {
        next_registry: Arc<ToolRegistry>,
        activated: Vec<ToolName>,
        deactivated: Vec<ToolName>,
    },
}

/// 繁忙期间无法直接写入 `SessionRunData` 或随运行归还的暂存变更。
#[derive(Debug, Default)]
pub struct DeferredSetting {
    pub loop_config: Option<(ConfigSource, Box<AgentLoopConfig>)>,
    pub permission_mode: Option<PermissionMode>,
    pub switch_mode: Option<(ModeName, Option<Arc<str>>)>,
    pub compact_pending: Option<Option<Arc<str>>>,
    pub deferred_controls: VecDeque<DeferredControl>,
}

/// `run_session_loop` 的运行期通道与初始账本输入。
pub struct SessionLoopConfig {
    pub session_id: SessionId,
    pub capacities: SessionChannelCapacities,
    pub mail_rx: SessionMailBox,
    pub command_rx: ControlBox,
    pub owner_rx: OwnerBox,
    pub prompt_tx: PromptQueueSender,
    pub event_tx: broadcast::Sender<SharedObservationRecord>,
    pub persist_tx: Option<mpsc::Sender<SharedObservationRecord>>,
    pub close_token: CancellationToken,
    pub initial_seq: u64,
    pub initial_usage: Usage,
}

/// `SessionLoop` 退出的终态原因。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionExitReason {
    Evicted(SessionEvictReason),
    Closed {
        reason: SessionCloseReason,
        message: Option<Arc<str>>,
    },
}

/// `run_session_loop` 正常收尾后归还给 `OwnerHandle` 的全部数据与账本快照。
pub struct SessionLoopExit<R, C, H, P>
where
    R: ToolRuntime + 'static,
    for<'e> R::Executor<'e>: Unpin,
    C: CompactionStrategy + 'static,
    H: AgentLoopHook + 'static,
    P: SessionPermission,
{
    pub data: Box<SessionRunData<R, C, H, P>>,
    pub seq: u64,
    pub usage: Usage,
    pub reason: SessionExitReason,
}

/// `SessionLoop` 控制面错误（C5：`thiserror::Error`）。
#[derive(Debug, Error)]
pub enum SessionLoopError {
    /// 占有状态在稳态入口丢失。
    #[error("session occupancy ownership was lost")]
    OccupancyLost,
    /// 活跃运行任务 panic 或被外部中止，状态无法归还。
    #[error("active session run task failed: {0}")]
    ActiveTaskLost(#[source] JoinError),
    /// 会话累计用量溢出。
    #[error(transparent)]
    UsageOverflow(#[from] UsageOverflowError),
    /// 会话事件序号溢出。
    #[error("session observation sequence number overflowed")]
    SeqOverflow,
    /// 持久化观测接收端已关闭，无法交付权威事件。
    #[error("session persistence channel is closed")]
    PersistenceClosed,
    /// 存在活跃运行时拒绝 `Evict`。
    #[error("session is busy and cannot be evicted")]
    Busy,
    /// 致命 Hook 错误。
    #[error("fatal session hook error: {0}")]
    HookFatal(#[source] HookError),
    /// 延迟应用的权限模式切换被拒绝。
    #[error("deferred permission mode change failed: {0}")]
    Permission(#[from] ToolPermissionError),
    /// 初始或运行期配置无效。
    #[error("invalid session loop configuration: {0}")]
    InvalidConfig(#[source] Box<LoopError>),
    /// 主错误后的清理路径也发生失败，保留双错误链。
    #[error("session loop failed: {source}; cleanup also failed: {cleanup}")]
    Cleanup {
        #[source]
        source: Box<Self>,
        cleanup: Box<Self>,
    },
}
