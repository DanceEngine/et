//! Hook 具名默认值与安全边界常量（C3）。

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
/// 单条 Hook 注入上下文文本默认预算上限（10,000 字符）。
pub const MAX_HOOK_CONTEXT_INJECTION_CHARS: usize = 10_000;
/// Hook 溢出落盘默认近似 Token 阈值（2,500 tokens）。
pub const DEFAULT_HOOK_SPILL_TOKENS: u32 = 2_500;
/// MCP 类 Hook 允许配置的最大上下文 Token 上限（10,000 tokens）。
pub const MAX_MCP_HOOK_SPILL_TOKENS: u32 = 10_000;
/// 面向模型的 Hook 拒绝/阻断原因最大字节数（1 KiB）。
pub const MAX_HOOK_DENIAL_REASON_BYTES: usize = 1_024;
/// 外部命令/HTTP Hook 输入 JSON 载荷最大字节上限（128 KiB）。
pub const MAX_HOOK_STDIN_BYTES: usize = 131_072;
/// 外部命令/HTTP Hook 单流输出捕获上限（1 MiB）。
pub const MAX_HOOK_STDIO_BYTES: usize = 1_048_576;
/// 并发后台异步 Hook 槽位上限。
pub const MAX_CONCURRENT_ASYNC_HOOKS: usize = 8;
/// 单会话由扩展/Skill 注册的 Hook 数量上限。
pub const MAX_EXTENSION_HOOKS_PER_SESSION: usize = 1_024;
/// 单条 Matcher 表达式最大字符数。
pub const MAX_HOOK_MATCHER_CHARS: usize = 16_384;
