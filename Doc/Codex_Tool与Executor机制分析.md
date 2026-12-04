# OpenAI Codex Tool 与 ToolExecutor 机制分析

- **分析目标**：`D:\Code\Github\codex\codex-rs`
- **路径约定**：文中相对路径均相对于 `D:\Code\Github\codex\codex-rs\`

---

## 一、核心架构共识与设计不变量

现代 `codex-rs` 已完成 `ToolHandler → ToolExecutor + CoreToolRuntime` 跨 crate 重构，移除 `is_mutating()`，并将 `ToolPayload` 收敛为 `Function`/`ToolSearch`/`Custom` 三态、`FunctionCallError` 收敛为 `RespondToModel`/`Fatal` 二态。其工程设计围绕七条核心不变量展开：

| 共识维度 | 核心不变量 | 实现机制 |
| :--- | :--- | :--- |
| **顶层 `tools[]` 永不因搜索改写** | `tool_search` 命中的工具绝不提升到顶层 `tools[]`；延迟目录与顶层工具声明可进一步通过增量 Diff 下沉至对话历史，最大化前缀 KV Cache 命中率 | `ToolSearchOutput` 携带 `LoadableToolSpec::Namespace`（`defer_loading: true`）直入历史由 Responses API 原生识别；`DeferredToolWorldState`（RFC 7386 Diff）与 `IncrementalTools`（`AdditionalTools`） |
| **流式即派发 + `RwLock` 读写屏障 + 发出序回收** | 收到 `OutputItemDone` 立即写入历史并异步派发，并行工具持读锁并发、独占工具持写锁形成完整屏障；依赖就绪等待在锁外完成；结果经 `FuturesOrdered` 严格按模型发出顺序回写 | `ToolCallRuntime`（`tokio::sync::RwLock<()>` + `AbortOnDropHandle` + `wait_until_ready` 锁外执行 + `FuturesOrdered`） |
| **执行前锁定环境 + 参数改写清空评估缓存** | 目标执行环境在 `PreToolUse` 之前解析锁定，禁止 Hook 偷换执行环境；Hook 改写参数后立刻清空风险评估与探测缓存强制复审 | `ToolRegistry::dispatch_any_with_state` 11 步管线；`preserve_hook_selector`；`serving_assessment` 失效重建 |
| **沙箱优先 → 拒绝启发式检测 → 二次提权重试** | 所有命令与补丁先走平台强沙箱；仅在检测到沙箱拒绝且无 `denied_read` 限制时发起二次人工提权审批并在批准后无沙箱重试；存在 `denied_read` 时绝不移除沙箱 | `ToolOrchestrator::run`；`EscalatedSandboxWithRestrictions`；`is_likely_sandbox_denied`；Guardian 沙箱批准绝不预批无沙箱重试 |
| **短等待自动转后台 PTY 会话** | Shell 命令在短 `yield_time_ms` 内未退出不强杀，自动转入持久化后台 PTY 返回 `session_id` 供 `write_stdin` 续交互；提权或策略漂移终端上的非空写入强制复审 | `unified_exec`（`exec_command` + `write_stdin`）；`ProcessStore`（64 进程 LRU 护近 8）；`extend_deadlines_while_paused`；`stdin_approval.rs` |
| **三层 1:1 配对防线 + 确定性 UUIDv5** | 流中先写 call、异常必 `drain_in_flight`、出站前 `normalize` 确定性合成补全并清理孤儿、头部淘汰原子配对移除，确保前缀缓存稳定与零孤儿 | `stream_events_utils.rs` + `try_run_sampling_request::drain_in_flight` + `normalize.rs`（`SYNTHETIC_OUTPUT_ID_NAMESPACE` UUIDv5） |
| **多模态与受控 V8 嵌套编排复用主链路** | Code Mode 在开启 V8 Sandbox 的独立进程中以 JS 编排多工具调用，所有嵌套调用回流主 `ToolCallRuntime`，100% 复用并发锁、Hook、审批、沙箱与遥测 | `codex-code-mode-host`（V8 Sandbox + gRPC）+ `CodeModeDispatchBroker` → `ToolCallRuntime::handle_tool_call_with_source` |

---

## 二、Tool 抽象、元数据契约与注册组装

### 2.1 分层 Crate 与核心 Trait

| 层级 | 核心文件 | 职责 |
| :--- | :--- | :--- |
| **协议层** | `protocol/src/{tool_name.rs, models.rs, protocol.rs, approvals.rs, dynamic_tools.rs}` | `ToolName`（`{ name, namespace }`，默认归一化为 `"functions"`）、`ResponseItem`、`ResponseInputItem`、`EventMsg`、`AskForApproval`、`DynamicToolSpec` |
| **跨 crate 工具契约** | `tools/src/{tool_executor.rs, tool_spec.rs, tool_payload.rs, tool_output.rs, function_call_error.rs, json_schema.rs}` | `ToolExecutor<Input>`、`ToolExposure`、`ToolSpec`、`ToolPayload`、`ToolOutput`、`FunctionCallError`、`JsonSchema` 清洗与压缩 |
| **核心运行期** | `core/src/tools/{router.rs, registry.rs, parallel.rs, context.rs, spec_plan.rs, orchestrator.rs}` | `CoreToolRuntime`、`ToolRegistry`、`ToolRouter`、`ToolCallRuntime`、`ToolOrchestrator`、`ToolInvocation` |

1. **`ToolExposure` 六态模型（`tools/src/tool_executor.rs`）**：
   - `Direct`（顶层 `tools` + Code Mode）
   - `Deferred`（仅经 `tool_search` 发现 + Code Mode）
   - `DeferredModelOnly`（仅经 `tool_search` 对模型可见，不入 Code Mode）
   - `DirectModelOnly`（仅顶层可见，不入 Code Mode，如 `clock::sleep`）
   - `CodeModeOnly`（仅 Code Mode 嵌套可见）
   - `Hidden`（仅驻留 `ToolRegistry` 响应回调/历史，不广告；并发调度强制走写锁）
2. **`ToolExecutor<Input>` 与 `CoreToolRuntime`**：
   - `ToolExecutor`：`tool_name()`、`spec()`、`exposure()`（默认 `Direct`）、`search_info()`、`supports_parallel_tool_calls()`（**默认 `false`，驱动并发/串行的唯一开关**）、`environment_arguments()`、`handle()`。
   - `CoreToolRuntime: ToolExecutor<ToolInvocation>`（`core/src/tools/registry.rs`）：扩展 `finishes_on_cancellation()`、`is_builtin_control_tool()`、`immutable_spec()`、`cached_code_mode_definitions()`、`wait_until_ready(session)`（锁外就绪等待）、`is_third_party_tool()`、`environments_for_input` / `live_environment_resolver`、`pre_tool_use_payload` / `with_updated_hook_input` / `post_tool_use_payload`、`create_diff_consumer()`（流式参数预览）。
3. **`ToolInvocation` 上下文（`core/src/tools/context.rs`）**：携带 `session`, `turn`, `step_context`, `cancellation_token`, `tracker`（`SharedTurnDiffTracker`）, `call_id`, `tool_name`, `source`（`Direct` / `DirectPlaintextMessage` / `CodeMode { cell_id, runtime_tool_call_id }`）, `native_call`, `environments`, `payload`。
4. **`ToolOutput` trait（`tools/src/tool_output.rs`）**：统一分离三路消费——模型回传 `to_response_item()`、日志 `log_output()`、Hook `post_tool_use_*()`、Code Mode `code_mode_result()`，以及 `output_budget_applied()`、`fallback_token_limit_override()`、`contains_external_context()`（触发线程记忆污染标记）。

### 2.2 `ToolSpec` 与 `JsonSchema` 四阶段有损压缩

- **`ToolSpec` 五变体（`tools/src/tool_spec.rs`, `#[serde(tag = "type")]`）**：
  1. `Function`（`type: "function"`, 含 `strict`, `defer_loading`, `parameters`, `output_schema`）；
  2. `Namespace`（`type: "namespace"`, 聚合 `Function`/`Freeform`）；
  3. `ToolSearch`（`type: "tool_search"`, `execution: "client"`）；
  4. `WebSearch`（`type: "web_search"`, 服务端托管工具）；
  5. `Freeform`（`type: "custom"`, 含 Lark 语法定义，用于 `apply_patch` 与 Code Mode `exec`）。
