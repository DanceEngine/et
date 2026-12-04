# Grok Build Hook 机制分析

- **分析目标**：`G:\BACK\code\agent\grok-build`（主线 108-crate Rust Workspace；附辅线 TypeScript 分支 `grok-bot-0.18-reconstructed/source/` 架构对照）
- **路径约定**：除显式标明 `grok-bot-0.18-reconstructed/...` 外，文中相对路径均相对于 `G:\BACK\code\agent\grok-build\`

---

## 一、四套独立 Hook 子系统边界与核心安全不变量

### 1.1 主线 Workspace 四套独立子系统澄清

Grok Build 主线代码中存在四套职责正交的 Hook 子系统，各自独立演化与治理：

| 子系统 | 核心 Crates / 文件 | 职责与边界 |
| :--- | :--- | :--- |
| **① 生命周期 Hook 引擎（核心主线）** | `xai-grok-hooks`、`xai-hooks-plugins-types`、`xai-grok-config`、`xai-grok-permission-rules`、`xai-grok-workspace`、`xai-grok-workspace-types`、`xai-grok-agent`、`xai-grok-external-agent-migration`、`xai-grok-sandbox`、`xai-grok-shell`、`xai-grok-telemetry` | 覆盖用户、项目、插件、托管策略与 ACP 客户端的 15 规范生命周期事件（+ 1 兼容别名 `SubagentEnd`）的发现、信任、托管治理、匹配、执行与结果归约 |
| **② Hub Harness→Tool-Server 中继协议** | `crates/common/xai-tool-protocol/src/{hook.rs, turn_hook.rs}`、`xai-computer-hub-sdk/src/harness.rs`、`xai-grok-workspace/src/{hub_server.rs, handle.rs, workspace_ops.rs}` | `xai-tool-protocol/src/hook.rs` 定义的是 Harness 发往远端工具服务端的控制帧 `HookEvent::{Cancel, Pause, Resume, SessionEnded, Custom}`（非工具前后拦截 trait）；`turn_hook.rs` 寄宿于 `Custom` 承载 `before_turn` / `after_turn` / `turn_hook`（YOLO 状态同步与 Artifact 上传确认） |
| **③ Pager UI 通知 Hook** | `xai-grok-pager/src/notifications/hooks.rs` | 独立配置 `[ui.notifications.hooks]`，以 `std::thread::spawn` + `sh -c` 触发桌面/终端事件回调，注入 `GROK_EVENT`/`GROK_MESSAGE`/`GROK_SESSION_ID`；**不受 `allow_managed_hooks_only` 管辖**，但由 `PATCH_STRIP_PATHS` 禁止通过运行期配置补丁注入 |
| **④ 内部代码钩子** | `xai-grok-shell/src/session/memory/hooks.rs`、`xai-grok-pager/src/minimal/hook.rs` | 前者在 `Shutdown` 时做零 LLM 每日摘要落盘（`MIN_USER_MESSAGES = 3`, `MIN_TOTAL_QUERY_BYTES = 50`）；后者以 `OnceLock<MinimalHooks>` 打破 Cargo 循环依赖 |

### 1.2 十二条核心共识与安全不变量

| # | 共识维度 | 核心不变量 | 实现机制与源码定位 |
| :--- | :--- | :--- | :--- |
| 1 | **Fail-Open 主线 + 退出码 2 强阻断 + 6 处结构 Fail-Closed** | 命令崩溃/超时/非 0 非 2 退出码/HTTP 失败/畸形 JSON 均 fail-open；退出码 `2`（`GATE_EXIT_CODE`）强制阻断；6 处结构边界强制 fail-closed | Fail-Closed 边界：① `updatedInput` 校验失败或篡改 `UseTool` 目标/注入 `source_path`（`HookBlockCause::UnusableRewrite`，`tool_calls.rs:1386-1444`）；② 跨进程还原非法正则编为 `HookMatcher::never()`（`discovery.rs:101-125`）；③ `ManagedPolicy` 任一层损坏/冲突锁死 `allow_managed_hooks_only`（`managed_policy/mod.rs:155-230`）；④ 未信任目录屏蔽项目 Hook；⑤ `env_overlay` 白名单剥离 `hooks`；⑥ `hook_write_deny.rs` 遇 symlink/hardlink/快照失配拒启沙箱 |
| 2 | **`HookHealth` 二态机单向剥离** | 仅 `Healthy`（exit 0 / HTTP 2xx）允许改写输入输出或注入上下文；`Broken`（含 exit 2）经 `drop_if_broken` 剥离 `updatedInput`/`additionalContext`/`updatedToolOutput`/`updatedMCPToolOutput`，仅保留 `Deny`/`block_reason` | `xai-grok-hooks/src/runner/mod.rs:276-286,357-368,518-538`（源码无 `Degraded` 变体） |
| 3 | **6 级 `ManagedPolicy` + `allowManagedHooksOnly` + 高权威去重** | `Mdm > SystemRequirements > SystemManaged > UserRequirements > UserManaged > Vendor` 只收紧不放松；去重按 `authority_rank()`（7→0）保留最高来源；托管 Hook `pinned: true` 禁关 | `xai-grok-config/src/global_hook_sources.rs:18-88`；`xai-grok-hooks/src/discovery.rs:514-540`；`xai-grok-workspace/src/permission/managed_hooks.rs`；`managed_hooks_tests.rs:103-270` |
| 4 | **Folder Trust 屏蔽与 `SessionStart` 延迟派发** | 未受信任仓库屏蔽 `.ocra/hooks`、`.claude/settings*.json`、`.cursor/hooks.json`、项目插件与项目 Agent 内联 Hook；`SessionStart` 延迟至首 Prompt / Trust 决议后再热重载并派发 | `xai-grok-workspace/src/folder_trust.rs:389-525`；`xai-grok-shell/src/session/acp_session_impl/run_loop.rs:1918-1970`；`tests/session_create_hook_deferral.rs` |
| 5 | **Hook 防篡改写保护（bwrap + seccomp + `ST_RDONLY`）** | 除 `Devbox`/`Off` 外全部沙箱 Profile 强制启用三阶段抗 TOCTOU 写保护，封锁 Hook 目录与信任边界文件 | `xai-grok-sandbox/src/{hook_write_deny.rs:1-449, command/protected.rs:164-217}`；`global_hook_sources.rs` |
| 6 | **HTTP SSRF / 禁重定向 / 凭据脱敏** | 仅允许 `https://`；硬禁用重定向；变量先展开再查全部 DNS A/AAAA 拦截内网/链路/CGNAT/ULA/IPv4-mapped IPv6（显式放行 `127.0.0.0/8` 与 `::1`）；错误调用 `e.without_url()` | `xai-grok-hooks/src/runner/http.rs:58-245` |
| 7 | **`PreToolUse` `Ask` 压过 YOLO（`hook_forced_prompt`）** | `PolicyDeny` 仍最高优先；`PreToolUse` 返回 `Ask` 置 `hook_forced_prompt = true`，强制穿透 YOLO、会话授权、策略 Allow、Auto 快路径/分类器、沙箱 Bash 自动放行与 Plan 自动批准 | `xai-grok-workspace/src/permission/manager/mod.rs:756-1370`；`tool_calls.rs:1741` |
| 8 | **MCP 参数 Coercion 二次门禁与 `UseTool` 防重路由** | `updatedInput` 禁改 `UseTool` 的 `dispatch_target_name` 或注入 `source_path`；MCP 参数类型强制转换若改变了 `raw_input`，完整重跑 `apply_pre_tool_use_gate` | `xai-grok-shell/src/session/acp_session_impl/tool_calls.rs:1386-1444,1660-1712` |
| 9 | **ACP Client Hook 并发委派与隔离** | 经 `_meta["x.ai/hooks"]` 注册，观测走 `x.ai/hooks/event`，门禁走并发 RPC `x.ai/hooks/run`（`PreToolUse` 首 `deny` 短路，`Stop`/`PostToolUse` 按注册序归约）；不受 `allow_managed_hooks_only` 屏蔽 | `xai-grok-shell/src/extensions/hooks.rs`、`session/acp_session/hooks.rs`、`client_hooks_tests.rs` |
| 10 | **Hub 转发排除 `PreToolUse`** | `hub_hook_kind` 为除 `PreToolUse` 外的 14 事件生成 `"hook.{event}"` 转发 Hub，`PreToolUse` 恒不上送 | `xai-grok-hooks/src/event.rs:133-179`、`dispatcher.rs:1069` |
| 11 | **Stop 8 次硬上限 + `TurnReport` 单次认领** | 每 Turn 最多续跑 `MAX_STOP_HOOK_CONTINUATIONS_PER_TURN = 8` 次并置 `stopHookActive = true`；`TurnReport` epoch 认领保证 `Stop`/`StopFailure`/`StopCancelled` 互斥且至多提交一次 | `xai-grok-shell/src/session/acp_session_impl/{stop_gate.rs:9, turn_end_hooks.rs}` |
| 12 | **全进程树隔离、网络限制与延迟收割** | 子进程经 `detach_command` 建独立进程组 + `restrict_child_network` + `ProcessScope` + `HookProcessGuard`（Drop 杀整组并入队 `500ms` 延迟收割）+ `kill_on_drop(true)` | `xai-grok-hooks/src/runner/command.rs:42-170` |

