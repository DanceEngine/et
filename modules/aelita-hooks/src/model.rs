//! 上下文压缩、模型请求与流式增量 Hook 上下文和决策类型。

use std::sync::Arc;

use aelita_events::{CompactionKind, CompactionTrigger, ModelError};
use aelita_tools::ServiceMap;
use aelita_types::context::Context;
use aelita_types::id::{
    DurationMs, ModelId, RequestId, ResponseId, SessionId, TokenCount, TurnIndex,
};
use aelita_types::protocol::{ApiProtocol, ModelStreamDelta, StopReason, Usage};
use serde::{Deserialize, Serialize};

use crate::types::SubagentContext;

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

macro_rules! compact_ctx {
    ($( $name:ident < $lt:lifetime > { $( $f:ident : $ty:ty ),* $(,)? } );* $(;)?) => {
        $(
            #[derive(Debug, Clone, Copy)]
            pub struct $name<$lt> {
                pub session_id: SessionId, pub turn: Option<TurnIndex>, pub trigger: CompactionTrigger,
                pub strategy: CompactionKind, pub before_tokens: TokenCount, pub context: &$lt Context,
                pub subagent: Option<SubagentContext<$lt>>, pub services: &$lt ServiceMap,
                $( pub $f: $ty, )*
            }
        )*
    };
}
compact_ctx! {
    PreCompactContext<'a> { custom_instructions: Option<&'a str> };
    PostCompactContext<'a> { after_tokens: TokenCount, compacted_items: u32, duration_ms: DurationMs, summary: Option<&'a str> };
}

#[derive(Debug, Default)]
pub enum PreCompactAction {
    #[default]
    Proceed,
    ProceedWithInstructions {
        instructions: Arc<str>,
    },
    Skip {
        reason: Arc<str>,
    },
    Abort {
        reason: Arc<str>,
    },
}
#[derive(Debug, Default)]
pub struct PreCompactHookOutcome {
    pub action: PreCompactAction,
    pub system_message: Option<Arc<str>>,
}

macro_rules! request_ctx {
    ($( $name:ident < $lt:lifetime > { $( $f:ident : $ty:ty ),* $(,)? } );* $(;)?) => {
        $(
            #[derive(Debug, Clone, Copy)]
            pub struct $name<$lt> {
                pub session_id: SessionId, pub turn: TurnIndex, pub request_id: RequestId,
                pub kind: ModelRequestKind, pub model_id: &$lt ModelId, pub protocol: ApiProtocol,
                pub attempt: u32, pub subagent: Option<SubagentContext<$lt>>, pub services: &$lt ServiceMap,
                $( pub $f: $ty, )*
            }
        )*
    };
}
request_ctx! {
    BeforeRequestContext<'a> { context: &'a Context };
    AfterRequestContext<'a> {
        status: ModelRequestStatus, response_id: Option<ResponseId>, stop_reason: Option<StopReason>,
        usage: Option<&'a Usage>, error: Option<&'a ModelError>, duration_ms: DurationMs,
    };
}

#[derive(Debug, Default)]
pub enum BeforeRequestAction {
    #[default]
    Proceed,
    Abort {
        reason: Arc<str>,
    },
}
#[derive(Debug, Default)]
pub struct BeforeRequestHookOutcome {
    pub action: BeforeRequestAction,
    pub system_message: Option<Arc<str>>,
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