- **`JsonSchema` 清洗与压缩（`tools/src/json_schema.rs`, `compaction.rs`）**：
  - 清洗：裁剪不可达 `$defs`/`definitions`、`const` 转单元素 `enum`、推断缺失 `type`、补全 `properties`/`items`。
  - 压缩阈值：通用 **`DEFAULT_COMPACT_TOOL_SCHEMA_BYTES = 5,000 B`**（Agent 插件 MCP 单工具 **`8,000 B`** / 总量 **`64,000 B`**）。超限时按序执行 **4 阶段 best-effort 压缩**（每步达标即停）：
    1. `strip_schema_descriptions`（剥除描述）；
    2. `drop_schema_definitions`（移除 `$defs`/`definitions`）；
    3. `collapse_deep_schema_objects_from_root`（深度超 **`3`** 层折叠为空对象）；
    4. `prune_schema_compositions`（裁剪 `anyOf`/`oneOf`/`allOf` 组合）。

### 2.3 双通道 `ToolRegistry` 与每步 `spec_plan::build_tool_router`

`ToolRegistry`（`core/src/tools/registry.rs`）以 `IndexMap<ToolName, RegisteredTool>` 保序存储，区分两类注册通道：
- **`register_trusted*`**：内置与受信任扩展，重名报错/panic；
- **`register_external*`**：MCP / Dynamic 工具，**禁止占用保留名 `exec_command`/`shell_command`**，碰撞记 `first_collision`（`error_on_tool_collisions` 开启时硬失败）。

每采样 Step 前 `spec_plan::build_tool_router` → `finalize_tool_router`（`core/src/tools/spec_plan.rs`）精确按序装配：
1. `add_core_tool_sources`（`exec_command`/`write_stdin`、MCP 资源 3 工具、`update_plan`、`request_user_input{_async}`、`request_permissions`、`clock::sleep`、`apply_patch`、`view_image`、插件发现 2 工具、Multi-Agents V1 或 V2/V3 等）；
2. `McpHandlerCache::append_mcp_tools` + `apply_mcp_tool_exposure_policy`（应用预算、白名单与严格第三方策略）；
3. `append_extension_tool_executors`（`web.run`, `imagegen`）→ `append_dynamic_tool_runtimes` → `hosted_model_tool_specs`（`web_search`）；
4. `finalize_tool_router`：应用 `ToolPolicy` → `enforce_strict_3p_tools` → 清除与 `exec`/`wait`/`tool_search` 冲突的外部工具 → 注入描述前缀 → 按条件附加 `ToolSearchHandler` → 若开 Code Mode 则生成 `exec`/`wait` 并**将 `exec` 前置到索引 0** → 碰撞检查 → `merge_into_namespaces` 合并命名空间产出 `model_visible_specs`。

---

## 三、Tool Search 与动态延迟加载（Deferred Tool Loading）

核心文件：`core/src/tools/handlers/{tool_search.rs, tool_search_spec.rs, mcp.rs, dynamic.rs}`、`tools/src/tool_search.rs`、`codex-mcp/src/tools.rs`、`core/src/context/world_state/{tools.rs, tools_budget.rs, top_level_tools.rs}`。

### 3.1 启用门控、延迟范围与命名空间规则

