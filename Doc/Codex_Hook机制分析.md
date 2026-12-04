# OpenAI Codex Hook 机制分析

- **分析目标**：`D:\Code\Github\codex`（核心 Rust 实现 `codex-rs/`，附顶层 `sdk/typescript/` 核实结论）
- **路径约定**：除显式标明 `sdk/typescript/...`（相对于 `D:\Code\Github\codex\`）外，文中相对路径均相对于 `D:\Code\Github\codex\codex-rs\`

---

## 一、核心 Hook 架构共识与安全不变量

OpenAI Codex 的 Hook 体系以**显式信任门禁与指纹复验、托管策略硬锁、强 Schema 协议校验、环境侧权限只缩不扩、显式失败策略（`FailurePolicy`）与追加式上下文隔离**为核心共识，覆盖配置发现、工具拦截、审批路由、模型采样观测、压缩、中止、子代理、插件与远端执行环境全链路。

源码强制维持以下九条核心不变量：

| # | 共识维度 | 核心不变量 | 实现机制与源码定位 |
| :--- | :--- | :--- | :--- |
| 1 | **双引擎并存与内置保留** | 现代引擎 `ClaudeHooksEngine` 由 `Feature::CodexHooks`（key=`"hooks"`，默认开启）门控，关闭后仍保留 `builtin: true` 内置 Hook；遗留 `notify` 独立注册 `HookEvent::AfterAgent` detached 触发 | `hooks/src/engine/mod.rs:285,316-342`；`features/src/lib.rs:128,1650-1655`；`hooks/src/legacy_notify.rs`、`registry.rs:64-67,102-104,423-437` |
| 2 | **双阶段信任审核与插件运行期双哈希复验** | 非托管 Hook（`User`/`Project`/`SessionFlags`/`Plugin`）须同时满足 `enabled == true` 且（`bypass_hook_trust` 或 `Managed \| Trusted`）方可执行；`hooks.state` 仅从 `User`/`SessionFlags` 读取；插件 Hook 维护 `<declaration_hash>/<content_hash>` 双哈希并在每次执行前实测目录树哈希 | `hooks/src/engine/discovery.rs:873-878,1046-1114`；`hooks/src/config_rules.rs:15-69`；`hooks/src/engine/{plugin_fingerprint.rs:15-91, plugin_trust.rs:27-115}`；`command_runner.rs:230-249`；`mcp_runner.rs:51-55` |
| 3 | **Linked Git Worktree 防偷渡** | Git linked worktree 下项目层 `hooks.json` 与 `[hooks]` 重定向至主 checkout 根目录 `.codex/`，阻止未信任 worktree 夹带恶意 Hook | `config/src/loader/mod.rs:1945,2037-2061`；`config/src/state.rs:241-251`（`hooks_config_folder_override`） |
| 4 | **托管治理与 Required Hooks 启动期 Fail-Closed** | `allow_managed_hooks_only = true` 丢弃全部非托管来源；跨层 `managed_dir`/`windows_managed_dir` 冲突 fail-closed；`Managed` 与 `Environment` Hook 任意配置/正则/不支持类型错误直接阻断启动，且 `Managed` Hook 不可禁用 | `hooks/src/engine/discovery.rs:116-118,176-178,292-294,518-533,1091-1093`；`hooks/src/registry.rs:88-90`；`config/src/requirements_layers/{hooks.rs:122-160, stack.rs:220-240}`；`config/src/config_requirements.rs:2646-2673` |
| 5 | **目标环境先锁定 + `updatedInput` 清空审查/密文缓存** | 解析并锁定 `invocation.environments` 先于 `PreToolUse`；`updatedInput` 严禁修改环境选择器（`environment_id`/`server`/`session_id`）；载荷一旦变动立即清空 `serving_assessment`/`guardian_probe`/`encrypted_content` 强制重审 | `core/src/tools/registry.rs:193-288,899-907,1243-1246`；`handlers/{apply_patch.rs:374-398, request_permissions.rs:165-180}`；`core/src/tools/native_tool_review.rs:42-52` |
| 6 | **环境侧 `PermissionRequest` 只能收紧 + `NeedsHumanApproval` 不可绕过** | `HandlerSourcePath::Environment` 的 `PermissionRequest` 静默忽略 `Allow` 仅生效 `Deny`，且覆写 `cwd` 并抹除 `transcript_path`；命中 `NeedsHumanApproval` 时忽略一切 Hook `Allow`（仍接受 `Deny`）并绕过 Guardian 交人工审批 | `hooks/src/events/permission_request.rs:235-243`；`hooks/src/engine/mod.rs:108-121`；`core/src/tools/approvals.rs:602-629,695-696` |
| 7 | **显式 `FailurePolicy` 与兄弟不可覆盖** | 默认 `Continue`（fail-open）；同步阻断事件可声明 `onFailure: "block"` 显式 fail-closed；运行失败提升为 `Blocked` 且同事件成功的兄弟 Hook 不可覆盖该阻断 | `protocol/src/hooks.rs:215`；`discovery.rs:659-675`；`events/common.rs:75-99`；`engine/failure_policy_tests.rs:420-441` |
| 8 | **加密上下文零 UI/日志泄露 + 追加式 KV Cache 保护** | 仅同步 MCP `SessionStart` 可返回 `_meta["codex/encryptedContent"]: true`（≤ 40,000 字节），绕过 spiller 与 `HookCompletedEvent.run.entries` 直写独立 `FunctionCallOutput`；全部 Hook 上下文均仅在安全边界尾部追加 | `protocol/src/models/mcp_content.rs:58-65`；`engine/mcp_runner.rs:24,109-141`；`core/src/hook_runtime.rs:916-968` |
| 9 | **严格输出 Schema、环境清洗与内置隔离** | 全部事件输出 Wire 结构带 `#[serde(deny_unknown_fields)]`，保留字段（如 `PermissionRequest.updatedInput`）显式报错拒绝；本地子进程经 `is_non_inheritable_env_var` 清洗；`builtin` Hook 隐藏于 `hooks/list` 与通知，但全量计入 OTel/Analytics；`McpTool` Hook 完成触发 `memories.disable_on_external_context` 标记 | `hooks/src/schema.rs:170-495`；`command_runner.rs:537`；`core/src/hook_runtime.rs:970-1014`；`app-server/src/request_processors/catalog_processor.rs:75` |

