//! 统一事件枚举及其专用载荷类型定义。

use std::sync::Arc;

use aelita_types::basic_types::{ToolDenialSource, ToolExecOutput, ToolInput};
use aelita_types::context::{PriorTurnInterrupt, SyntheticReason};
use aelita_types::id::{
    DurationMs, HookName, HttpStatusCode, InjectionTag, MediaUrl, MessageId, ModeName, ModelId,
    PromptId, ProviderMessageId, RequestId, ResponseId, SessionId, TaskId, TokenCount, ToolCallId,
    ToolName, TurnIndex,
};
use aelita_types::prompt::{Delivery, PromptContent};
use aelita_types::protocol::{ApiProtocol, AssistantPhase, ModelStreamDelta, StopReason, Usage};
use bytes::Bytes;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::error::ModelError;

macro_rules! copy_enum {
    ($(pub enum $name:ident { $($variant:ident),+ $(,)? })*) => {
        $(
            #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
            #[serde(rename_all = "snake_case")]
            pub enum $name { $($variant),+ }
        )*
    };
}

copy_enum! {
    pub enum ConfigScope { Persisted, Runtime }
    pub enum SessionEvictReason { IdleTimeout, MemoryPressure, Manual }
    pub enum SessionCloseReason { Completed, UserClosed, HostShutdown, FatalError }
    pub enum LoopOutcome { Completed, MaxTurnsReached, Deferred, Interrupted, Failed }
    pub enum TurnInterruptReason { UserAbort, PermissionRejected, PermissionCancelled, HookAborted, Cancelled }
    pub enum RetrySource { Transport, AgentLoop }
    pub enum CancelReason { UserAbort, Timeout, Superseded, SessionClosed, Other }
    pub enum CompactionTrigger { ThresholdReached, ContextOverflow, Manual, HookRequested, ModelSwitch }
    pub enum CompactionKind { Summary, NativeResponses, NativeAnthropic, Truncation }
    pub enum ImageStripReason { ServerRejectedImage, PayloadTooLarge }
    pub enum ApprovalStage { AutomatedReview, HumanApproval }
    pub enum PermissionActor { User, Policy, Hook, Reviewer }
    pub enum PermissionDecision { AllowOnce, AllowSession, AllowAlways, Deny }
    pub enum OutputStream { Stdout, Stderr, Combined }
    pub enum ToolInterruptReason { UserAbort, Timeout, Cancelled, ProcessKilled }
    pub enum HookFailureKind { Error, Panic, Timeout }
    pub enum HookPoint {
        SessionStart, SessionEnd, UserPromptSubmit, LoopStart, LoopEnd,
        TurnStart, TurnEnd, TurnInterrupt, TurnError,
        BeforeRequest, AfterRequest, BeforeCompact, AfterCompact,
        PreToolUse, PermissionRequest, PostToolUse, PostToolUseFailure,
        ToolCallDeny, PostToolBatch, BeforeStop, StreamEvent, ToolsUpdate, ConfigChange,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SessionOrigin {
    Created,
    Forked { parent_session_id: SessionId },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConfigChange {
    pub key: Arc<str>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current: Option<Value>,
}

impl From<PriorTurnInterrupt> for TurnInterruptReason {
    fn from(interrupt: PriorTurnInterrupt) -> Self {
        match interrupt {
            PriorTurnInterrupt::MidTurnAbort => Self::UserAbort,
            PriorTurnInterrupt::PermissionRejected => Self::PermissionRejected,
            PriorTurnInterrupt::PermissionCancelled => Self::PermissionCancelled,
            PriorTurnInterrupt::Unknown => Self::Cancelled,
        }
    }
}

impl From<TurnInterruptReason> for PriorTurnInterrupt {
    fn from(reason: TurnInterruptReason) -> Self {
        match reason {
            TurnInterruptReason::UserAbort
            | TurnInterruptReason::HookAborted
            | TurnInterruptReason::Cancelled => Self::MidTurnAbort,
            TurnInterruptReason::PermissionRejected => Self::PermissionRejected,
            TurnInterruptReason::PermissionCancelled => Self::PermissionCancelled,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RetryReason {
    RateLimited {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        retry_after_secs: Option<u64>,
    },
    Overloaded,
    ServerError {
        status: HttpStatusCode,
    },
    Connect,
    ConnectTimeout,
    IdleTimeout,
    PreBodyStreamError,
    Http1RebuildRequired,
    StreamIncomplete,
    ContextOverflow,
    ImageRejected,
    Other,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ToolProgress {
    OutputChunk {
        stream: OutputStream,
        chunk: Arc<str>,
    },
    Status {
        message: Arc<str>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        percent: Option<u8>,
    },
    Backgrounded {
        task_id: TaskId,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Event {
    SessionInitialized {
        session_id: SessionId,
        origin: SessionOrigin,
        mode: ModeName,
        model_id: ModelId,
        protocol: ApiProtocol,
    },
    SessionResumed {
        session_id: SessionId,
        mode: ModeName,
        model_id: ModelId,
    },
    SessionConfigChanged {
        scope: ConfigScope,
        changes: Vec<ConfigChange>,
    },
    ModeChanged {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        previous_mode: Option<ModeName>,
        current_mode: ModeName,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<Arc<str>>,
    },
    SessionEvicted {
        session_id: SessionId,
        reason: SessionEvictReason,
    },
    SessionClosed {
        session_id: SessionId,
        reason: SessionCloseReason,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        message: Option<Arc<str>>,
    },
    AgentLoopStarted {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        trigger_prompt_id: Option<PromptId>,
        start_turn: TurnIndex,
    },
    AgentLoopFinished {
        outcome: LoopOutcome,
        turn_count: u32,
        total_usage: Usage,
        duration_ms: DurationMs,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<Box<ModelError>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        message: Option<Arc<str>>,
    },
    TurnStarted {
        turn: TurnIndex,
    },
    TurnFinished {
        turn: TurnIndex,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        stop_reason: Option<StopReason>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        usage: Option<Usage>,
        duration_ms: DurationMs,
    },
    TurnInterrupted {
        turn: TurnIndex,
        reason: TurnInterruptReason,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        partial_usage: Option<Usage>,
        duration_ms: DurationMs,
    },
    TurnFailed {
        turn: TurnIndex,
        error: Box<ModelError>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        partial_usage: Option<Usage>,
        duration_ms: DurationMs,
    },
    PromptAdded {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        turn: Option<TurnIndex>,
        prompt_id: PromptId,
        delivery: Delivery,
        content: Vec<PromptContent>,
    },
    PromptInjected {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        turn: Option<TurnIndex>,
        prompt_id: PromptId,
        reason: SyntheticReason,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tag: Option<InjectionTag>,
        content: Vec<PromptContent>,
    },
    AgentMessageAdded {
        turn: TurnIndex,
        message_id: MessageId,
        sender: SessionId,
        starts_task: bool,
        prompt_id: PromptId,
        content: Vec<PromptContent>,
    },
    ModelRequestStarted {
        turn: TurnIndex,
        request_id: RequestId,
        model_id: ModelId,
        protocol: ApiProtocol,
        attempt: u32,
    },
    ModelRequestRetrying {
        turn: TurnIndex,
        request_id: RequestId,
        source: RetrySource,
        reason: RetryReason,
        attempt: u32,
        max_attempts: u32,
        delay_ms: DurationMs,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        message: Option<Arc<str>>,
    },
    ModelResponseOpened {
        turn: TurnIndex,
        request_id: RequestId,
        status: HttpStatusCode,
        attempt: u32,
        queue_wait_ms: DurationMs,
        response_headers_ms: DurationMs,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        provider_message_id: Option<ProviderMessageId>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model_id: Option<ModelId>,
    },
    ModelFirstToken {
        turn: TurnIndex,
        request_id: RequestId,
        ttft_ms: DurationMs,
    },
    AssistantMessageBoundary {
        turn: TurnIndex,
        request_id: RequestId,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        phase: Option<AssistantPhase>,
    },
    ModelStreamDelta {
        turn: TurnIndex,
        request_id: RequestId,
        chunk_index: u64,
        delta: ModelStreamDelta,
    },
    ModelRawFrame {
        turn: TurnIndex,
        request_id: RequestId,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        event: Option<Arc<str>>,
        data: Bytes,
        frame_index: u64,
    },
    ModelRequestCompleted {
        turn: TurnIndex,
        request_id: RequestId,
        response_id: ResponseId,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        provider_message_id: Option<ProviderMessageId>,
        model_id: ModelId,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        stop_reason: Option<StopReason>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        stop_sequence: Option<Arc<str>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        stop_message: Option<Arc<str>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        usage: Option<Usage>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        ttft_ms: Option<DurationMs>,
        duration_ms: DurationMs,
    },
    ModelRequestFailed {
        turn: TurnIndex,
        request_id: RequestId,
        error: Box<ModelError>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        partial_usage: Option<Usage>,
        duration_ms: DurationMs,
    },
    ModelRequestCancelled {
        turn: TurnIndex,
        request_id: RequestId,
        reason: CancelReason,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        partial_usage: Option<Usage>,
        duration_ms: DurationMs,
    },
    CompactionStarted {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        turn: Option<TurnIndex>,
        trigger: CompactionTrigger,
        strategy: CompactionKind,
        before_tokens: TokenCount,
    },
    CompactionCompleted {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        turn: Option<TurnIndex>,
        strategy: CompactionKind,
        before_tokens: TokenCount,
        after_tokens: TokenCount,
        compacted_items: u32,
        duration_ms: DurationMs,
    },
    CompactionFailed {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        turn: Option<TurnIndex>,
        strategy: CompactionKind,
        message: Arc<str>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model_error: Option<Box<ModelError>>,
        duration_ms: DurationMs,
    },
    CompactionCancelled {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        turn: Option<TurnIndex>,
        strategy: CompactionKind,
        duration_ms: DurationMs,
    },
    ImageStripped {
        turn: TurnIndex,
        stripped_count: u32,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        stripped_urls: Vec<MediaUrl>,
        reason: ImageStripReason,
    },
    ToolPermissionRequested {
        turn: TurnIndex,
        tool_call_id: ToolCallId,
        tool_name: ToolName,
        ordinal: u32,
        input: ToolInput,
        stage: ApprovalStage,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        summary: Option<Arc<str>>,
    },
    ToolPermissionDecided {
        turn: TurnIndex,
        tool_call_id: ToolCallId,
        tool_name: ToolName,
        ordinal: u32,
        actor: PermissionActor,
        decision: PermissionDecision,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<Arc<str>>,
    },
    ToolApprovalWithdrawn {
        turn: TurnIndex,
        tool_call_id: ToolCallId,
        tool_name: ToolName,
        ordinal: u32,
        reason: TurnInterruptReason,
    },
    ToolCallStarted {
        turn: TurnIndex,
        tool_call_id: ToolCallId,
        tool_name: ToolName,
        ordinal: u32,
        input: ToolInput,
    },
    ToolCallProgress {
        turn: TurnIndex,
        tool_call_id: ToolCallId,
        tool_name: ToolName,
        ordinal: u32,
        progress: ToolProgress,
    },
    ToolCallCompleted {
        turn: TurnIndex,
        tool_call_id: ToolCallId,
        tool_name: ToolName,
        ordinal: u32,
        is_error: bool,
        output: Vec<ToolExecOutput>,
        duration_ms: DurationMs,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        background_task_id: Option<TaskId>,
    },
    ToolCallDenied {
        turn: TurnIndex,
        tool_call_id: ToolCallId,
        tool_name: ToolName,
        ordinal: u32,
        input: ToolInput,
        source: ToolDenialSource,
        reason: Arc<str>,
    },
    ToolCallInterrupted {
        turn: TurnIndex,
        tool_call_id: ToolCallId,
        tool_name: ToolName,
        ordinal: u32,
        reason: ToolInterruptReason,
        output: Vec<ToolExecOutput>,
        duration_ms: DurationMs,
    },
    DynamicToolsActivated {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        turn: Option<TurnIndex>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        activated: Vec<ToolName>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        deactivated: Vec<ToolName>,
    },
    HookFailed {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        turn: Option<TurnIndex>,
        hook_name: HookName,
        hook_point: HookPoint,
        failure: HookFailureKind,
        message: Arc<str>,
    },
}

impl Event {
    #[must_use]
    pub const fn is_persistable(&self) -> bool {
        !matches!(
            self,
            Self::ModelStreamDelta { .. }
                | Self::ModelRawFrame { .. }
                | Self::ToolCallProgress { .. }
        )
    }
}
