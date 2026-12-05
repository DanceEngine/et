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

/// 会话创建来源。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SessionOrigin {
    Created,
    Forked { parent_session_id: SessionId },
}

/// 配置变更生效范围。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConfigScope {
    /// 会话级持久化配置变更。
    Persisted,
    /// 仅当前运行期生效的动态配置更新。
    Runtime,
}

/// 单项配置字段变更记录。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConfigChange {
    pub key: Arc<str>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current: Option<Value>,
}

/// 会话退内存卸载原因。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionEvictReason {
    IdleTimeout,
    MemoryPressure,
    Manual,
}

/// 会话永久关闭原因。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionCloseReason {
    Completed,
    UserClosed,
    HostShutdown,
    FatalError,
}

/// AgentLoop 运行终态。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LoopOutcome {
    Completed,
    MaxTurnsReached,
    Deferred,
    Interrupted,
    Failed,
}

/// Turn 被中断的原因。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TurnInterruptReason {
    UserAbort,
    PermissionRejected,
    PermissionCancelled,
    HookAborted,
    Cancelled,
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

/// 发起重试的层级来源。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RetrySource {
    Transport,
    AgentLoop,
}

/// 触发模型请求重试的结构化原因。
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

/// 模型请求被取消的原因。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CancelReason {
    UserAbort,
    Timeout,
    Superseded,
    SessionClosed,
    Other,
}

/// 触发上下文压缩的动因。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CompactionTrigger {
    ThresholdReached,
    ContextOverflow,
    Manual,
    HookRequested,
    ModelSwitch,
}

/// 上下文压缩实现策略。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CompactionKind {
    Summary,
    NativeResponses,
    NativeAnthropic,
    Truncation,
}

/// 从上下文剥离图片的原因。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ImageStripReason {
    ServerRejectedImage,
    PayloadTooLarge,
}

/// 工具权限审批所处阶段。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalStage {
    AutomatedReview,
    HumanApproval,
}

/// 做出权限裁决的主体。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PermissionActor {
    User,
    Policy,
    Hook,
    Reviewer,
}

/// 工具权限裁决结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PermissionDecision {
    AllowOnce,
    AllowSession,
    AllowAlways,
    Deny,
}

/// 工具增量输出流通道。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OutputStream {
    Stdout,
    Stderr,
    Combined,
}

/// 本地工具执行期增量进度载荷。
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

/// 本地工具执行中途被中断的原因。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolInterruptReason {
    UserAbort,
    Timeout,
    Cancelled,
    ProcessKilled,
}

/// 触发故障的钩子扩展点。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HookPoint {
    SessionStart,
    SessionEnd,
    UserPromptSubmit,
    LoopStart,
    LoopEnd,
    TurnStart,
    TurnEnd,
    TurnInterrupt,
    TurnError,
    BeforeRequest,
    AfterRequest,
    BeforeCompact,
    AfterCompact,
    PreToolUse,
    PermissionRequest,
    PostToolUse,
    PostToolUseFailure,
    ToolCallDeny,
    PostToolBatch,
    BeforeStop,
    StreamEvent,
    ToolsUpdate,
    ConfigChange,
}

/// 钩子执行失败形态。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HookFailureKind {
    Error,
    Panic,
    Timeout,
}