---

## 二、Hook 事件全集与工具名归一化

Codex 定义 **14 个现代生命周期事件**（`HookEventName`，`protocol/src/protocol.rs:1802-1817`）及 **1 个遗留事件**（`HookEvent::AfterAgent`，`hooks/src/types.rs:92-95`）。源码中**不存在** `PostToolUseFailure` 与 `Notification`。

### 2.1 事件元规则

- **作用域 `HookScope`**（`hooks/src/engine/dispatcher.rs:307-324`）：
  - `Thread`：`SessionStart`、`SessionEnd`、`SubagentStart`；
  - `Turn`：其余 11 个事件。
- **支持 Matcher 的 9 个事件**（`HOOK_EVENT_NAMES_WITH_MATCHERS`，`hooks/src/lib.rs:51-61`）：
  - `PreToolUse`、`PermissionRequest`、`PostToolUse`（匹配工具规范名及别名）；
  - `PreCompact`、`PostCompact`（匹配 `trigger`：`"manual" | "auto"`）；
  - `SessionStart`（匹配 `source`：`"startup" | "resume" | "clear" | "compact" | "fork"`）；
  - `SessionEnd`（匹配 `reason`：`"other"`）；
  - `SubagentStart`、`SubagentStop`（匹配 `agent_type`）。
  - **其余 5 个事件忽略 Matcher**（配置非法正则亦直接跳过不报错，`events/common.rs:171-176`）：`PreModelRequest`、`PostModelRequest`、`UserPromptSubmit`、`Stop`、`Interrupt`。
- **支持 `additionalContextLimit` 的 5 个事件**（`discovery.rs:984-1016`）：`PreToolUse`、`PostToolUse`、`SessionStart`、`UserPromptSubmit`、`SubagentStart`。
- **默认超时与边界**（`discovery.rs:1020-1042`、`engine/mod.rs:438`）：`SessionEnd` 与 `Interrupt` 默认 `1s`，钳制 `[1s, 3s]`；`ExecutorScoped` 默认 `5s`（下限 `1s`）；其余默认 `600s`（下限 `1s`）。
- **子代理上下文过滤**（`core/src/hook_runtime.rs:144-166,402-450,478-507,530-532`）：`ThreadSpawn` 子代理与共享根 `session_id` 的 hosted worker 携带 `agent_id`、`agent_type` 并触发 `SubagentStart`/`SubagentStop`；非 `ThreadSpawn` 内部/合成子代理跳过用户生命周期 Hook；`MemoryConsolidation` 仅运行托管/策略类 Hook 与 `ExecutorScoped` 清理 Hook（`engine/mod.rs:181-197`）。

### 2.2 工具名归一化与挂载覆盖（`core/src/tools/hook_names.rs`）

| Codex 内部工具 / 动作 | Hook 规范名 (`tool_name`) | `matcher_aliases` | `tool_input` 形态 | 触发事件 | 源码位置 |
| :--- | :--- | :--- | :--- | :--- | :--- |
| `exec_command` / shell 工具 | `"Bash"` | `[]` | `{"command": <cmd>}`（审批态可附 `"description"`） | Pre / Perm / Post | `tools/hook_names.rs:13-30`、`handlers/unified_exec/exec_command.rs:342-415` |
| `NetworkAccess` 审批 | `"Bash"` | `[]` | `{"command": ..., "description": ...}` | Perm | `tools/approvals.rs`、`tools/hook_names.rs:13` |
| `apply_patch` | `"apply_patch"` | `["Write", "Edit"]` | `{"command": <patch>}` | Pre / Perm / Post | `tools/hook_names.rs:31-42`、`handlers/apply_patch.rs:350-430` |
| `spawn_agent`（默认 / `multi_agent_v1`） | `"spawn_agent"` | `["Agent"]` | 原始 JSON 参数 | Pre / Perm / Post | `tools/hook_names.rs:44-66` |
| MCP 工具 | `"mcp__<server>__<tool>"` | `[]` | 原始 JSON 参数 | Pre / Perm / Post | `handlers/mcp.rs:145-190,400-460,540-620`、`mcp_tool_call.rs:2060-2135` |
| 其他 Function 工具（含 `request_permissions`） | `flat_tool_name(&name)` | `[]` | 原始 JSON 参数 | Pre / Perm / Post | `tools/registry.rs:120-192`、`handlers/request_permissions.rs:150-210` |
| `write_stdin` | Perm: `"write_stdin"` / Post: `"Bash"` | `[]` | 进程退出时以原 `exec_command` 的 `call_id`/`command`/`cwd` 触发 Post | 无 Pre / 有 Perm / 有 Post | `handlers/unified_exec/{write_stdin.rs:130-158, mod.rs:120-175}` |
| `DynamicToolHandler` | 扁平工具名 | `[]` | 原始 JSON；Post 先判 `has_post_tool_use_match` 避免无谓序列化大响应 | Pre / Post | `handlers/dynamic.rs:275-320` |
| `code_mode` `wait` | `None` | — | — | **无 Pre / 无 Post** | `tools/code_mode/wait_handler.rs:225-252` |

### 2.3 14 个现代事件 + 1 个 Legacy 事件明细

通用基础字段（见 `hooks/src/schema.rs:276-639`、`events/model_request.rs:118-143`）：`session_id`、`transcript_path`（环境侧恒 `null`）、`cwd`、`hook_event_name`；除 `SessionEnd` 外均含 `model`；除 `SessionEnd`/`PreCompact`/`PostCompact`/`PreModelRequest`/`PostModelRequest` 外均含 `permission_mode`（`"default" | "acceptEdits" | "plan" | "dontAsk" | "bypassPermissions"`，`schema.rs:849-857`）；全部 Turn 级事件与 `SubagentStart` 含 Codex 扩展字段 `turn_id`。

