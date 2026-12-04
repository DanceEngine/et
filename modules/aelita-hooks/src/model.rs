//! 上下文压缩、模型请求与流式增量 Hook 上下文和决策类型。

use std::sync::Arc;

use aelita_events::{CompactionKind, CompactionTrigger, ModelError};
use aelita_tools::ServiceMap;
use aelita_types::context::Context;
use aelita_types::id::{DurationMs, ModelId, RequestId, ResponseId, SessionId, TokenCount, TurnIndex};
use aelita_types::protocol::{ApiProtocol, ModelStreamDelta, StopReason, Usage};
use serde::{Deserialize, Serialize};
use smallvec::SmallVec;

use crate::types::{RequestEphemeralInjection, SubagentContext};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelRequestKind {
    PrimarySampling,
    RetrySampling,
    ForegroundCompaction,
    BackgroundCompaction,
    SidecarReview,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelRequestStatus {
    Completed,
    Failed,
    Cancelled,
}

#[derive(Debug, Clone, Copy)]
pub struct PreCompactContext<'a> {
    pub session_id: SessionId,
    pub turn: Option<TurnIndex>,
    pub trigger: CompactionTrigger,
    pub strategy: CompactionKind,
    pub before_tokens: TokenCount,
    pub custom_instructions: Option<&'a str>,
    pub context: &'a Context,
    pub subagent: Option<SubagentContext<'a>>,
    pub services: &'a ServiceMap,
}

#[derive(Debug, Default)]
pub enum PreCompactAction {
    #[default]
    Proceed,
    ProceedWithInstructions { instructions: Arc<str> },
    Skip { reason: Arc<str> },
    Abort { reason: Arc<str> },
}

#[derive(Debug, Default)]
pub struct PreCompactHookOutcome {
    pub action: PreCompactAction,
    pub system_message: Option<Arc<str>>,
}

#[derive(Debug, Clone, Copy)]
pub struct PostCompactContext<'a> {
    pub session_id: SessionId,
    pub turn: Option<TurnIndex>,
    pub trigger: CompactionTrigger,
    pub strategy: CompactionKind,
    pub before_tokens: TokenCount,
    pub after_tokens: TokenCount,
    pub compacted_items: u32,
    pub duration_ms: DurationMs,
    pub summary: Option<&'a str>,
    pub context: &'a Context,
    pub subagent: Option<SubagentContext<'a>>,
    pub services: &'a ServiceMap,
}

#[derive(Debug, Clone, Copy)]
pub struct BeforeRequestContext<'a> {
    pub session_id: SessionId,
    pub turn: TurnIndex,
    pub request_id: RequestId,
    pub kind: ModelRequestKind,
    pub model_id: &'a ModelId,
    pub protocol: ApiProtocol,
    pub attempt: u32,
    pub context: &'a Context,
    pub subagent: Option<SubagentContext<'a>>,
    pub services: &'a ServiceMap,
}

#[derive(Debug, Default)]
pub enum BeforeRequestAction {
    #[default]
    Proceed,
    Abort { reason: Arc<str> },
}

#[derive(Debug, Default)]
pub struct BeforeRequestHookOutcome {
    pub action: BeforeRequestAction,
    pub ephemeral_injections: SmallVec<[RequestEphemeralInjection; 1]>,
    pub system_message: Option<Arc<str>>,
}

#[derive(Debug, Clone, Copy)]
pub struct AfterRequestContext<'a> {
    pub session_id: SessionId,
    pub turn: TurnIndex,
    pub request_id: RequestId,
    pub kind: ModelRequestKind,
    pub status: ModelRequestStatus,
    pub response_id: Option<ResponseId>,
    pub model_id: &'a ModelId,
    pub protocol: ApiProtocol,
    pub attempt: u32,
    pub stop_reason: Option<StopReason>,
    pub usage: Option<&'a Usage>,
    pub error: Option<&'a ModelError>,
    pub duration_ms: DurationMs,
    pub subagent: Option<SubagentContext<'a>>,
    pub services: &'a ServiceMap,
}

#[derive(Debug, Default)]
pub struct AfterRequestHookOutcome {
    pub extra_budget_units: Option<f64>,
    pub system_message: Option<Arc<str>>,
}

#[derive(Debug, Clone, Copy)]
pub struct StreamEventContext<'a> {
    pub session_id: SessionId,
    pub turn: TurnIndex,
    pub request_id: RequestId,
    pub chunk_index: u64,
    pub delta: &'a ModelStreamDelta,
    pub subagent: Option<SubagentContext<'a>>,
}