---

## 二、Hook 事件全集、Envelope 契约与 Hub 桥接

### 2.1 `HookEventName` 15 规范事件 + 1 别名全表

源码定义：`crates/codegen/xai-grok-hooks/src/event.rs:78-220`（Wire DTO 见 `crates/codegen/xai-hooks-plugins-types/src/lib.rs:15-40`，含 `#[serde(other)] Unknown`）。

| # | 规范变体（`display`） | `GateKind` | `MatcherPolicy` & 目标 | `hub_forward` | 默认超时 | 兼容别名 | 触发源码定位 | 决策/输出能力与运行时副作用 |
| :--- | :--- | :--- | :--- | :---: | :---: | :--- | :--- | :--- |
| 1 | `PreToolUse` (`pre_tool_use`) | `Tool` | `Tested`：`tool_name`（含双向别名） | **false** | `5s` | `preToolUse`, `beforeShellExecution`, `beforeMCPExecution`, `beforeReadFile` | `tool_calls.rs:1292-1460`（+ MCP coercion 二次触发 `1660-1712`） | `allow`/`deny`/`ask`/`defer`、`reason`、`updatedInput`（覆盖入参并重校验）、`additionalContext`（工具后追加 `<system-reminder>`）、`systemMessage`。`Deny` 短路返因给模型；`Ask` 设 `hook_forced_prompt` 压过 YOLO |
| 2 | `PostToolUse` (`post_tool_use`) | `PostTool` | `Tested`：`tool_name`（含别名） | true | `600s` | `postToolUse`, `afterShellExecution`, `afterMCPExecution`, `afterFileEdit`, `afterAgentResponse`, `afterAgentThought` | `tool_calls.rs:1900-1955`、`post_tool_use_delivery.rs`（工具成功返回） | `decision: "block"`+`reason`（反馈模型不回滚）、`additionalContext`、`updatedToolOutput`（内置/MCP）/`updatedMCPToolOutput`（仅 MCP，≤ 64 KiB，仅替换送给模型的输出，Transcript/UI 保留原值）、`systemMessage` |
| 3 | `UserPromptSubmit` (`user_prompt_submit`) | `Prompt` | `Ignored` | true | `30s` | `beforeSubmitPrompt` | `turn.rs:910-975` | `decision: "block"` / `continue: false` + `reason`/`stopReason`（阻断提交，用户可见，不入模型上下文）、`additionalContext`（`<system-reminder>`）、`systemMessage` |
| 4 | `Stop` (`stop`) | `Stop` | `Ignored` | true | `600s` | — | `turn.rs:1380-1445`、`stop_gate.rs`、`turn_end_hooks.rs` | `continue: false`+`stopReason`（强制停机压过一切 `block`）；`decision: "block"`+`reason`（阻断停机并续跑，每 Turn ≤ 8 次）；`additionalContext`、`systemMessage` |
| 5 | `SubagentStop` (`subagent_stop`) + `SubagentEnd` | `Stop` | `Tested`：`subagent_type` | true | `600s` | `SubagentEnd`（`canonical()` 归并） | 同 `Stop`（子代理） | 同 `Stop`；`agent:<name>` frontmatter 中的 `Stop` 自动重映射为 `SubagentStop` |
| 6 | `SessionStart` (`session_start`) | `Observe` | `Tested`：`source`（`new`/`load`） | true | `5s` | — | `run_loop.rs:1918-1970`（`DeferredStart`；子代理不触发） | 纯观测 + `systemMessage`（**源码无 `additionalContext` 注入、无 `env`/`CLAUDE_ENV_FILE` 导出**） |
| 7 | `SessionEnd` (`session_end`) | `Observe` | `Tested`：`reason` | true | `1500ms`（可配 `GROK_SESSION_END_HOOKS_TIMEOUT_MS` ≤ 60s） | — | `run_loop.rs` Shutdown / `acp_session/hooks.rs` | 纯观测 + `systemMessage`；紧接在 `5s` `SESSION_END_STOP_BUDGET` 内跑 observe-only `Stop`（`demote_ignored_blocks` 剥离阻断） |
| 8 | `PostToolUseFailure` (`post_tool_use_failure`) | `Observe`（调度传 `GateKind::PostTool`） | `Tested`：`tool_name`（含别名） | true | `5s` | — | `tool_calls.rs:1840-1900`（硬派发错或 MCP `is_error`；**内置工具非零逻辑错误走 `PostToolUse`**） | 仅提取 `additionalContext` 注入模型，丢弃 `block` 与输出改写（`dispatcher.rs:885-960`）；与 `PostToolUse` 严格互斥 |
| 9 | `PermissionDenied` (`permission_denied`) | `Observe` | `Tested`：`tool_name`（含别名） | true | `5s` | — | `tool_calls.rs:1760-1790`（`PolicyDeny` 或 `Reject`；`Cancelled` 不触发） | 纯观测 + `systemMessage`（含 `tool_name`, `tool_input`, `reason`, `source: "policy" \| "user"`） |
| 10 | `StopFailure` (`stop_failure`) | `Observe` | `Tested`：`error`（`StopFailureKind` 6 值） | true | `5s` | — | `turn_end_hooks.rs` | 纯观测；`error`: `rate_limit`/`authentication_failed`/`invalid_request`/`server_error`/`max_output_tokens`/`unknown`；消耗 `TurnReport` claim |
| 11 | `StopCancelled` (`stop_cancelled`) | `Observe` | `Tested`：`reason`（`StopCancelledReason` 6 值） | true | `5s` | — | `turn_end_hooks.rs` | 纯观测；`reason`: `user_interrupt`/`permission_rejected`/`permission_cancelled`/`max_turns`/`no_progress`/`unknown` + 派生 `cancelledBy`（`user`/`system`）；消耗 `TurnReport` claim |
| 12 | `Notification` (`notification`) | `Observe` | `Tested`：`notification_type` | true | `5s` | — | `updates.rs:720-780,920-975`、`idle_prompt.rs`（默认 60s 去抖） | 纯观测（`permission_prompt`/`agent_error`/`idle_prompt`）；注意避开 `RefCell` 跨 `.await` 重入 |
| 13 | `SubagentStart` (`subagent_start`) | `Observe` | `Tested`：`subagent_type` | true | `5s` | — | `subagent/handle_request.rs:1345-1405` | 纯观测（含 `agent_id`, `subagent_type`, 截断 `prompt`） |
| 14 | `PreCompact` (`pre_compact`) | `Observe` | `Tested`：`source`（`manual`/`auto`） | true | `5s` | — | `session/compaction.rs:975-1008` | 纯观测（`source`, `trigger`, `token_count` 等） |
| 15 | `PostCompact` (`post_compact`) | `Observe` | `Tested`：`source`（`manual`/`auto`） | true | `5s` | — | `session/compaction.rs:2020-2048` | 纯观测（压缩前后 token 估算与摘要信息） |

