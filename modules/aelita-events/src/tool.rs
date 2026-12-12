//! 本地工具的审批、实际执行和结果写回。并发执行按请求和批内序号关联。

use std::sync::Arc;

pub use aelita_permission::{ApprovedBy, Decision, Denial, ToolPermissionError};
use aelita_types::basic_types::{ToolExecOutput, ToolUse};
use aelita_types::context::ToolResultItem;
use aelita_types::id::{DurationMs, RequestId, TaskId, ToolName, TurnIndex};

use crate::event::TurnInterruptReason;

/// 同一轮重采样可能重新分配序号，旧请求的执行结果仍归原请求。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ToolPosition {
    pub turn: TurnIndex,
    pub request_id: RequestId,
    pub order: usize,
}

/// 建立模型调用 ID 和本地执行序号的对应关系，记录前置 Hook 处理后的实际参数。
#[derive(Debug)]
pub struct ToolCall {
    pub position: ToolPosition,
    pub call: ToolUse,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApprovalStage {
    AutomatedReview,
    HumanApproval,
}

#[derive(Debug)]
pub struct ToolPermissionRequested {
    pub position: ToolPosition,
    pub stage: ApprovalStage,
    pub summary: Option<Arc<str>>,
}

/// 放行依据、拒绝来源和是否终止本轮由权限裁决给出。审批通道或检查故障走 Err。
#[derive(Debug)]
pub struct ToolPermissionDecided {
    pub position: ToolPosition,
    pub outcome: Result<Decision, ToolPermissionError>,
}

#[derive(Debug)]
pub struct ToolApprovalWithdrawn {
    pub position: ToolPosition,
    pub stage: ApprovalStage,
    pub reason: TurnInterruptReason,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutputStream {
    Stdout,
    Stderr,
    Combined,
}

#[derive(Debug)]
pub struct OutputChunk {
    pub stream: OutputStream,
    pub chunk: Arc<str>,
}

#[derive(Debug)]
pub struct ToolStatus {
    pub message: String,
    pub percent: Option<u8>,
}

#[derive(Debug)]
pub enum ToolProgress {
    OutputChunk(OutputChunk),
    Status(ToolStatus),
    Backgrounded(TaskId),
}

#[derive(Debug)]
pub struct ToolCallProgress {
    pub position: ToolPosition,
    pub progress: ToolProgress,
}

/// 执行器完成时可展示实际输出。后置 Hook 仍可能改写结果，失败的采样也可能丢弃它。
#[derive(Debug)]
pub struct ToolCallCompleted {
    pub position: ToolPosition,
    pub result: ToolResultItem,
    pub duration_ms: DurationMs,
    pub background_task_id: Option<TaskId>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolInterruptReason {
    UserAbort,
    Timeout,
    Cancelled,
    ProcessKilled,
}

#[derive(Debug)]
pub struct ToolCallInterrupted {
    pub position: ToolPosition,
    pub reason: ToolInterruptReason,
    pub partial_output: Vec<ToolExecOutput>,
    pub duration_ms: DurationMs,
}

/// 常规写回只需确认位置。结果发生替换或首次写入拒绝结果时才携带新内容。
#[derive(Debug)]
pub struct ToolResultCommitted {
    pub position: ToolPosition,
    pub replacement: Option<ToolResultItem>,
}

/// 跨重启挂起的记录以原轮次和 ToolCallId 恢复，宿主可直接展示待处理的调用。
#[derive(Debug)]
pub struct DeferredCall {
    pub turn: TurnIndex,
    pub order: usize,
    pub call: ToolUse,
    pub reason: Option<String>,
}

#[derive(Debug)]
pub struct DeferredResolved {
    pub turn: TurnIndex,
    pub result: ToolResultItem,
}

#[derive(Debug)]
pub struct DynamicToolsChanged {
    pub turn: Option<TurnIndex>,
    pub revision: u64,
    pub activated: Vec<ToolName>,
    pub deactivated: Vec<ToolName>,
}
