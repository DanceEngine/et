//! 核心 Hook 具名默认值与安全边界常量（C3）。

/// 常规生命周期 Hook 默认执行超时（600 秒）。
pub const DEFAULT_HOOK_TIMEOUT_MS: u64 = 600_000;
/// `PreToolUse` / `PermissionRequest` / `UserPromptSubmit` 默认执行超时（30 秒）。
pub const DEFAULT_INTERACTIVE_GATE_TIMEOUT_MS: u64 = 30_000;
/// `SessionEnd` / `TurnInterrupt` 短生命周期 Hook 默认超时（1.5 秒）。
pub const DEFAULT_SHORT_LIFECYCLE_TIMEOUT_MS: u64 = 1_500;
/// `SessionEnd` / `TurnInterrupt` 硬超时上限（3 秒）。
pub const MAX_SHORT_LIFECYCLE_TIMEOUT_MS: u64 = 3_000;
/// 单 Turn 内 `before_stop` / `on_subagent_stop` 阻断续跑硬上限。
pub const DEFAULT_MAX_STOP_CONTINUATIONS: u32 = 8;
/// `PostToolUse` 允许替换工具输出的最大字节上限（64 KiB）。
pub const MAX_HOOK_OUTPUT_REPLACEMENT_BYTES: usize = 65_536;
/// 面向模型的 Hook 拒绝/阻断原因最大字节数（1 KiB）。
pub const MAX_HOOK_DENIAL_REASON_BYTES: usize = 1_024;
