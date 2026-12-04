//! Aelita 单所有权零锁 Hook 核心契约与最小组合链门面。

#![deny(clippy::indexing_slicing)]

pub mod chain;
pub mod constants;
pub mod error;
pub mod hook;
pub mod lifecycle;
pub mod merge;
pub mod model;
pub mod sanitize;
pub mod stop_guard;
pub mod system;
pub mod tool;
pub mod types;

pub use chain::HookChain;
pub use constants::{
    DEFAULT_HOOK_TIMEOUT_MS, DEFAULT_INTERACTIVE_GATE_TIMEOUT_MS, DEFAULT_MAX_STOP_CONTINUATIONS,
    DEFAULT_SHORT_LIFECYCLE_TIMEOUT_MS, MAX_HOOK_DENIAL_REASON_BYTES,
    MAX_HOOK_OUTPUT_REPLACEMENT_BYTES, MAX_SHORT_LIFECYCLE_TIMEOUT_MS,
};
pub use error::{HookError, HookErrorSeverity};
pub use hook::{AgentLoopHook, HookFuture, NoopAgentLoopHook};
pub use lifecycle::{
    LoopEndContext, LoopStartContext, SessionEndContext, SessionStartAction, SessionStartContext,
    SessionStartHookOutcome, SessionStartSource, StopHookAction, StopHookContext, StopHookOutcome,
    SubagentStartAction, SubagentStartContext, SubagentStartHookOutcome, SubagentStopContext,
    TurnEndAction, TurnEndContext, TurnEndHookOutcome, TurnErrorContext, TurnErrorHookAction,
    TurnInterruptContext, TurnStartAction, TurnStartContext, TurnStartHookOutcome,
    UserPromptSubmitAction, UserPromptSubmitContext, UserPromptSubmitHookOutcome,
};
pub use model::{
    AfterRequestContext, AfterRequestHookOutcome, BeforeRequestAction, BeforeRequestContext,
    BeforeRequestHookOutcome, ModelRequestKind, ModelRequestStatus, PostCompactContext,
    PreCompactAction, PreCompactContext, PreCompactHookOutcome, StreamEventContext,
};
pub use sanitize::{
    cap_denial_reason, replacement_output_bytes, truncate_utf8_bytes, validate_entry_config,
    validate_entry_config_for_point, validate_post_tool_replacement,
};
pub use stop_guard::{StopGuard, TurnEndClaim};
pub use system::{
    ConfigChangeAction, ConfigChangeContext, ConfigChangeHookOutcome, ConfigSource,
    NotificationContext, NotificationKind,
};
pub use tool::{
    BatchToolSummary, PermissionRequestDecision, PermissionRequestHookContext,
    PermissionRequestHookOutcome, PostToolBatchAction, PostToolBatchContext,
    PostToolBatchHookOutcome, PostToolUseContext, PostToolUseDecision, PostToolUseFailureContext,
    PostToolUseHookOutcome, PreToolUseAction, PreToolUseContext, PreToolUseHookOutcome,
    ToolCallDenyContext, ToolCallDenyHookOutcome, ToolsUpdateAction, ToolsUpdateContext,
    ToolsUpdateHookOutcome,
};
pub use types::{
    ContextHookOutcome, CoreHookPoint, HookContextInjection, HookEntryConfig, HookFailurePolicy,
    HookFailureRecord, HookHealth, HookPointSet, HookScope, LoopStateSnapshot, ObserveHookOutcome,
    RequestEphemeralInjection, SubagentContext, TurnStateSnapshot,
};
