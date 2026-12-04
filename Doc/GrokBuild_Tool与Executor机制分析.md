# Grok Build Tool 与 ToolExecutor 机制分析

- **分析目标**：`G:\BACK\code\agent\grok-build`（主线官方 Rust Cargo Workspace 108 crates；附辅线 TypeScript 重构版 `grok-bot-0.18-reconstructed/` 差异对照）
- **路径约定**：文中相对路径均相对于 `G:\BACK\code\agent\grok-build\`

---

## 一、核心架构共识与设计不变量

### 1.1 仓库主辅线边界

| 目录树 | 技术栈 | 定位与职责 |
| :--- | :--- | :--- |
| **主线**：`crates/common/` + `crates/codegen/` | Rust Workspace（108 crates） | 官方 SpaceXAI Grok Build CLI/TUI & Agent Runtime（核心载体：`xai-tool-{types,protocol,runtime}`、`xai-grok-{tools,agent,shell,workspace,permission-rules,hooks,sandbox,mcp,shell-terminal,session-events,sampler,sampling-types}`、`xai-chat-state`） |
| **构建/DTO 辅助**：`crates/build/xai-proto-build`、`prod/mc/cli-chat-proxy-types` | Rust | Proto 构建脚手架与纯 serde Wire DTO，不含工具执行器 |
| **辅线**：`grok-bot-0.18-reconstructed/` | TypeScript / Electron | 反编译重构的 Grok Bot 0.18.0 桌面应用（Anysphere/Cursor 体系），采用独立的动态命名空间与 RE2 检索架构 |

### 1.2 核心架构共识与设计不变量

| 共识维度 | 核心不变量 | 实现机制 |
| :--- | :--- | :--- |
| **协议无关的 KV Cache 零破坏** | 全链路不依赖厂商原生 `defer_loading` / `tool_reference`；全部 MCP 工具永不进入请求 `tools[]` 数组，确保 MCP 热插拔与重连时 `system + tools[]` 前缀逐字节不变 | `tool_definitions_builtins_only()` 过滤全部含 `"__"` 工具；常驻两元工具 `search_tool` + `use_tool`；已连接 Server 摘要经 FNV-1a 指纹以 `<system-reminder>` Delta 追加 |
| **串行门控 + 同路径写互斥并发** | 参数解析、Hook、Schema 纠偏与权限审批先串行收口；执行阶段仅对存在写操作的规范路径建 `Mutex`，实现同文件 Read+Read 无锁并行、Read+Write / Write+Write 串行 | `execute_tool_calls_batch` 三阶段流水线；`lock_path_for_path()` 规范化路径（含最长已存在祖先 `canonicalize`）；`FuturesUnordered` 并发派发 |
| **结果邻接性保护与 1:1 配对** | Hook 附加上下文、图片提醒、动态 Skill 宣告绝不插在同批 `tool_result` 中间；任何早停/拒绝/强停均立即补全未执行调用的合成结果 | `deferred_followups` 批次末统一追加；`handle_tool_not_executed`、`ensure_conversation_integrity_answering`、`repair_dangling_after_harness_halt` |
| **权限安全底线不可绕过** | `Deny` 规则永远压过 YOLO 模式；Plan Mode 写门控在 YOLO 下同样生效；Hook 改写或 MCP 参数 Coercion 后必经 Schema 校验并重跑 `PreToolUse` Hook | `CompiledPolicy` 严格 `Deny > Ask > Allow`；`plan_mode_edit_gate`；`mcp_argument_coercion` 改写后重跑 `apply_pre_tool_use_gate()` |
| **分层输出截断 + 缓存滞回预算** | Bash 始终全量落盘 + 头尾截断；MCP 先抽 Base64 图再截头 + 超限落盘；跨轮图片压缩采用高/低滞回水位保护 KV Cache | `terminal/<id>.log`（5 GiB 硬顶）；`mcp/<id>.{json,txt}`；`PruningConfig`（>50% 窗口软/硬裁剪）；`image_budget.rs`（`MAX-3MiB` 触发降至 `MAX/2`） |
| **动作驻停死循环熔断** | 连续发出完全相同工具调用集合时按阶梯注入提醒并强行熔断 | `IdenticalToolCallRun`（Read/Plan 4/8，通用 8/12，`bash "true"` 4） |

---

## 二、Tool 抽象、元数据契约与注册组装

### 2.1 双层 Trait 架构

#### Layer 1：跨生态通用执行层（`crates/common/xai-tool-{types,protocol,runtime}`）
- **`Tool` trait**（`xai-tool-runtime/src/tool.rs`）：关联强类型 `Args: DeserializeOwned + JsonSchema + Send` 与 `Output: ToolOutput + Serialize + Send`；方法含 `id()`、`description(ctx)`、`capabilities()`、`run(ctx, args)` 以及流式默认包装入口 `execute(ctx, args) -> ToolStream<Self::Output>`。
- **`ToolDyn` & `ArcTool = Arc<dyn ToolDyn>`**：为所有 `Tool` 提供类型擦除 blanket impl，统一为 `serde_json::Value` 入参与 `ToolStreamItem::{Progress(ToolProgress), Terminal(Result<TypedToolOutput, ToolError>)}`。
- **`ToolDispatch` trait**（`xai-tool-runtime/src/dispatch.rs`）：统一 `LocalRegistry`、远端 `ToolHarness` 与 `FinalizedToolset` 的 `call` / `call_terminal` 契约。
- **`ToolCapabilities`**（`xai-tool-protocol/src/capabilities.rs`）：`streaming: Option<StreamingSpec>`、`supports_cancel`、`max_concurrency`、`is_read_only`、`hooks: Vec<HookKind>`、`behavior_version`、`max_frame_bytes`、`timeout_ms`、`tool_scope: Option<ToolScope>`（`Read`/`Write`）、`custom_capabilities`（承载 `lock_path_param:<client_param>`）。
- **`ToolCallContext`**（`xai-tool-runtime/src/context.rs`）：承载 `call_id` 与基于 `TypeId` 的 `TypedExtensions`（注入 `Cwd`, `BehaviorVersion`, `TraceContext`, `SessionContext`, `Cancellation`, `WorkspaceViewerContext`, `ToolApprovalPolicy`, `SharedResources`, `SourceSummarySlot`, `InvokingToolParamNames`, `PerCallNotificationSink`）。

#### Layer 2：Grok 业务元数据层（`crates/codegen/xai-grok-tools/src/types/`）
- **`ToolNamespace`**（6 命名空间）：`GrokBuild`, `GrokBuildConcise`, `GrokBuildHashline`, `Codex`, `OpenCode`, `MCP`，全限定 ID 格式 `"{Namespace}:{tool_id}"`。
- **`ToolKind`**（37 语义分类）：`Read`, `Edit`, `Search`, `List`, `Execute`, `Monitor`, `BackgroundTaskAction`, `KillTaskAction`, `WaitTasksAction`, `Todo`, `Task`, `ActiveAgentMessage`, `Workflow`, `GoalUpdate`, `EnterPlan`, `ExitPlan`, `AskUser`, `Feedback`, `Memory`, `WebSearch`, `WebFetch`, `Lsp`, `ImageGen`, `VideoGen`, `AppBuilder`, `Scheduler`, `SearchTool`, `UseTool`, `Other` 等；由 `ToolKind::is_read_only()` 与 `WRITING_TOOL_WIRE_NAMES`（`tool_taxonomy.rs`）驱动并发与安全策略。
- **`ToolMetadata` trait**（`tool_metadata.rs`）：
  - `kind()`、`tool_namespace()`、`emitted_notifications()`；
  - `description_template()`：MiniJinja 模板，支持 `${{ tools.by_kind.* }}` / `${{ params.* }}` 跨工具名与参数名动态重映射；
  - `lock_path_param()`：声明需按路径互斥的参数名，注册时自动写入 `custom_capabilities` 的 `lock_path_param:<remapped_name>`；
  - `requires_expr() -> Expr<ToolRequirement>`：声明静态工具间依赖约束；
  - `advertised_input_schema(...)` / `versioned_definition(...)`：按 `contract_version` 与 `param_map` 动态投影发给模型的 Schema。

### 2.2 Registry 组装、静态依赖校验与三协议 Wire 序列化

1. **46 个内置工具 + 3 个横切 Reminder（`xai-grok-tools/src/registry/types.rs`）**：
   - 覆盖文件读写/编辑/Patch/Hashline、终端与后台任务（`run_terminal_cmd`, `get_task_output`, `wait_tasks`, `kill_task`, `monitor`）、子 Agent 与编排（`task`, `send_subagent_message`, `workflow`, `goal_update`, `todo_write`, `enter/exit_plan_mode`, `ask_user_question`, `scheduler_*`）、检索记忆多媒体 LSP（`web_search`, `web_fetch`, `memory_*`, `lsp`, `image_gen/edit`, `*_to_video`, `app_builder_*`）以及元工具 `search_tool` / `use_tool`。
   - 横切 `Reminder`：`LspDiagnosticsReminder`、`TaskCompletionReminder`、`SkillDiscoveryReminder`。支持通过 `register_tool_pack()` 挂载树外工具包。
2. **`AgentBuilder::build()` 裁剪（`xai-grok-agent/src/builder.rs`, `tool_list.rs`）**：
   - 按能力开关增删工具；主 Agent 自动补全 Plan 三件套；子 Agent 剥离 `AskUser`/`Feedback`/`Workflow`；应用 `ToolList::Denylist` / `Allowlist`（支持 Claude 工具别名；**`SearchTool` 与 `UseTool` 在 allowlist 模式下默认常驻放行**）。
3. **`finalize_with_trunc_config()` 静态约束校验**：
   - 强制校验 `requires_expr()`（如启用后台的 `run_terminal_cmd` 必须存在 `BackgroundTaskAction` + `KillTaskAction`；`search_replace` 依赖 `Read`；标准集与 Hashline 集互斥；`enter_plan_mode` 与 `exit_plan_mode` 成对；禁止重复 `client_name`）。
   - 生成 **`FinalizedToolset`**（内部持有 `LocalRegistry` + `parking_lot::RwLock<Vec<FinalizedTool>>` 支持热插拔 MCP 工具 + `SharedResources` + `ResourcesPersistence`）；Schema 通过 `OnceLock<RwLock<HashMap<TypeId, Value>>>` 生成 draft-07（`inline_subschemas = true`）并缓存。
4. **三套 Wire 协议序列化（`xai-grok-sampling-types/src/conversation/` & `sampler_turn.rs`）**：
   - `prepare_tool_definitions_inner()` 仅输出内置工具 + `search_tool` + `use_tool`，剔除全部 MCP 工具；`backend_search_active()` 为真时隐藏本地 `web_search` 转由 `hosted_tools` 承载；子 Agent 经 `child_safe_tool_specs()` 过滤。
   - **Anthropic Messages (`/v1/messages`)**：`ToolParam { name, description, input_schema }`（无 `defer_loading`/`tool_reference`）；因 Anthropic 拒绝顶层 `oneOf`，通过 `mcp_file_forms_hidden()` 自动切换 `tool_definitions_builtins_only_inline_mcp()` 仅暴露 `use_tool` 内联形态。Prompt Cache 仅打 **3 个 `ephemeral` 断点**（`system_blocks.last()`、最新非 thinking 消息末尾、上条 assistant 前最近 user 消息末尾），刻意预留第 4 槽给网关自动缓存。
   - **Responses API (`/responses`)**：`rs::Tool::Function` + `splice_extra_tool_entries` 拼入 `web_search`/`x_search`；设置 `prompt_cache_key` 并按原序重放 `Reasoning`/`BackendToolCall`。
   - **Chat Completions (`/chat/completions`)**：标准 OpenAI `ToolDefinition::function`。

---

## 三、Tool Search 与动态延迟加载（Deferred Tool Loading）

主线 Rust 与辅线 TS 均不使用 Provider 原生 `defer_loading` / `tool_reference` 线协议，而是在 Harness 层通过静态元工具完成延迟发现与按需调用。

### 3.1 主线 Rust：两元工具（`search_tool` + `use_tool`）+ `<system-reminder>` Delta

- **覆盖范围**：仅延迟 MCP 工具（本地 MCP Server + 远端 Managed Gateway Connectors）；内置工具全量随 `tools[]` 下发。
- **零缓存失效核心机制**：`tool_definitions_builtins_only()` 彻底屏蔽含 `MCP_TOOL_NAME_DELIMITER`（`"__"`）的工具进入 `tools[]`；`search_tool` 将命中的完整 `input_schema` 写入普通 `ToolResult` 返回给模型，**无需维护“已激活工具集合”去改写后续请求的 `tools[]`**。

```mermaid
flowchart LR
  MCP["本地 MCP Servers +\nManaged Gateway Connectors"] --> INIT["JoinSet 并行握手\n首轮宽限 2s / 总上限 120s\n过滤 app-only (非 model 可见)"]
  INIT --> FP["FNV-1a ServerFingerprint\n(tool_count, desc_hash, names_hash)"]
  FP -- "对比 announcement_state.json" --> DELTA["McpReminderMode::Delta\n注入 system-reminder\n格式: - server (N tools): desc\n(刻意不含工具名)"]
  DELTA --> LLM["模型按需调用 search_tool(query)"]
  LLM --> BM25["Bm25ToolSearchIndex\n标识符切词 + 精确名 score=1.0 快路径\n默认 Top 5 (按 Server 分组)"]
  BM25 -- "返回完整 input_schema +\nstatus: ready | partial" --> USE["模型调用 use_tool\n(Inline / ArgumentsFile / InvocationFile)"]
  USE --> COERCE["Schema 自动类型 Coercion\n(深度<=32 / 节点<=10k)\n改写后重跑 PreToolUse Hook"]
  COERCE --> CALL["InnerDispatch -> FinalizedToolset::call_raw()\n(绕开外层 Reminders 防重入)"]