### 2.2 Envelope 线格式、双命名兼容与截断（`event.rs:230-560`）

- **权威字段（camelCase）**：`hookEventName`（snake_case）、`sessionId`、`cwd`、`timestamp`（RFC3339）、`permissionMode?`、`transcriptPath?`、`agentId?`、`agentType?` + 扁平化 `HookPayload`。
- **Claude 兼容补全（`to_hook_json` & `SNAKE_CASE_ALIASES`）**：仅当目标键不存在时增补 10 项 snake_case 别名（`sessionId -> session_id`、`toolName -> tool_name`、`toolInput -> tool_input`、`toolResult -> tool_response`、`toolUseId -> tool_use_id`、`permissionMode -> permission_mode`、`transcriptPath -> transcript_path`、`stopHookActive -> stop_hook_active`、`agentId -> agent_id`、`agentType -> agent_type`），并额外补写 PascalCase 的 `hook_event_name`。
- **载荷截断**：`MAX_PAYLOAD_SIZE = 128 KiB`，超限递归裁剪文本并置 `_truncated: true`；`MAX_ASSISTANT_MESSAGE_CHARS = 32_768`、`MAX_STOP_ENTRY_TEXT_CHARS = 1000`、`MAX_CANCEL_TRIGGER_CHARS = 64`。

### 2.3 Hub 控制面 `xai-tool-protocol` 桥接边界

