//! `SessionLoop` 全具体零泛型内部载体、占有状态机、外部事件类型、配置与错误定义。

use std::collections::VecDeque;
use std::sync::Arc;

use aelita_agent_loop::prompt_queue::{PromptPendingQueue, PromptQueueReceiver, PromptQueueSender};
use aelita_agent_loop::{
    ActiveModelConfig, AgentLoopConfig, InferencePatch, LoopControlCommand, LoopControlSender,
    LoopEnd, LoopError, LoopState,
};
use aelita_compaction::v1::V1CompactionStrategy;
use aelita_compaction::{CompactionError, CompactionOutcome, CompactionState, ReconstructionSnapshot};
use aelita_events::{Event, ObservationReceiver, SessionCloseReason, SessionEvictReason};
use aelita_hooks::{ConfigSource, HookChain, HookError, StopGuard};
use aelita_permission::{
    PermissionEngine, PermissionMode, PermissionRequestSender, ToolPermissionError,
};
use aelita_sampler::SamplerMailAddr;
use aelita_tool_executor::DefaultToolRuntime;
use aelita_tools::{ServiceMap, ToolRegistry, ToolSessionState};
use aelita_types::context::Context;
use aelita_types::id::{ChannelCapacity, HookName, ModeName, SessionId, ToolName, TurnIndex};
use aelita_types::protocol::Usage;
use thiserror::Error;
use tokio::sync::{mpsc, oneshot};
use tokio::task::{JoinError, JoinHandle};
use tokio_util::sync::CancellationToken;

use crate::control::ControlBox;
use crate::data::SessionMeta;
use crate::mail::{MailAddr, MailBox, SessionMailBox};
use crate::paths::SessionPaths;
use crate::session::SessionConfig;
use crate::storage::SessionStorageError;

use super::usage::UsageOverflowError;

/// 经外部事件通道发出的统一会话观测事件（不维护无意义的内部 `seq`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionEvent {
    pub session_id: SessionId,
    pub event: Event,
}

/// 宿主外部注入的有界事件通道写端。
pub type SessionEventSender = mpsc::Sender<SessionEvent>;

/// `SessionLoop` 内部全部有界通道的显式容量配置（无内置策略默认值）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SessionChannelCapacities {
    pub mail: ChannelCapacity,
    pub commands: ChannelCapacity,
    pub owner: ChannelCapacity,
    pub observation: ChannelCapacity,
}

/// 仅限 `SessionHandle` 发送的会话生命周期销毁/淘汰命令。
#[derive(Debug)]
pub(crate) enum OwnerCommand {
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

/// `SessionHandle` 独占的所有者命令发送端。
pub(crate) type OwnerAddr = MailAddr<OwnerCommand>;

/// `SessionLoop` 独占的所有者命令接收端。
pub(crate) type OwnerBox = MailBox<OwnerCommand>;

/// 压缩回退重建快照提供方类型别名。
pub type ReconstructionProvider = Arc<dyn Fn(&Context) -> ReconstructionSnapshot + Send + Sync>;

/// `SessionPersistHook` 最近一次成功同步到双文件的精确事实指纹（避免 `restore_idle` 重复全量写盘）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct PersistedSnapshot {
    pub usage: Usage,
    pub next_turn: TurnIndex,
    pub context_len: usize,
}

/// 一次运行所需的全部可移动所有权（空闲归控制循环，繁忙整体 `move` 进运行任务；零泛型，不派生 `Clone`）。
pub(crate) struct SessionRunData {
    pub paths: Arc<SessionPaths>,
    pub meta: SessionMeta,
    pub context: Context,
    pub config: SessionConfig,
    pub prompt_rx: PromptQueueReceiver,
    pub pending_queue: PromptPendingQueue,
    pub tool_state: ToolSessionState,
    pub compaction_state: CompactionState,
    pub stop_guard: StopGuard,
    pub loop_state: LoopState,
    pub tool_runtime: DefaultToolRuntime,
    pub compaction: V1CompactionStrategy,
    pub hooks: HookChain,
    pub permission: PermissionEngine,
    pub sampler: SamplerMailAddr,
    pub permission_tx: Option<PermissionRequestSender>,
    pub services: Arc<ServiceMap>,
    pub reconstruction_provider: Option<ReconstructionProvider>,
}

/// 单次活跃运行返回的结果分类。
#[derive(Debug)]
pub(crate) enum RunOutcome {
    AgentLoop(Result<LoopEnd, LoopError>),
    ManualCompaction(Result<CompactionOutcome, CompactionError>),
    ManualCompactionSkipped,
    ManualCompactionHookAborted(Arc<str>),
    ManualCompactionHookFatal(HookError),
}

/// 活跃运行任务归还的全部所有权与运行结局。
pub(crate) struct RunCompletion {
    pub data: Box<SessionRunData>,
    pub outcome: RunOutcome,
    pub usage_delta: Usage,
    pub unconsumed_controls: VecDeque<LoopControlCommand>,
    pub persist_error: Option<SessionStorageError>,
    pub usage_overflow: bool,
    pub last_persisted: Option<PersistedSnapshot>,
}

/// 控制循环在繁忙态持有的瞬态运行句柄与控制通道。
pub(crate) struct ActiveRun {
    pub handle: JoinHandle<Box<RunCompletion>>,
    pub cancel: CancellationToken,
    pub control_tx: Option<LoopControlSender>,
    pub obs_rx: ObservationReceiver,
    pub obs_closed: bool,
}

/// 执行数据占有状态机：`Idle` 与 `Busy` 严格互斥，同一时刻状态只在一处。
pub(crate) enum Occupancy {
    Idle(Box<SessionRunData>),
    Busy(ActiveRun),
}

/// 繁忙期间暂存的模型、推理参数或工具表切换动作（不包含事件层 diff 类型）。
#[derive(Debug)]
pub(crate) enum DeferredControl {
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

/// 繁忙期间无法直接写入 `SessionRunData` 的暂存变更。
#[derive(Debug, Default)]
pub(crate) struct DeferredSetting {
    pub loop_config: Option<(ConfigSource, Box<AgentLoopConfig>)>,
    pub permission_mode: Option<PermissionMode>,
    pub switch_mode: Option<(ModeName, Option<Arc<str>>)>,
    pub compact_pending: Option<Option<Arc<str>>>,
    pub deferred_controls: VecDeque<DeferredControl>,
}

/// `run_session_loop` 的运行期通道与启动配置。
pub(crate) struct SessionLoopConfig {
    pub session_id: SessionId,
    pub hook_name: HookName,
    pub capacities: SessionChannelCapacities,
    pub mail_rx: SessionMailBox,
    pub command_rx: ControlBox,
    pub owner_rx: OwnerBox,
    pub prompt_tx: PromptQueueSender,
    pub event_tx: Option<SessionEventSender>,
    pub close_token: CancellationToken,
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

/// 退出后归还宿主的纯轻量终态事实（落盘已在循环内完成，不倒回运行依赖或整份 `Context`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionExit {
    pub paths: SessionPaths,
    pub reason: SessionExitReason,
    pub usage: Usage,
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
    /// 外部事件接收端已关闭，无法交付权威事件。
    #[error("session event channel is closed")]
    EventChannelClosed,
    /// 本会话双文件落盘失败（Fail-Closed）。
    #[error("session storage failed: {0}")]
    Storage(#[from] SessionStorageError),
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
