//! `SessionLoop` 全具体零泛型内部载体、占有状态机、外部事件与错误定义。

use std::collections::VecDeque;
use std::sync::Arc;

use aelita_agent_loop::prompt_queue::{PromptPendingQueue, PromptQueueReceiver, PromptQueueSender};
use aelita_agent_loop::{
    ActiveModelConfig, AgentLoopConfig, InferencePatch, LoopControlCommand, LoopControlSender,
    LoopEnd, LoopError, LoopState,
};
use aelita_compaction::v1::V1CompactionStrategy;
use aelita_compaction::{
    CompactionError, CompactionOutcome, CompactionState, ReconstructionSnapshot,
};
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

pub type SessionEventSender = mpsc::Sender<SessionEvent>;
pub type ReconstructionProvider = Arc<dyn Fn(&Context) -> ReconstructionSnapshot + Send + Sync>;
pub(crate) type OwnerAddr = MailAddr<OwnerCommand>;
pub(crate) type OwnerBox = MailBox<OwnerCommand>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionEvent {
    pub session_id: SessionId,
    pub event: Event,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SessionChannelCapacities {
    pub mail: ChannelCapacity,
    pub commands: ChannelCapacity,
    pub owner: ChannelCapacity,
    pub observation: ChannelCapacity,
}

#[derive(Debug)]
pub(crate) enum OwnerCommand {
    Evict {
        reason: SessionEvictReason,
        reply: oneshot::Sender<Result<(), SessionLoopError>>,
    },
    Close {
        reason: SessionCloseReason,
        message: Option<Arc<str>>,
        reply: oneshot::Sender<()>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct PersistedSnapshot {
    pub usage: Usage,
    pub next_turn: TurnIndex,
    pub context_len: usize,
}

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
    pub io_buf: Vec<u8>,
}

#[derive(Debug)]
pub(crate) enum RunOutcome {
    AgentLoop(Result<LoopEnd, LoopError>),
    ManualCompaction(Result<CompactionOutcome, CompactionError>),
    ManualCompactionSkipped,
    ManualCompactionHookAborted(Arc<str>),
    ManualCompactionHookFatal(HookError),
}

pub(crate) struct RunCompletion {
    pub data: Box<SessionRunData>,
    pub outcome: RunOutcome,
    pub usage_delta: Usage,
    pub unconsumed_controls: VecDeque<LoopControlCommand>,
    pub persist_error: Option<SessionStorageError>,
    pub usage_overflow: bool,
    pub last_persisted: Option<PersistedSnapshot>,
}

impl RunCompletion {
    pub(super) fn manual(
        data: Box<SessionRunData>,
        outcome: RunOutcome,
        usage_delta: Usage,
    ) -> Box<Self> {
        Box::new(Self {
            data,
            outcome,
            usage_delta,
            unconsumed_controls: VecDeque::new(),
            persist_error: None,
            usage_overflow: false,
            last_persisted: None,
        })
    }
}

pub(crate) struct ActiveRun {
    pub handle: JoinHandle<Box<RunCompletion>>,
    pub cancel: CancellationToken,
    pub control_tx: Option<LoopControlSender>,
    pub obs_rx: Option<ObservationReceiver>,
}

pub(crate) enum Occupancy {
    Idle(Box<SessionRunData>),
    Busy(ActiveRun),
}

#[derive(Debug)]
pub(crate) enum DeferredOp {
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
    UpdateLoopConfig {
        source: ConfigSource,
        config: Box<AgentLoopConfig>,
    },
    SetPermissionMode(PermissionMode),
    SwitchMode {
        mode: ModeName,
        reason: Option<Arc<str>>,
    },
}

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

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionExitReason {
    Evicted(SessionEvictReason),
    Closed {
        reason: SessionCloseReason,
        message: Option<Arc<str>>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionExit {
    pub paths: SessionPaths,
    pub reason: SessionExitReason,
    pub usage: Usage,
}

#[derive(Debug, Error)]
pub enum SessionLoopError {
    #[error("session occupancy ownership was lost")]
    OccupancyLost,
    #[error("active session run task failed: {0}")]
    ActiveTaskLost(#[source] JoinError),
    #[error(transparent)]
    UsageOverflow(#[from] UsageOverflowError),
    #[error("session event channel is closed")]
    EventChannelClosed,
    #[error("session storage failed: {0}")]
    Storage(#[from] SessionStorageError),
    #[error("session is busy and cannot be evicted")]
    Busy,
    #[error("fatal session hook error: {0}")]
    HookFatal(#[source] HookError),
    #[error("deferred permission mode change failed: {0}")]
    Permission(#[from] ToolPermissionError),
    #[error("invalid session loop configuration: {0}")]
    InvalidConfig(#[source] Box<LoopError>),
    #[error("session loop failed: {source}; cleanup also failed: {cleanup}")]
    Cleanup {
        #[source]
        source: Box<Self>,
        cleanup: Box<Self>,
    },
}
