//! Aelita 零锁流式工具执行器、Hook/Permission 门控流水线、截断落盘与全路径 1:1 配对运行时。

pub mod executor;
pub mod hooks;
pub mod pairing;
pub mod permission;
pub mod runtime;
pub mod truncation;

pub use executor::{
    DEFAULT_CANCEL_GRACE, DEFAULT_MAX_CONCURRENCY, DEFAULT_TOOL_TIMEOUT, DefaultTurnToolExecutor,
    OutputOrder, ToolExecutorConfig,
};
pub use hooks::{
    MAX_HOOK_OUTPUT_REPLACEMENT_CHARS, NoopToolHooks, ToolDenyNotice, ToolHookChain,
    ToolPostHookOutput, ToolPostHookRequest, ToolPreHookAction, ToolPreHookRequest,
};
pub use pairing::{
    MISSING_RESULT_TEXT, SYNTHETIC_OUTPUT_NAMESPACE, deterministic_synthetic_id,
    ensure_tool_result_pairing, synthetic_missing_result,
};
pub use permission::{
    AllowAllPermissionGate, ToolPermissionAnswer, ToolPermissionDecision, ToolPermissionGate,
    ToolPermissionRequest,
};
pub use runtime::DefaultToolRuntime;
pub use truncation::{
    DEFAULT_PREVIEW_CHARS, DEFAULT_SINGLE_RESULT_CHARS, DEFAULT_TURN_AGGREGATE_CHARS,
    TruncationConfig, apply_single_result_limit, apply_turn_aggregate_budget,
    format_persisted_preview, truncate_head_tail_arc,
};