1. **注册门控（三条件同时满足）**：`model_info.supports_search_tool == true` && `tool_policy.allows("tool_search")` && 存在至少一个 `exposure.is_deferred()` 且 `search_info().is_some()` 的已注册工具。
2. **各来源默认 Exposure 策略**：
   - **MCP / Codex Apps / Connectors**：模型支持搜索时默认 **`Deferred`**（否则 `Direct`），可被 `direct_only_tool_namespaces` / `omit_tools_from` 覆写；
   - **`DynamicToolSpec`**：按每个工具的 `defer_loading: bool`（兼容旧字段 `exposeToContext = !defer_loading`）精确控制；
   - **Multi-Agent V1**：支持搜索时默认 **`Deferred`**（V2/V3 为 `Direct`/`DirectModelOnly`）；
   - **内置核心工具**：默认 `Direct`/`DirectModelOnly`；
   - **`CodeModeOnlyStrictThirdPartyTools`**：强制将全部第三方工具压为 `Deferred`。
3. **MCP 命名与长度约束（`codex-mcp/src/tools.rs`）**：默认 `mcp__<server>` 前缀；多环境限定为 `<sha1_12(env_id)>__<namespace>`；冲突追加 `_<sha1_12>`；`namespace.len() + name.len() + 2 <= MAX_TOOL_NAME_LENGTH (128)`。
4. **客户端 vs 服务端 `ToolSearchCall`**：`ToolRouter::build_tool_call` 仅派发 `execution == "client"` 的 `ToolSearchCall`（`execution != "client"` 视为服务端已完成，客户端跳过）。

### 3.2 跨 Turn 指针缓存与取消安全的懒加载 BM25 索引

```mermaid
flowchart LR
  C1["McpHandlerCache\n(按 Arc::as_ptr(input_schema) 缓存 McpHandler)"] --> C2["ToolSearchHandlerCache\n(Weak::ptr_eq O(1) 恒等比对复用 Handler)"]
  C2 -- "仅首次查询触发" --> IDX["OnceLock + watch::Receiver (ToolSearchIndex)\nspawn_blocking 后台拟合 BM25 (Language::English)\n(独立 watch 通道 -> 首次查询被取消也不丢索引)"]
  IDX --> Q["SearchToolCallParams { query, limit = 8 }\nBM25 降序取前 limit 条"]
  Q --> PACK["打包为 LoadableToolSpec::Namespace\n(强制标 defer_loading: true, 剥离 output_schema)\n-> coalesce_loadable_tool_specs 合并同命名空间"]
  PACK -- "ToolCallSource::Direct" --> OUT1["ResponseInputItem::ToolSearchOutput\n(写入历史由 Responses API 原生加载)"]
  PACK -- "ToolCallSource::CodeMode\n(CodeModeToolSearch)" --> OUT2["JsonToolOutput\n{ tools: [{ name: js_id, description: ts_decl }] }"]
```

- **索引语料构造**：
  - 通用/动态工具（`tools/src/tool_search.rs`）：拼接 `namespace name/description` + `tool name` + `tool_name.replace('_', " ")` + `description` + 递归遍历 JSON Schema 所有属性名与描述；
  - MCP/Apps 工具（`handlers/mcp.rs::build_mcp_search_text`）：拼接规范名 + `callable_name` + 原始名 + `server_name` + `title` + `description` + `connector_name` + `namespace_description` + `plugin_display_names` + 排序顶层 `properties` 键名。
- **常量**：`TOOL_SEARCH_DEFAULT_LIMIT = 8`、`MAX_TOOL_SEARCH_SOURCE_DESCRIPTION_BYTES = 512 KiB`。

### 3.3 激活态管理与 KV Cache 稳定机制

1. **绝不改写顶层 `tools[]`**：搜索结果只以 `ResponseItem::ToolSearchOutput` 写入对话历史尾部，Responses API 原生识别历史中的工具定义；顶层 `tools[]` 跨 Turn 完全不动。
2. **无“已激活白名单”门禁**：全部延迟工具在每步 `build_tool_router` 时已全量注册入 `ToolRegistry`，`dispatch` 不校验是否曾被 `tool_search` 命中，模型凭记忆记住 `(namespace, name)` 时可直接调用。
3. **延迟目录外置化与预算分配（`Feature::DeferredToolWorldState`）**：
   - 关闭时把 `- <source>: <description>` 拼进 `tool_search.description`（MCP 增删会扰动顶层 spec）；
   - 开启时 `tool_search.description` 保持静态常量，延迟命名空间摘要交由 `WorldState::ToolsState`（`core/src/context/world_state/tools.rs`）以开发者消息 `<tools>` 注入并通过 **RFC 7386 JSON Merge Patch** 仅发射增删 Diff；
   - 预算控制（`tools_budget.rs`）：总渲染上限 **`4 KiB`**，单描述上限 **`250 chars`**，算法先保所有命名空间名称，再用 **round-robin** 公平分配剩余描述字节。
4. **全量工具下沉历史（`Feature::IncrementalTools` + `use_responses_lite`）**：顶层 `tools` 仅留 `WebSearch`，全部客户端工具经 `TopLevelToolsState` 以 `ResponseItem::AdditionalTools { role: "developer", tools }` 增量写历史并按 `WorldStateHash` 做 Diff（移除时发 `RemovedTools`）。

### 3.4 边界场景矩阵