```

1. **目录宣告与非阻塞启动（`mcp.rs`, `mcp_init.rs`, `mcp_snapshot.rs`, `announcement_state.rs`）**：
   - 首轮启动给 **`MCP_STARTUP_GRACE = 2s`** 宽限期（总上限 **`MCP_INIT_WAIT_BOUND = 120s`**）；未连完不阻塞对话，先注入连接中提示；失败/需鉴权 Server 由 `mcp_failed_reminder.rs` 宣告；`meta.ui.visibility` 不含 `"model"` 的 app-only 工具不向模型注册。
   - 使用确定性 FNV-1a 哈希 `ServerFingerprint(tool_count, desc_hash, tool_names_hash)` 计算增量变化，状态持久化至 `announcement_state.json`（Resume 不重复注入）；描述截断上限 **`MAX_MCP_DESCRIPTION_LENGTH = 2,048`** chars，且**刻意隐藏工具名列表**以引导模型走 `search_tool`。
2. **`search_tool` 检索算法（`session/tool_index.rs`, `implementations/search_tool/`）**：
   - 合并本地 `ToolBridge` 与远端 `ManagedGatewayToolCatalog`（重名本地优先）；
   - 按 `"__"`, `"_"`, `"-"`, 空白与 `camelCase` 边界切词；查询精确匹配 `server__tool` 时走快路径 `score = 1.0`；其余基于当前快照动态建 BM25 索引，默认返回 **Top 5**，按 Server 最高分降序分组，附完整 `input_schema` 与就绪态 `status: "ready" | "partial"`。
3. **`use_tool` 三种调用形态与纠偏（`implementations/use_tool/`, `mcp_file_input.rs`, `mcp_argument_coercion.rs`）**：
   - **输入形态**：`Inline { name, arguments }`、`ArgumentsFile { name, arguments_file }`、`InvocationFile { invocation_file }`（Anthropic Messages 下隐藏文件形态规避顶层 `oneOf`）；
   - **文件限额**：单文件 **`8 MiB`**、单批源预算 **`16 MiB`**、单批快照预算 **`32 MiB`**，先过 `Read` 权限再过 MCP 权限；
   - **误用纠偏**：若模型将原生内置工具塞进 `use_tool`，`validate_mcp_target()` 返回明确纠偏报错；
   - **参数 Coercion**：按工具 `input_schema` 递归纠正误字符串化的 number/boolean/array/object（深度 **`<= 32`**、节点 **`<= 10,000`**），成功后附教学型 `<system-reminder>`；**若发生改写且存在 `PreToolUse` Hook，强制用纠偏后参数重跑 `apply_pre_tool_use_gate()`**。
4. **Compaction、Resume 与动态 Skills 联动**：
   - **Compaction 保留（`compaction.rs:1445-1693, 2005-2024`）**：抓取 `connected_server_summaries()`，经 MiniJinja 解析当前会话实际的 `search_tool` / `use_tool` 名称，在压缩后 `<system-reminder>` 中重新注入 `## Connected MCP Servers` 与 `## Available Skills`；调用 `on_agents_md_compaction()`、`on_skill_discovery_compaction()`（清空已宣告与已查目录，保留已发现技能）与 `rearm_failed_server_announcements()`；若存在 `UseTool` 则补推 MCP 用法提示。
   - **动态 Skills（`skill_discovery_tracker/mod.rs`, `reminders/skill_discovery.rs`）**：带 `paths:` 条件的 Skill 启动时不暴露，待读写命中对应路径后由 `SkillDiscoveryReminder` 激活并经 `<system-reminder>` 交付（不改 System Prompt）。
   - **MCP 热重载**：`McpState::update_configs_diff()` 按 `added/removed/retained` 增量更新 `FinalizedToolset`，不中断会话且零缓存扰动。