| # | 事件 | 触发位置 | 专属输入字段 | Matcher 目标 | 输出能力、显式拒绝字段与运行时副作用 |
| :--- | :--- | :--- | :--- | :--- | :--- |
| 1 | `SessionStart` | `session.rs:1725-1780,2185-2260` 入队，`turn.rs:391,826` 消费 | `source`（`startup`/`resume`/`clear`/`compact`/`fork`）；无 `turn_id` | `source` | 退出码 0 非 JSON stdout → `additionalContext`；JSON 支持 `hookSpecificOutput.additionalContext`、`systemMessage`、`continue: false`+`stopReason`（中止 Turn）；禁 `suppressOutput`。退出码 2 仅记 `Failed`（除非 `onFailure: block`）。同步 MCP 独有 `codex/encryptedContent`。 |
| 2 | `SubagentStart` | `hook_runtime.rs:144-166`（仅 `ThreadSpawn` 的 `Startup`/`Fork`） | `turn_id`、`agent_id`、`agent_type`（无 `source`） | `agent_type` | 同 `SessionStart`，但**显式忽略 `continue: false`/`stopReason`**（`session_start.rs:274-287`），仅 `onFailure: block` 置 `should_stop`；不支持加密上下文。 |
| 3 | `UserPromptSubmit` | `turn.rs:1200-1245` → `hook_runtime.rs:764` | `turn_id`、`prompt`、`agent_id?`、`agent_type?` | 忽略 | 退出码 0 非 JSON stdout → `additionalContext`；`continue: false`/`stopReason` → `should_stop`（仍记录已收集上下文，`turn.rs:1229`）；`decision: "block"`+必填非空 `reason` 或 exit 2 → 拒收用户提示；禁 `suppressOutput`。 |
| 4 | `PreToolUse` | `tools/registry.rs:907,1219`（锁环境后、执行/审批前） | `turn_id`、`tool_name`、`tool_input`、`tool_use_id`、`agent_id?`、`agent_type?` | `tool_name` + 别名 | 非 JSON 忽略。`permissionDecision: "deny"`+非空 reason、弃用 `decision: "block"`+reason 或 exit 2 → 阻断并返回模型错误；`permissionDecision: "allow"` **强制要求附带 `updatedInput`**（否则判无效输出失败，`pre_tool_use.rs:380-405`）；支持 `additionalContext`/`systemMessage`。**显式拒绝**：`continue: false`、`stopReason`、`suppressOutput`、`permissionDecision: "ask"`、弃用 `approve`。 |
| 5 | `PermissionRequest` | `tools/approvals.rs:604`（含首次、`:retry` 重试、`NetworkAccess`）及 `mcp_tool_call.rs:2060-2135` | `turn_id`、`tool_name`、`tool_input`、`agent_id?`、`agent_type?` | `tool_name` + 别名 | 非 JSON 忽略。`hookSpecificOutput.decision = { behavior: "allow" \| "deny", message? }`；exit 2 → `Deny`。**显式拒绝**：`continue: false`、`stopReason`、`suppressOutput`、`updatedInput`、`updatedPermissions`、`interrupt: true`（`schema.rs:200-219`, `permission_request.rs:207-234`）。环境侧忽略 `Allow`；`NeedsHumanApproval` 忽略 `Allow`。 |
| 6 | `PostToolUse` | `tools/registry.rs:1061-1135`（**仅工具返回 `Ok` 时**） | `turn_id`、`tool_name`、`tool_input`、`tool_response`、`tool_use_id`、`agent_id?`、`agent_type?` | `tool_name` + 别名 | 非 JSON 忽略。`decision: "block"`+非空 reason 或 exit 2 → 扣留原输出返回模型错误；`continue: false`+`stopReason` → 中止本轮并以 `PostToolUseFeedbackOutput` 替换模型可见结果；支持 `additionalContext`/`systemMessage`。**显式拒绝**：`suppressOutput`、`updatedMCPToolOutput`。仅放行后触发 `on_tool_result_accepted`。 |
| 7 | `PreCompact` | `compact.rs:200`、`compact_remote_v2.rs:206`、`compact_token_budget.rs:49` | `turn_id`、`trigger`（`manual`/`auto`）、`agent_id?`、`agent_type?`（无 `permission_mode`） | `trigger` | 仅 `HookUniversalOutputWire`，非 JSON 忽略；`continue: false`/`stopReason` 或 `onFailure: block` → `Err(CodexErr::TurnAborted)`；禁 `decision: "block"`、`suppressOutput`。 |
| 8 | `PostCompact` | `compact.rs:228`、`compact_remote_v2.rs:260`、`compact_token_budget.rs:70` | 同 `PreCompact` | `trigger` | 同 `PreCompact`。 |
| 9 | `Stop` | `session/turn.rs:860-905` → `hook_runtime.rs:395` | `turn_id`、`stop_hook_active`、`last_assistant_message` | 忽略 | **同步非 JSON 直接报错失败**（`stop.rs:313-328`）。`continue: false`/`stopReason` → `should_stop`（压过 `block` 且抑制 legacy `notify`）；`decision: "block"`+非空 reason 或 exit 2 → 封装 `HookPromptFragment` 写 `user` 历史并置 `stop_hook_active = true` 续跑（`MemoryConsolidation` 直接报 `InvalidRequest` 不循环）；禁 `suppressOutput`/`additionalContext`。 |
| 10 | `SubagentStop` | 同 `Stop`（`ThreadSpawn` 子代理） | 同 `Stop` + `agent_id`、`agent_type`、`agent_transcript_path` | `agent_type` | 同 `Stop`。 |
| 11 | `Interrupt` | `tasks/mod.rs:1065,1331`（`TurnAbortReason::Interrupted`，仅根会话，先 `flush_rollout`） | `turn_id` | 忽略 | 超时 `[1s, 3s]`；仅接受 `{ systemMessage }`，非 JSON 报错失败（`interrupt.rs:144-155`）；不可撤回中断（`onFailure: block` 仅记 `Blocked`）。 |
| 12 | `SessionEnd` | `session/handlers.rs:522`（`hooks.shutdown()` 与 `mcp_runtime.shutdown()` **之后**，仅根会话，先 `flush_rollout`） | `reason: "other"`（无 `model`/`permission_mode`/`turn_id`） | `reason` | 超时 `[1s, 3s]`；仅同步 Command（`async: true` 强降同步；MCP Hook 与 `onFailure: block` 在发现期报错）；退出码 0 → `Completed`，非 0 → `Failed`。 |
| 13 | `PreModelRequest` | `hook_runtime/sampling.rs:34-233`（覆盖 `Sampling`/`ForegroundCompaction`/`BackgroundCompaction`） | `kind`、`request_id`、`attempt_number`、`thread_id`、`turn_id`、`agent_id?`、`agent_type?`（无 `permission_mode`） | 忽略 | 纯观测，禁 `onFailure: block`。 |
| 14 | `PostModelRequest` | 同上（`SamplingAttempt::drop` 兜底 `Cancelled`） | 同上 + `status`（`completed`/`failed`/`cancelled`）、`error`、`token_usage`、`response_id` | 忽略 | 纯观测，禁 `onFailure: block`；Turn 取消时经 `oneshot` 提前报 `Stopped`。**计费扩展**：同步 MCP Hook 可返回 `structuredContent.extra_codex_rollout_budget_units`（非负有限 `f64`）经 `BudgetUnitsSum` 汇总为 `HookCharge::{Units, Overflow}` 扣减滚动预算（`rollout_budget.rs:120-165`）。 |
| — | Legacy `AfterAgent` | `session/turn.rs:1105-1107`（正常完成且未被 `Stop` `should_stop` 拦截） | `UserNotification::AgentTurnComplete` JSON 字符串 | — | 拼接为 `config.notify` argv **最后一个命令行参数**（非 stdin），`stdin/stdout/stderr` 置 `null`，经环境清洗后 detached 触发。 |