| 边界场景 | 精确行为与源码依据 |
| :--- | :--- |
| **Compaction 压缩** | 本地压缩（`compact.rs`）与远程 V2（`compact_remote_v2.rs`）均**不保留**历史 `ToolSearchCall`/`ToolSearchOutput`；压缩后 `WorldState` 以 `new_window: true` 重建重新注入 `<tools>` 目录（及 `AdditionalTools`），模型可重搜或凭摘要签名直调 |
| **Rollout / Resume** | `rollout_reconstruction.rs` 重放最近一次 Compaction 后的 `ToolSearchCall`/`ToolSearchOutput`、`WorldState` 基线与 `DynamicToolsUpdated`；缺失配对输出由 `normalize::ensure_call_outputs_present` 用确定性 UUIDv5 补空 `ToolSearchOutput` |
| **未安装插件发现（`ToolSuggest`）** | `list_available_plugins_to_install` + `request_plugin_install`（或 `<recommended_plugins>`）面向未安装连接器/插件，经 `request_mcp_server_elicitation` 请用户安装后调用 `request_mcp_runtime_refresh(PluginInstalled)` 纳入下步 `ToolRegistry` 与 `tool_search` 索引 |
| **`DynamicToolSpec` 协作** | 宿主通过会话创建或 `Op::ReplaceDynamicTools` 注入，支持 `defer_loading: true` 并入 `tool_search`（source `"Dynamic tools"`）；调用时挂起 `oneshot` 委托宿主执行 |

---

## 四、ToolExecutor 调度、流式执行与并发屏障

核心文件：`core/src/session/turn.rs`、`core/src/stream_events_utils.rs`、`core/src/tools/parallel.rs`。

### 4.1 流式边收边派发与增量参数预览

1. **增量预览（`OutputItemAdded` + `ToolCallInputDelta`）**：对实现 `create_diff_consumer()` 的 `CustomToolCall`（如 `ApplyPatchHandler`），每 **`500ms`** 节流解析局部补丁并向 UI 发 `EventMsg::PatchApplyUpdated`。
2. **完成即派发（`OutputItemDone` → `handle_output_item_done`）**：
   - 调用 `tool_router.build_tool_call` 构造 `ToolCall`；
   - **立即将调用项写入历史**（`record_completed_response_item`），防止中断遗漏 `call_id`；
   - 若被用户 steer 抢占、邮箱排空或取消，直接推入已就绪的 `aborted_before_dispatch`；否则立刻派发至 `ToolCallRuntime::handle_tool_call`，将 Future 推入 **`FuturesOrdered`**（**执行并发，回收严格保持模型发出顺序**）。

### 4.2 `ToolCallRuntime` 与 `RwLock` 读写屏障（`parallel.rs:323-396`）

每次调用在 `tokio::spawn`（外包 `AbortOnDropHandle`）内严格执行五步：
1. 检查 `work_budget().is_exhausted()`；
2. **锁外就绪等待**：`tool_runtime.wait_until_ready(&session).or_cancel_tool()`（如等待 MCP Server 初始化，不占用并发锁，不阻塞其他工具）；
3. **读写屏障锁获取（`Arc<tokio::sync::RwLock<()>>`）**：
   - `supports_parallel = tool_runtime.supports_parallel_tool_calls() && tool_runtime.exposure() != ToolExposure::Hidden`；
   - `true` → `lock.read().await`（共享并行：`exec_command`, `write_stdin`, `view_image`, `tool_search`, 并行 MCP）；
   - `false` → `lock.write().await`（独占屏障：`apply_patch`, Code Mode `exec`/`wait`, `request_user_input`, `sleep`, `Hidden` 工具）。等待过程可取消。
4. **门禁因果计时与准入复查**：`gate_timing.admit(...)` 记录等待依赖，复查 `tool_start_denial()`；
5. **执行并就地释放**：派发 `router.dispatch_tool_call_with_state`；完成后**在 spawn 任务内部立即释放 `_admitted_timing` 与 `RwLock` guard**（早于 `FuturesOrdered` 外层按序 `drain`，彻底消除队头锁阻塞）。

### 4.3 取消与异常流 `drain_in_flight` 兜底

- **单调用取消（`parallel.rs:423-473`）**：`tokio::select!` 同时监听 `dispatch_handle` 与 `cancellation_token.cancelled()`；若 `finishes_on_cancellation() == true`（如 `DynamicToolHandler`）则等其自然收尾，否则 abort 并合成 `AbortedToolOutput`（`exec_command` 格式 `"Wall time: {secs:.1} seconds\naborted by user"`，其余 `"aborted by user after {secs:.1}s"`）。
- **流结束或网络断连兜底（`session/turn.rs:4002-4014`）**：无论 SSE 流正常结束、报错断开、用户中断还是邮箱抢占，`try_run_sampling_request` **必然执行 `drain_in_flight`**，按序回收所有在途工具结果写回历史。

---

## 五、单次调用全生命周期流水线

### 5.1 `ToolRegistry::dispatch_any_with_state` 11 步管线（`core/src/tools/registry.rs:773-1149`）

```mermaid
flowchart TD
  R1["1. 预留 invocation_id + 查找 RegisteredTool\n2. 校验 matches_kind(payload)\n(未知->RespondToModel; 不匹配->Fatal)"] --> R2["3. 解析并锁定目标执行环境\n(preserve_hook_selector 防 Hook 偷换环境)"]
  R2 --> R3["4. PreToolUse Hook\n(可阻断或改写 tool_input;\n改写后清空 serving_assessment 与 guardian_probe 缓存)"]
  R3 -- "阻断" --> ERR["返回 RespondToModel (Outcome::Blocked)"]
  R3 -- "放行/改写" --> R4["5. 应用 serving_assessment + NativeReview::Required 同步 Guardian 审核"]
  R4 --> R5["6. 准入复检 + notify_tool_start (MCP 内部自发)"]
  R5 --> R6["7. CoreToolRuntime::handle(ToolInvocation)\n(Shell/ApplyPatch 进入 ToolOrchestrator 审批-沙箱-提权循环)"]
  R6 -- "失败" --> R8["10. notify_tool_finish + ToolDispatchTrace"]
  R6 -- "成功" --> R7["8. 若 contains_external_context -> 标记记忆污染\n9. PostToolUse Hook (仅成功时运行)\n可阻断转为 RespondToModel 或用 PostToolUseFeedbackOutput 替换模型输出"]
  R7 --> R8
```

