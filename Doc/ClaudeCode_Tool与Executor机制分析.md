# Claude Code Tool 与 ToolExecutor 机制分析

- **分析目标**：`J:\Analysis\CC\JS-project-restored`（Claude Code `v2.1.332`）
- **路径约定**：文中相对路径均相对于 `J:\Analysis\CC\JS-project-restored\`

---

## 一、核心架构共识与设计不变量

Claude Code 的 Tool 与 ToolExecutor 围绕六条核心工程不变量构建：

| 共识维度 | 核心不变量 | 实现机制 |
| :--- | :--- | :--- |
| **KV Cache 前缀字节稳定** | 会话首轮锁存的内联 `tools[]` 前缀永不中途插删；工具池分段排序；超大结果的替换决策跨 Turn 精确重放且永不回溯修改已见过结果 | `assembleToolPool` 分段排序（内置 → MCP → 插件）；`heldInlineTools` 首轮锁存；`defer_loading: true` + `tool_reference` 原地展开；`aj()` 5000 条离场 Schema LRU 回填；`ContentReplacementState` 三桶算法 |
| **保守默认非并发 + 读写屏障** | 未知工具、未声明工具、入参解析失败的工具一律按非并发安全串行处理；任何独占工具形成完整前向与后向屏障 | `defineTool` 默认 `isConcurrencySafe = () => false`；`StreamingToolExecutor.processQueue()` 遇非并发安全工具立即 `break` 阻断后续全部排队项 |
| **流式边收边执行 + 安全回退隔离** | 收到完整 `tool_use` 块立即入队推进，不等待模型流闭合；流回退取消在途工具时必须切断子→父级联中止，避免误杀外层会话 | `StreamingToolExecutor` + `Dd(parent)` / `KJn(child, parent, discardController.signal)` 双向门控；回退时先 `discardController.abort()` 再取消子任务 |
| **Hook 在权限前且改写必重校验** | `PreToolUse` 在权限检查前运行；Hook 与 `canUseTool` 改写的 `updatedInput` 必重跑 Schema + `validateInput` 校验；`deny` 规则永远压过 Hook `allow`/`ask` | `Wbr` → `TBn` → `ABn`（`zMt` 重校验）→ `Vri`/`XNt`（强制重查 `checkRuleBasedPermissions`）→ `qbr`（权限改写重校验） |
| **单条上限 + Turn 聚合预算 + 独占落盘** | 单条超限或单 Turn 合计超 200K 字符时写入会话磁盘文件并替换为 2,000 字符预览，拒绝符号链接/硬链接写入 | `d3` 阈值计算、`hV` 安全独占写盘（1 GiB 上限）、`ContentReplacementState` 按体积降序贪心落盘 |
| **全路径严格 1:1 配对** | 发往模型前每条 `tool_use` 必有且仅有唯一对应 `tool_result`，孤儿结果与重复调用均被清理 | `ensureToolResultPairing`（`Bta`/`iws`）+ 异常退场 `Ha()`/`eh()` 兜底补齐 |

---

## 二、Tool 抽象、元数据契约与注册组装

### 2.1 `defineTool` 工厂模式与默认行为

位置：`src/_unclassified/chunk-8wz0dhf8.js:1192-1400`（导出别名 `Tn`）。

1. **默认元数据 `So`（`1195-1203`）**：
   - `isEnabled: () => true`
   - `isConcurrencySafe: () => false`（保守默认串行）
   - `isReadOnly: () => false`
   - `isDestructive: () => false`
   - `remoteExecution: WLs`（`{ supported: false }`）
   - `toAutoClassifierInput: () => ""`
   - `userFacingName: () => e.name`（允许工具覆写）
   - `backgrounding`（`cWl`, `1192-1194`）：缺省为 `"never"`，合法取值 `"never" | "detach" | "self"`。
2. **工厂协议 `create(deps)`**：
   - 工具通过 `create(deps)` 返回 `{ call, validateInput?, checkPermissions?, permissionCheckFailureDecision?, deriveObservableInput? }`。
   - 默认 `validateInput`（`1348-1350`）返回 `{ result: true }`；默认 `checkPermissions`（`1365-1368`）返回 `{ behavior: "allow", updatedInput }`。
   - **远程执行接管（`TO(session, name)`, `1320-1378`）**：当会话为工具注册了远程 runner 时，`validateInput` 转交 `refusedUnasked`，`checkPermissions` 默认走 `passthrough`（失败返回 `deny`），`call` 强制校验 `permissionCheckedFor === toolUseId`，未过权限检查直接抛 `Yqe(..., "NOT_RUN")`。
3. **传给 `tool.call(input, callCtx)` 的调用上下文**：
   - 包含 `parentMessage`, `runEngine`, `ask`, `toolUseId`, `signal`, `abort`, `abortTurn`, `onProgress`, `permissionPhase`, `permissionRound`, `sameTurnToolUses`, `sameTurnErroredToolUseIds`, `sameTurnEndRequested`, `remoteCall`, `permissionSurface`。

### 2.2 完整 Tool 元数据接口

| 分类 | 核心字段与方法 |
| :--- | :--- |
| **身份与路由** | `registryToolId`（UUIDv5）、`name`、`aliases?: string[]`、`familyParentToolName?`、`underlyingV1ToolName?`、`uiTableKey?`、`isMcp?: boolean`、`mcpInfo?` |
| **发现与提示词** | `description()`、`prompt(opts)`（支持 `model`/`leanPrompt`/`loadedThroughToolSearch`/`describesSystemTurns`）、`whenToUse?`、`alwaysListsWhenToUse?`、`searchHint?`、`shouldDefer?: boolean`、`alwaysLoad?: boolean` |
| **Schema 与校验** | `inputSchema`（Zod）、`inputJSONSchema`（原始 JSON Schema）、`strict?: boolean`、`strictInputJSONSchema?`、`coerceInput?`、`outputSchema`、`outputJSONSchema?`、`validateInput(input, ctx)` |
| **并发与安全分类** | `isEnabled()`、`isConcurrencySafe(parsedInput)`、`isReadOnly(parsedInput)`、`isDestructive(parsedInput)`、`isOpenWorld(parsedInput)`、`enablesCodeExecution?`、`startsAfterResponse?: boolean` |
| **执行与后台化** | `backgrounding: "never" \| "detach" \| "self"`、`remoteExecution: { supported, decidingInputFields? }`、`stampsOwnResults?: boolean` |
| **输出预算控制** | `maxResultSizeChars: number`（可为 `Infinity`）、`persistenceThresholdCeiling?: number`、`skipAggregateToolResultBudget?: boolean` |
| **权限与观测辅助** | `ruleContentField?`、`getPath?(input)`、`requiresUserInteraction?()`、`suppressesAlwaysAllowRule?`、`suppressesAllPermissionUpdates?`、`ignoresWholeToolAllowRule?`、`toAutoClassifierInput(input)`、`backfillObservableInput?`、`deriveObservableInput?`、`checkPermissions(input, ctx)`、`permissionCheckFailureDecision?` |
| **结果映射与持久化** | `mapToolResultToToolResultBlockParam(data, toolUseId)`、`stripForCreation?(data)`、`stripForStorage?(data)`、`restoreTransientForRemap?`、`renderToolUseMessage?` |
| **批处理工具协议** | `$I(tool)`（`chunk-8wz0dhf8.js:1401-1404`）要求同时具备 `underlyingV1ToolName`、`entryFieldName`、`perEntryHookInputs`、`reassemble`；`ET(tool, list)` 按 `name` / `underlyingV1ToolName` / `familyParentToolName` 联合匹配规则 |

### 2.3 查找、校验与工具池装配

1. **工具查找 `findToolByName`（`chunk-8wz0dhf8.js:1166-1179`，别名 `Zt`）**：先查 `toolAliases`，对同一工具数组从第 2 次查找起构建 `WeakMap` 索引加速；匹配 `tool.name === target || tool.aliases?.includes(target)`，并特殊处理 `EVAL_TOOL_NAME` / `REPL_TOOL_NAME` 优先级。
2. **入参校验 `normalizeAndValidateToolInput`（`1181-1184`，别名 `vT`）**：先 `coerceInput` 再 `inputSchema.safeParse`。
3. **工具池过滤 `getTools`（`chunk-gnb0k6mq.js:7379-7413`，别名 `uq`）**：
   - `CLAUDE_CODE_SIMPLE` 裁剪 → 移除内部专用工具 → `filterToolsByDenyRules`（**命中全局无参数整工具 `alwaysDenyRules` 的工具在此直接剔除，不可调用亦不可被 `ToolSearch` 发现**）→ CodeMode/REPL 隐藏顶层工具 → `Bash` 禁用时保底 `Glob`/`Grep` → 过滤 `isEnabled() === false`。
4. **分段稳定排序 `assembleToolPool`（`chunk-gnb0k6mq.js:7432-7443`，别名 `sDn`）**：
   - **排序结构**：`内置工具.toSorted(localeCompare)` + `MCP 工具.sort(localeCompare)` + `插件/Mod 工具`，再按 `name` 去重（**内置工具优先于同名 MCP 工具**）。
   - **缓存意义**：将异步热插拔的 MCP 工具隔离在内置工具段之后，避免字母序靠前的 MCP 工具插入内置工具前缀中间导致 KV Cache 前缀失效。
   - **Memo TTL**：受 `tengu_curious_rivest` 控制，区间 `[30_000ms, 300_000ms]`。
5. **服务端托管工具**：`server_tool_use` / `mcp_tool_use` / `web_search` 在流阶段由 `recordServerToolUses` 记账，不进入本地 `StreamingToolExecutor`。

### 2.4 执行上下文 `toolUseContext`

由 `_buildToolUseContextWith`（`src/ui/repl/session-runtime.js:78740-78975`）构建，核心成员：
- **工具选项**：`options: { tools, toolAliases, refreshTools, isNonInteractiveSession, autoCompactWindow, agentDefinitions, fastMode, activeMcpServer, activeMcpTool }`
- **生命周期与取消**：`abortController`、`session`、`agentId`、`agentContext`、`queryTracking`（`chainId`, `depth`）
- **状态与任务**：`getAppState()`、`setAppState(updater)`、`toolState`（按类 key 隔离的会话态容器）、`taskRegistry`、`sessionHooksRegistry`、`sessionState`、`messageQueue`
- **文件与记忆**：`readFileState`、`fileReadingLimits`、`memorySelector`、`dynamicSkillDirTriggers`、`nestedMemoryAttachmentTriggers`
- **交互与观测**：`requestDialog`、`permissionRelays`、`credentials`、`storageV5`、`messages`、`responseLength`、`setResponseLength`、`setInProgressToolUseIDs`、`addNotification`

---

## 三、Tool Search 与动态延迟加载（Deferred Tool Loading）

### 3.1 延迟判定规则与会话锁存不变量

核心文件：`src/_unclassified/chunk-759krg7e.js:168-235`。

1. **单工具判定 `isDeferredTool`（`n9`, `168-177`）**：
   - 优先检查运行时覆写 `fR.deferralOf(tool.name)`；否则执行 `isDeferredToolByEngine`：
     1. `tool.alwaysLoad === true` → 返回 `false`（内联加载）。对 MCP 工具（`chunk-grymm0bj.js:8390`），仅当未触发屏蔽且（Server 启用 `alwaysLoad` 且动态 Server 未显式设 `_meta["anthropic/alwaysLoad"] === false`，或工具显式声明 `_meta["anthropic/alwaysLoad"] === true`）时 `alwaysLoad` 才为 `true`。
     2. 命中 `isNeverDeferrableTool`（`192-216`）→ 返回 `false`。永不延迟集合：`ToolSearch` 自身、`StructuredOutput`、fork 模式 `Agent`、`Brief`、后台会话工具、`tengu_non_deferrable_builtins` / `non_deferrable_builtins`。
     3. CodeMode-only 模式 → 返回 `false`。
     4. 其余工具（`E(tool)`, `185-190`）：**所有 MCP 工具默认返回 `true`（全部延迟）**；低频内置工具（`ReportFindings` / `WorkflowTool` / `ShareOnboardingGuide` 及 `tengu_snug_nautilus` 名单）返回 `true`；其余取决于 `tool.shouldDefer === true`（如 `McpTaskCheckTool`）。
2. **会话期锁存不变量 `isDeferredToolInConversation`（`dU`, `218-235`）**：
   - 首轮请求向 API 锁存初始内联工具集合 `heldInlineTools`。
   - 之后**任何不在 `heldInlineTools` 中的晚到达工具（即便显式标注 `alwaysLoad: true`）均强制判定为延迟工具**，严禁中途插入内联 `tools[]` 前缀。

### 3.2 启用模式、Token 阈值与模型/Provider 门控

核心文件：`src/_unclassified/chunk-30qk325f.js:168-265`、`src/runtime/shared-runtime.js:73902-74008, 74203-74230`、`src/runtime/shared-functions/_unclassified/scc_02807-Bvt.js`。

| 控制项 | 规则与精确阈值 |
| :--- | :--- |
| **`ENABLE_TOOL_SEARCH` 模式** | 未设 / `"true"` / `"auto:0"` → `"tst"`（常开）；`"false"` / `"auto:100"` / `CLAUDE_CODE_DISABLE_EXPERIMENTAL_BETAS`（非 `"force"`）→ `"standard"`（关闭）；`"auto"` 或 `"auto:N"`（`0 < N < 100`）→ `"tst-auto"` |
| **`tst-auto` 自动启用阈值** | 延迟工具定义占上下文窗口默认 **`$vt = 10%`** 时启用；先尝试精确 Token 计数（按 `model + 延迟工具名集合` 缓存），不可用时降级字符估算 **`DEs = 2.5 chars/token`** |
| **模型与云厂商门控** | 默认黑名单：`claude-3-opus/sonnet/haiku`, `claude-3-5-sonnet/haiku`, `claude-3-7-sonnet`（可由 `tengu_tool_search_unsupported_models` 覆写）；Vertex 要求 `opus/sonnet/haiku >= 4.5`；Foundry 要求 `tool_search_server` + `tool_search` 能力；`firstParty` 在 `tengu_swift_pelican` 下允许非原生模型经 `ekt` 降级文本 XML |
| **Beta Header 与自动回退** | 携带 `advanced-tool-use-2025-11-20` 或 `tool-search-tool-2025-10-19`（Bedrock 跳过）；若上游返回 400/422 拒收 `defer_loading` / `tool_reference`，自动去掉延迟标记重试并在 `stickyBetas` 永久锁存关闭该模型的 ToolSearch |

### 3.3 `ToolSearchTool` 协议与检索打分算法

核心文件：`src/runtime/shared-runtime.js:60689-61325`、`src/_unclassified/chunk-s4cdpc70.js:15849-16009`。

- **属性**：`name = "ToolSearch"`，`isConcurrencySafe = true`，`isReadOnly = true`，`backgrounding = "never"`，`maxResultSizeChars = 100_000`。
- **I/O Schema**：
  - 输入：`{ query: string, max_results?: number /* 默认 5 */ }`；
  - 输出：`{ matches: string[], query: string, total_deferred_tools: number, pending_mcp_servers?: string[], failed_mcp_servers?: Array<{ name, errorCode?, error? }> }`。
- **防 DoS 裁剪（`boundToolSearchQuery`）**：`query` 最大 **`16,384` chars**；关键词模式最多 **`32`** 个词项；`select:<a,b,...>` 模式（`/^select:(.+)$/i`）最多 **`64`** 个名称；循环每耗时 **`20ms`** 让出事件循环。
- **Pending MCP 等待与重连**：存在 `pending` 状态 MCP Server 且查询含该 Server 名或初搜 0 命中时，触发 `searchRedial.redial`，以 **`50ms`** 间隔轮询，最长等待 **`YKn = 5,000ms`** 后重搜。
- **关键词检索与打分权重（`searchToolsWithKeywords`, `chunk-s4cdpc70.js:15961-16009`）**：
  1. 忽略大小写完全等于工具名 → 短路返回 `[name]`；
  2. 以 `"mcp__"` 开头且长度 `> 5` → 前缀直通过滤取前 `max_results`；
  3. `+term` 词项作为必选过滤：所有 `+term` 必须至少命中 `parts` / `coarseParts` / `searchHint` / `description` 之一，否则淘汰；
  4. 累加打分后降序取前 `max_results`：

| 匹配位置与方式 | MCP 工具分值 | 内置工具分值 |
| :--- | :---: | :---: |
| `parts` 精确匹配 | **+12** | **+10** |
| `parts` 子串匹配 | **+6** | **+5** |
| `coarseParts` 精确匹配 | **+12** | **+10** |
| `coarseParts` 子串匹配 | **+4** | **+3** |
| 完整名 `full` 子串匹配（仅当 `score === 0`） | **+3** | **+3** |
| `searchHint` 词边界 `\bterm\b` | **+4** | **+4** |
| `description` / `prompt()` 词边界 `\bterm\b` | **+2** | **+2** |

- **上下文空间预算（`VKn`, `shared-runtime.js:60689-60736`）**：按 `ceil((utf8Bytes(JSON.stringify(inputJSONSchema)) + utf8Bytes(description)) / 2.5)` 估算工具加载成本，过滤 `alreadyLoaded` / `tooLarge` / `overRoom`，通过 `isMeta` 消息告知被跳过原因。
- **返回载荷与降级**：
  - 原生命中返回 `content: [{ type: "tool_reference", tool_name }]`；
  - 非原生模型在出站前由 `ekt`（`src/runtime/shared-functions/_unclassified/scc_02084-ekt.js`）改写为 `<functions><function>{...}</function></functions>` 文本 XML；
  - 0 命中返回细分诊断（区分连接中、连接失败、`tools/list` 失败、组织 Managed Policy 封禁、保留地址/网络代理/Chrome 策略拒绝等），并附防提示注入隔离声明。

### 3.4 Wire 协议、历史纯函数推导与 KV Cache 保活

```mermaid
flowchart TD
  POOL["assembleToolPool\n(内置排序 + MCP排序 + 插件)"] --> SPLIT{"会话期判定\nisDeferredToolInConversation"}
  SPLIT -- "在 heldInlineTools 内" --> INLINE["顶层 tools[] 正常内联发送\n(首轮锁存至 stickyBetas.declaredTools\n离场保留原位不位移)"]
  SPLIT -- "延迟工具" --> HIST["extractDiscoveredToolNames(messages)\n扫描三处纯历史来源:\n1. user tool_result.tool_reference\n2. compact_boundary.preCompactDiscoveredTools\n3. deferred_tools_delta.surfacedNames"]
  HIST -- "已发现" --> DEFER_SEND["放入 tools[] 并标注 defer_loading: true\n(服务端仅在 tool_reference 处原地展开)"]
  HIST -- "未发现" --> DELTA["不发 JSON Schema\n仅通过 deferred_tools_delta attachment\n增量宣布新增/移除的纯名称列表"]
  HIST -- "历史已发现但工具已离场" --> LRU{"命中全局 5000 条\nSchema LRU 缓存 aj()?"}
  LRU -- "命中" --> SPLICE["ixl() 原地回填历史 Schema\n保住 KV Cache 且防 API 400"]
  LRU -- "未命中" --> STRIP["vZi 剥离失效 tool_reference\n替换为占位文本"]