---

## 三、Hook Handler 类型与执行载体全集

### 3.1 `HookHandlerType` 真实支持矩阵（`protocol/src/protocol.rs:1821-1828`）

| 变体 | 配置 `type` | 实现状态 | 源码定位 |
| :--- | :--- | :--- | :--- |
| `Command` | `"command"` | **完整实现**（本地 Shell / 远端 Environment Executor，支持 `Sync` / `Async`） | `engine/command_runner.rs`、`core/src/hook_environment_executor.rs` |
| `McpTool` | `"mcp_tool"` | **完整实现**（支持 `Sync` / `Async`；禁用于 `SessionEnd`） | `engine/mcp_runner.rs`、`core/src/hook_mcp_executor.rs` |
| `Prompt` | `"prompt"` | **未实现（Schema 占位）**：非托管报 warning 跳过；托管/环境进入 `required_load_errors` 阻断启动 | `engine/discovery.rs:818-827` |
| `Agent` | `"agent"` | **未实现（Schema 占位）**：同上 | `engine/discovery.rs:828-837` |

### 3.2 本地 Command Handler（`hooks/src/engine/command_runner.rs`）

1. **跨平台命令选择与 Shell 包装**：
   - Windows 优先 `command_windows`，否则回落 `command`（`discovery.rs:731-752`）。
   - 复用会话配置 Shell（`session/mod.rs:6562-6570`）；缺省 Unix 用 `$SHELL` 或 `/bin/sh -lc <cmd>`，Windows 用 `%COMSPEC%` 或 `cmd.exe /C` + `raw_arg("\"{cmd}\"")`（`command_runner.rs:365-455`）。
   - PowerShell `-Command` 对不含顶层命名块（`begin`/`process`/`end`/`clean`/`dynamicparam`）的脚本自动外包以保留 `$LASTEXITCODE`（`command_runner.rs:410-448`）。
2. **工作目录 `cwd` 铁律**（`core/tests/suite/hooks_cwd_tests.rs`、`core/src/hook_runtime.rs:284-289`、`events/common.rs:24-29`、`exec_command.rs:349-365`）：
   - 本地 Hook 子进程的 OS 工作目录**恒为宿主机 `tool_hook_cwd`**（`local_environment_cwd` 或 `turn.cwd`），绝不切入工具自定义 `workdir` 或远端目录；
   - 但 stdin JSON 中的 `"cwd"` 字段：本地 `exec_command` 上报实际 `workdir`（`tool_cwd`），远端命令置 `tool_cwd = None` 以维持上报宿主机 `cwd`。
3. **环境变量、IO 与退出码**：
   - 继承环境前调用 `is_non_inheritable_env_var` 清洗敏感/非继承变量（`command_runner.rs:537`）。
   - 事件 JSON 写 `stdin` 后立即关闭；本地读取经 `child.wait_with_output()` **无硬字节截断**（由下游 `HookOutputSpiller` 按 token 溢出落盘）。
   - 退出码 `0` 解析 stdout；退出码 `2` 为阻断信号（读取 stderr）；其他非 `0` 为 `Failed`（受 `FailurePolicy` 支配）。
4. **进程树隔离、并发限流与关停**：
   - Unix：`ProcessMode::NewSession` + `ProcessTreeGuard`（超时/Drop 杀整个进程组，正常退出 disarm 保留后台子进程，`command_runner.rs:290-360`）。
   - Windows：`CREATE_NO_WINDOW` + `JobObject::spawn_background`，正常结束 `preserve_descendants()`，超时/取消 `job.terminate()` 回落 `taskkill /T /F`（`command_runner.rs:460-530`）。
   - 异步 Hook 受 `MAX_CONCURRENT_ASYNC_HOOKS = 8` 信号量限流并登记在 `JoinSet`，`Hooks::shutdown()` 时全部 abort 并 join（`command_runner.rs:54,176-200`）。