### 5.2 `ToolOrchestrator` 审批 → 沙箱 → 拒绝检测 → 提权重试循环

核心文件：`core/src/tools/{orchestrator.rs, approvals.rs, sandboxing.rs, network_approval.rs}`、`sandboxing/src/{manager.rs, denial.rs}`、`core/src/exec_policy.rs`。

```mermaid
flowchart TD
  O1["Stage 1: ExecPolicy 评估\n拆解 shell -lc / PowerShell -Command\nStarlark 规则 + 危险命令启发式 + AskForApproval"]
  O1 -- "Forbidden" --> DENY["立即拒绝"]
  O1 -- "NeedsApproval / NeedsHumanApproval" --> O2["Stage 2: 审批路由 (Session::request_approval)\n1. PermissionRequest Hook (Deny胜出; 环境Hook禁Allow; NeedsHumanApproval不可绕过)\n2. Guardian 自动审核 或 人工弹窗 + ApprovalStore 缓存\n3. 批准带 Amendment -> 写入 default.rules 并原子替换 ArcSwap Policy"]
  O1 -- "Skip" --> O3
  O2 -- "拒绝" --> DENY
  O2 -- "批准" --> O3["Stage 3: Attempt 1 沙箱执行\nSandboxOverride: NoOverride / BypassSandboxFirstAttempt /\nEscalatedSandboxWithRestrictions (有 denied_read 绝不移除沙箱!)\n平台沙箱: Seatbelt / LinuxSeccomp+Landlock+Bwrap / WindowsMxc|RestrictedToken\n+ NetworkApprovalService 代理内联域名审批"]
  O3 -- "成功或非沙箱错" --> DONE["返回结果"]
  O3 -- "SandboxErr::Denied" --> O4{"Stage 4: 提权重试门控\n1. is_likely_sandbox_denied 命中?\n2. escalate_on_failure & wants_no_sandbox_approval?\n3. 非网络重试时 !has_denied_reads?"}
  O4 -- "否" --> DONE
  O4 -- "是" --> O5["二次提权审批\n(Guardian 沙箱批准绝不预批无沙箱重试)"]
  O5 -- "拒绝" --> DENY
  O5 -- "批准" --> O6["Attempt 2: SandboxType::None 执行 (网络重试保持原沙箱)"]
```

---

## 六、权限、审批、Hook 与沙箱集成

### 6.1 审批策略、ExecPolicy 与托管网络审批

- **`AskForApproval` 模式**：`UnlessTrusted`、`OnRequest`、`Granular { sandbox_approval, rules, skill_approval, request_permissions, mcp_elicitations }`、`Never`。
- **`ApprovalStore` 缓存键**：由 `ApprovalCacheKey` 与 `exec_policy.fingerprint()` 联合构成，策略变更自动失效；`BANNED_PREFIX_SUGGESTIONS` 禁止为 `bash`/`sh`/`python`/`node`/`rm`/`sudo`/`git` 等宽泛前缀生成持久化自动规则。
- **沙箱拒绝启发式 `is_likely_sandbox_denied`（`sandboxing/src/denial.rs`）**：
  1. `sandbox == None` 或 `exit_code == 0` → `false`；
  2. 输出（小写）命中 7 关键词之一（`"operation not permitted"`, `"permission denied"`, `"read-only file system"`, `"seccomp"`, `"sandbox"`, `"landlock"`, `"failed to write file"`）→ `true`；
  3. 命中快速排除码 `QUICK_REJECT_EXIT_CODES = [2, 126, 127]` → `false`；
  4. LinuxSeccomp 且 `exit_code == 128 + SIGSYS` → `true`；
  - 命中后经 `record_filesystem_sandbox_violation` 提取路径记违例日志。`wants_no_sandbox_approval` 在默认 `UnifiedExec` 下 `OnRequest = false`（网络除外），而 `ApplyPatchRuntime` 覆写使 `OnRequest = true`。
- **托管网络内联审批（`core/src/tools/network_approval.rs`）**：按 `(environment_id, protocol, host, port)` 查缓存；同 host 并发连接通过 `PendingHostApproval`（`SyncOnceLock` + `Notify`）合并去重，人工弹窗经每 host `Semaphore(1)` 串行化；拒绝后立即取消命令 `CancellationToken` 并留 **`100ms`** 宽限捕获退出竞态的迟到网络拒绝。

### 6.2 Hooks 引擎契约（`hooks/src/`, `core/src/hook_runtime.rs`）

- **3 个工具级 Hook**：
  - `PreToolUse`：可阻断（exit 2 或 JSON `permissionDecision: "deny"` / `decision: "block"`）、在 `allow` 下改写 `updatedInput`（多并发 Hook 按**最后完成胜出**）、注入 `additionalContext`；
  - `PermissionRequest`：运行在审批最前；仅能 `Allow` / `Deny` / 弃权；多 Hook 保守合并（任意 `Deny` 胜出）；**`HandlerSourcePath::Environment` 环境 Hook 禁止授予 `Allow`**；
  - `PostToolUse`：仅成功执行后触发；可阻断、停止并反馈、或通过 `PostToolUseFeedbackOutput` 替换模型可见文本（日志与 Code Mode 保留原输出）；不支持 `updatedMCPToolOutput`。
- **Matcher 与别名兼容（`hook_names.rs`）**：支持 `All`/`Exact`/`Regex`；兼容 Claude Code 别名且同一 handler 命中多别名仅跑一次（shell → `Bash`，`apply_patch` → `Write|Edit`，`spawn_agent` → `Agent`；`write_stdin` 不触发 `PreToolUse`，命令退出时触发 `Bash` 的 `PostToolUse`；Code Mode `wait` 跳过 `Pre/PostToolUse`）。
- **并发与进程树隔离**：同步 Hook 用 `FuturesUnordered` 并发；异步 Hook 经信号量限流 **`MAX_CONCURRENT_ASYNC_HOOKS = 8`** 且剥离控制效果；Unix 新会话 / Windows JobObject 超时整树清理（正常退出允许有意分离的后台子进程存活）。