- `xai-tool-protocol/src/turn_hook.rs` 承载在 `HookEvent::Custom` 之上，定义 fire-and-forget `before_turn`/`after_turn` 及请求-响应 `turn_hook`（返回 `HookReply { injections, control: TurnControl::{Auto, ForceContinue, ForceStop}, after_turn_ack }`）。
- Harness 端 `xai-computer-hub-sdk/src/harness.rs:1530-1640` 以硬编码 `TURN_HOOK_TIMEOUT = 10s` 发送；Workspace 端 `hub_server.rs:1165-1290` / `handle.rs:1348-1393` 仅执行 `on_before_turn`（同步 YOLO 状态）与 `process_after_turn`（等待 Artifact 入队），当前恒返空 `injections` 与 `TurnControl::Auto`。
- 跨进程快照同步：`xai-grok-workspace-types/src/rpc/hooks.rs` 提供 `workspace.hook_registry` RPC（`HookRegistryWire`）供远端 Workspace 进程拉取并重建本地 `HookRegistry`。

---

## 三、Handler 类型与执行引擎

### 3.1 真实支持矩阵（`config.rs:186-215`, `error.rs:1-75`, `hooks_cla.rs:35-60`）

| Handler 类型 | 状态 | 说明 |
| :--- | :--- | :--- |
| `command` | **完整实现** | 直接执行或 Shell 包装，stdin JSON，stdout/stderr 各自 1 MiB 上限 |
| `http` | **完整实现** | HTTPS POST JSON，内置 SSRF 检查与禁重定向 |
| `prompt` / `agent` | **未实现（显式报错）** | 解析期返回 `HookError::UnsupportedHandlerType` |
| ACP Client Callback | **完整实现** | 独立于文件配置，经会话 `_meta["x.ai/hooks"]` 注册，反向 RPC `x.ai/hooks/run` / 单向 `x.ai/hooks/event` |
| Plugin Hook | **复用 `command`/`http`** | 经 `xai-grok-agent/src/plugins/hooks_adapter.rs` 转为标准 `HookSpec` 并注入插件变量 |

### 3.2 `command` Runner（`runner/command.rs`, `env_expand.rs`）

1. **执行形态判定**（`runner/command.rs:220-430`）：命令含元字符 `' '`、`|`、`&`、`;`、`>`、`<`、`$` 或以 `~` 开头走 Shell（Unix `sh -c`，Windows PowerShell 且自动将未转义 `$VAR` 改写为 `$env:VAR`）；否则直接执行，相对路径相对 `spec.source_dir` 解析并预检 `.exists()`。
2. **变量展开与未定义预检**（`env_expand.rs:1-705`、`command.rs:175-218`）：使用随机化 PUA 哨兵保护 POSIX 修饰符（`${VAR:-default}` 等）；命令加载期不强行展开，运行前调用 `find_unresolved_env_vars`（排除修饰符形式、已知环境与脚本内 `VAR=...`/`read` 局部赋值）拦截裸未定义变量。
3. **环境变量注入序（低 → 高）**（`config.rs:70-95,580-615`、`hooks_adapter.rs:220-260`、`command.rs:435-485`）：
   - ① `handler.env`（加载期经 `strip_reserved_env_keys` 剥离全部保留键）；
   - ② 插件变量：`GROK_PLUGIN_ROOT`、`CLAUDE_PLUGIN_ROOT`、`GROK_PLUGIN_DATA`、`CLAUDE_PLUGIN_DATA`；
   - ③ Runner 强制注入（`RUNNER_ALWAYS_SET_ENV`）：`GROK_HOOK_EVENT`、`GROK_HOOK_NAME`、`GROK_SESSION_ID`、`GROK_WORKSPACE_ROOT`、`CLAUDE_PROJECT_DIR`（**无 `CLAUDE_ENV_FILE`**）。
4. **IO、超时与进程树回收**（`command.rs:39-170,490-615`）：`cwd` 为会话工作目录；stdout/stderr 各截断至 `MAX_OUTPUT_BYTES = 1 MiB`；`detach_command` + `restrict_child_network` + `ProcessScope` + `HookProcessGuard`（超时/取消 Drop 杀整个进程组并入队 `HOOK_GROUP_REAP = 500ms` 延迟收割）+ `kill_on_drop(true)`。
5. **退出码、健康态与 JSON 语义矩阵**（`command.rs:640-920`、`runner/mod.rs:276-666`）：

| `GateKind` | 退出码 `0`（`Healthy`） | 退出码 `2`（`GATE_EXIT_CODE`，**`Broken`**） | 其他非 0（`Broken`） |
| :--- | :--- | :--- | :--- |
| **`Tool` (`PreToolUse`)** | 解析 `GateHookJson`（`hookSpecificOutput` 及顶层兼容键）：`allow`/`deny`/`ask`/`defer`、`updatedInput`、`additionalContext`、`systemMessage`；非 Object `updatedInput` 告警丢弃但保留 `Allow`/`Ask` | **无论 stdout 返回 `allow`/`ask`/`defer` 一律强制升级 `Deny`**（stderr 回退 reason）；`drop_if_broken` 剥离 `updatedInput`/`additionalContext` | stdout 合法 JSON 且为 `deny`/`block` 则保留 `Deny`；否则 fail-open 为 `Allow`，剥离改写与上下文 |
| **`Prompt` (`UserPromptSubmit`)** | `decision: "block"` / `continue: false` 阻断；提取 `additionalContext`/`systemMessage` | **即使 JSON 非法仍强制 `Block`**（stderr 回退原因）；剥离 `additionalContext` | JSON 显式阻断则 `Block`；否则 fail-open，剥离上下文 |
| **`Stop` (`Stop`/`SubagentStop`)** | `continue: false`（`PreventContinuation`）压过 `decision: "block"`；提取 `additionalContext`/`systemMessage` | 强制 `Block`（除非 JSON 显式 `continue: false`）；剥离 `additionalContext` | fail-open（除非 JSON 显式阻断/停机）；剥离上下文 |
| **`PostTool` (`PostToolUse` / `PostToolUseFailure`)** | 提取 `block`、`additionalContext`、`updatedToolOutput`、`updatedMCPToolOutput`、`systemMessage` | stderr 回退为 `block_reason`；因标记 `Broken`，剥离 `additionalContext` 与输出改写 | 仅保留 JSON 显式 `block_reason`；剥离上下文与输出改写 |
| **`Observe`** | 提取 `systemMessage` | 记失败不阻断 | 记失败不阻断 |