/// Agent 全链路向调用方发出的统一通知与观测事件。
///
/// 所有变体均可 `Clone` 与序列化；流式增量、原始帧与工具进度不落盘（见 [`Event::is_persistable`]）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Event {
    // ── 会话生命周期与配置 ──
    /// 新建或 `Fork` 会话首次提交的权威基点事实。
    SessionInitialized {
        session_id: SessionId,
        origin: SessionOrigin,
        mode: ModeName,
        model_id: ModelId,
        protocol: ApiProtocol,
    },
    /// 会话从持久化或卸载态恢复进入活跃态。
    SessionResumed {
        session_id: SessionId,
        mode: ModeName,
        model_id: ModelId,
    },
    /// 会话级持久化配置或运行期动态配置更新生效。
    SessionConfigChanged {
        scope: ConfigScope,
        changes: Vec<ConfigChange>,
    },
    /// 会话当前运行模式切换完成。
    ModeChanged {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        previous_mode: Option<ModeName>,
        current_mode: ModeName,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<Arc<str>>,
    },
    /// 满足门禁完成退内存卸载。
    SessionEvicted {
        session_id: SessionId,
        reason: SessionEvictReason,
    },
    /// 会话永久关闭或因致命异常终止。
    SessionClosed {
        session_id: SessionId,
        reason: SessionCloseReason,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        message: Option<Arc<str>>,
    },

    // ── AgentLoop 生命周期 ──
    /// 整个 AgentLoop 启动。
    AgentLoopStarted {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        trigger_prompt_id: Option<PromptId>,
        start_turn: TurnIndex,
    },
    /// 整个 AgentLoop 结束，携带终态、完成回合数与累计用量。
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

    // ── Turn 生命周期 ──
    /// 新回合开始。
    TurnStarted { turn: TurnIndex },
    /// 回合正常结束。
    TurnFinished {
        turn: TurnIndex,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        stop_reason: Option<StopReason>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        usage: Option<Usage>,
        duration_ms: DurationMs,
    },
    /// 当前回合被中断。
    TurnInterrupted {
        turn: TurnIndex,
        reason: TurnInterruptReason,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        partial_usage: Option<Usage>,
        duration_ms: DurationMs,
    },
    /// 当前回合因不可恢复错误失败终止。
    TurnFailed {
        turn: TurnIndex,
        error: Box<ModelError>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        partial_usage: Option<Usage>,
        duration_ms: DurationMs,
    },

    // ── Prompt 与上下文输入 ──
    /// 人类用户输入进入上下文。
    PromptAdded {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        turn: Option<TurnIndex>,
        prompt_id: PromptId,
        delivery: Delivery,
        content: Vec<PromptContent>,
    },
    /// 引擎或钩子注入的合成提示进入上下文（非用户输入）。
    PromptInjected {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        turn: Option<TurnIndex>,
        prompt_id: PromptId,
        reason: SyntheticReason,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tag: Option<InjectionTag>,
        content: Vec<PromptContent>,
    },
    /// 协作 Agent 消息实际进入上下文窗口（只记录消费事实）。
    AgentMessageAdded {
        turn: TurnIndex,
        message_id: MessageId,
        sender: SessionId,
        starts_task: bool,
        prompt_id: PromptId,
        content: Vec<PromptContent>,
    },

    // ── 模型请求与流式输出 ──
    /// 向 LLM API 提交请求的起始事件。
    ModelRequestStarted {
        turn: TurnIndex,
        request_id: RequestId,
        model_id: ModelId,
        protocol: ApiProtocol,
        attempt: u32,
    },
    /// 模型请求排定重试（涵盖传输层重试与语义层重试）。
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
    /// 收到 HTTP 2xx 响应头、响应流建立。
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
    /// 收到首个实质内容或推理 token（每请求至多一次，标记 TTFT）。
    ModelFirstToken {
        turn: TurnIndex,
        request_id: RequestId,
        ttft_ms: DurationMs,
    },
    /// 同一响应中每条原生助手消息的边界；用量仍属于整个响应。
    AssistantMessageBoundary {
        turn: TurnIndex,
        request_id: RequestId,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        phase: Option<AssistantPhase>,
    },
    /// 模型流式输出增量帧（不落盘）。
    ModelStreamDelta {
        turn: TurnIndex,
        request_id: RequestId,
        chunk_index: u64,
        delta: ModelStreamDelta,
    },
    /// 原始提供方流帧（UI 调试用，不落盘）。
    ModelRawFrame {
        turn: TurnIndex,
        request_id: RequestId,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        event: Option<Arc<str>>,
        data: Bytes,
        frame_index: u64,
    },
    /// 单次 LLM API 请求正常完成。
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
    /// 单次 LLM API 请求失败结束。
    ModelRequestFailed {
        turn: TurnIndex,
        request_id: RequestId,
        error: Box<ModelError>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        partial_usage: Option<Usage>,
        duration_ms: DurationMs,
    },
    /// 单次 LLM API 请求中途取消结束。
    ModelRequestCancelled {
        turn: TurnIndex,
        request_id: RequestId,
        reason: CancelReason,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        partial_usage: Option<Usage>,
        duration_ms: DurationMs,
    },

    // ── 上下文压缩与图片清理 ──
    /// 上下文压缩开始。
    CompactionStarted {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        turn: Option<TurnIndex>,
        trigger: CompactionTrigger,
        strategy: CompactionKind,
        before_tokens: TokenCount,
    },
    /// 上下文压缩成功完成。
    CompactionCompleted {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        turn: Option<TurnIndex>,
        strategy: CompactionKind,
        before_tokens: TokenCount,
        after_tokens: TokenCount,
        compacted_items: u32,
        duration_ms: DurationMs,
    },
    /// 单次上下文压缩失败。
    CompactionFailed {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        turn: Option<TurnIndex>,
        strategy: CompactionKind,
        message: Arc<str>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model_error: Option<Box<ModelError>>,
        duration_ms: DurationMs,
    },
    /// 上下文压缩中途取消。
    CompactionCancelled {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        turn: Option<TurnIndex>,
        strategy: CompactionKind,
        duration_ms: DurationMs,
    },
    /// 服务端拒收或超限的图片已在 `Context` 中替换为占位文本。
    ImageStripped {
        turn: TurnIndex,
        stripped_count: u32,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        stripped_urls: Vec<MediaUrl>,
        reason: ImageStripReason,
    },

    // ── 工具审批、执行与动态工具集 ──
    /// 工具调用进入自动评审或人工权限审批等待。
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
    /// 工具权限裁决完成。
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
    /// 中断撤销等待中的人工审批。
    ToolApprovalWithdrawn {
        turn: TurnIndex,
        tool_call_id: ToolCallId,
        tool_name: ToolName,
        ordinal: u32,
        reason: TurnInterruptReason,
    },
    /// 本地工具开始执行（被拒工具发 `ToolCallDenied`，不走此事件）。
    ToolCallStarted {
        turn: TurnIndex,
        tool_call_id: ToolCallId,
        tool_name: ToolName,
        ordinal: u32,
        input: ToolInput,
    },
    /// 本地工具执行期增量进度（不落盘）。
    ToolCallProgress {
        turn: TurnIndex,
        tool_call_id: ToolCallId,
        tool_name: ToolName,
        ordinal: u32,
        progress: ToolProgress,
    },
    /// 本地工具调用结算完成。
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
    /// 工具被钩子阻止、权限拒绝或审批取消，未进入执行阶段。
    ToolCallDenied {
        turn: TurnIndex,
        tool_call_id: ToolCallId,
        tool_name: ToolName,
        ordinal: u32,
        input: ToolInput,
        source: ToolDenialSource,
        reason: Arc<str>,
    },
    /// 执行器没有真实结果；输出文本仍用于模型配对，不声称完成或成功。
    ToolCallInterrupted {
        turn: TurnIndex,
        tool_call_id: ToolCallId,
        tool_name: ToolName,
        ordinal: u32,
        reason: ToolInterruptReason,
        output: Vec<ToolExecOutput>,
        duration_ms: DurationMs,
    },
    /// 动态工具在当前会话被检索激活或停用。
    DynamicToolsActivated {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        turn: Option<TurnIndex>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        activated: Vec<ToolName>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        deactivated: Vec<ToolName>,
    },

    // ── 钩子故障诊断 ──
    /// 钩子返回错误、发生 panic 或执行超时。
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
    /// 是否属于需落盘持久化的权威事件（流式增量、原始调试帧与工具进度不落盘）。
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
