//! Aelita 统一 Hook 边界契约与强类型模型门面。

pub mod constants;
pub mod error;
pub mod hook;
pub mod lifecycle;
pub mod model;
pub mod system;
pub mod tool;
pub mod types;

pub use constants::{
    DEFAULT_HOOK_SPILL_TOKENS, DEFAULT_HOOK_TIMEOUT_MS, DEFAULT_INTERACTIVE_GATE_TIMEOUT_MS,
    DEFAULT_MAX_STOP_CONTINUATIONS, DEFAULT_SHORT_LIFECYCLE_TIMEOUT_MS, MAX_CONCURRENT_ASYNC_HOOKS,
    MAX_EXTENSION_HOOKS_PER_SESSION, MAX_HOOK_CONTEXT_INJECTION_CHARS, MAX_HOOK_DENIAL_REASON_BYTES,
    MAX_HOOK_MATCHER_CHARS, MAX_HOOK_OUTPUT_REPLACEMENT_BYTES, MAX_HOOK_STDIN_BYTES,
    MAX_HOOK_STDIO_BYTES, MAX_MCP_HOOK_SPILL_TOKENS, MAX_SHORT_LIFECYCLE_TIMEOUT_MS,
};
pub use error::{HookError, HookErrorSeverity};
pub use hook::{AgentLoopHook, NoopAgentLoopHook};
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
    ContextHookOutcome, CoreHookPoint, HookContextInjection, HookExecutionMode, HookFailurePolicy,
    HookHealth, HookMetadata, HookProvenance, HookScope, HookTrustStatus, LoopStateSnapshot,
    ObserveHookOutcome, RequestEphemeralInjection, SubagentContext, TurnStateSnapshot,
};