### 3.3 `http` Runner（`runner/http.rs:1-800`）

- **运行期先展开后校验**：每次调用先用 `extra_env` + 5 个 Runner 变量展开 `spec.url`，再调用 `validate_hook_url` 校验。
- **SSRF 与传输安全**：强制 `https://`；`reqwest::redirect::Policy::none()` 硬禁重定向；解析主机名全部 A/AAAA 记录并拦截 RFC1918（`10/8`, `172.16/12`, `192.168/16`）、Link-Local（`169.254/16`, `fe80::/10`）、CGNAT（`100.64/10`）、Unspecified（`0.0.0.0`, `::`）、Broadcast/Doc、IPv6 ULA（`fc00::/7`）及 IPv4-mapped IPv6（`::ffff:x.x.x.x`）；**显式放行 Loopback（`127.0.0.0/8`, `::1`）**；源码注释明示校验在 DNS 解析期而非连接 socket 绑定 IP（理论存在 DNS rebinding 窗口）。
- **字段与脱敏**：不支持自定义 `headers` 或 URL 白名单，仅发 `Content-Type: application/json`；响应体经 `read_body_capped` 限 `1 MiB`；传输错误调用 `e.without_url()` 且日志仅打印未展开的 `spec.url_raw`；`2xx` 为 `Healthy`，非 `2xx` 为 `Broken`（复用同表 `drop_if_broken`）。

### 3.4 ACP Client Hooks 委派协议（`extensions/hooks.rs`, `acp_session/hooks.rs`, `client_hooks_tests.rs`）

- 注册：经 `session/new` 或 `session/load` 的 `_meta["x.ai/hooks"]` 传入 `{ matcher?, hookCallbackIds, timeout? }`（单位秒，上限 `600s`；默认 `PreToolUse`/`Prompt` `30s`，`Stop`/`PostToolUse` `600s`），主会话注册自动继承给子代理（`client_hooks_tests.rs:194`）。
- 覆盖面：`ADVERTISED_BLOCKING_EVENTS` 仅声明 `PreToolUse`/`Stop`/`SubagentStop`，实际在 `PostToolUse` 也执行反向 RPC 门禁并合并 `block`/`additionalContext`（`client_hooks_tests.rs:812,960`）。
- 并发调度：观测事件发单向 `x.ai/hooks/event`；门禁事件按 `callback_id` 去重后经 `FuturesUnordered` 并发调用 `x.ai/hooks/run`：
  - `PreToolUse`：遇首个 `deny`/`block` **立即短路**；仅支持 `deny`/`block`（遇 `ask` 告警并 fail-open，不支持 `updatedInput`/`additionalContext`）。
  - `Stop`/`SubagentStop`/`PostToolUse`：等待全部完成后由 `ordered_client_gate_responses` **严格按注册序归约**；若本地 Hook 已返回 `continue: false`，跳过 Client `Stop` 门禁仅发单向通知（`client_hooks_tests.rs:1136`）。
- **治理边界**：ACP Client Hooks 不经过 `HookRegistry`/`DisabledHooks`，不受 `allow_managed_hooks_only` 限制。

---

## 四、配置发现、去重权威序、Managed Policy 与 Folder Trust

### 4.1 配置加载层级与 `HookProvenance` 9 变体权威序

发现链路：`xai-grok-workspace/src/hook_inputs.rs` → `xai-grok-hooks/src/discovery.rs:341-460` → `xai-grok-config/src/{loader.rs:384-499, global_hook_sources.rs:18-380}`。

1. **TOML 配置层（高 → 低）**：System `requirements.toml`（`Requirements` / 签名通过为 `SignedRequirements`，rank `7`，Unix 非 root 属主触发 `warn_unless_root_owned`）→ User `requirements.toml`（`UserRequirements`, rank `4`）→ System `managed_config.toml`（`SystemManaged`, rank `6`）→ User `managed_config.toml`（`Managed`, rank `5`）→ User `config.toml`（`User`, rank `3`）。
2. **全局文件源**：`$GROK_HOME/hooks`、`$GROK_HOME/hooks-paths`（每行绝对路径）、`~/.claude/settings(.local).json`（未导入标记时）、`~/.cursor/hooks.json`（`File`, rank `2`）。
3. **项目文件源（受 `Trust::Trusted` 门控，基准为 Git Worktree 根）**：`<git_root>/.claude/settings(.local).json`（未导入时）、`<git_root>/.ocra/hooks`、`<git_root>/.cursor/hooks.json`。
4. **插件 Hook（`Plugin`, rank `1`）**：经 `xai-grok-agent/src/plugins/hooks_adapter.rs` 加载与热替换（`PluginHookSource::{Registry, Parent}`）。
5. **Agent Frontmatter 内联 Hook**：命名空间 `agent:<name>`；项目 Agent 内联 Hook 受 Folder Trust 门控；插件 Agent 忽略内联 Hook；`Stop` 自动映射为 `SubagentStop`。

