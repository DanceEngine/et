# aelita-hooks

单所有权零锁 `AgentLoopHook` 核心契约、全生命周期类型化上下文/结果与最小组合链门面。

## 内部依赖

- `aelita-events`
- `aelita-tools`
- `aelita-types`

## 职责与模块

- **Hook 契约与组合链（`hook` / `chain` / `merge`）**：定义 `AgentLoopHook` trait、`NoopAgentLoopHook` 及按序组合多个 Hook 的 `HookChain` 与结果合并规则。
- **全生命周期 Hook 点（`lifecycle` / `model` / `tool` / `system` / `types`）**：覆盖会话/循环/Turn/子代理起止与中断（`SessionStart` / `SessionEnd` / `LoopStart` / `LoopEnd` / `TurnStart` / `TurnEnd` / `TurnError` / `TurnInterrupt` / `UserPromptSubmit` / `Stop` / `SubagentStart` / `SubagentStop`）、模型请求与压缩前后（`BeforeRequest` / `AfterRequest` / `StreamEvent` / `PreCompact` / `PostCompact`）、工具调用全链路（`PreToolUse` / `PostToolUse` / `PostToolUseFailure` / `PostToolBatch` / `PermissionRequest` / `ToolCallDeny` / `ToolsUpdate`）以及配置变更与通知（`ConfigChange` / `Notification`）。
- **防无限续跑与边界清洗（`stop_guard` / `sanitize` / `constants` / `error`）**：提供 `StopGuard` 限制 Stop Hook 连续续跑次数，校验单条 Hook 超时配置并对拒绝原因与输出替换大小施加字节上限。
