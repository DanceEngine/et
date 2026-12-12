# `aelita-hooks`

Aelita 统一单所有权零锁 `Hook` 核心干预契约与无锁顺序组合实现。

## 设计原则

- **统一契约，不按运行层割裂**：单一 `Hook: Send` Trait 覆盖 Session、Loop、Prompt、Turn、Compaction 与 Tool 全链路，不把钩子锚死在 `AgentLoop` 内部，也不在 Session 与 Loop 之间拆分多套互不贯通的 Trait。
- **单所有权零锁**：全部拦截点接收 `&mut self`（不要求 `Sync`），无锁、无 `unsafe`、无后台 Actor、无 `catch_unwind`、无事件通道耦合。
- **类型级 KV-Cache 前缀保护**：所有历史感知拦截点仅传入只读 `&Context`；持久化上下文补充一律经显式只追加载荷 `ContextInjection` 返回，由调用方追加至尾部。
- **与 `Observation` / `ToolPermission` 严格正交**：
  - 只读流增量、通知与终态事件归属 `Observation`（`aelita-events`），不在 Hook 中重复暴露；
  - `on_pre_tool_use` 严格位于 `ToolPermission` 之前，仅提供 `Proceed` / `RewriteInput` / `Deny`（无 `Allow`/`Ask`/`Defer`），无法绕过权限裁决；
  - `on_post_tool_use` 按单次工具调用独立裁决，类型系统保证 `ToolCallId` 1:1 配对不被破坏、`is_error` 不可伪造。
- **严禁 Hook 控制循环续跑**：彻底移除 `before_stop`、`on_subagent_stop`、`StopGuard`、`TurnEndClaim`、`on_session_start` `initial_prompt`、`on_turn_end` 续跑注入、`on_turn_error` 重试/接管动作及 `on_post_tool_use` `followup_items`。
- **强类型标识直通 `aelita-types`**：`Hook::name(&self) -> &HookName` 直接返回 `aelita_types::id::HookName`，`AfterCompactParams::summary` 直接借用 `Option<&CompactionSummaryText>`，无需下游重复校验与转换。
- **零锁顺序组合**：`HookList<H: Hook + ?Sized = dyn Hook>`（含 `pub name: HookName` 与 `pub hooks: Vec<Box<H>>`）实现 `Hook`，按注册顺序确定性执行（注入累积、输入改写/输出替换级联、压缩指令拼接、`Abort`/`Reject`/`Block`/`Deny`/`Skip` 即时短路），无位图、无 `unsafe`、无 `catch_unwind`、无锁。

## 模块布局

| 文件 | 职责 |
| :--- | :--- |
| `src/lib.rs` | 公开门面与重导出 |
| `src/action.rs` | `ContextInjection`、会话枚举/配置变更描述及全部显式动作枚举 |
| `src/params.rs` | 16 个只读 `Copy` 借用参数结构体 |
| `src/hook.rs` | 统一 `Hook` Trait、`NoopHook` 与无锁顺序组合 `HookList<H>` |

## 拦截点一览（16 个）

| 阶段 | 方法 | 触发时机 | 动作能力 |
| :--- | :--- | :--- | :--- |
| Session | `on_session_start` | `Session::create` / `Session::resume` 启动前 | `ContextHookAction::{Proceed, Inject, Abort}` |
| Session | `on_session_end` | `Session::close` 关闭退出时（`evict` 不触发） | `()` |
| Session | `on_mode_change` | 会话切换运行模式前 | `ChangeDecision::{Allow, Reject}` |
| Session / Turn | `on_config_change` | 变更模型/推理/循环配置前 | `ChangeDecision::{Allow, Reject}` |
| Session / Turn | `on_tools_update` | 切换活跃工具注册表前 | `ChangeDecision::{Allow, Reject}` |
| Loop | `on_loop_start` | 首轮 Turn 开始前 | `ContextHookAction::{Proceed, Inject, Abort}` |
| Loop | `on_loop_end` | 循环统一收尾时（含正常/中止/错误） | `()` |
| Prompt | `on_prompt_submit` | 用户 `Prompt` 从队列领取、写入上下文前 | `PromptSubmitAction::{Proceed, Inject, Block, Abort}` |
| Turn | `on_turn_start` | 已调度 Turn 压缩与采样前 | `ContextHookAction::{Proceed, Inject, Abort}` |
| Turn | `on_turn_end` | Turn 提交上下文后、停止条件判定前 | `HookDecision::{Proceed, Abort}` |
| Turn | `on_turn_error` | Turn 报错、进入循环内置恢复前 | `HookDecision::{Proceed, Abort}` |
| Compaction | `before_compact` | 上下文压缩执行前（自动与手动共用） | `BeforeCompactAction::{Proceed, WithInstructions, Skip, Abort}` |
| Compaction | `after_compact` | 上下文压缩完成后（自动与手动共用） | `ContextHookAction::{Proceed, Inject, Abort}` |
| Tool | `on_pre_tool_use` | 本地工具调用进入 `ToolPermission` 前 | `PreToolAction::{Proceed, RewriteInput, Deny}` |
| Tool | `on_post_tool_use` | 单条本地工具执行完成后、写入上下文前 | `PostToolAction::{Proceed, ReplaceOutput, Deny, Abort}` |
| Tool | `on_tool_denied` | 本地工具调用被 Hook/权限/用户/取消拒绝时 | `()` |

## 依赖

- 内部依赖：仅 `aelita-types`
- 外部依赖：仅 `futures`