- **去重键**（`discovery.rs:514-540`）：`(event.canonical(), command_raw, url_raw, configured_matcher)`（不含 `timeout_ms`/`extra_env`），高 `authority_rank()` 先入队并保留其 `HookProvenance`（阻止低权限层用相同声明降级托管 Hook）。
- **托管判定**：仅 `SignedRequirements`(7)、`Requirements`(7)、`SystemManaged`(6) 的 `is_managed_policy() == true`。
- **Claude 迁移去重**（`hooks_cla.rs:1-218`, `claude_import.rs`）：仅迁移 `type == "command"` 至 `<git_root>/.ocra/hooks/imported-from-claude.json` 并写入 `ClaudeImport::Imported` 标记，停止实时扫描 `.claude/settings*.json` 防重复触发。

### 4.2 6 级 `ManagedPolicy`、Folder Trust 与覆盖隔离

1. **`ManagedPolicy`（`managed_policy/{mod.rs, layer.rs, parse.rs}`, `managed_hooks.rs`, `managed_hooks_tests.rs`）**：
   - 6 级 Tier：`Mdm > SystemRequirements > SystemManaged > UserRequirements > UserManaged > Vendor`（只收紧不放松）。
   - `BoolPin::NonManagedHooks` 对应 `allow_managed_hooks_only` / `allowManagedHooksOnly`；任一层开启或解析失败/键冲突即 fail-closed 锁定：`DisabledHooks.managed_only = true` 令所有非托管 Hook 触发 `HookSkipReason::ManagedOnly`；UI/Action 拒绝禁用托管 Hook，锁定态下批量启用若含任一非托管 Hook 整批拒绝（仍允许禁用非托管 Hook）。
2. **Folder Trust 与延迟热重载**（`folder_trust.rs:389-525`, `run_loop.rs:1918-1970`, `session_create_hook_deferral.rs`）：
   - 单扫描器 `collect_repo_config_kinds` 以类型无关存在性探测 `path_present_or_uncertain` 识别 `.ocra/hooks`、`.cursor/hooks.json`（含目录、悬空软链、权限错）、沿 cwd-to-root 链的 `.claude/settings*.json` 与项目插件目录。
   - `SessionStart` 不在 `session/new` 内同步跑，而是挂起 `DeferredStart`；交互信任确认后执行 `reload_hooks_impl` / `apply_plugin_registry_snapshot` 热重载并推 `HooksChanged`，再派发 `SessionStart`。
3. **环境变量与补丁隔离**：`env_overlay.rs:34-90` 白名单 `OVERLAY_ALLOW_PATHS` 剥离 `hooks` 与 `ui.notifications.hooks`；`config_override.rs` `PATCH_STRIP_PATHS` 剥离运行期配置补丁中的 `ui.notifications.hooks`。

---

## 五、匹配器、调度归约与 Stop 反循环机制

### 5.1 匹配器与 33 项双向工具别名

- **`HookMatcher` 四形态**（`matcher.rs:1-195`）：`All`（`None`/`""`/`*`/`.`/`.*`）、`Never`（非法正则 fail-closed 占位）、`Exact(Vec<String>)`（`|` 分隔字面量，大小写敏感）、`Regex(regex::Regex)`（含元字符，大小写敏感子串匹配）。
- **工具名展开**（`xai-grok-tools/src/types/claude_alias.rs:1-143`）：先将 `UseTool` 还原为 `dispatch_target_name`，再查 `CLAUDE_TOOLS` 33 项映射表双向展开候选集（如 `Bash` ↔ `run_terminal_command`、`Read` ↔ `view_file`/`hashline_read`、`Edit` ↔ `edit_file`/`hashline_edit`/`apply_patch`、`Write` ↔ `create_file`/`write`、`Grep` ↔ `grep_search`/`hashline_grep`、`Glob` ↔ `glob_files`/`find_files`、`Task`/`Agent` ↔ `spawn_agent`；`LS` 映射为空切片，`ListDir` 不在表中）。

### 5.2 顺序/并发调度与事件结果归约

本地 Hook 在 `dispatcher.rs` 中**按配置序串行执行**，随后派发并发的 ACP Client Hooks：

| 事件 | 合并与优先级规则 | 源码定位 |
| :--- | :--- | :--- |
| **`PreToolUse`** | **`Deny`（立即短路，丢弃已累积改写与上下文，跳过 Client） > `Ask`（last-writer-wins，置 `hook_forced_prompt`） > `Defer`（告警丢弃改写与上下文） > `Allow`**；所有 Hook 见原始输入，多 `Healthy` `updatedInput` last-writer-wins 并做 Schema 与 `UseTool` 目标/`source_path` 重检；`additionalContext` 以 `\n\n` 拼接、经 `escape_reminder_tags` 转义并裁剪至 `10,000` 字符包入 `<system-reminder>` 于工具后注入 | `dispatcher.rs:210-370`、`tool_calls.rs:1292-1460`、`reminders.rs` |
| **`PostToolUse`** | 无短路，按序拼接 `blocks` 与 `additionalContext`（本地先、Client 后）。输出替换：内置工具拒 `updatedMCPToolOutput` 且要求 `updatedToolOutput` 精确反序列化为匹配 `ToolsToolOutput` 变体；MCP 同时接受两者，按 `run_index` 最大者胜出，上限 **64 KiB**；仅替换送模型视图，保留真实 Transcript/UI | `dispatcher.rs:640-880`、`post_tool_use_delivery.rs` |
| **`UserPromptSubmit`** | 遇 `Block`（`block`/`continue: false`/exit 2）立即短路阻断提交；否则拼接 `Healthy` `additionalContext` 入 `<system-reminder>` | `dispatcher.rs:375-465`、`turn.rs:910-975` |
| **`Stop` / `SubagentStop`** | **`continue: false`（first-writer-wins，强制停机且跳过 Client 门禁） > `decision: "block"`（拼接全部理由驱动续跑） > 放行**；`suppressOutput` 仅抑制 UI 注释 | `dispatcher.rs:470-635`、`stop_gate.rs` |

### 5.3 Stop 反循环与 `TurnEndQueue` 生命周期