### 3.3 MCP Tool Handler（`hooks/src/engine/mcp_runner.rs`、`core/src/hook_mcp_executor.rs`）

- **参数模板展开**（`mcp_runner.rs:195-261`）：递归展开配置 `input` JSON Map 中的 `${field.nested}`：整串占位符保持原 JSON 类型，内嵌占位符序列化为字符串；引用缺失路径直接令 Hook 失败。
- **路由与鉴权**（`core/src/hook_mcp_executor.rs:46-119`）：
  - 在 MCP 请求 `_meta` 自动注入 `metadata["threadId"]`。
  - **内置 App Hook 准入锁**：对 `bundled_app_hook_connector` 调用前通过 `prepare_app_hook_call` + `capture_app_hook_admission` 原子核验 connector 启用态与免审批策略，再调用 `call_with_admission`（`hook_mcp_executor.rs:46-92`、`mcp_tool_call.rs:2069-2082`）。
  - 内置 `node_repl`/`cua_repl` 的 `turn_ended` 传递 `SkipDormantReplCleanup` 避免递归触发。
- **结果解析**：`isError: true` → `Failed`；同步 `SessionStart` 抽离 `_meta["codex/encryptedContent"] == true` 文本块（总计 ≤ `MAX_ENCRYPTED_CONTEXT_BYTES = 40_000`，`mcp_runner.rs:24,109-175`），剩余明文块拼接走标准输出解析；同步 `PostModelRequest` 解析 `structuredContent.extra_codex_rollout_budget_units`。

### 3.4 Environment Executor（`core/src/hook_environment_executor.rs`）

- 挂载路径：`TurnEnvironment` 声明 `environment_hooks` 时经 `with_environment_hooks` 注入为 `HandlerSourcePath::Environment`，经 `exec_server` 在目标环境内执行。
- 单行 stdin 包装：POSIX 注入 `IFS= read -r` 透传，PowerShell 使用 `[Console]::In.ReadLine()`，**明确拒绝 `Cmd`**（`hook_environment_executor.rs:199`）。
- 边界硬约束：stdout 与 stderr **各自硬截断上限 `MAX_HOOK_OUTPUT_BYTES = 1 MiB`**（L35, L288-311）；沙箱配置 `PermissionProfile::Disabled`（沿用环境 owner FS 权限）叠加托管网络代理；Drop/超时经 `HookProcessGuard` 远端杀进程（L60-90）。
- 信息与权限隔离：`HandlerSourcePath::Environment::event_input` 覆写环境 `cwd` 并抹除 `transcript_path`/`agent_transcript_path`；`PermissionRequest` 静默忽略 `Allow`。

### 3.5 Plugin / Bundled App / ExecutorScoped 内置清理 Hook

| 类别 | 源码位置 | 生命周期与特殊属性 |
| :--- | :--- | :--- |
| **普通插件 Hook** | `hooks/src/declarations.rs:20-97`、`core/src/session/mod.rs:2624-2650` | 来源 `HookSource::Plugin`，键 `<plugin_id>:<rel_path>:<event_snake>:<group_idx>:<handler_idx>`；受双哈希信任与运行期复验保护；策略刷新经 `Session::refresh_hooks` → `Hooks::reconfigured` 原子替换 `ArcSwap<Hooks>` 同时保留在途异步任务 |
| **Bundled App Hook** | `plugin/src/bundled_hooks.rs:116-138`、`core/tests/suite/scenarios_bundled_app_hooks.rs` | 当前内置 `codex-dream-memory@openai-bundled`（`SessionStart`，matcher `^(startup\|compact)$`，调 `codex_apps` `codex_dream_memory.get_mec`）；`builtin: true`（免信任、关闭 `Feature::CodexHooks` 仍保留、对 `hooks/list` 与通知隐藏） |
| **ExecutorScoped 清理 Hook** | `core-plugins/src/executor_hooks.rs:1-192`、`hooks/src/engine/mod.rs:90-104,358-462`、`dispatcher.rs:205-229` | 白名单限定 `node_repl`/`cua_repl` `turn_ended` 与远端 `codex_apps` `browser.turn_ended`，仅绑 `Stop`/`Interrupt`/`SubagentStop`；恒为 `builtin: true` + `Async` + 默认 `5s` + 忽略 `onFailure: block` + 按 `(event, mcp_env, server, tool)` 去重；在同步完成后只要 `should_stop \|\| !should_block`（或 `MemoryConsolidation` 强制路径）即异步触发 |

---

## 四、配置发现、信任审核、外部迁移、托管治理与失败策略

### 4.1 多源配置发现顺序（`hooks/src/engine/discovery.rs:95-335`）

配置模型支持 `hooks.json` 与 `config.toml` 的 `[hooks]`（`protocol/src/hooks.rs` `HookEventsToml` 兼容 camelCase/snake_case）。来源枚举 `HookSource`（`protocol/src/protocol.rs:1844-1859`）：`User`、`Project`、`SessionFlags`、`Plugin { plugin_name }`、`Managed`、`Environment`、`System`、`Unknown`。

1. **托管层（`HookSource::Managed`）**：`ManagedHooksRequirements` 内联声明 + `managed_dir`/`windows_managed_dir` 下 `hooks.json`（始终加载，不受 `allow_managed_hooks_only` 裁剪）。
2. **配置栈各层（`ConfigLayerStack` 低→高）**：同时加载 `.codex/hooks.json` 与 `config.toml` `[hooks]`；`allow_managed_hooks_only == true` 时整层跳过；Git linked worktree 由 `hooks_config_folder_override` 重定向至主 checkout `.codex/`。
3. **已启用插件层（`HookSource::Plugin`）**：加载插件 `hooks/hooks.json` 或声明；`allow_managed_hooks_only == true` 时仅保留 `builtin`。
4. **步骤级动态层**：`TurnEnvironment.environment_hooks`（`HookSource::Environment`）与 `ExecutorScoped`（`builtin: true`）。

