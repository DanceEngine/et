//! Aelita 零锁流式主动派发工具执行器、Hook 流水线、截断落盘与全路径 1:1 配对运行时。
//!
//! 权限裁决与审批流归属独立 `aelita-permission` crate；本 crate 仅负责工具调度、并发屏障与执行治理。

pub mod executor;
pub mod hooks;
pub mod pairing;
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
pub use runtime::DefaultToolRuntime;
pub use truncation::{
    DEFAULT_PREVIEW_CHARS, DEFAULT_SINGLE_RESULT_CHARS, DEFAULT_TURN_AGGREGATE_CHARS,
    TruncationConfig, apply_single_result_limit, apply_turn_aggregate_budget,
    format_persisted_preview, truncate_head_tail_arc,
};
