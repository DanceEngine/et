//! Aelita 零锁流式主动派发工具执行器、截断落盘与全路径 1:1 配对运行时。
//!
//! 权限裁决归属 `aelita-permission`，生命周期钩子归属 `aelita-hooks`，二者均由 `aelita-agent-loop` 单所有权驱动；
//! 本 crate 仅负责已放行工具的并发屏障调度、超时/取消控制、截断落盘与 1:1 配对。

pub mod executor;
pub mod pairing;
pub mod runtime;
pub mod truncation;

pub use executor::{
    DEFAULT_CANCEL_GRACE, DEFAULT_MAX_CONCURRENCY, DEFAULT_TOOL_TIMEOUT, DefaultTurnToolExecutor,
    OutputOrder, ToolExecutorConfig,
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