```

核心源码：`extractDiscoveredToolNames.js`、`shared-runtime.js:53550-53699, 74010-74202, 86671-87795`、`chunk-bkxvmxgf.js:551-800`、`chunk-ngevhc9m.js:950-1150`、`scc_05909-vZi.js`。

### 3.5 边界场景处理矩阵

| 边界场景 | 精确行为与源码依据 |
| :--- | :--- |
| **Compaction 压缩** | 生成 `compact_boundary` 时将 `extractDiscoveredToolNames` 结果写入 `compactMetadata.preCompactDiscoveredTools` 并落盘为 `pre_compact_discovered_tools`；压缩后直接恢复无需重搜；`iVn` 注入 `loadedBeforeSummaryNames` 提醒；`HXn`/`BXn` 扫描压缩前最近 **`30`** 条 assistant 消息，自动浮出最多 **`5`** 个或 **`5,000`** tokens 的高频延迟工具 |
| **Resume / Fork** | 因已发现集合完全由持久化消息历史纯函数推导，Resume/Fork 天然继承一致集合；若目标 MCP 尚未连接且无缓存，由 `vZi` 剥离失效引用防 400 |
| **直接调用未加载延迟工具** | **强门控族（`HPi`）**：对 plugin / `linked_computer` / `connector_file` / gated families 直接拒绝并要求先调 `ToolSearch`；**普通延迟工具**：参数合法时允许走常规校验与权限执行；Zod 校验失败（`dsi`）或 MCP 执行报错（`zHt`）时自动附带 `ToolSearch("select:<name>")` 提示，且 Schema 序列化长度 **`<= 10,000` chars（`J9t`）** 时直接内联完整 Schema 进报错省去一轮往返 |
| **MCP 动态变更列表** | 收到 `notifications/tools/list_changed` 重拉 `tools/list` 后：新增工具受 `dU` 锁存强制走延迟通道经 `deferred_tools_delta` 增量宣布；消失的已引用工具由 `aj()`/`ixl()` 保持历史 Schema 直到压缩 |
| **权限与 Hook 交互** | `ToolSearch` 自身完整经过 `PreToolUse` / `PostToolUse` / 权限链；命中整工具 `alwaysDenyRules` 的工具在 `getTools` 即剔除，既不进入 `deferred_tools_delta` 也不被搜出 |

---

## 四、ToolExecutor 调度、流式执行与并发屏障

### 4.1 `StreamingToolExecutor` 状态机与屏障调度

核心文件：`src/agent/query-runtime.js:3847-4465`（主循环接入 `11055-11110, 12430-12451, 13495-13520`）。

```mermaid
stateDiagram-v2
  [*] --> queued: addTool(block, assistantMsg)
  queued --> executing: processQueue() 通过并发门禁且满足 startsAfterResponse
  executing --> completed: 工具完成/失败/被拒/取消
  completed --> yielded: getCompletedResults() 按到达序发射结果
  yielded --> [*]