### 4.2 双阶段信任模型（`HookTrustStatus`）与审核流

- **四态定义**（`protocol/src/protocol.rs:1861-1870`）：`Managed`（免审且不可禁用）、`Trusted`、`Untrusted`（首次出现）、`Changed`（指纹变动）。
- **归一化声明指纹与插件双哈希**：
  - `version_for_toml` 将 `NormalizedHookIdentity` 规范化为 TOML 后算 SHA-256（`discovery.rs:1046-1070`），确保等价 JSON/TOML 声明同指纹。
  - 插件 Hook 版本为 `<declaration_hash>/<content_hash>`；`plugin_content_hash`（`plugin_fingerprint.rs:15-91`）递归哈希插件目录（忽略 `__pycache__`/`.venv`/`*.pyc`/`*.egg-info`，拒绝符号链接、特殊文件与并发尺寸漂移）；执行前在单次 timeout 预算内实时复验（`plugin_trust.rs:27-69`），并支持旧单哈希信任向 `<codex_home>/.hook-trust/<sha256>` 基线迁移（L72-115）。
- **状态隔离与写回**：`hooks/src/config_rules.rs:15-69` 仅采信 `User` 与 `SessionFlags` 层的 `[hooks.state."<key>"]`；App-Server `config_manager_service.rs:455-485` 写回时将 `<decl>/<content>` 拆分为 `trusted_hash` 与 `trusted_content_hash`。
- **交互 vs 非交互 & `--dangerously-bypass-hook-trust`**（`utils/cli/src/shared_options.rs:63-64`、`tui/src/lib.rs:2262,2365`、`core/src/config/mod.rs:3687-3692`）：
  - TUI 在 `!bypass_hook_trust && review_needed_count > 0` 时弹出 `startup_hooks_review`（切换工作目录亦重检，`working_directory.rs:672-684`）；启用 bypass 则跳过审核并显示警告条。
  - 非交互模式（`codex exec`）未传 bypass 时静默跳过所有 `Untrusted`/`Changed` Hook 并输出启动告警。

### 4.3 外部配置迁移与托管治理

- **外部迁移**：`external-agent-migration/src/{hooks_common.rs, hooks_cla.rs, hooks_cur.rs}` 支持从 Claude Code `settings.json` / Cursor `hooks.json` 迁移 Command Hook，记录 `HookMigration { name }`（`app-server-protocol/src/protocol/v2/config.rs:948,979`）；迁移产物按非托管来源进入首次信任审核，不自动授予 `Trusted`。
- **托管约束**（`config/src/requirements_layers/{hooks.rs, stack.rs:220-240}`、`config_requirements.rs:2646-2673`）：
  - `allow_managed_hooks_only: Option<bool>` 裁剪全部非托管来源；
  - 多层 `ManagedHooksRequirementsToml` 合并时高优先级层事件组排前；当前活动平台对应的 `managed_dir` / `windows_managed_dir` 冲突直接 fail-closed；`ConstrainedWithSource` 锁死防覆盖。

### 4.4 `HookExecutionMode` 与 `HookFailurePolicy`

1. **`HookExecutionMode::{Sync, Async}`**（`protocol/src/protocol.rs:1830-1835`）：
   - `Async`（`async: true`）严禁施加控制效果（`can_apply_control_effects() == false`，`command_runner.rs:149-171` 剥离 `Stop`/`Feedback`，仅保留经 spiller 截断的 `Context` 与 `Warning`），且不发 `HookStarted`/`HookCompleted` 外部通知。
   - 异步完成队列在两个安全边界由 `drain_async_hook_results`（`core/src/hook_runtime.rs:846-885`、`session/turn.rs:265,717`）消费：Turn 记录用户提示前直写历史；采样返回后经 `inject_hook_context_if_running` 注入当前 Turn 待处理队列。
   - `SessionEnd` 强制将 `async: true` 降为同步执行。
2. **`HookFailurePolicy::{Continue, Block}`**（`protocol/src/hooks.rs:215`、`discovery.rs:659-675`、`events/common.rs:75-99`、`failure_policy_tests.rs`）：
   - 发现期门禁：`onFailure: "block"` 仅允许用于同步且可阻断事件，禁止用于 `SessionEnd`/`PreModelRequest`/`PostModelRequest` 及任意 `async: true`。
   - 运行期触发：`apply_failure_policy` 将 `Failed` 提升为 `Blocked`，保留原 `Error` 并追加 `Feedback`；生效效果为：`PreToolUse` 拒执行、`PostToolUse` 扣输出、`PermissionRequest` 强转 `Deny`、`SessionStart`/`SubagentStart`/`UserPromptSubmit`/`PreCompact`/`PostCompact` 置 `should_stop`、`Stop`/`SubagentStop` 注入 `HookPromptFragment` 阻断完成直至恢复（`core/tests/suite/scenarios.rs:740-850`）、`Interrupt` 仅记 `Blocked`。兄弟成功 Hook 不可覆盖失败阻断。

---

## 五、匹配引擎、并发调度、结果合并与上下文治理

### 5.1 匹配与并发顺序语义

- **Matcher**（`hooks/src/engine/matcher.rs:1-49`）：`None`/`""`/`"*"` 全匹配；其余按 Rust `regex::Regex`（区分大小写、非隐式锚定）匹配候选集合 `[canonical_name, ...matcher_aliases]`。
- **并发与确定性重排**（`hooks/src/engine/dispatcher.rs:161-235`）：
  1. 匹配到的全部同步 Handler 分配全局单调 `configured_order`，放入 `FuturesUnordered` **全并发执行**；
  2. 记录每个 Handler 实际完成序 `completion_order`；
  3. 全部结束后按 **`configured_order` 稳定重排**，保证事件展示、上下文拼接与首个阻断归因确定性；
  4. 随后在满足触发条件时调度去重后的 `ExecutorScoped` 异步清理 Hook。