### 3.2 辅线 TypeScript（`grok-bot-0.18-reconstructed/`）动态命名空间差异

源码：`source/host/runner/tools/{turn-toolset.ts,mcp-meta-tools.ts}`、`source/packages/agent/tools/{core.ts,mcp/{get-mcp-tools.ts,mcp.ts,mcp-execution-guards.ts}}`。

| 维度 | 主线 Rust（Grok Build） | 辅线 TS（Grok Bot 0.18） |
| :--- | :--- | :--- |
| **延迟范围** | 仅 MCP / Managed Gateway 工具 | MCP 工具 + **9 类低频内置工具**（`SAND_DYNAMIC_TOOL_HINTS` 经 `withDynamicToolPlacement()` 移入保留命名空间 `CURSOR_DYNAMIC_TOOLS_NAMESPACE`） |
| **检索算法** | `Bm25ToolSearchIndex`（标识符切词 + 精确快路径） | **RE2 正则（`RE2JS`）**（`MAX_REGEX_PATTERN_LENGTH = 256`），支持 `catalog`/`search`/`server`/`single_tool` 4 模式 |
| **检索结果落盘** | 内联返回（默认 Top 5） | JSON 超 **`12,000` B** 自动落盘并仅返回路径与行数/大小 |
| **直接调用兜底** | 仅原生工具直调；MCP 须走 `use_tool` | `additionalExecutableTools` 实现 **Direct Tool Recovery**，动态内置工具被直调时可兜底执行 |
| **调用前强校验** | 无需先读定义 | Filesystem 模式下 `checkMcpToolDefinitionRead()` 强制要求模型先读过工具定义文件；接入 `SmartModeClassifier` 审批重试机制 |

