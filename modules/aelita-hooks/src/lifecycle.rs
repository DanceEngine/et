//! Session、Prompt、Loop、Turn、Stop 与 Subagent 生命周期上下文和决策类型。

use std::sync::Arc;

use aelita_events::{ModelError, SessionCloseReason, SessionOrigin, TurnInterruptReason};
use aelita_tools::ServiceMap;
use aelita_types::context::Context;
use aelita_types::id::{DurationMs, ModeName, ModelId, PromptId, SessionId, TurnIndex};
use aelita_types::prompt::Prompt;
use aelita_types::protocol::{ApiProtocol, Usage};
use serde::{Deserialize, Serialize};
use smallvec::SmallVec;

use crate::types::{
    HookContextInjection, LoopStateSnapshot, SubagentContext, TurnStateSnapshot,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionStartSource {
    Startup,
    Resume,
    Clear,
    Compact,
    Fork,
}

#[derive(Debug, Clone, Copy)]
pub struct SessionStartContext<'a> {
    pub session_id: SessionId,
    pub origin: SessionOrigin,
    pub source: SessionStartSource,
    pub mode: &'a ModeName,
    pub model_id: &'a ModelId,
    pub protocol: ApiProtocol,
    pub subagent: Option<SubagentContext<'a>>,
    pub services: &'a ServiceMap,
}

#[derive(Debug, Default)]
pub enum SessionStartAction {
    #[default]
    Proceed,
    Abort { reason: Arc<str> },
}

#[derive(Debug, Default)]
pub struct SessionStartHookOutcome {
    pub action: SessionStartAction,
    pub additional_context: SmallVec<[HookContextInjection; 1]>,
    pub initial_prompt: Option<Prompt>,
    pub system_message: Option<Arc<str>>,
}

#[derive(Debug, Clone, Copy)]
pub struct SessionEndContext<'a> {
    pub session_id: SessionId,
    pub reason: SessionCloseReason,
    pub message: Option<&'a str>,
    pub services: &'a ServiceMap,
}

#[derive(Debug, Clone, Copy)]
pub struct UserPromptSubmitContext<'a> {
    pub session_id: SessionId,
    pub turn: Option<TurnIndex>,
    pub prompt: &'a Prompt,
    pub context: &'a Context,
    pub subagent: Option<SubagentContext<'a>>,
    pub services: &'a ServiceMap,
}

#[derive(Debug, Default)]
pub enum UserPromptSubmitAction {
    #[default]
    Proceed,
    Block { reason: Arc<str> },
    Abort { reason: Arc<str> },
}

#[derive(Debug, Default)]
pub struct UserPromptSubmitHookOutcome {
    pub action: UserPromptSubmitAction,
    pub additional_context: SmallVec<[HookContextInjection; 1]>,
    pub system_message: Option<Arc<str>>,
}

#[derive(Debug, Clone, Copy)]
pub struct LoopStartContext<'a> {
    pub session_id: SessionId,
    pub trigger_prompt_id: Option<PromptId>,
    pub start_turn: TurnIndex,
    pub model_id: &'a ModelId,
    pub protocol: ApiProtocol,
    pub context: &'a Context,
    pub subagent: Option<SubagentContext<'a>>,
    pub services: &'a ServiceMap,
}

#[derive(Debug, Clone, Copy)]
pub struct LoopEndContext<'a> {
    pub session_id: SessionId,
    pub state: LoopStateSnapshot<'a>,
    pub context: &'a Context,
    pub error: Option<&'a ModelError>,
    pub message: Option<&'a str>,
    pub subagent: Option<SubagentContext<'a>>,
    pub services: &'a ServiceMap,
}

#[derive(Debug, Clone, Copy)]
pub struct TurnStartContext<'a> {
    pub session_id: SessionId,
    pub turn: TurnIndex,
    pub model_id: &'a ModelId,
    pub protocol: ApiProtocol,
    pub context: &'a Context,
    pub pending_prompts: &'a [Prompt],
    pub subagent: Option<SubagentContext<'a>>,
    pub services: &'a ServiceMap,
}

#[derive(Debug, Default)]
pub enum TurnStartAction {
    #[default]
    Proceed,
    Abort { reason: Arc<str> },
}