### 5.2 逐事件冲突裁决与合并规则

| 事件 | 合并与优先级规则 | 源码定位 |
| :--- | :--- | :--- |
| **`PreToolUse`** | 任一 `deny` / 弃用 `block` / exit 2 / `FailurePolicy::Block` → 整体拒绝并**抑制全部 `updatedInput`**；无阻断时多个 `updatedInput` **按 `completion_order` 最后完成者胜出**（再检环境选择器不变性）；`additionalContext` 按 `configured_order` 拼接 | `events/pre_tool_use.rs:120-210` |
| **`PostToolUse`** | `should_stop`（`continue: false`）中止本轮并替换模型输出为 `PostToolUseFeedbackOutput`；`should_block`（`block`/exit 2/`FailurePolicy::Block`）扣留原输出并返回经 2,500 token 溢出控制的反馈；`additionalContext` 按 `configured_order` 拼接 | `events/post_tool_use.rs:140-260`、`engine/mod.rs:530-539`、`tools/registry.rs:1095-1135` |
| **`PermissionRequest`** | 剥离 `Environment` 来源的 `Allow` → **任意 `Deny` 立即胜出**（取 `configured_order` 首个 `Deny`）→ 无 `Deny` 取 `configured_order` 最后一个 `Allow` → 全无则 `None` 回落 Guardian / 人工 UI | `events/permission_request.rs:157-177,235-243` |
| **`UserPromptSubmit`** | `should_stop`（`continue: false` / `FailurePolicy::Block`）优先中止（仍记上下文）；`should_block`（`block` / exit 2）拒收本条用户提示；`additionalContext` 按 `configured_order` 拼接 | `events/user_prompt_submit.rs:115-210`、`session/turn.rs:1200-1245` |
| **`SessionStart` / `SubagentStart`** | 按 `configured_order` 收集明文与（仅同步 MCP `SessionStart`）密文上下文；`SessionStart` 采纳 `continue: false` 置 `should_stop`，`SubagentStart` 忽略 `continue: false` | `events/session_start.rs:160-290` |
| **`Stop` / `SubagentStop`** | **`continue: false` 压过 `decision: "block"`**（置 `should_stop` 且抑制 legacy `notify`）；否则多个 `block` 理由经 `\n\n` 合并，逐条经 2,500 token 溢出控制封装为 `HookPromptFragment` 写 `user` 历史并置 `stop_hook_active = true` 续跑（依赖脚本读取 `stop_hook_active` 或返回 `continue: false` 收敛；无硬编码续跑次数上限） | `events/stop.rs:240-430`、`engine/mod.rs:587-595`、`session/turn.rs:537,860-905` |
| **`PreCompact` / `PostCompact`** | 任一 `continue: false` 或 `FailurePolicy::Block` → `Err(CodexErr::TurnAborted)` | `events/compact.rs:110-220` |
| **`PreModelRequest` / `PostModelRequest`** | 纯观测；同步 MCP `PostModelRequest` 累加 `extra_codex_rollout_budget_units` 为 `HookCharge::{Units, Overflow}` | `events/model_request.rs:140-260` |

### 5.3 溢出落盘、明文/密文封装与 KV Cache 约束

1. **`HookOutputSpiller`**（`hooks/src/output_spill.rs:13-135`）：默认上限 `2,500` 近似 tokens（覆盖 `additionalContext`、`PostToolUse.feedback_message`、`Stop.continuation_fragments`）。5 个支持事件可配置 `additionalContextLimit`：Command 允许设 `0` 禁用或任意正值；MCP 遇 `0` 或 `> 10,000`（`MAX_MCP_HOOK_CONTEXT_TOKENS`）告警并钳制为 `10,000`（`discovery.rs:984-1016`）。超限全文落盘至 `<temp_dir>/hook_outputs/<thread_id>/<uuid>.txt`，返回预算裁剪预览 + `\n\nFull hook output saved to: <path>`。
2. **明文上下文封装**：
   - `additionalContext`（`core/src/context/hook_additional_context.rs:1-43`、`hook_runtime.rs:916-933`）：`ResponseItem::Message { role: "developer", content: [InputText] }`，附 `ContentItemKind("hooks.additional_context")` 与 `ContentItemMetadata`（`command_hook()`/`tool(ns)`/`harness()`）。
   - `HookPromptFragment`（`protocol/src/items.rs:780-834`）：`role: "user"` 下的 `<hook_prompt hook_run_id="...">text</hook_prompt>`。
3. **加密上下文封装**（`hooks/src/context.rs`、`hook_runtime.rs:934-968`、`scenarios_encrypted_hooks.rs`）：
   - 仅同步 MCP `SessionStart` 返回 `_meta: { "codex/encryptedContent": true }`，总计 ≤ `40,000` 字节，绕过 `HookOutputSpiller`，完全排除出 `HookCompletedEvent.run.entries`（UI/日志/通知均不可见）。
   - 以 `ResponseItem::FunctionCallOutput { id: None, call_id: None, name: Some(tool), namespace, output: [EncryptedContent], internal_chat_message_metadata_passthrough }` 写入历史并随 rollout 持久化，支持冷恢复重放。
4. **KV Cache 稳定性**：全部 Hook 上下文均严格 append-only 追加于历史尾部（`SessionStart` 在首条用户消息前、`UserPromptSubmit` 紧随用户提示、工具 Hook 在工具边界、异步 Hook 在 Turn/采样安全边界），不改写既有前缀。

---

## 六、协议、App-Server、TUI、Exec、可观测性与 TS SDK