---

## 四、ToolExecutor 调度、流式执行与并发屏障

核心文件：`crates/codegen/xai-grok-shell/src/session/acp_session_impl/{tool_calls.rs,tool_dispatch.rs}`、`crates/codegen/xai-grok-tools/src/util/lock_path.rs`。

### 4.1 调度模式：收集后批处理 + 批前屏障拆分

- **非流式预执行**：采样流阶段（`xai-grok-sampler/src/stream/`）仅累积 `ToolCall` 参数并向 UI 推 `ToolCallDelta`，待收到 `SamplingEvent::Completed`（或 `LengthPolicy::CompleteToolCalls` 闭合）后整批移交 `execute_tool_calls()`。
- **批前处理**：
  1. **`reject_excess_media_gen_calls`**：单批 `image_gen`/`video_gen` 超配额 K 时，尾部直接写回合成错误 `ToolResult`；超 2K 时由 `turn.rs` 触发重采样；
  2. **`split_exit_plan_tail`**：当批次同时含普通工具与 `ExitPlan`（`exit_plan_mode`）时，拆为 `body` 与 `tail` 两批先后执行，确保计划文件先落盘再触发审批弹窗。

### 4.2 单批次三阶段并发架构（`execute_tool_calls_batch`）

```mermaid
flowchart TD
  P1["Phase 1: 串行准备与门控\n早停检查 -> JSON解析/拼接恢复 -> MCP文件加载\n-> PreToolUse Hooks -> MCP Coercion(+重跑Hook)\n-> Plan Mode写门控 -> 权限瀑布审批 -> ExitPlan拦截 -> 批文件预算"]
  P1 -- "收集通过审批的 PreparedCall" --> P2["Phase 2: 并发派发 (FuturesUnordered)\n1. spawn_blocking 计算规范路径 lock_path_for_args()\n2. 仅为存在至少一个写调用的路径创建 tokio::sync::Mutex\n3. 独立 drainer (AbortOnDrop) 并发执行并通过 mpsc 回传"]
  P2 -- "按完成顺序 recv().await" --> P3["Phase 3: 后置处理与 1:1 写回\nPostToolUse / PostToolUseFailure Hook\n-> 后台完成态收敛 / Git信号 / 图片提取\n-> push_tool_result(call_id, ...)"]
  P3 -- "全部 tool_result 写完后" --> DEF["统一追加 deferred_followups\n(Hook上下文 / 图片提醒 / Skill公告)\n严守 tool_use 与 tool_result 邻接性"]
```

### 4.3 并发语义、锁粒度与隔离规则

- **同路径写互斥锁（`lock_path.rs`）**：
  - 抽取键 `PROD_LOCK_PATH_KEYS = ["file_path", "path", "target_file"]`（排除 `target_directory`）；拼接 `cwd`、词法折叠 `.`/`..` 并对最长已存在祖先执行 `dunce::canonicalize`，统一相对路径、符号链接与待创建新文件的锁键。
  - **仅对 `write_paths`（存在 `!is_read_only` 调用的路径）建 `Mutex`**：
    - 同文件 **Read + Read**：无锁全并发；
    - 同文件 **Read + Write / Write + Write**：共享路径 `Mutex` 串行；
    - 不同文件或无单路径参数工具（如 `bash`, `apply_patch`）：无锁并发。