```

1. **流式边收边推进**：每解析完一个 `tool_use` 块立即调用 `addTool`，并在流事件间隔通过 `Rs()` 增量产出已完成工具结果；流闭合后由 `getRemainingResults()` 排空剩余项。
2. **并发门禁与严格屏障（`canExecuteTool` `3988-3991`, `processQueue` `3992-4001`）**：
   - `canExecuteTool(safe) = (executing.length === 0) || (safe && executing.every(t => t.isConcurrencySafe))`。
   - `isConcurrencySafe` 在 `addTool` 时用解析参数计算；解析失败或抛错一律降级为 `false`。
   - `processQueue()` 按到达顺序扫描 `queued`：遇 `responseOpen && tool.startsAfterResponse` 或 `canExecuteTool === false` 立即 **`break`**。一个非并发安全工具既等待所有前置工具完成，也阻断排在其后的所有并发安全工具，形成严格读写屏障。
3. **结果保序产出（`getCompletedResults`, `4392-4418`）**：按 `this.tools` 原始到达序遍历发射，遇到仍在 `"executing"` 的非并发安全工具即停止向后推进。
4. **不可变 `contextLayers` 合入（`4383, 4449-4452`, `chunk-yrx4fbgw.js:900-928`）**：独占工具完成立即合入；并发工具组暂存各自 layers，待全组 `executing.length === 0` 时按原始到达序批量合入，消除上下文写竞争。
5. **调度流水线优化（`3600-3797`）**：
   - **推测预读 `Zi`**：缓存 TTL **`5,000ms`**，提前预读后续只读操作；
   - **相邻独占工具 `PostToolUse` 重叠（`Hd` / `lateHookContext`）**：允许前一个独占工具的耗时 `PostToolUse` 钩子与下一个工具重叠收尾，同时保持 `contextLayers` 顺序正确。

### 4.2 流回退丢弃与双向级联中止（Sibling Abort）

核心文件：`src/_unclassified/chunk-j1z7xse3.js:99-157`、`src/agent/query-runtime.js:3875-3907, 4232-4233`。

- **双向链接控制器**：每个执行中工具创建 `child = Dd(parent)`（parent → child 下传），并挂载 `KJn(child, parent, discardController.signal)`（child → parent 反向传播以瞬时取消全部兄弟工具；若 `discardController.signal` 已中止则静默屏蔽反向传播）。
- **流回退顺序（`discardAndAbortInFlight`）**：
  1. 先执行 **`this.discardController.abort()`**（切断反向传播，保护外层会话 `abortController`）；
  2. 逐个中止在途子工具控制器；
  3. 停止推测预读、丢弃缓冲消息、移除进行中 ID、重建干净的 `StreamingToolExecutor`。
- **级联中止触发边界**：
  - **触发**：`permission.behavior === "deny" && endsTurn`（`shared-runtime.js:132964`）、`EndConversation` 工具、安全监控阻断（`"safety-monitor-block"`）、用户取消/进程退出；
  - **不触发**：普通工具执行报错、JSON/Zod/`validateInput` 校验失败、非 `endsTurn` 的 Hook 或规则拒绝、流式回退丢弃。

### 4.3 非流式批次调度（`chunk-3kmk3zzz.js:285-398`）

- `partitionToolCalls`（`oo`）：将连续 `isConcurrencySafe === true` 合并为并发批，每个 `false` 独占串行批；
- `runToolsConcurrently`（`so`）：并发池最大上限 **`CLAUDE_CODE_MAX_TOOL_USE_CONCURRENCY ?? 10`**，整批完成后按原始块序合入 `contextLayers`；
- `runToolsSerially`（`ro`）：逐条执行并即时合入 `contextLayers`。

---

## 五、单次调用全生命周期流水线

核心文件：`src/runtime/shared-runtime.js:101342-101446, 114100-114550, 129938-134103`。

```mermaid
flowchart TD
  S0["1. 等待 Pending MCP (l$n/ZGe) + findToolByName"] -- "未找到" --> E0["zgs 诊断报错 -> is_error:true"]
  S0 -- "找到" --> S1["2. 未加载强门禁 (HPi) / 隔离锁存 / 远程路由"]
  S1 --> S2["3. 参数规范化与 Zod/JSON Schema 校验 (Wbr)"]
  S2 -- "失败" --> E1["追加 dsi 延迟提示 -> is_error:true"]
  S2 -- "通过" --> S3["4. 工具自定义校验 tool.validateInput (TBn)"]
  S3 -- "失败" --> E2["合成 is_error:true"]
  S3 -- "通过" --> S4["5. PreToolUse Hooks (ABn)"]
  S4 -- "updatedInput" --> S4R["zMt 重跑 Schema + validateInput\n拒保留键/剔未知键 (非法即 DENY)"]
  S4 -- "defer (仅非交互 solo 批)" --> DEF["发射 hook_deferred_tool\n主循环退出 reason: tool_deferred"]
  S4 -- "deny / preventContinuation" --> DENY["合成拒绝结果"]
  S4 -- "allow / ask / 无修改" --> S5["6. 权限判定链 (Vri -> XNt -> canUseTool)"]
  S4R -- "通过" --> S5
  S5 -- "deny" --> S5D["Auto-Mode 拒触发 PermissionDenied Hook\nendsTurn 时触发 sibling abort"]
  S5 -- "allow + updatedInput" --> S5R["qbr 再次校验 inputSchema"]
  S5 -- "allow" --> S6["7. 执行 tool.call (挂 30s 心跳 Wgs + 可选 ALo detach)"]
  S5R -- "通过" --> S6
  S6 -- "正常返回" --> S7["8a. mapToolResultToToolResultBlockParam\n-> PostToolUse Hooks (可改写输出并按 outputSchema 重校验)\n-> Edit/Write 后 Bgs 自动重同步 readFileState\n-> 单条截断与落盘 (mOe/gVt) -> 回传 contextLayers"]
  S6 -- "执行失败" --> S8["8b. PostToolUseFailure Hooks (CBn)\n-> MCP 追加 zHt 提示 (Schema <= 10K 直联)\n-> is_error:true"]
  S7 --> BATCH["9. 批次末尾执行 PostToolBatch Hooks"]
  S8 --> BATCH