- **续跑硬上限**：`MAX_STOP_HOOK_CONTINUATIONS_PER_TURN = 8`（`stop_gate.rs:9`）；续跑次起置 `stopHookActive: true`（`stop_hook_active: true`）。
- **`TurnReport` Epoch 单次认领**（`turn_end_hooks.rs`）：保证单 Turn 内 `Stop` / `StopFailure` / `StopCancelled` 互斥且至多提交一次（`Stop` 触发续跑或 Client Gate 未获响应时释放槽位）。
- **排空预算**：`TurnEndQueue` 单工作线程享 `TURN_END_DRAIN_BUDGET = 250ms`；`SessionEnd` 后 observe-only `Stop` 享独立 `SESSION_END_STOP_BUDGET = 5s`。

---

## 六、防篡改写保护、可观测性、UI 呈现与文档偏差

### 6.1 沙箱写保护（`hook_write_deny.rs`, `command/protected.rs`）

1. **Linux Bubblewrap 三阶段抗 TOCTOU**（`hook_write_deny.rs:1-449`）：对除 `Devbox`/`Off` 外的全部沙箱 Profile 保护 `$GROK_HOME/hooks`、`hooks-paths` 及其中全部绝对路径和 `TRUST_BOUNDARY_FILENAMES`（`config.toml`, `trusted_folders.toml`, `managed_config.toml`, `requirements.toml`, `sandbox.toml`）：
   - **准备期**：`ensure_grok_hook_slots` 以 `O_NOFOLLOW` 预建槽位，捕获 `(dev, ino, is_dir, st_nlink == 1)` 及目录 `*.json` 快照；
   - **绑定前重核验**：`lstat` 复验快照一致（失配 fail-closed 拒启）；祖先目录 `--bind` 固定挂载点（使沙箱内 `rename` 掉包触发 `EBUSY`），受保护叶子 `--ro-bind`；
   - **运行期自检**：seccomp 锁死命名空间（禁 `unshare`/`mount`），子进程 re-exec 后逐项 `statvfs` 核验 `ST_RDONLY`。
2. **命令沙箱工作区保护底线**（`command/protected.rs:164-217`）：无论工作区写授权如何，永久保护 `.ocra`、`.cursor`、`.claude`、`.vscode`、`.idea`、`.git/{hooks, config, config.worktree, info}`（含 `.git/modules/**/hooks`）与 `GROK_HOME_PROTECTED_NAMES`。

### 6.2 遥测、日志与 Pager UI

- **遥测（`xai-grok-telemetry/src/events/hooks.rs`）**：6 类事件——`HookAdded`、`HookRemoved`、`HookTrusted`、`HookExecuted`（`Success`/`Error`/`Blocked`）、`HookBlocked`（`Denied`/`UnusableRewrite`/`StopBlocked`/`PromptBlocked`）、`ClientHookGate`（`Denied`/`Proceeded`/`TimedOut`/`TransportError`/`Malformed`/`UnknownDecision`）。
- **专用日志（`logs/hooks_log.rs`）**：`GROK_HOOKS_LOG` 开启写入 `~/.ocra/logs/hooks.log` 或自定义路径，非阻塞写入，`EnvFilter = "xai_grok_hooks=debug,xai_grok_agent::plugins=debug"`，带相对启动时间 `UptimeTimer`。
- **Pager 呈现（`session_notification.rs:895-970`, `acp/tracker.rs:68-75,651-710`）**：`HookRunStarted`/`HookExecution` 按 `HookBatchId` 关联并过滤异源 Turn；Spinner 经 `HOOK_REVEAL_DELAY = 300ms` 延迟显现；独立通知 Hook（`notifications/hooks.rs`）走 `std::thread::spawn` + `sh -c`，继承进程组与网络隔离并在 `ECHILD` 身份不确定时禁止误杀。

### 6.3 仓库内置文档 vs 实际源码偏差清单

| 偏差项 | 文档声称（`xai-grok-pager/docs/`） | 实际源码事实 |
| :--- | :--- | :--- |
| 过时工具名 | `custom-hooks.md:95,109` 写 `run_terminal_cmd` | 实际为 `run_terminal_command` |
| 工具别名失真 | `10-hooks.md:174,176` 写 `ListDir -> list_dir` | `claude_alias.rs` 无 `ListDir`（`LS` 映射为空），且漏写 `write`/`hashline_*`/`NotebookEdit` |
| `SessionStart` 导出 `env` | `10-hooks.md:15`、`custom-hooks.md:15` 声称支持 | 实际纯 `Observe`，无 `env` 导出与 `CLAUDE_ENV_FILE` |
| 非 Object `updatedInput` | `10-hooks.md:306` 称令 Hook 失败 | `runner/mod.rs:341-355,639-666` 仅告警丢弃改写，保留原 `Allow`/`Ask` |
| Client Hook 超时字段 | `10-hooks.md:486` 写 `timeoutS` | `extensions/hooks.rs:207` 实际为 `timeout`（秒 `f64`） |

---

## 七、辅线 TypeScript 分支（`grok-bot-0.18-reconstructed/`）架构对照

辅线源码位于 `grok-bot-0.18-reconstructed/source/packages/{hooks, hooks-carriers, hooks-exec, agent-exec/hook-*, agent/tools/core/remote-hooks.ts}`，沿袭 Cursor 架构，与主线 Rust 存在本质分歧：