- **并发上限**：本地批处理**无全局并发信号量上限**（`ToolCapabilities.max_concurrency` 仅存于协议字段未在批处理强制实施；仅 workflow 冒烟检查有 `workflow_smoke_check_permits`）。
- **批内失败与早停隔离**：
  - 单条 JSON 失败、Hook Deny、`PolicyDeny` 仅令该条返回错误 `ToolResult`，同批后续照常执行；
  - 人工 `Reject`、`Cancelled`、`FollowupMessage` 或会话 Cancel 立即置 `final_result`，Phase 1 剩余调用跳过执行并通过 `handle_tool_not_executed` 批量补写合成取消 `ToolResult`。
- **双模执行底层（`WorkspaceOps::call_tool_with_context`, `workspace_ops.rs:1767-1823`）**：`Local` 直调进程内 `FinalizedToolset`；`Proxy` 经 Hub WebSocket `ToolHarness::call` 远端执行。

---

## 五、单次调用全生命周期流水线

精确执行顺序（`tool_calls.rs`, `tool_dispatch.rs`, `registry/types.rs`）：

```mermaid
flowchart TD
  A1["1. 发射 ToolStarted + ACP Pending 卡片"] --> A2["2. MCP Server 可派发预检 (mcp_server_dispatchable)"]
  A2 -- "不可用" --> ERR["写回错误 ToolResult"]
  A2 -- "可用" --> A3["3. 参数解析与拼接 JSON 恢复 (prepare_tool_call)"]
  A3 -- "失败" --> ERR
  A3 -- "通过" --> A4["4. MCP 文件参数物化 (Read权限 + <=8 MiB)"]
  A4 --> A5["5. PreToolUse Hooks (fail-open; Deny中止; Ask强弹窗;\nupdated_input 经 Schema 校验且防跨工具重定位)"]
  A5 -- "Deny" --> ERR
  A5 -- "放行/改写" --> A6["6. MCP Schema Coercion (深度<=32 / 节点<=10k)\n若发生改写且存在 Hook -> 重跑步骤 5"]
  A6 --> A7["7. Plan Mode 写门控 (非 plan.md 写/patch 强制拒绝, 压过 YOLO)"]
  A7 -- "拒绝" --> ERR
  A7 -- "通过" --> A8["8. PermissionManager 决策瀑布\n(Deny > YOLO > 持久授权 > Auto分类器 > 交互审批)"]
  A8 -- "PolicyDeny / Reject / Cancel" --> ERR
  A8 -- "Allow" --> A9["9. exit_plan_mode 反向 RPC 拦截 + MCP 批文件预算准入"]
  A9 --> A10["10. 并发派发: 401刷新OnceCell去重 -> 持路径写锁 -> OS Sandbox包装 -> execute()/run()"]
  A10 --> A11["11. FinalizedToolset::finalize_output\n(Base64图片提取 + 截断落盘 + 3个横切Reminders + 状态持久化)"]
  A11 --> A12["12. PostToolUse / PostToolUseFailure Hook\n(仅派发Err或MCP is_error走Failure; 内置逻辑错仍走PostToolUse)\n支持 <=64 KiB 输出替换"]
  A12 --> A13["13. push_tool_result(call_id) + 批末统一追加 deferred_followups + OTel/事件"]
```

---

## 六、权限、审批、Hook 与沙箱集成

### 6.1 `PermissionManager` 决策瀑布（`xai-grok-workspace/src/permission/manager/mod.rs:688-1050`）

1. 检查调用方通道关闭（已取消即返回 `Cancelled`）；按需热重载磁盘持久授权（`store.reload_if_changed()`）。
2. **Bash 命令深度分析**：拆解 `&&`/`||`/`;`/`|` 链式段，剥离包装器（`env`/`timeout`/`nice` 等），递归展开 `bash -c`/`env -S`，识别受保护路径与环境风险。
3. **`CompiledPolicy` 评估（`xai-grok-permission-rules`）**：合并 `requirements.toml`、`managed-settings.json`、`managed_config`、`~/.ocra/config.toml`、受信任项目 `.ocra/config.toml` 与 `.claude/settings.json`；严格 **`Deny > Ask > Allow`**（顺序无关）；`Read` 拒绝同步覆盖 `Grep`；原生文件操作对符号链接目标做 escalate-only 复查。
4. **命中 `Deny`**：立即返回 `Decision::PolicyDeny`（**优先于 YOLO 模式**）。
5. **YOLO / AlwaysApprove**：无 `shell_forced_prompt`、`hook_forced_prompt` 且未被 `requirements.toml` 的 `yolo_pin` 锁定时放行。
6. **会话持久授权短路**：无强提示门控且非受保护编辑时放行。
7. **Auto Mode LLM 分类器（`permission/auto_mode/mod.rs`）**：
   - 仅精确窄范围 `Allow` 规则（排除 `Bash(*)` 及 `EXEC_VEHICLE_HEADS` 如 `python`/`node`/`bash`/`npx`/`xargs`/`find`/`sudo`/`docker`）且无静态告警时跳过分类器；
   - `SharedClassifier::classify()` 携带近期对话、历史审批、`AGENTS.md` 与 `BashSecurityAssessment`：返回 `Allow` 重置连拒计数；返回 `Block` 时交互端转人工弹窗，无交互端在未超限（**连拒上限 `3` / 总拒上限 `20`**）时返回带纠偏指导的 `PolicyDeny`，超限强制阻断。
8. **交互式人工审批（`AcpPrompter`）**：返回 `Allow` / `Reject` / `Cancelled` / `FollowupMessage`；被拒触发 `PermissionDenied` Hook。