#[derive(Debug, Default)]
pub struct TurnStartHookOutcome {
    pub action: TurnStartAction,
    pub additional_context: SmallVec<[HookContextInjection; 1]>,
    pub system_message: Option<Arc<str>>,
}

#[derive(Debug, Clone, Copy)]
pub struct TurnEndContext<'a> {
    pub session_id: SessionId,
    pub turn_state: TurnStateSnapshot<'a>,
    pub loop_state: LoopStateSnapshot<'a>,
    pub context: &'a Context,
    pub subagent: Option<SubagentContext<'a>>,
    pub services: &'a ServiceMap,
}

#[derive(Debug, Default)]
pub enum TurnEndAction {
    #[default]
    Proceed,
    AbortLoop { reason: Arc<str> },
}

#[derive(Debug, Default)]
pub struct TurnEndHookOutcome {
    pub action: TurnEndAction,
    pub followup_injections: SmallVec<[HookContextInjection; 1]>,
    pub system_message: Option<Arc<str>>,
}

#[derive(Debug, Clone, Copy)]
pub struct TurnInterruptContext<'a> {
    pub session_id: SessionId,
    pub turn: TurnIndex,
    pub reason: TurnInterruptReason,
    pub partial_usage: Option<&'a Usage>,
    pub duration_ms: DurationMs,
    pub subagent: Option<SubagentContext<'a>>,
    pub services: &'a ServiceMap,
}

#[derive(Debug, Clone, Copy)]
pub struct TurnErrorContext<'a> {
    pub session_id: SessionId,
    pub turn: TurnIndex,
    pub context: &'a Context,
    pub error: &'a ModelError,
    pub partial_usage: Option<&'a Usage>,
    pub duration_ms: DurationMs,
    pub subagent: Option<SubagentContext<'a>>,
    pub services: &'a ServiceMap,
}

#[derive(Debug, Default)]
pub enum TurnErrorHookAction {
    #[default]
    Pass,
    Retry { delay_ms: Option<DurationMs> },
    CompactAndRetry,
    Abort { reason: Arc<str> },
}

#[derive(Debug, Clone, Copy)]
pub struct StopHookContext<'a> {
    pub session_id: SessionId,
    pub turn_state: TurnStateSnapshot<'a>,
    pub loop_state: LoopStateSnapshot<'a>,
    pub context: &'a Context,
    pub stop_hook_active: bool,
    pub continuation_count: u32,
    pub max_continuations: u32,
    pub last_assistant_text: Option<&'a str>,
    pub services: &'a ServiceMap,
}

/// 停止门禁决策（优先级恒为 `ForceStop > Continue > Allow`）。
#[derive(Debug, Default)]
pub enum StopHookAction {
    #[default]
    Allow,
    Continue { feedback: Arc<str> },
    ForceStop { reason: Arc<str> },
}

#[derive(Debug, Default)]
pub struct StopHookOutcome {
    pub action: StopHookAction,
    pub additional_context: SmallVec<[HookContextInjection; 1]>,
    pub system_message: Option<Arc<str>>,
}

#[derive(Debug, Clone, Copy)]
pub struct SubagentStartContext<'a> {
    pub parent_session_id: SessionId,
    pub agent_session_id: SessionId,
    pub agent_type: &'a str,
    pub mode: &'a ModeName,
    pub model_id: &'a ModelId,
    pub services: &'a ServiceMap,
}

#[derive(Debug, Default)]
pub enum SubagentStartAction {
    #[default]
    Proceed,
    Deny { reason: Arc<str> },
}

#[derive(Debug, Default)]
pub struct SubagentStartHookOutcome {
    pub action: SubagentStartAction,
    pub additional_context: SmallVec<[HookContextInjection; 1]>,
    pub system_message: Option<Arc<str>>,
}

#[derive(Debug, Clone, Copy)]
pub struct SubagentStopContext<'a> {
    pub parent_session_id: SessionId,
    pub agent_session_id: SessionId,
    pub agent_type: &'a str,
    pub turn_state: TurnStateSnapshot<'a>,
    pub loop_state: LoopStateSnapshot<'a>,
    pub context: &'a Context,
    pub stop_hook_active: bool,
    pub continuation_count: u32,
    pub max_continuations: u32,
    pub last_assistant_text: Option<&'a str>,
    pub services: &'a ServiceMap,
}