---

## 七、执行期控制：取消、超时、转后台与交互等待

### 7.1 `unified_exec` 持久化 PTY 与自动转后台机制

源码：`core/src/tools/handlers/unified_exec/`、`core/src/unified_exec/{mod.rs, process_manager.rs, process.rs, oneshot.rs, stdin_approval.rs}`。

| 常量 | 精确值 | 语义 |
| :--- | :---: | :--- |
| `default_exec_yield_time_ms` | **`10,000ms`** | `exec_command` 默认前台等待时长（clamp `[250ms, 30,000ms]`；Windows 下限 `10,000ms`） |
| `default_write_stdin_yield_time_ms` | **`250ms`** | 非空 `write_stdin` 默认等待（空轮询范围 `[5,000ms, 300,000ms]`） |
| `DEFAULT_EXEC_COMMAND_TIMEOUT_MS` | **`10,000ms`** | One-Shot 模式默认超时（超时强制退出码 **`124`**，永不转后台） |
| `EARLY_EXIT_GRACE_PERIOD` | **`150ms`** | 启动后快速探测是否立刻因沙箱拒绝退出以触发提权重试 |
| `UNIFIED_EXEC_OUTPUT_MAX_BYTES` | **`1 MiB`** | 单进程 `pending` 与 `transcript` 双 `HeadTailBuffer` 容量 |
| `MAX_UNIFIED_EXEC_PROCESSES` | **`64`** | 后台 PTY 进程上限（驱逐时保护最近 `last_used` 的 **8** 个及持锁中进程） |
| `MAX_STDIN_APPROVAL_BYTES` | **`8,000 B`** | 提权/策略漂移终端上 `write_stdin` 复审单次写入上限（超限或含 NUL 直接拒绝） |

- **运行与交接流程**：启动 PTY/Pipe 过 150ms 沙箱早退期后登记进 `ProcessStore`（分配 `1,000..100,000` `process_id`），等待至 `yield_time_ms`（若期间弹出审批/Elicitation 弹窗，由 **`extend_deadlines_while_paused` 自动顺延计时**）；超时未退出则返回已捕获输出与 `session_id`，进程留后台运行。
- **`write_stdin` 安全控制**：同一终端经 `interaction_lock` 串行化；非 TTY 仅允许发送 `\u{3}`（Ctrl+C）；若该终端曾绕过沙箱、带额外权限或当前 Turn 策略/denied-read 发生漂移，由 `stdin_approval.rs` 强制走 `ApprovalAction::WriteStdin` 复审（新 `denied-read` 无法追溯时直接拒绝要求新建终端）。
- **Shell 内 `apply_patch` 拦截**：执行命令前经 `intercept_apply_patch` 识别误走 shell 的 patch 命令并转接结构化补丁审批流。

### 7.2 挂起等待宿主与外部事件的工具族

| 工具 | 挂起与唤醒机制 | 关键边界与常量 |
| :--- | :--- | :--- |
| **`clock::sleep`** | `tokio::select!` 监听定时器与 `input_queue.subscribe_activity()`，新输入/邮箱消息立即早醒 | 上限 **`12h`**；`DirectModelOnly`；内置控制工具 |
| **`wait_agent` (V1 / V2)** | V1 订阅指定 subagent 状态并 `now_or_never` 收割同时就绪项；V2/V3 监听邮箱/用户 steer 活动流 | `MIN = 10s`, `DEFAULT = 30s`, `MAX = 1h` |
| **`request_user_input`** | 同步阻塞发 `EventMsg::RequestUserInput`，在 `TurnState` 挂 `oneshot` 等 `Op::UserInputAnswer`（仅 root thread） | Plan 模式下 `is_blocking = true`；另提供非阻塞 `request_user_input_async` |
| **`request_permissions`** | 挂起等待用户/Guardian 批准，批准后写入当前 turn/environment sticky 权限 | 受 `Granular.request_permissions` 门控 |
| **Dynamic Tools** | 发 `EventMsg::DynamicToolCallRequest` 并挂 `oneshot` 等 `Op::DynamicToolResponse` | `finishes_on_cancellation() = true`；支持文本/图片多模态回传 |

---

## 八、工具输出处理、截断落盘、多模态与上下文预算

### 8.1 对称头尾截断算法（`utils/string/src/truncate.rs`, `utils/output-truncation`, `utils/head-tail-buffer`）

- **Token 估算**：`APPROX_BYTES_PER_TOKEN = 4`（`len.div_ceil(4)`）；`with_serialization_allowance` 附加 **`1.2×`** JSON 序列化余量。
- **对称 50%/50% 头尾截断**：严格对齐 UTF-8 字符边界（`floor_char_boundary` / `ceil_char_boundary`）；省略标记位于头尾预算外（`…{N} tokens truncated…` 或 `…{N} chars truncated…`）；`formatted_truncate_text` 在头部附原始 token 数与总行数元信息。
- **流式缓冲区 `HeadTailBuffer`**：单进程 `1 MiB`，前后各 50%，中间插 `... {N} bytes omitted ...`。
- **多模态 `ContentItems` 混合预算**：顺序扣除 `InputText` 与 `InputAudio` token，**`InputImage` 与 `EncryptedContent` 原样保留不因文本超限丢弃**，被省项追加 `[omitted N text/audio items ...]` 占位。

### 8.2 四通道隔离截断策略（模型 vs Rollout vs UI vs Code Mode）