### 6.2 Hooks 与 OS 沙箱

- **Hooks（`xai-grok-hooks`）**：支持 16 种事件（工具侧为 `PreToolUse`、`PostToolUse`、`PostToolUseFailure`、`PermissionDenied`），支持命令与 HTTP Handler、Claude/Cursor 事件别名与 snake_case/camelCase 双键载荷（上限 **`128 KiB`**）；Hook 自身崩溃/超时采用 **fail-open**；`PostToolUse` 替换输出上限 **`64 KiB`**（`MAX_HOOK_OUTPUT_REPLACEMENT_CHARS = 65,536`），反馈上限 `10,000` chars。
- **OS 沙箱（`xai-grok-sandbox/src/command/policy.rs`, `sandbox_launch.rs`）**：读写白黑名单 + 强制只读 `protected` 底线；屏蔽 `*KEY*`/`*SECRET*`/`*TOKEN*`/`*PASSWORD*`/`LD_PRELOAD`/`DYLD_*` 敏感环境变量；网络隔离 `Off` 或本地受控 `Proxy`；macOS Seatbelt SBPL 包装；子进程统一关闭 stdin、`kill_on_drop(true)`、Unix `setsid` 独立进程组 / Windows Job Object。

---

## 七、执行期控制：取消、超时、转后台与交互等待

### 7.1 取消与双轨中断语义（`cancel.rs`, `tool_calls.rs`）

- **用户 Ctrl-C（`cancel_running_task`）**：触发 `CancellationToken`，发 `KillForegroundCommands` 强杀前台命令进程组；正在 `get_task_output`/`wait_tasks` 等待时经 `tokio::select! { biased; ... }` 立即响应插话中断。
- **中途插话 / Send Now（`cancel_turn_for_send_now`）**：**不强杀前台命令**，而是发 `BackgroundForegroundCommands` 将在跑命令转入后台保留编译/测试进度。
- **强停后悬空修复**：调用 `repair_dangling_after_harness_halt()` 补全未写回的 `tool_call_id`。

### 7.2 全量超时常量表

| 维度 | 源码位置 | 默认值 / 上限 | 行为机制 |
| :--- | :--- | :--- | :--- |
| Bash 前台超时（two-knob） | `bash/mod.rs` | 默认 **`120s`**，默认上限 **`300s`**，硬顶 **`10h`** | 不可后台化命令受 `MAX_FOREGROUND_BLOCK = 300s` 约束 |
| Bash 自动转后台（`current`） | `bash/mod.rs`, `terminal.rs` | **`DEFAULT_BLOCK_UNTIL_MS = 30s`**（two-knob auto-bg **`15s`**） | 到时**不杀进程**，自动转后台并返回 `task_id`；`block_until_ms: 0` 立即后台启 |
| 后台任务最大存活期 | `computer/local/terminal.rs:46` | **`36,000s`** (10h) | 到期强杀标 `signal = "max_runtime"`；完成快照保留 `300s`（上限 100 tombstone） |
| 终止宽限与回收 | `computer/local/terminal.rs:44,71,74` | `SIGTERM_GRACE = 1s` → `SIGKILL`；`DRAIN = 2s`；`REAP = 5s` | Unix `killpg` / Windows Job Object 整树清理防孙进程挂管道 |
| 日志文件保护上限 | `computer/local/terminal.rs:61,76` | **`5 GiB`**（保留上限 `64 MiB`） | 超 5 GiB 主动杀进程防打爆磁盘 |
| MCP 初始化与调用超时 | `mcp_snapshot.rs`, `xai-grok-mcp/src/servers.rs` | 首轮宽限 **`2s`**，初始化总限 **`120s`** | 支持每 Server `startup_timeout_ms` / `tool_timeout_ms` 及每工具覆写 |
| `AskUserQuestion` 超时 | `ask_user_question/mod.rs:53` | **`30m`**（可禁超时） | 超时返回非错误未作答文本 |
| PPTX 解析超时 | `read_file/mod.rs:96` | **`60s`**（文件上限 `50 MiB`） | 防大文档阻塞 |

### 7.3 后台终端 Actor 与交互挂起

- **`LocalTerminalActor`（`computer/local/terminal.rs`）**：单 Actor 独占 `ProcessState` 无锁状态机（`COMMAND_CHANNEL_SIZE = 32`），支持 `Run`、`RunBackground`、`GetTask`、`Kill`、`BackgroundForeground`（Ctrl+G）、`WaitForCompletion`、`ReparentNotifications`（子 Agent 退出时把存活后台任务过户给父会话）；Unix 经 fd 4 持久化跨调用 `cwd`/env/aliases；`bash/mod.rs` 静态拦截未配 `wait` 的后台 `&` 与自杀模式 `pkill -f`；`TaskCompletionReminder` 在后续工具结果顶部以 `<system-reminder>` 自动通知已完成后台命令（摘要上限 `4,000 B`）与子 Agent（内联上限 `16,000 B`）。
- **MCP Elicitation（`xai-grok-mcp/src/elicitation.rs`）**：MCP 工具执行期间支持 `elicitation/create` 反向弹窗；用户拒绝/取消时在 `CallToolResult` **头部**拼接最多 `3` 条防幻觉说明（避免被截尾裁掉），调用结束后留 `250ms` 宽限。

---

## 八、工具输出处理、截断落盘、多模态与上下文预算

### 8.1 单条截断与落盘矩阵