| 对比维度 | 主线 Rust（`xai-grok-hooks` + `xai-grok-shell`） | 辅线 TypeScript（`grok-bot-0.18-reconstructed`） |
| :--- | :--- | :--- |
| **事件模型** | 15 规范事件（+ `SubagentEnd`），通用工具事件靠 matcher + 33 项别名区分；含 `PermissionDenied`/`StopFailure`/`StopCancelled`/`Notification`/`PostCompact` | 21 步 `HookStep`（11 个 Cursor IDE/Tab 步骤 + 10 个 Claude 步骤）；缺 5 个 Rust 观测事件；新增 `workspaceOpen`（可返 `pluginPaths`） |
| **Handler 类型** | `command` + `http` + ACP Client Callback；明确拒绝 `prompt`/`agent` | `command` + `prompt`（支持指定 `model`）+ Protobuf Remote Hook（`ExecuteHookArgs`/`ExecuteHookRequest` 覆盖 6 步）；**无 `http`** |
| **Fail-Closed 粒度** | 全局 Fail-Open + exit 2 强阻断 + 6 处结构 Fail-Closed；`HookHealth::Broken` 单向剥离 | 脚本级显式 `failClosed: boolean`（`withFailClosed` 异常抛 `FailClosedError`） |
| **`PreToolUse` `ask`** | `hook_forced_prompt` 完整穿透 YOLO/Auto/Allowlist 弹窗 | Shell Hook 具 `FORCE_PROMPT`，但 `remote-hooks.ts` 通用 `preToolUse` 遇 `ask` 直接抛 `RemoteHookBlockedError` 视作拒绝 |
| **`SessionStart` / `SubagentStart`** | 均为纯 `Observe` | `sessionStart` 支持返回 `env` 映射表、`additional_context`、`continue: false`；`subagentStart` 为门禁事件支持 `allow`/`deny` |
| **`additionalContext` 载体** | 上限 10,000 字符**裁剪保留**；标签 `<system-reminder>`（连字符） | 仅 5 步支持；上限 10,000 字符**抛 `HookAdditionalContextTooLargeError` 整条丢弃**；标签 `<system_reminder>`（下划线） |
| **防循环与治理** | 每 Turn 硬上限 8 次 + `TurnReport` epoch；6 级 `ManagedPolicy` + Folder Trust 延迟热重载 + bwrap 写保护 + SSRF | 脚本级 `loop_limit: number \| null` + `followup_message`；无本地 6 级 MDM/Folder Trust 延迟重载及 bwrap 写保护 |

---

## 八、核心源码路径与关键符号索引

| 领域 | 源码路径（相对 `G:\BACK\code\agent\grok-build\`） | 核心符号 |
| :--- | :--- | :--- |
| **事件与线格式** | `crates/codegen/xai-grok-hooks/src/event.rs`、`crates/codegen/xai-hooks-plugins-types/src/lib.rs` | `HookEventName`, `GateKind`, `MatcherPolicy`, `HookEventEnvelope`, `SNAKE_CASE_ALIASES`, `MAX_PAYLOAD_SIZE` |
| **发现、配置与匹配** | `crates/codegen/xai-grok-hooks/src/{config.rs, discovery.rs, matcher.rs, trust.rs, env_expand.rs}` | `HookSpec`, `RUNNER_ALWAYS_SET_ENV`, `HookRegistry`, `recompile_matchers`, `HookMatcher`, `DisabledHooks`, `HookSkipReason` |
| **执行、健康与归约** | `crates/codegen/xai-grok-hooks/src/{dispatcher.rs, runner/mod.rs, runner/command.rs, runner/http.rs}` | `HookHealth`, `drop_if_broken`, `GATE_EXIT_CODE`, `MAX_OUTPUT_BYTES`, `HookProcessGuard`, `validate_hook_url`, `is_blocked_ip`, `hub_hook_kind` |
| **别名与迁移** | `crates/codegen/xai-grok-tools/src/types/claude_alias.rs`、`xai-grok-external-agent-migration/src/hooks_cla.rs` | `CLAUDE_TOOLS`, `grok_names_for`, `claude_names_for`, `ClaudeImport` |
| **治理、Trust 与权限** | `crates/codegen/xai-grok-config/src/{global_hook_sources.rs, env_overlay.rs, config_override.rs}`、`xai-grok-permission-rules/src/managed_policy/`、`xai-grok-workspace/src/{hook_inputs.rs, folder_trust.rs, permission/managed_hooks.rs, permission/manager/mod.rs}` | `HookProvenance`, `authority_rank`, `PolicyLayerTier`, `BoolPin::NonManagedHooks`, `OVERLAY_ALLOW_PATHS`, `PATCH_STRIP_PATHS`, `hook_forced_prompt` |
| **Session 与 ACP Client** | `crates/codegen/xai-grok-shell/src/{extensions/hooks.rs, session/acp_session/hooks.rs, session/acp_session_impl/{hook_dispatch.rs, hooks_plugins.rs, tool_calls.rs, stop_gate.rs, turn_end_hooks.rs, post_tool_use_delivery.rs, run_loop.rs}, session/memory/hooks.rs}` | `ADVERTISED_BLOCKING_EVENTS`, `apply_pre_tool_use_gate`, `MAX_STOP_HOOK_CONTINUATIONS_PER_TURN`, `TurnReport`, `TurnEndQueue`, `DeferredStart`, `on_session_end` |
| **Hub 协议与写保护** | `crates/common/xai-tool-protocol/src/{hook.rs, turn_hook.rs}`、`xai-grok-workspace-types/src/rpc/hooks.rs`、`xai-grok-sandbox/src/{hook_write_deny.rs, command/protected.rs}` | `TurnHookRequest`, `HookReply`, `TurnControl`, `HookRegistryWire`, `ensure_grok_hook_slots`, `HookTargetSnapshot` |
| **遥测、UI 与辅线 TS** | `crates/codegen/xai-grok-telemetry/src/{events/hooks.rs, logs/hooks_log.rs}`、`xai-grok-pager/src/{notifications/hooks.rs, minimal/hook.rs, acp/tracker.rs}`、`grok-bot-0.18-reconstructed/source/packages/{hooks, hooks-carriers, hooks-exec, agent-exec, agent/tools/core/remote-hooks.ts}` | `HookExecuted`, `HookBlocked`, `ClientHookGate`, `GROK_HOOKS_LOG`, `HOOK_REVEAL_DELAY`, `HookStep`, `withFailClosed` |