| 消费通道 | 截断与限额规则 | 源码依据 |
| :--- | :--- | :--- |
| **模型活体历史（Live History）** | `ContextManager::record_item_with_metadata` 对未标 `output_budget_applied()` 的结果应用模型 `truncation_policy`（或 `fallback_token_limit_override()`）兜底截断；`ExecCommandToolOutput` 预先扣除头部元数据迭代收缩防二次截断 | `core/src/context_manager/history.rs:819-829`, `tools/context.rs` |
| **Rollout 持久化** | 保留未 fallback 截断的原始负载（MCP 资源工具序列化时按 `1.2×` 限流），保障审计完整 | `history.rs`, `handlers/mcp_resource.rs` |
| **UI 事件流** | `ExecCommandOutputDelta` 每调用上限 **`10,000`** 帧；`ExecCommandEnd` 持 `1 MiB` `transcript`；`McpToolCallEnd` 上限 **`1 MiB`** | `core/src/exec.rs:89`, `mcp_tool_call.rs:139` |
| **Code Mode 脚本** | `ExecCommandToolOutput::code_mode_result()` **默认跳过模型截断**（除非显式传 `max_output_tokens`），`McpToolOutput` 返回去 `_meta` 原 JSON，让 JS 自主筛选后再由 `CodeModeToolOutput`（默认 `10,000` tokens）截断返回模型 | `tools/context.rs`, `tools/code_mode/output.rs` |
| **`view_image` 与错误预算** | `view_image` 校验 `input_modalities` 含 `Image`，sanitizer 模式下预缩放并输出 inline data URL（日志脱敏）；错误上下文 `ErrorContextBudget` 限 `256 B / 512 B`，审批拒绝消息限 `900 tokens` | `handlers/view_image.rs`, `tools/events.rs` |

---

## 九、错误处理、全路径 1:1 配对与异常恢复

### 9.1 `FunctionCallError` 二元分类（`tools/src/function_call_error.rs`）

- **`RespondToModel(String)`**：可恢复错误（未知工具 `"unsupported call: ..."`、JSON/参数校验错、Hook 阻断、审批/策略/Guardian 拒绝、沙箱失败、MCP 错），转为 `success: Some(false)` 输出回传模型自纠。
- **`Fatal(String)`**：不可恢复内部/协议不变量违例（`ToolPayload` 与 Handler `matches_kind` 不匹配、序列化失败、时钟故障），中止当前 Turn。

### 9.2 三层 1:1 配对防线（`core/src/context_manager/normalize.rs`）

1. **实时层**：`OutputItemDone` 先写 call 入历史；取消产出 `AbortedToolOutput`；流异常断开必然执行 `drain_in_flight`。
2. **出站归一化层（每次 `ContextManager::for_prompt` 必运行）**：
   - **`ensure_call_outputs_present`**：缺失输出紧跟 call 后（`idx + 1`）插入合成输出（`FunctionCall`/`LocalShellCall`/`CustomToolCall` → `"aborted"`；client `ToolSearchCall` → 空 `ToolSearchOutput`），并赋予**确定性 UUIDv5 ID**（命名空间 `SYNTHETIC_OUTPUT_ID_NAMESPACE = 0x90d38d3e_6a5b_4d52_bfe2_2f1e634bfac4`）确保重放前缀缓存字节一致；
   - **`remove_orphan_outputs`**：清除无对应 call 的孤儿输出（触发 `error_or_panic` 暴露缺陷）；
   - **`strip_images_when_unsupported` / `strip_audio_when_unsupported`**：按当前模型 `input_modalities` 清洗不兼容多模态。
3. **头部淘汰原子配对（`remove_corresponding_for`）**：上下文裁剪最旧项时原子化连带移除其配对的 call 或 output。

---

## 十、进度流式上报、可观测性与特殊工具模式

### 10.1 生命周期事件、因果关键路径与追踪

- **`EventMsg` 双轨事件（`protocol/src/protocol.rs:1638-1776`）**：通用 `ItemStarted`/`ItemCompleted` + 专项细粒度事件（`ExecCommand{Begin,OutputDelta,End}`、`TerminalInteraction`、`PatchApply{Updated,Begin,End}`、`McpToolCall{Begin,End}`、`Elicitation{Request,Abandoned}`、`GuardianAssessment`、`Hook{Started,Completed}`、`DynamicToolCall{Request,Response}`、`WebSearch{Begin,End}`、`CollabAgent*`）。
- **因果关键路径计时（`codex-direct-tool-timing`）**：将单次工具耗时拆分为 `WorkKind::{Tools, AutoReview, UserWait, Unknown}`（重叠时 `UserWait > AutoReview`），并由 `ToolGateTiming`/`AdmittedToolTiming` 在并发 `RwLock` 门禁上执行因果 `CriticalPath::join` 精准定位 Turn 瓶颈。
- **审计与脱敏追踪**：`call_trace`（零 PII 里程碑事件）、`tool_dispatch_trace`（桥接 `codex-rollout-trace`）、`ExecutedToolCalls`（Direct 元数据 `1 MiB` 4 级渐进降级，单 Turn `ResultBodyTurn` 上限 `1 MiB` / `256` 条）。

### 10.2 特殊工具模式