| 工具类别 | 默认上限 | 截断算法 | 落盘策略 | 源码位置 |
| :--- | :--- | :--- | :--- | :--- |
| **通用工具默认** | `40,000 B` (~10k tokens) | 支持 `TruncationConfig` 按工具名覆写 | 视工具而定 | `xai-grok-tools/src/lib.rs:9` |
| **Bash / Terminal** | **`20,000` chars**；软折行 `2,000` 宽 | **头尾各半保留** + 中间 `... (output truncated) ...`，头部附文件路径 | **始终落盘**：`terminal/<call_id>.log` | `bash/mod.rs`, `util/truncate.rs` |
| **MCP / Text** | **`20,000 B`**（多级配置可覆写） | **先抽 Base64 图/剥 PDF，再保留头部前缀**，尾部按 `McpDumpKind`（`LONG_LINE_BYTES = 2,000`）给读取导引 | **超限落盘**：`mcp/<sanitized_id>.{json,txt}` | `util/mcp_truncate.rs` |
| **ReadFile** | **`1,000` 行 / `25,000` tokens**（`100,000 B`） | 超 `max_output_bytes` 按整行截断给 `offset=`；超 25k tokens 报 `FileTooLarge`。特例：`SKILL.md`/`AGENTS.md`/`CLAUDE.md` 在 25k token 内强制整读；每 10 行加 `N→` 锚点 | 原文件在盘上 | `read_file/mod.rs` |
| **Hook 输出替换** | **`64 KiB`**（反馈 `10,000` chars） | 截尾并附 `… [+N chars]` | 否 | `xai-grok-hooks/src/event.rs` |

### 8.2 多模态提取与跨轮缓存感知预算

1. **Base64 图片提取与 PDF 处理（`util/base64_images.rs`, `read_file/mod.rs`）**：
   - 扫描 `data:image/(png|jpeg|gif|webp|bmp|tiff);base64,...`（兼容 76 列折行）；跳过 `< 1,024 B` 小图标，超 `10 MiB`（预检 `20 MiB`）替换为 `[large image removed]`，单条结果最多 **`5`** 张，提取后转为 `ToolResultItem.images` 视觉块。
   - `read_file` 原生支持 `.pdf`（`> 10` 页须传 `pages`，单次最多 `20` 页）；MCP 文本内嵌 PDF base64 直接剥离为 `[PDF attachment removed — N KB]`。
2. **跨轮旧工具结果裁剪（`xai-chat-state/src/actor/request_builder.rs`）**：
   - `total_tokens > context_window / 2`（超 50%）时在请求构造期非破坏性裁剪：近 **`3`** 轮绝不裁剪；距今 **`>= 10`** 轮硬替换为 `"[Tool result omitted — too old]"`；3~9 轮且超 `4,000` 字符的软裁剪为头 `1,500` + `[…trimmed…]` + 尾 `1,500`。
3. **图片滞回预算（`xai-chat-state/src/image_budget.rs`）**：
   - 针对 50 MB 请求体硬限，高水位 **`MAX_REQUEST_BYTES - 3 MiB`** 触发驱逐，从最旧图片依次清理直至降回低水位 **`MAX_REQUEST_BYTES / 2`**，一次性改写前缀换取后续多轮 KV Cache 命中，同时注入防幻觉占位说明。

---

## 九、错误处理、全路径 1:1 配对与异常恢复

### 9.1 全异常路径处理表

统一错误模型 `ToolError` 包含 19 种 `ToolErrorKind`（`xai-tool-runtime/src/error.rs`）：

| 异常场景 | 处理逻辑 | 对同批其他工具影响 |
| :--- | :--- | :--- |
| **未知工具名** | 写回错误 `ToolResult`（`use_tool` 误调原生工具返回纠偏报错） | 隔离，不中止同批 |
| **JSON 解析 / Schema 失败** | 拼接 JSON 自动尝试恢复；否则回显行列号与截断原参（上限 `2,000 B`） | 隔离，不中止同批 |
| **PreToolUse Deny / PolicyDeny / Plan 拒绝** | 写回带原因或 `AUTO_DENY_GUIDANCE` 的错误 `ToolResult` | 隔离，不中止同批 |
| **人工 Reject / Cancelled / Followup** | 置 `final_result`；剩余未执行调用经 `handle_tool_not_executed` 批量写回合成取消 `ToolResult` | **立即中止同批剩余准备** |
| **MCP 传输 / 401 鉴权失败** | 可恢复传输错（排除 JSON-RPC `-32700/-32600/-32601/-32602`）自动重连 1 次；有 auth 时 `force_reauth()` 重试 1 次；批内并发 401 经 `OnceCell<bool>` 去重 | 单调用透明重试 1 次 |
| **强停 / 压缩导致悬空调用** | `ensure_conversation_integrity_answering()` 与 `repair_dangling_after_harness_halt()` 补齐缺失结果并去重；`sanitize_compacted_history()` 剥离孤立结果 | 自动修复防 400 |

### 9.2 动作驻停死循环熔断（`IdenticalToolCallRun`, `turn.rs`）

每轮对全部 `ToolCall` 按键规范化 JSON 并排序生成 `step_signature`：
- **Read / Plan 阶梯**：连续 **`4`** 次注入提醒 nudge，**`8`** 次熔断（`StopCancelledReason::NoProgress`）；
- **通用工具阶梯**：连续 **`8`** 次 nudge，**`12`** 次熔断；
- **空转特例**：连续 `bash "true"` **`4`** 次直接强停。

---

## 十、进度流式上报、可观测性与特殊工具模式

### 10.1 进度流式、审计与 Telemetry