```

---

## 六、权限、审批、Hook 与沙箱集成

### 6.1 权限裁决优先级链（`Vri` / `XNt`）

即使 `PreToolUse` Hook 返回 `allow`，`Vri` 仍强制在 Hook 改写后的最终参数上运行 `checkRuleBasedPermissions`，确保安全底线不可绕过。`XNt` 精确规则求值顺序：
1. `deny` 规则（`cwo`，**永远压过 Hook `allow`/`ask` 与一切放行模式**）；
2. `ask` 规则（`fwo`，沙箱 Bash 自动放行 `pwo` 除外）；
3. 工具级 `tool.checkPermissions(finalInput, ctx)`；
4. 后置修饰器（`mwo`）与二次 `deny` 检查；
5. `requiresUserInteraction()` 强制转 `ask`（禁止 Auto-Mode 自动放行，自动设 `suppressAlwaysAllowRule: true`；唯一例外是 `PreToolUse` 通过 `updatedInput` 预填了交互答案）；
6. 组织级 `ask` 上限（`ywo`）；
7. 权限模式旁路：`bypassPermissions` / `acceptEdits` / `plan`（`planModeWriteFloor` 与 Auto-Mode 会将 Hook `allow` 降级送入完整 `canUseTool`）；
8. `allow` 规则（`A4s`）；
9. `passthrough` → `ask` → Auto-Mode 分类器 / `PermissionRequest` Hooks / 人工弹窗 / `dontAsk` 模式拒绝。

### 6.2 `PermissionUpdate` 六类更新与持久化安全

位置：`src/_unclassified/chunk-x9z8xenx.js:7793-8045`（内存 `H_`/`dp`/`_j`，落盘 `JZe`/`UV`/`up`）：
- 支持 `setMode`、`addRules`、`replaceRules`、`removeRules`、`addDirectories`、`removeDirectories`；
- 模式集合：`default | acceptEdits | plan | dontAsk | auto | bypassPermissions`；
- **安全不变量**：`setMode: "bypassPermissions"` 仅允许会话级生效，**严禁写入 settings 持久化文件**；磁盘持久化仅对 `localSettings | userSettings | projectSettings` 生效并受 `shouldAllowManagedPermissionRulesOnly()` 门控。

### 6.3 Hooks 完整介入点

| Hook 事件 | 触发时机 | 可执行干预 |
| :--- | :--- | :--- |
| **`PreToolUse`** | `validateInput` 之后、权限裁决之前 | 改写 `updatedInput`（强制经 `zMt` 重校验）、`deny`/`preventContinuation`、`allow`/`ask`（仍须过 `deny` 规则检查）、`defer`（仅非交互单调用批） |
| **`PermissionRequest`** | 权限裁决落入 `ask` 阶段 | 自动化批准/拒绝权限请求 |
| **`PermissionDenied`** | 被 Auto-Mode 分类器拒绝后 | 注入重试指导或审计记录 |
| **`PostToolUse`** | 工具调用成功后 | `updatedToolOutput` / `updatedMCPToolOutput` 改写输出（按 `outputSchema` 重校验，失败回退原输出）；Edit/Write 后触发 `Bgs` 重同步 `readFileState` |
| **`PostToolUseFailure`** | 工具调用失败后 | 失败观测与附加反馈 |
| **`PostToolBatch`** | 整批工具调用全部完成后 | 批次级收尾检查与上下文注入 |

---

## 七、执行期控制：取消、超时、转后台与交互等待

### 7.1 中断与三态后台化模型

`v2.1.332` 不使用 `interruptBehavior` 属性，由四套正交机制协作控制执行期行为：
1. **`backgrounding: "never" | "detach" | "self"`**（`chunk-8wz0dhf8.js:1192-1194`）：
   - `"never"`（默认，如 `FileReadTool`/`ToolSearchTool`/`McpTaskCheckTool`）：不可后台化，中断直接取消；
   - `"detach"`：执行器通用 `ALo` 包装（`shared-runtime.js:129966-130070`），用户发新消息或显式后台化时剥离到后台运行；门禁 `e5e` 要求主 Agent、非远程/内嵌、非受限非交互、`tengu_tool_detach` 开启且 **`!Gri()`（未命中任何 `PostToolUse` / `PostToolUseFailure` / `PostToolBatch` Hook）**；
   - `"self"`（如 `BashTool`、`AgentTool`、MCP 模板 `Phr`）：工具内部自行管理后台任务与 `taskRegistry` 注册。
2. **Detach 后台上限与结果回流**：最长运行 **`ZWe = 300,000ms`（5 分钟）**，到期中止 `"detached-ceiling"`；完成后由 `qri` 映射并经 `enqueuePendingNotification` 以 `task-notification` 注入后续回合；结果超 **`CLo = 98,000` chars** 时由 `hV` 落盘仅通知路径。
3. **Abort 分类与停等宽限**：`HHn`（`shared-runtime.js:33137`）区分 `"user-cancel"`、`"permission-stop"`、退出关闭；异步 REPL 停等宽限 `Ean() = 10,000ms` / `NTi = 2,000ms`。
4. **`startsAfterResponse`**：标记工具须待响应流闭合后方可启动。

### 7.2 全量超时与限流常量表

| 子系统 | 配置 / 符号 | 默认值 | 范围与说明 | 源码位置 |
| :--- | :--- | :---: | :--- | :--- |
| Bash 默认超时 | `BASH_DEFAULT_TIMEOUT_MS` (`LJ`) | **`120,000ms`** (2m) | — | `chunk-5r07dxbn.js:6-15` |
| Bash 最大超时 | `BASH_MAX_TIMEOUT_MS` (`pue`) | **`600,000ms`** (10m) | 扩展档 `1.8e6ms`(30m) / `7.2e6ms`(2h)，硬顶 `2147483647ms` | `chunk-5r07dxbn.js:7-28` |
| 自动转后台阈值 | `CLAUDE_CODE_AUTO_BACKGROUND_TIMEOUT_MS` | 未设不触发 | 最小下限 **`2,000ms`** | `chunk-5r07dxbn.js:35-47` |
| Detach 后台天花板 | `ZWe` | **`300,000ms`** (5m) | 超期中止 `"detached-ceiling"` | `shared-runtime.js:67413` |
| Hook 默认超时 | `rm` | **`600,000ms`** (10m) | — | `chunk-c927a2t6.js:436` |
| MCP 单次调用超时 | `MCP_TOOL_TIMEOUT` (`uh`) | **`1e8ms`** (≈27.78h) | 钳位 `[1,000ms, 2,147,483,647ms]` | `chunk-grymm0bj.js:4528, 4832` |
| MCP 空闲超时 | `CLAUDE_CODE_MCP_TOOL_IDLE_TIMEOUT` | stdio **`30m`** / 远程 **`5m`** | `sse-ide`/`ws-ide`/`sdk` 返回 `0`（禁用） | `chunk-grymm0bj.js:4836-4849` |
| ToolSearch MCP 等待 | `YKn` | **`5,000ms`** | `50ms` 轮询间隔 | `shared-runtime.js:60753` |
| `McpTaskCheck` 限流 | `S`, `C` | **`30,000ms`** 缓存 | 每轮用户输入后上限 **`3`** 次 | `api/mcp/McpTaskCheckTool.js:301` |
| 工具执行心跳 | `Wgs` | **`30,000ms`** | 周期发射 `tool_heartbeat` | `shared-runtime.js:32456-32494` |

### 7.3 Defer 挂起机制

`PreToolUse` 返回 `defer` 时，**严格限定于非交互（print/SDK/headless）模式、非远程调用且本批仅含 1 个工具调用**（避免挂起导致同批并行兄弟变成孤儿）。满足条件后发射 `hook_deferred_tool` attachment，主循环在 `query-runtime.js:13584` 立即退出并返回 `{ reason: "tool_deferred" }`，由外层宿主决定后续恢复。

---

## 八、工具输出处理、截断落盘、多模态与上下文预算

### 8.1 输出预算常量表

源码：`src/_unclassified/chunk-3p904g07.js:5-23`、`chunk-mb5gygac.js:157-170`、`chunk-ph3m7yfv.js:16-47`。

| 常量 | 精确值 | 语义 |
| :--- | :---: | :--- |
| `hb` | **`50,000` chars** | 单工具结果默认落盘阈值上限（`persistenceThresholdCeiling` 默认值） |
| `x0t` | **`128,000` chars** | Bash / PowerShell 单条持久化阈值上限 |
| `Ope` | **`500,000` chars** | MCP 高限持久化上限（MCP 默认模板 `maxResultSizeChars = 100,000`） |
| `J9l` | **`400,000` chars** | 未声明 `maxResultSizeChars` 时的兜底上限 |
| `t0e` | **`200,000` chars** | **单 Turn 聚合工具结果总预算** + 写盘失败时 `<truncated-output>` 共享上限 |
| `lU` | **`2,000` chars** | `<persisted-output>` 预览片段长度（后半段优先对齐最后一个 `\n`） |
| `Bjr` | **`1 GiB`** | 单次磁盘持久化写入字节硬上限 |
| `n0e` | **`10,000` chars** | Hook 输出落盘阈值 |
| `MAX_MCP_OUTPUT_TOKENS` | **`25,000` tokens** | MCP 输出 Token 预算（`100,000` chars；单图折算 `1,600` tokens） |
| `M` | **`65,536` chars** | MCP 文本块 `_meta` JSON 总字符上限（超限剥离全部 `_meta`） |

### 8.2 单条截断与安全磁盘持久化

1. **单条阈值计算 `d3(toolName, maxResultSizeChars, ceiling = 50_000)`**：`Infinity`（如 `FileReadTool`、`memory_read`/`write`）豁免单条截断；否则优先取 GrowthBook `tengu_velvet_ibis` 覆写，默认 `Math.min(maxResultSizeChars, ceiling)`。空输出规范化为 `(${toolName} completed with no output)`。
2. **安全落盘 `hV`（`chunk-mb5gygac.js:157-215`）**：
   - 含非 `text` 块（`image`/`document`）拒绝落盘；
   - 文件名 `%XX` 转义消毒，数组块存 `.json`，纯文本存 `.txt`；
   - 独占创建（`writeExclusive`），遇 `EEXIST` 校验非符号链接且 `nlink <= 1` 防链接攻击；
   - 结果替换为 `<persisted-output>...</persisted-output>`（对原内容中的同名标签做中和防注入）；
   - 落盘失败降级为内联 `<truncated-output>...</truncated-output>`（共享 `200,000` 字符预算）。

### 8.3 `ContentReplacementState` 单 Turn 聚合预算与缓存一致性

核心文件：`src/_unclassified/chunk-mb5gygac.js`（`Evo`/`Ukl`/`Hkl`/`jkl`/`eCs`/`Cvo`）及 `query-runtime.js:10374`。

- 针对每组 `user` `tool_result` 消息，将结果划入三桶处理：
  1. **`mustReapply`**：`tool_use_id` 已有历史替换记录 → **逐字节重放同一替换文本**（保障跨 Turn KV Cache 命中）；
  2. **`frozen`**：`tool_use_id` 已在 `seenIds` 中且未曾替换 → **永久冻结，绝不事后回溯替换**；
  3. **`fresh`**：本轮新增结果 → 若 `size(frozen) + size(fresh) > 200,000`，将 `fresh` 按字符数**降序贪心落盘**为 `<persisted-output>` 直至总额 `<= 200,000`，将替换决策写入 `seenIds` / `replacements` 并经 `recordContentReplacement` 持久化至会话日志，保障 Resume/Fork 后字节级一致重放。
- **豁免条件**：`tool.maxResultSizeChars === Infinity`、`tool.skipAggregateToolResultBudget === true`、或结果含任何 `image`/`document` 块。

### 8.4 多模态与文件读取限额

核心文件：`chunk-2ewd1ag1.js`、`chunk-mvken9ab.js`、`chunk-xvrvt2c9.js`、`shared-runtime.js:160186-161300`。

- **文本文件读取**：默认 **`25,000` tokens**（`CLAUDE_CODE_FILE_READ_MAX_OUTPUT_TOKENS` 可覆写）；`allow_large: true` 按剩余上下文 `70%` 放宽。
- **图片限额**：默认 `2000 × 2000 px`，`maxBase64Size = 5 MiB`（`firstParty` 在 `tengu_crimson_vector` 下提至 `10 MiB`），`targetRawSize = 3.75 MiB`，本地缩放目标 `500 KiB`；Token 瓦片 `28px`（二分缩放至 `<= 1568`）；跨机 `session/relay` 限 `512 KiB`、`bridge/direct` 限 `307.2 KiB`。
- **PDF 限额**：整本直读上限 **`10` 页**，`pages` 单次上限 **`20` 页**，单回合上限 **`300` 页**；整本硬顶 **`32 MiB`**，超 **`20 MiB`**（跨机 `9.38 MiB`）自动转逐页图像抽取；附带文字层使 JSON 超 `12 MiB - 64 KiB` 时剥离文字层。

---

## 九、错误处理、全路径 1:1 配对与异常恢复

### 9.1 合成错误常量与全路径映射

定义于 `src/_unclassified/chunk-rn0db38y.js` 与 `shared-runtime.js:190706`：

| 异常场景 | 写回结果 | 备注 |
| :--- | :--- | :--- |
| 未知工具名 | `zgs` 诊断文本，`is_error: true` | 含拼写相近工具、未连接 MCP Server、策略禁用原因 |
| JSON/Zod 校验或 `validateInput` 失败 | 校验报错，`is_error: true` | 未加载延迟工具追加 `dsi` 引导提示 |
| `PreToolUse` / 权限拒绝 | 拒绝理由，`is_error: true` | `endsTurn` 触发兄弟级联中止；Auto-Mode 拒跑 `PermissionDenied` Hook |
| 兄弟调用级联取消 | `"Cancelled: parallel tool call ... errored"`，`is_error: true` | 仅在触发级联中止时产出 |
| 工具内部异常 / MCP 报错 | 错误文本，`is_error: true` | 跑 `PostToolUseFailure`；未加载 MCP 附 `zHt`（Schema `<= 10K` 直联） |
| 缺失 `tool_result` 兜底 | `"[Tool result missing due to internal error]"`，`is_error: true` | 由 `ensureToolResultPairing` 合成 |
| 孤儿 `tool_result` / 非法 `tool_use` | 剥离后若空分别补 `"[Orphaned tool result removed due to conversation resume]"` / `"[Tool use removed]"` / `"[Tool use interrupted]"` | 防止破坏相邻 thinking 块或产生空消息 |

### 9.2 `ensureToolResultPairing` 双向修复（`shared-runtime.js:196429-196586`）

每次发往模型 API 前必经三步校验：
1. 清理无前置 `assistant` 对应的孤儿 `tool_result`；
2. 对同一 `assistant` 内的重复 `tool_use.id` 去重，剔除未配对的 `server_tool_use` / `mcp_tool_use` 及错位 `tool_result`；
3. 比对前置 `assistant` 全部 `tool_use.id` 与后续 `user` 的 `tool_result.tool_use_id`：缺失者自动补全 `is_error: true` 合成块，多余/重复者剥离；若后无 `user` 消息则新建 `isMeta: true` 的 `user` 消息承载；流异常退场时（`query-runtime.js:11111-11139, 12646-12655`）先 drain 已完成工具再对所有未响应 ID 批量补齐。开启 `getStrictToolResultPairing()` 时违例直接抛错暴露缺陷。

---

## 十、进度流式上报、可观测性与特殊工具模式

### 10.1 进度流式与可观测性

- **流式进度 `onProgress`（`shared-runtime.js:131908-131941`）**：工具实时回调 `onProgress(data)`，包装为 `type: "progress"` 推送 UI/SDK，主循环在 `ja()`（`query-runtime.js:11084`）将其过滤出模型上下文历史。
- **执行心跳 `Wgs`**：每 `30,000ms` 发射 `tool_heartbeat`。
- **工具摘要 `emitToolUseSummaries`（`query-runtime.js:13528-13560`）**：批次完成后异步生成本轮工具调用摘要。

### 10.2 特殊工具与执行器耦合机制

1. **MCP 工具代理（`chunk-4n98yq01.js`, `chunk-grymm0bj.js:8263-8480`）**：
   - 命名：`mcp__<sanitizedServer>__<sanitizedTool>`（命名碰撞或与 `claude.ai` 连接器前缀碰撞时置 `legacyGrantRefused` 禁止整工具 allow 规则）；
   - Annotations 映射：`isConcurrencySafe = mayOverlap || (readOnlyHint ?? false)`、`isReadOnly = readOnlyHint ?? false`、`isDestructive = destructiveHint ?? false`、`isOpenWorld = openWorldHint ?? false`；
   - `stripForCreation` 剥离超 64 KiB 文本 `_meta` 及 `document` base64 载荷；
   - `McpTaskCheckTool`（`shouldDefer: true`, `maxResultSizeChars = 4,000`）对同一 `task_id` 缓存 `30s`，每轮用户输入后限查 `3` 次防模型空转轮询。
2. **`readFileState` 文件版本追踪（`chunk-10v4jxfh.js:33-250`）**：
   - LRU 容量 **`25 MiB`**，`<= 4,096 B` 小文件存原文，大文件存 `Bun.hash` 36 进制哈希 + 可选 SHA-256 `readBaseline`；
   - `FileEditTool` / `FileWriteTool` 写前强制检查文件是否被外部改动；
   - **`PostToolUse` 自动重同步（`Bgs`, `shared-runtime.js:130208, 133752`）**：Edit/Write 完成后若 `PostToolUse` Hook（如代码格式化工具）修改了该文件，执行器立即重同步 `readFileState`，防止下次编辑误报外部冲突；
   - **Compaction 基线保留（`clearForCompaction`）**：压缩时清空原文保留哈希元数据至 `readsBeforeCompaction`；服务端 `hint_clears` 清理旧 `Read` 结果时同步剔除对应路径。
3. **不可变 `contextLayers` 隔离**：`EnterPlanMode`/`ExitPlanMode`/`SetCwd`/`Bash`/`Agent` 等工具不直接修改共享上下文，全部返回不可变 `contextLayers` 由执行器在并发安全边界统一合入。

---

## 十一、核心源码路径与符号索引

| 模块 | 相对文件路径 | 核心符号 |
| :--- | :--- | :--- |
| Tool 工厂与校验 | `src/_unclassified/chunk-8wz0dhf8.js` | `defineTool` (`Tn`), `So`, `cWl`, `findToolByName` (`Zt`), `normalizeAndValidateToolInput` (`vT`), `$I`, `ET` |
| 工具池与稳定排序 | `src/_unclassified/chunk-gnb0k6mq.js` | `getAllBaseTools` (`sT`), `getTools` (`uq`), `assembleToolPool` (`sDn`), `hye` |
| 流式执行器 | `src/agent/query-runtime.js` | `StreamingToolExecutor`, `addTool`, `processQueue`, `getCompletedResults`, `getRemainingResults`, `discardAndAbortInFlight`, `Zi`, `Hd` |
| 非流式分批与中止链 | `src/_unclassified/chunk-3kmk3zzz.js`, `chunk-j1z7xse3.js`, `chunk-yrx4fbgw.js` | `oo` (`partitionToolCalls`), `so`, `ro`, `Dd`, `KJn`, `applyContextLayers` |
| 单次调用全流水线 | `src/runtime/shared-runtime.js` | `dispatchToolUse`, `executeToolWithPermissions`, `Wbr`, `TBn`, `ABn`, `zMt`, `Vri`, `XNt`, `qbr`, `ALo`, `gdt`, `Bgs`, `CBn`, `Wgs`, `HPi`, `zgs` |
| 权限更新引擎 | `src/_unclassified/chunk-x9z8xenx.js` | `H_`, `dp`, `_j`, `JZe`, `UV`, `up`, `checkReadPermissionForTool`, `checkWritePermissionForTool` |
| Tool Search 全链路 | `src/_unclassified/chunk-759krg7e.js`, `chunk-30qk325f.js`, `chunk-s4cdpc70.js`, `chunk-bkxvmxgf.js`, `chunk-ngevhc9m.js`, `src/runtime/shared-functions/extractDiscoveredToolNames.js`, `scc_02807-Bvt.js`, `scc_02084-ekt.js`, `scc_05909-vZi.js`, `scc_04426-zHt.js`, `scc_04427-dsi.js`, `scc_02410-iVn.js` | `isDeferredTool`, `isDeferredToolInConversation`, `nae`, `Ups` (`ToolSearchTool`), `searchToolsWithKeywords`, `VKn`, `extractDiscoveredToolNames`, `getDeferredToolsDelta`, `aj`, `ixl`, `ekt`, `vZi`, `zHt`, `dsi` |
| 截断、落盘与聚合预算 | `src/_unclassified/chunk-3p904g07.js`, `chunk-mb5gygac.js`, `chunk-ph3m7yfv.js` | `hb`, `x0t`, `Ope`, `t0e`, `lU`, `Bjr`, `d3`, `hV`, `ContentReplacementState` (`Evo`/`Ukl`/`Hkl`/`jkl`/`eCs`/`Cvo`) |
| 1:1 配对与多模态 | `src/_unclassified/chunk-rn0db38y.js`, `chunk-10v4jxfh.js`, `chunk-2ewd1ag1.js`, `chunk-mvken9ab.js`, `chunk-xvrvt2c9.js` | `ensureToolResultPairing`, `sZi`, `readFileState`, `LB`, `eR`, `A0s`, `C6t`, `afe`, `T6t` |
| MCP 与超时常量 | `src/_unclassified/chunk-4n98yq01.js`, `chunk-grymm0bj.js`, `chunk-5r07dxbn.js`, `chunk-c927a2t6.js`, `src/api/mcp/McpTaskCheckTool.js` | `Phr`, `getMcpToolTimeoutMs`, `getMcpToolIdleTimeoutMs`, `LJ`, `pue`, `Mvo`, `rm`, `McpTaskCheckTool` |