1. **App-Server 协议 v2**（`app-server-protocol/src/protocol/v2/{hook.rs, plugin.rs, config.rs}`、`app-server/src/{request_processors/catalog_processor.rs:70-130,645-760, bespoke_event_handling.rs:1140-1168, config_manager_service.rs:455-485}`）：
   - `hooks/list` 按事件返回清单、信任状态、当前指纹与 `HookErrorInfo`，过滤全部 `builtin: true`。
   - `HookStartedNotification` / `HookCompletedNotification` 仅向 `!builtin && execution_mode == Sync` 广播（`hook_runtime.rs:970-972`）。
2. **TUI 交互与渲染**：
   - **启动审阅**（`tui/src/startup_hooks_review.rs:1-500`、`hooks_rpc.rs`）：三选项（Review hooks / Trust all and continue / Continue without trusting）；`"Trust all"` 强制显式按键 Enter 确认，防止数字键或 OSC 转义序列误批准（L273-276, L435-461）。
   - **`/hooks` 浏览器**（`tui/src/bottom_pane/{hooks_browser_view.rs, hooks_browser_render.rs}`）：Events 总览页 + Handlers 详情页，托管 Hook 标示 `"Managed (always on)"` 只读。
   - **防闪烁 Live/History Cell**（`chatwidget/hook_lifecycle.rs:1-151`、`history_cell/hook_cell.rs:1-783`）：四态机 `PendingReveal(300ms) -> VisibleRunning -> QuietLinger(600ms) -> Completed`；静默成功不入历史；`HookOutputEntryKind::Context` 永不在 TUI 展示；`Warning` 支持 ANSI 渲染；`Failed`/`Blocked`/`Stopped` 红点展示全部非 `Context` 条目。
3. **`codex exec` 与可观测性**：
   - `codex exec` Human 模式向 `stderr` 打印 `hook: <Event> [<Status>]`（`event_processor_with_human_output.rs:275-315`）；JSONL 模式显式丢弃 `HookStarted`/`HookCompleted`（`event_processor_with_jsonl_output.rs:478-480`）。
   - Analytics 上报 `codex_hook_run`（`HookRunFact`），OTel 暴露 `codex.hooks.run` 与 `codex.hooks.run.duration_ms`（`otel/src/metrics/names.rs:87-88`、`hook_runtime.rs:1026-1127,1280-1384`），覆盖全部 Hook（含 `builtin` 与 `Async`）。
4. **`sdk/typescript/`**：零专用 Hook API、事件或信任标志；经 `codex exec --experimental-json` 运行，由于 JSONL 处理器主动丢弃 Hook 事件，TS SDK 不暴露运行态 Hook 通知，仅能经通用 `CodexOptions.config`（`--config key=value`）间接改写配置。

---

## 七、核心源码路径与关键符号索引

| 领域 | 源码路径（相对 `D:\Code\Github\codex\codex-rs\`） | 核心符号 |
| :--- | :--- | :--- |
| **引擎门面与配置** | `hooks/src/{lib.rs, registry.rs, config_rules.rs, declarations.rs, legacy_notify.rs, output_spill.rs, schema.rs}` | `Hooks`, `HooksConfig`, `HOOK_EVENT_NAMES_WITH_MATCHERS`, `HookOutputSpiller`, `HookEvent::AfterAgent` |
| **发现、指纹与匹配** | `hooks/src/engine/{mod.rs, discovery.rs, matcher.rs, plugin_fingerprint.rs, plugin_trust.rs}` | `ClaudeHooksEngine`, `HandlerSourcePath`, `NormalizedHookIdentity`, `version_for_toml`, `plugin_content_hash` |
| **执行与调度** | `hooks/src/engine/{dispatcher.rs, command_runner.rs, mcp_runner.rs, output_parser.rs}` | `MAX_CONCURRENT_ASYNC_HOOKS`, `ProcessTreeGuard`, `MAX_ENCRYPTED_CONTEXT_BYTES`, `can_apply_control_effects` |
| **事件处理** | `hooks/src/events/{common.rs, pre_tool_use.rs, post_tool_use.rs, permission_request.rs, session_start.rs, session_end.rs, user_prompt_submit.rs, stop.rs, compact.rs, interrupt.rs, model_request.rs}` | `apply_failure_policy`, `resolve_permission_request_decision`, `ModelRequestHookInput`, `HookCharge` |
| **配置与托管层** | `config/src/{hook_config.rs, requirements_layers/hooks.rs, requirements_layers/stack.rs, config_requirements.rs, loader/mod.rs, state.rs}` | `HooksConfigToml`, `ManagedHooksRequirementsToml`, `hooks_config_folder_override`, `allow_managed_hooks_only` |
| **Core 运行时与工具** | `core/src/{hook_runtime.rs, hook_runtime/sampling.rs, hook_environment_executor.rs, hook_mcp_executor.rs, context/hook_additional_context.rs}`、`core/src/tools/{hook_names.rs, registry.rs, approvals.rs, native_tool_review.rs}` | `SamplingRequest`, `CoreHookEnvironmentExecutor`, `MAX_HOOK_OUTPUT_BYTES`, `capture_app_hook_admission`, `drain_async_hook_results`, `preserve_hook_selector` |
| **内置与迁移** | `plugin/src/bundled_hooks.rs`、`core-plugins/src/executor_hooks.rs`、`external-agent-migration/src/{hooks_common.rs, hooks_cla.rs, hooks_cur.rs}` | `codex-dream-memory@openai-bundled`, `ExecutorScoped`, `HookMigration` |
| **协议、UI 与可观测** | `protocol/src/{hooks.rs, protocol.rs, items.rs, models/mcp_content.rs}`、`app-server-protocol/src/protocol/v2/hook.rs`、`tui/src/{startup_hooks_review.rs, bottom_pane/hooks_browser_view.rs, chatwidget/hook_lifecycle.rs, history_cell/hook_cell.rs}` | `HookEventName`, `HookFailurePolicy`, `HookTrustStatus`, `HookPromptFragment`, `HookRunSummary`, `codex.hooks.run` |