- **流式进度帧（`ToolStreamItem::Progress`）**：`BashTool` 通过 `PerCallNotificationSink` 每 ~100ms 合并输出，单帧上限 **`16 KiB`**（UTF-8 对齐），终态前强制 flush；`ReadFileTool` 按 **`4 KiB`** 切片重放；同步推 ACP `ToolCall(Pending)` → `ToolCallUpdate(InProgress/Completed/Failed, diff/locations)`。
- **结构化审计日志（`xai-grok-session-events` → `events.jsonl`, Schema `"1.0"`）**：覆盖 `ToolStarted`/`ToolCompleted`（8 态 `ToolOutcome`）、`PermissionRequested`/`Resolved`（含分类器判决/延迟/队列深度）、以及完整 12 类 MCP 生命周期事件。
- **OTel & 产品 Telemetry（`session/telemetry/tool_call.rs`）**：输出 `tool.execution`、`mcp.tool_call`、`bash.command_wait`、`hooks.dispatch` Span；记录 `source_status`（如 `grep` exit 1 归为 `Empty`）、`path_scope`、`ReadProfile`、输入输出字节数及 git commit/PR 信号。

### 10.2 特殊工具协作模式

- **Shell（`run_terminal_cmd`）**：多版本契约共存（`current` 单旋钮 `block_until_ms` vs `legacy` 双旋钮），经 `versioned_definition()` 动态投影；支持 `find→bfs`/`grep→ugrep` 影子加速与 `PYTHONUNBUFFERED=1`。
- **文件编辑与 LSP**：编辑后由 `LspDiagnosticsReminder` 主动推送 `DiskChangeKind` 并 drain LSP 诊断（避免 OS watcher 泄漏），同步更新 `HunkTracker` 与 `SkillDiscoveryReminder`。
- **MCP 传输与子会话共享（`xai-grok-mcp`）**：支持 Stdio、Streamable HTTP/SSE、In-Process ACP SDK（`x.ai/mcp/sdk_call` 反向 RPC）及父子会话共享连接池 `SharedMcpPool`；支持每 Server `disabled_tools` 热启停无需重跑 `tools/list`。
- **Subagent（`task`）**：默认嵌套深度上限 **`MAX_SUBAGENT_DEPTH = 1`**，支持 worktree 隔离、前后台执行、活体通信 `send_subagent_message`（门控于 `ChildMessagingGrant`），透传父会话 `PermissionHandle` 与 `deny_read_globs`。

---

## 十一、核心源码路径与符号索引

| 模块 | 相对文件路径 | 核心符号 |
| :--- | :--- | :--- |
| 通用 Tool 契约 | `crates/common/xai-tool-{types,protocol,runtime}/src/{definition,capabilities,tool,dispatch,context,error,search}.rs` | `Tool`, `ToolDyn`, `ToolDispatch`, `ToolCapabilities`, `ToolCallContext`, `ToolError`, `ToolSearchIndex` |
| Grok 工具与注册表 | `crates/codegen/xai-grok-tools/src/{tool_taxonomy.rs,registry/types.rs,types/{tool,tool_metadata,output,context}.rs}` | `ToolNamespace`, `ToolKind`, `ToolMetadata`, `ToolRegistryBuilder`, `FinalizedToolset`, `ToolRunResult` |
| Agent 裁剪与 Wire | `crates/codegen/xai-grok-agent/src/{builder,tool_list}.rs`, `xai-grok-sampling-types/src/conversation/{messages,responses,chat_completions}.rs` | `AgentBuilder`, `ToolList`, `apply_cache_breakpoints`, `build_responses_tools` |
| Tool Search & UseTool | `crates/codegen/xai-grok-tools/src/implementations/{search_tool/mod.rs,use_tool/mod.rs}`, `xai-grok-shell/src/session/{tool_index.rs,announcement_state.rs,compaction.rs}`, `acp_session_impl/{mcp_snapshot.rs,mcp_file_input.rs,mcp_argument_coercion.rs}` | `SEARCH_TOOL_NAME`, `ServerFingerprint`, `Bm25ToolSearchIndex`, `UseToolInput`, `build_delta_reminder`, `connected_server_summaries` |
| ToolExecutor 与并发锁 | `crates/codegen/xai-grok-shell/src/session/acp_session_impl/{tool_calls.rs,tool_dispatch.rs,turn.rs,sampler_turn.rs,cancel.rs}`, `xai-grok-tools/src/util/lock_path.rs`, `xai-grok-workspace/src/workspace_ops.rs` | `execute_tool_calls`, `execute_tool_calls_batch`, `split_exit_plan_tail`, `lock_path_for_path`, `IdenticalToolCallRun`, `WorkspaceOps` |
| 权限、Hooks、沙箱 | `xai-grok-workspace/src/permission/{manager/mod.rs,auto_mode/mod.rs}`, `xai-grok-permission-rules/src/{resolution,policy}.rs`, `xai-grok-hooks/src/{dispatcher,event}.rs`, `xai-grok-sandbox/src/command/policy.rs` | `PermissionManager`, `CompiledPolicy`, `SharedClassifier`, `SandboxPolicy`, `apply_pre_tool_use_gate` |
| 终端、截断与对话状态 | `xai-grok-tools/src/{computer/local/terminal.rs,util/{truncate,mcp_truncate,base64_images}.rs,reminders/*.rs}`, `xai-chat-state/src/{image_budget.rs,actor/{mutations,request_builder}.rs}` | `LocalTerminalActor`, `truncate_tool_output`, `PruningConfig`, `ensure_conversation_integrity_answering` |
| 辅线 TS 动态工具 | `grok-bot-0.18-reconstructed/source/{host/runner/tools/turn-toolset.ts,packages/agent/tools/{core.ts,mcp/{get-mcp-tools.ts,mcp.ts,mcp-execution-guards.ts}}}` | `withDynamicToolPlacement`, `ToolSetHandle`, `GetMcpTools`, `RE2JS`, `SmartModeClassifier` |
