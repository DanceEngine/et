//! Aelita `Hook` 各拦截点的只读借用参数结构体。
//!
//! 所有涉及会话历史的拦截点均仅传入只读 `&Context`，在编译期禁止 Hook 改写历史前缀。

use std::error::Error as StdError;

use aelita_types::basic_types::{ToolDenialSource, ToolExecOutput, ToolInput};
use aelita_types::context::Context;
use aelita_types::id::{
    CompactionSummaryText, DurationMs, ModeName, ModelId, SessionId, TokenCount, ToolCallId,
    ToolName, TurnIndex,
};
use aelita_types::prompt::Prompt;
use aelita_types::protocol::{ApiProtocol, StopReason, Usage};

use crate::action::{
    ConfigChangeEntry, ConfigChangeSource, SessionCloseReason, SessionStartSource,
};

// ── 会话生命周期参数 ─────────────────────────────────────────────────────────

/// `on_session_start` 只读参数。
#[derive(Debug, Clone, Copy)]
pub struct SessionStartParams<'a> {
    pub session_id: SessionId,
    pub source: SessionStartSource,
    pub mode: &'a ModeName,
    pub model_id: &'a ModelId,
    pub protocol: ApiProtocol,
    pub context: &'a Context,
}

/// `on_session_end` 只读参数。
#[derive(Debug, Clone, Copy)]
pub struct SessionEndParams<'a> {
    pub session_id: SessionId,
    pub reason: SessionCloseReason,
    pub message: Option<&'a str>,
    pub total_usage: Usage,
    pub context: &'a Context,
}

/// `on_mode_change` 只读参数。
#[derive(Debug, Clone, Copy)]
pub struct ModeChangeParams<'a> {
    pub session_id: SessionId,
    pub previous_mode: &'a ModeName,
    pub next_mode: &'a ModeName,
    pub reason: Option<&'a str>,
    pub context: &'a Context,
}

/// `on_config_change` 只读参数。
#[derive(Debug, Clone, Copy)]
pub struct ConfigChangeParams<'a> {
    pub session_id: SessionId,
    pub turn: Option<TurnIndex>,
    pub source: ConfigChangeSource,
    pub changes: &'a [ConfigChangeEntry<'a>],
}

/// `on_tools_update` 只读参数。
#[derive(Debug, Clone, Copy)]
pub struct ToolsUpdateParams<'a> {
    pub session_id: SessionId,
    pub turn: Option<TurnIndex>,
    pub revision: u64,
    pub activated: &'a [ToolName],
    pub deactivated: &'a [ToolName],
}

// ── 循环、提示词与回合生命周期参数 ───────────────────────────────────────────

/// `on_loop_start` 只读参数。
#[derive(Debug, Clone, Copy)]
pub struct LoopStartParams<'a> {
    pub session_id: SessionId,
    pub start_turn: TurnIndex,
    pub model_id: &'a ModelId,
    pub protocol: ApiProtocol,
    pub context: &'a Context,
}

/// `on_loop_end` 只读参数。
#[derive(Debug, Clone, Copy)]
pub struct LoopEndParams<'a> {
    pub session_id: SessionId,
    pub turn_count: u32,
    pub total_usage: Usage,
    pub context_compacted: bool,
    pub duration_ms: DurationMs,
    pub error: Option<&'a (dyn StdError + Send + Sync + 'static)>,
    pub context: &'a Context,
}

/// `on_prompt_submit` 只读参数。
#[derive(Debug, Clone, Copy)]
pub struct PromptSubmitParams<'a> {
    pub session_id: SessionId,
    pub turn: Option<TurnIndex>,
    pub prompt: &'a Prompt,
    pub context: &'a Context,
}

/// `on_turn_start` 只读参数。
#[derive(Debug, Clone, Copy)]
pub struct TurnStartParams<'a> {
    pub session_id: SessionId,
    pub turn: TurnIndex,
    pub model_id: &'a ModelId,
    pub protocol: ApiProtocol,
    pub context: &'a Context,
}

/// `on_turn_end` 只读参数。
#[derive(Debug, Clone, Copy)]
pub struct TurnEndParams<'a> {
    pub session_id: SessionId,
    pub turn: TurnIndex,
    pub turn_usage: Usage,
    pub total_usage: Usage,
    pub has_tool_use: bool,
    pub context_compacted: bool,
    pub stop_reason: Option<StopReason>,
    pub duration_ms: DurationMs,
    pub context: &'a Context,
}

/// `on_turn_error` 只读参数。
#[derive(Debug, Clone, Copy)]
pub struct TurnErrorParams<'a> {
    pub session_id: SessionId,
    pub turn: TurnIndex,
    pub error: &'a (dyn StdError + Send + Sync + 'static),
    pub partial_usage: Option<Usage>,
    pub duration_ms: DurationMs,
    pub context: &'a Context,
}

// ── 压缩与工具生命周期参数 ───────────────────────────────────────────────────

/// `before_compact` 只读参数。
#[derive(Debug, Clone, Copy)]
pub struct BeforeCompactParams<'a> {
    pub session_id: SessionId,
    pub turn: Option<TurnIndex>,
    pub tokens_before: TokenCount,
    pub custom_instructions: Option<&'a str>,
    pub context: &'a Context,
}

/// `after_compact` 只读参数。
#[derive(Debug, Clone, Copy)]
pub struct AfterCompactParams<'a> {
    pub session_id: SessionId,
    pub turn: Option<TurnIndex>,
    pub tokens_before: TokenCount,
    pub tokens_after: TokenCount,
    pub compacted_items: u32,
    pub summary: Option<&'a CompactionSummaryText>,
    pub context: &'a Context,
}

/// `on_pre_tool_use` 只读参数。
#[derive(Debug, Clone, Copy)]
pub struct PreToolParams<'a> {
    pub session_id: SessionId,
    pub turn: TurnIndex,
    pub tool_call_id: &'a ToolCallId,
    pub tool_name: &'a ToolName,
    pub input: &'a ToolInput,
    pub raw_arguments: Option<&'a str>,
    pub context: &'a Context,
}

/// `on_post_tool_use` 只读参数。
#[derive(Debug, Clone, Copy)]
pub struct PostToolParams<'a> {
    pub session_id: SessionId,
    pub turn: TurnIndex,
    pub tool_call_id: &'a ToolCallId,
    pub tool_name: &'a ToolName,
    pub input: &'a ToolInput,
    pub output: &'a [ToolExecOutput],
    pub is_error: bool,
    pub duration_ms: DurationMs,
    pub context: &'a Context,
}

/// `on_tool_denied` 只读参数。
#[derive(Debug, Clone, Copy)]
pub struct ToolDeniedParams<'a> {
    pub session_id: SessionId,
    pub turn: TurnIndex,
    pub tool_call_id: &'a ToolCallId,
    pub tool_name: &'a ToolName,
    pub input: &'a ToolInput,
    pub source: ToolDenialSource,
    pub reason: Option<&'a str>,
}