1. **`apply_patch`（Freeform Lark 语法 + 流式预览）**：向 GPT-5 等模型暴露为 `ToolSpec::Freeform`（附 `apply_patch.lark` 语法，多环境动态插入 `*** Environment ID:`）；流式 `500ms` 节流发 `PatchApplyUpdated`；执行走 `assess_patch_safety` + `ToolOrchestrator` + `ExecutorFileSystem`；沙箱绕过时自动设 `follow_symlinks = false` 防符号链接逃逸；`OnRequest` 下允许提权重试。
2. **MCP 工具与资源（`mcp_tool_call.rs`, `handlers/mcp_resource.rs`）**：完整链路含 `AppToolPolicy` → 审批（Guardian/用户 + 持久化）→ OpenAI 文件重写 → RMCP 调用 → 结果清洗 → 检测连接器鉴权失败自动拉起 `apps_auth_elicitation`；资源列举返回未启动的 `deferred_servers` 按需拉起。
3. **Multi-Agents V1 vs V2/V3**：V1 以 UUID 寻址且默认 `Deferred`；V2/V3 以层级 `AgentPath` 寻址且默认 `Direct`/`DirectModelOnly`，支持 `fork_turns`、`NativeReview::Required` 同步 Guardian 审核及邮箱驱动 `wait_agent`。
4. **`code_mode`（独立 V8 Sandbox 进程多工具编排）**：
   - 暴露 `exec`（Freeform Lark，前置至 `model_visible_specs[0]`，首行支持 `// @exec: {"yield_time_ms", "max_output_tokens"}`）与 `wait`（续等或终止运行中 cell）；
   - 运行在独立 `codex-code-mode-host` 进程中（强制断言启用 V8 Sandbox `v8 = "=152.2.0"`），经 gRPC 通信并按 revision 协商 `Catalog`；每个 cell 独立 `v8::Isolate`，删除 `console`/`Atomics`/`SharedArrayBuffer`/`WebAssembly`，注入延迟全局 `tools`、`ALL_TOOLS` 及 `text`/`content`/`image`/`audio`/`store`/`load`/`notify`/`yield_control`/`exit`；
   - 脚本内 `await tools.xxx(...)` 经 gRPC → `CodeModeCellDelegate` → `CodeModeDispatchBroker` → `CellDispatchGate` → **`ToolCallRuntime::handle_tool_call_with_source(..., ToolCallSource::CodeMode)`**，100% 复用主链路并发锁、Hook、审批与沙箱（仅禁 `exec` 递归）；配合 `CodeModeToolSearch` 可在脚本内调 `await tools.tool_search(...)` 动态检索并调用延迟工具。

---

## 十一、核心源码路径与符号索引

| 模块 | 相对文件路径 | 核心符号 |
| :--- | :--- | :--- |
| 工具契约与 Schema 压缩 | `tools/src/{tool_executor.rs, tool_spec.rs, tool_payload.rs, tool_output.rs, function_call_error.rs, json_schema.rs, json_schema/compaction.rs, tool_search.rs, responses_api.rs}` | `ToolExecutor`, `ToolExposure`, `ToolSpec`, `ToolPayload`, `ToolOutput`, `FunctionCallError`, `sanitize_json_schema`, `DEFAULT_COMPACT_TOOL_SCHEMA_BYTES` |
| 路由、注册与流式并发 | `core/src/tools/{router.rs, registry.rs, parallel.rs, context.rs, spec_plan.rs}`, `core/src/stream_events_utils.rs`, `core/src/session/turn.rs` | `CoreToolRuntime`, `ToolRegistry`, `ToolRouter`, `ToolCallRuntime`, `build_tool_router`, `finalize_tool_router`, `handle_output_item_done`, `drain_in_flight` |
| Tool Search & WorldState | `core/src/tools/handlers/{tool_search.rs, tool_search_spec.rs, mcp.rs, dynamic.rs, list_available_plugins_to_install.rs, request_plugin_install.rs}`, `core/src/mcp_tool_exposure.rs`, `codex-mcp/src/tools.rs`, `core/src/context/world_state/{tools.rs, tools_budget.rs, top_level_tools.rs}` | `ToolSearchHandler`, `ToolSearchHandlerCache`, `McpHandlerCache`, `ToolSearchIndex`, `ToolsState`, `TopLevelToolsState`, `LoadableToolSpec` |
| 审批、沙箱、网络与 Hooks | `core/src/tools/{orchestrator.rs, approvals.rs, sandboxing.rs, native_tool_review.rs, network_approval.rs, hook_names.rs}`, `sandboxing/src/{manager.rs, denial.rs, violation.rs}`, `core/src/exec_policy.rs`, `hooks/src/{events/{pre_tool_use,post_tool_use,permission_request}.rs, engine/{dispatcher,matcher,command_runner}.rs}` | `ToolOrchestrator`, `SandboxManager`, `is_likely_sandbox_denied`, `NetworkApprovalService`, `ApprovalStore`, `ExecPolicyManager`, `NativeReview` |
| Unified Exec 与等待工具 | `core/src/tools/handlers/unified_exec/{exec_command,write_stdin,preparation}.rs`, `core/src/unified_exec/{mod,process_manager,process,oneshot,stdin_approval}.rs`, `core/src/tools/handlers/{apply_patch,sleep,request_user_input,request_permissions,view_image,mcp_resource}.rs` | `ExecCommandHandler`, `WriteStdinHandler`, `ProcessStore`, `extend_deadlines_while_paused`, `ApplyPatchHandler`, `intercept_apply_patch` |
| 截断、1:1 配对与 Compaction | `utils/{string/src/truncate.rs, output-truncation/src/lib.rs, head-tail-buffer/src/lib.rs}`, `core/src/context_manager/{history.rs, normalize.rs}`, `core/src/{compact.rs, compact_remote_v2.rs}`, `core/src/session/rollout_reconstruction.rs` | `TruncationPolicy`, `HeadTailBuffer`, `ensure_call_outputs_present`, `remove_orphan_outputs`, `remove_corresponding_for`, `SYNTHETIC_OUTPUT_ID_NAMESPACE` |
| Code Mode 与可观测性 | `core/src/tools/code_mode/{mod,execute_handler,wait_handler,delegate,output}.rs`, `code-mode-runtime/src/runtime/{mod,globals}.rs`, `direct-tool-timing/src/{recorder.rs, recorder/runtime.rs}`, `core/src/tools/{executed_tool_calls,call_trace,tool_dispatch_trace}.rs` | `CodeModeExecuteHandler`, `CodeModeDispatchBroker`, `ToolGateTiming`, `DirectToolTimings`, `ExecutedToolCalls` |
