# Claude Code Hook 机制分析

- **分析目标**：`J:\Analysis\CC\JS-project-restored`（Claude Code `v2.1.332`）
- **路径约定**：文中相对路径均相对于 `J:\Analysis\CC\JS-project-restored\`

---

## 一、核心 Hook 架构共识与硬性安全不变量

Claude Code 的 Hook 体系由 **34 个 Classic 生命周期事件 + V2/Mods 插件 Function Hooks（独立 `worker_threads` 沙箱）+ 辅助命令/Runner 钩子** 构成，以**零信任改写重校验、规则/熔断不可绕过、关键安全事件 Fail-Closed、会话级配置快照隔离、线性时间防 ReDoS 匹配与全路径防递归/死循环**为核心不变量。

| # | 共识维度 | 核心不变量 | 实现机制与源码定位 |
| :--- | :--- | :--- | :--- |
| 1 | **零信任 `updatedInput` 四重重校验** | `PreToolUse` / `PermissionRequest` 改写输入必经受保护工具检查、服务端裁决禁止改写、保留键防注入、Zod Schema 剥离未知键、`validateInput` 与 `checkRuleBasedPermissions` 全套重检；失败即 `deny`（无头/不可弹窗下命中 `ask` 强转 `deny`） | `Mke`、`QWt`、`C$n`/`zMt`（`shared-runtime.js:101320-101427`）；`guardHookUpdatedInput`（`shared-functions/guardHookUpdatedInput.js:1-10`）；`Vri`（`shared-runtime.js:130546-130630`）；`chunk-2wz1brww.js:1451-1478`；`chunk-773hy4b9.js:1276-1299` |
| 2 | **Hook `allow` 永不压过规则与熔断底线** | `PreToolUse` / `PermissionRequest` 返回 `allow` 无法绕过 `deny` 规则、`ask` 规则、`planModeWriteFloor`、`CIRCUIT_BREAKER_TRAITS`（`bypassImmune` / `hostPersonOnly`）、Auto 分类器、`requiresUserInteraction()` 及受限上下文 | `Vri`（`shared-runtime.js:130546-130630`）；`stripConfinedHookApproval`/`Rbs`（`shared-runtime.js:171277-171316`）；`chunk-mendj918.js:90-192` |
| 3 | **关键安全事件 Fail-Closed** | `UK = {PreToolUse, PermissionRequest, PreSkillShellCommand}` 中存在不可解析/损坏 Hook 时直接阻断；云会话下无法经 Thompson NFA 编译正则对 `C8` 阻塞集按 fail-closed 处置 | `chunk-jg2w779v.js:280`（`UK`、`r6s`）；`shared-runtime.js:29881`（`C8`） |
| 4 | **会话配置快照隔离与防篡改** | 运行期仅读取启动捕获的快照 `getHooksConfigFromSnapshot`（`fx`），屏蔽盘面未授权修改；云会话锁定启动基线；若刷新移除了 `PreToolUse` 条目则立即撤销极端 bypass 豁免 | `chunk-5hh7fzta.js:31-196`；`chunk-s4cdpc70.js:11415-11443`；`chunk-w93djqm5.js:51-58`（`_Ba`） |
| 5 | **托管锁、不可读策略与未信任工作区门禁** | `policySettings.disableAllHooks` 最高优先关闭全部 Hook；`allowManagedHooksOnly` 仅留托管层；策略文件不可读（`Qh`）阻断一切豁免；未信任工作区或预热进程跳过全部项目与插件 Hook | `chunk-5hh7fzta.js:64-155`；`shouldSkipHookDueToTrust`（`shared-functions/shouldSkipHookDueToTrust.js:1-10`）；`shared-runtime.js:143621-143636` |
| 6 | **个人配置受限态强降权** | `CLAUDE_CODE_RESTRICT_PERSONAL_CONFIG` 开启时，个人/非托管层 Hook 剥离 `allow`/`updatedPermissions`/`classifierContext`/`retry`/`initialUserMessage`/`sessionTitle`/`WorktreeCreate` 路径，将 `updatedInput` 降为 `deny` 且忽略 `onFailure: "block"` | `Oge`/`$X`/`IQe`（`chunk-s4cdpc70.js:9743-9967`、`scc_05487-IQe.js`、`scc_05488-$X.js`） |
| 7 | **HTTP Hook SSRF / DNS 重绑定 / 双重白名单** | 校验 `allowedHttpHookUrls`（含 Punycode 防绕过）、`httpHookAllowedEnvVars ∩ allowedEnvVars`、`maxRedirects: 0`、自定义 `lookup`（`qSo`）拦截云元数据/私有网段/NAT64（放行公网与 loopback）、禁 `SessionStart`/`Setup`/无盘/HTTP MCP Server | `Ocn`（`shared-runtime.js:167109-167227`）；`OFi`/`PFi`/`zWn`/`qSo`（`chunk-s4cdpc70.js:16025-16128`）；`vmn`（`chunk-dyh2r11d.js:54-86`） |
| 8 | **线性时间 Thompson NFA 防 ReDoS** | 云/无盘会话使用自研有界步数 Thompson NFA 虚拟机 `iOo` 执行正则匹配，根除回溯炸弹 | `chunk-63m9g8m3.js:1-443`（`iOo`, `O_e`） |
| 9 | **全链路防递归、防死循环与输出回滚** | `prompt`/`agent` 检测 `agentId` 前缀 `hook-agent-` 立即 `cancelled`；`Stop` 阻断封顶 `CLAUDE_CODE_STOP_HOOK_BLOCK_CAP = 8`；`Fkr` 排除 `onFailure: "block"`；`PostToolUse` 禁改受保护输出且 Schema 失败回滚原输出并丢弃配对 `classifierContext`；`ConfigChange` 禁阻断 `policy_settings` | `shared-runtime.js:31415,125047-125079,133572-133807,166450,166790,167666-167669`；`query-runtime.js:13415` |
| 10 | **Skill Hook 原子配额** | 单会话按源限 `y_n = 1024` 条 Hook、`sOo = 16384` 字符 matcher；超限或云端不可测时整份 Skill 的 Hook 与 `allowed-tools` 原子全盘拒绝 | `Gt`（`chunk-82aeej95.js:104-156`）；`chunk-63m9g8m3.js:407-408` |

---

## 二、Hook 事件全集（34 个 Classic + V2/Mods 原生事件）

### 2.1 Classic 通用输入与输出基座

- **通用输入（`createBaseHookInput`/`yh`, `shared-runtime.js:169700+`; `chunk-9y6ef7q8.js:8080-8105`）**：必含 `session_id`, `transcript_path`, `cwd`, `hook_event_name`；条件附带 `permission_mode`, `agent_id`, `agent_type`。
- **通用顶层输出（`BPe`/`HM`, `chunk-s4cdpc70.js:9340-9550`）**：`continue`（`false` → `preventContinuation`）、`stopReason`、`suppressOutput`、`systemMessage`、`decision`（`"approve" | "block"`）、`reason`、`metrics`、`async`、`asyncTimeout`。

### 2.2 全部 34 个 Classic 事件全表（`Oc`, `chunk-jg2w779v.js:23`）

| # | 事件名 | 触发位置 | 专属输入字段 | Matcher 目标（`g_n`） | 专属输出与核心副作用 |
| :--- | :--- | :--- | :--- | :--- | :--- |
| 1 | `PreToolUse` | `ABn` (`shared-runtime.js:130630+,132549`)、REPL 内环、observer gate | `tool_name`, `tool_input`, `tool_use_id` | `tool_name`（展别名/族父名） | `permissionDecision` (`allow\|deny\|ask\|defer`), `permissionDecisionReason`, `updatedInput`, `additionalContext` |
| 2 | `PostToolUse` | `gdt` (`shared-runtime.js:130225,133678`)、Artifact、异步 REPL | `tool_name`, `tool_input`, `tool_response`, `tool_use_id` | `tool_name` | `additionalContext`, `updatedToolOutput`, `updatedMCPToolOutput`, `classifierContext`（≤ 2000 码元）, `decision: "block"` |
| 3 | `PostToolUseFailure` | `CBn` (`shared-runtime.js:130350,133959`) | `tool_name`, `tool_input`, `tool_use_id`, `error`, `is_interrupt` | `tool_name` | `additionalContext` |
| 4 | `PostToolBatch` | `query-runtime.js:3441` → `shared-runtime.js:124800+` | `tools[]`（整批 `{tool_name, tool_input, tool_use_id, is_error, ...}`） | `tools[].tool_name`（任一命中） | `additionalContext`, `decision: "block"` / `continue: false`（`hook_stopped_continuation`） |
| 5 | `PermissionRequest` | `chunk-2wz1brww.js:1411`, `chunk-773hy4b9.js:1234`, `shared-runtime.js:111200+` | `tool_name`, `tool_input`, `permission_suggestions` | `tool_name` | `decision: { behavior: "allow"\|"deny", updatedInput?, updatedPermissions?, message?, interrupt? }` |
| 6 | `PermissionDenied` | `shared-runtime.js:132946-132963`（**仅 Auto Mode 分类器拒绝**） | `tool_name`, `tool_input`, `tool_use_id`, `reason` | `tool_name` | `retry: boolean`（`true` 注入重试提示 `r7t`） |
| 7 | `UserPromptSubmit` | `chunk-p2d3am51.js:163` → `shared-runtime.js:168600+` | `prompt` | 无 | `additionalContext`, `sessionTitle`, `decision: "block"`（可选 `suppressOriginalPrompt`）, `continue: false` |
| 8 | `UserPromptExpansion` | `chunk-82aeej95.js:2160` → `BPi` (`shared-runtime.js:168500+`) | `expansion_type` (`slash_command\|mcp_prompt`), `name`, `args`, `source`, `prompt` | `name` / `expansion_type` | `additionalContext`, `decision: "block"`（阻断展开）, `continue: false` |
| 9 | `SessionStart` | `shared-runtime.js:62309` | `source` (`startup\|resume\|clear\|compact\|fork`), `model`, `agent_type` | `source` | `additionalContext`, `initialUserMessage`, `watchPaths`, `reloadSkills`, `sessionTitle`；支持 `CLAUDE_ENV_FILE` |
| 10 | `SessionEnd` | `shared-runtime.js:168195`, `session-runtime.js:20999` | `reason`（`Ged`: `clear\|resume\|logout\|prompt_input_exit\|other`，运行期另含 `bypass_permissions_disabled`） | `reason` | 非阻塞观测/清理（默认超时 `1500ms`） |
| 11 | `Setup` | `pcl` (`shared-runtime.js:62389`，`--init`/`--maintenance`) | `trigger` (`init\|maintenance`) | `trigger` | `additionalContext`；支持 `CLAUDE_ENV_FILE`；非阻塞 |
| 12 | `Stop` | `query-runtime.js:5500-6335` | `stop_hook_active`, `last_assistant_message` | 无 | `decision: "block"`+`reason`（注入续行，≤ 8 次）、`continue: false`（硬停）、goal `impossible: true` |
| 13 | `StopFailure` | `query-runtime.js:10583,12915,12961,13129,13261,13306,13315` | `error`, `error_details`, `last_assistant_message` | `error` | 非阻塞观测 |
| 14 | `SubagentStart` | `chunk-6bhy6ybw.js:2752` | `agent_id`, `agent_type` | `agent_type` | `additionalContext`（非 `isolatedContext` 时注入） |
| 15 | `SubagentStop` | `query-runtime.js:5500+`（子代理 frontmatter `Stop` 自动转此） | `stop_hook_active`, `agent_id`, `agent_type`, `agent_transcript_path`, `last_assistant_message` | `agent_type` | `decision: "block"`+`reason`, `continue: false` |
| 16 | `PreCompact` | `chunk-1a6j8krh.js:736` | `trigger` (`manual\|auto`), `custom_instructions` | `trigger` | `decision: "block"`（跳过本次压缩）、`newCustomInstructions`（`Ydn`，同时使预计算缓存失效） |
| 17 | `PostCompact` | `shared-runtime.js:67197,67326,75241,75516` | `trigger`, `compact_summary` | `trigger` | 非阻塞，拼为 `userDisplayMessage` |
| 18 | `PreModelSwitch` | `chunk-fk1r9zp8.js:272` → `oPi` | `from_model`, `to_model`, `requested_model`, `source` | `to_model` / `source` | `decision: "block"\|"ask"\|"proceed"`, `reason`, `skipConfirm`（期间模型突变重验 1 次，二次突变强 block） |
| 19 | `PostModelSwitch` | `sPi`/`Fll` (`shared-runtime.js:168000+`, `query-runtime.js:10715+`) | `from_model`, `to_model`, `requested_model`, `source` | `to_model` / `source` | 非阻塞（等待上限 `Thl = 5000ms`） |
| 20 | `Notification` | `shared-runtime.js:168100+`, `chunk-h5bqh64v.js:294,304,309` | `message`, `title`, `notification_type` | `notification_type` | `additionalContext`（非阻塞） |
| 21 | `TeammateIdle` | `query-runtime.js:6264` | `teammate_name`, `team_name` | 无 | `decision: "block"` / exit 2（注入反馈促继续）、`continue: false` |
| 22 | `TaskCreated` | `chunk-gnb0k6mq.js:6645` | `task_id`, `task_subject`, `task_description`, `teammate_name`, `team_name` | 无 | `decision: "block"` / exit 2（调 `Wpn` **回滚删除刚创建任务**） |
| 23 | `TaskCompleted` | `chunk-gnb0k6mq.js:7017` & `query-runtime.js:6251` | 同 `TaskCreated` | 无 | `decision: "block"` / exit 2（拒改完成状态） |
| 24 | `Elicitation` | `chunk-h5bqh64v.js:254`（MCP 弹窗前） | `mcp_server_name`, `message`, `mode`, `url`, `elicitation_id`, `requested_schema` | `mcp_server_name` | `action: "accept"\|"decline"\|"cancel"`, `content`（自动应答跳过 UI；阻断错强转 `decline`） |
| 25 | `ElicitationResult` | `chunk-h5bqh64v.js:285`（用户应答发回前） | `mcp_server_name`, `elicitation_id`, `mode`, `action`, `content` | `mcp_server_name` | `action`, `content`（改写或拦截为 `decline`） |
| 26 | `ConfigChange` | `chunk-4xs6gdzs.js:2516` → `DDi` (`shared-runtime.js:167648`) | `source` (`user_settings\|project_settings\|local_settings\|policy_settings\|skills`), `file_path` | `source` | `decision: "block"` / exit 2（`policy_settings` 强行置 `blocked = false`） |
| 27 | `WorktreeCreate` | `shared-runtime.js:45222` | `name`（slug） | 无 | stdout/JSON 返回绝对工作树路径替代内置 `git worktree` |
| 28 | `WorktreeRemove` | `shared-runtime.js:45652` | `worktree_path` | 无 | 返回 `{ kind: "removed"\|"not_configured"\|"failed" }`（失败不强删目录） |
| 29 | `InstructionsLoaded` | `shared-runtime.js:49685,164629` | `file_path`, `memory_type`, `load_reason`, `globs`, `trigger_file_path`, `parent_file_path` | `load_reason` | 非阻塞观测 |
| 30 | `CwdChanged` | `Le` (`shared-runtime.js:34789-34817`) | `old_cwd`, `new_cwd` | 无 | `watchPaths`、`systemMessage`；执行前清旧 `cwdchanged` `CLAUDE_ENV_FILE`（`Npl`） |
| 31 | `FileChanged` | `_e` (`shared-runtime.js:34749-34774`) | `file_path`, `event` (`change\|add\|unlink`) | `file_path`（支持逗号/空格分隔 `__n`） | `watchPaths`、`systemMessage`；支持 `CLAUDE_ENV_FILE`；HTTP MCP Server 下禁启 |
| 32 | `DirectoryAdded` | `chunk-qd0fj0tq.js:50` | `directory`, `source` | `source` | `systemMessage`（截断后入 `task-notification`），非阻塞 |
| 33 | `MessageDisplay` | `chunk-fsa1w4d8.js:298` → `ybs` | `turn_id`, `message_id`, `index`, `final`, `delta` | 无 | `displayContent`（重写流式展示文本，失败回退原 `delta`） |
| 34 | `PreSkillShellCommand` | `b9o`/`hXo` (`shared-runtime.js:174449-174520`) | `tool_name`, `command`, `skill_name`, `cwd` 等 | `command` / `tool_name` | 属 `UK` fail-closed 集；支持 `allow`/`deny`/`ask` 拦截 Skill 内联 `!` 命令 |

### 2.3 插件 Function Hooks（V2/Mods）与辅助命令钩子

- **V2 原生事件表 `iXt`（`shared-runtime.js:1048-1103`、`types/claude-code.d.ts:22060-22350`）**：涵盖 `tool.*`（`call`/`check`/`judge`/`run`/`describe`/`offer`）、`command.*`、`config.*`、`telemetry.*`、`prompt.*`（11 个编辑/补全/组合点）、`agent.*`、`skill.prompt`、`attribution.text`、`vcs.*`（6 个 VCS 钩子由 `VCS_HOOKS` 桥接）、`session.*`（10 个会话点）、`turn.*`（`start`/`step`/`complete`）、`ui.*`，以及桥接全部 Classic 事件的 `classic.<ClassicEvent>`（`shared-runtime.js:890-1047`）。
- **辅助外部命令钩子**：`StatusLine`（`Pbs`）、`FileSuggestion`（`qDi`）、Runner 编排层的 `runCheckoutHook` / `runPostSessionHook` / `spawn-runner`（`chunk-6qwbx0j1.js:2250-2353`）、隐藏子命令 `claude worktree-hook --json --event create|remove`（`registerWorktreeHookCommand.js:660-838`）。

---

## 三、八种 Hook Handler 类型与执行载体

配置 Schema `_t`/`tWe`（`chunk-jg2w779v.js:99-177`）声明 5 种可配置类型 + 1 种构建禁用类型 + 2 种运行时内部类型：

1. **`command`（`HX`, `shared-runtime.js:170000-170650`）**：
   - 支持 Shell 模式（`shell: "bash" | "powershell"`；POSIX `cbs` 自动为 `$CLAUDE_PLUGIN_ROOT`/`$CLAUDE_PLUGIN_DATA` 补引号，PS `Obs` 重写 `$env:...`）与 Exec `args: string[]` 数组模式（不经 shell）。
   - 环境变量：`CLAUDE_PROJECT_DIR`、`CLAUDE_PLUGIN_ROOT`、`CLAUDE_PLUGIN_DATA`、`CLAUDE_CODE_REMOTE` 及条件 `CLAUDE_ENV_FILE`。
   - **`CLAUDE_ENV_FILE` 四段有序持久化（`chunk-gdw4wjfk.js:1-183`）**：仅 POSIX 下对 **`Setup` → `SessionStart` → `CwdChanged` → `FileChanged`** 分配独立临时文件，后续 Bash 按此确定顺序合并加载；`CwdChanged` 先清旧 `cwdchanged` 文件。
   - `cwd` 经 `hookInputCwd`（`pS`）与 `safeHookCwd`（`Abs`）校验；输入 JSON 限 `b_n() = Math.floor(MAX_STRING_LENGTH / 2)`；输出超 `n0e = 10_000` 字符经 `Wve` 落盘（单文件上限 `1 GiB`）。
   - **退出码语义**：`0` 走 `T8` JSON 解析（非 JSON 作纯文本）；`2` 为阻断错误（`exitTwoMeansMissingScript`/`O_o` 排除缺脚本误报）；其他非 0 为非阻断错误（配置 `onFailure: "block"` 且不在 `Fkr` 则升级阻断）。
   - **超时层级**：全局默认 `600_000ms`；`UserPromptSubmit` / `PreModelSwitch` / `PostModelSwitch` 默认 `30_000ms`（`PostModelSwitch` 等候上限 `5_000ms`）；`SessionEnd` 默认 `1500ms`（自配上限 `60_000ms`，环境变量上限 `3_600_000ms`）；超时/Abort 进程组 `SIGTERM → SIGKILL`。
2. **`http`（`Ocn`, `shared-runtime.js:167109-167227`）**：
   - POST JSON；`headers` 仅允许 `httpHookAllowedEnvVars ∩ hook.allowedEnvVars` 插值且剥离 `Content-Length`/`Transfer-Encoding`；`allowedHttpHookUrls` 经 `vmn` 通配（含 Punycode 检核）；`OFi`/`qSo` 自定义 DNS `lookup` 拦截元数据/私网/NAT64（放行公网与 loopback）；`maxRedirects: 0`；禁用于 `SessionStart`/`Setup`/无盘/HTTP MCP Server；`2xx` 按 `T8` 解析。
3. **`prompt`（`R3o`, `shared-runtime.js:166430-166760`）**：
   - 单轮快速 LLM 评估（默认超时 `30_000ms`），`$ARGUMENTS` 替换事件 JSON，期望严格 JSON `{ ok, reason? }`；受模型钩子并发槽池 `mbn` 节流（单次 `12` / 全局 `24` / 溢出 `12`，`32540-32670`）；`agentId` 以 `hook-agent-` 开头直接 `cancelled`。
4. **`agent`（`eVt`, `shared-runtime.js:166770-167108`）**：
   - 多轮核查子代理（`agentId = "hook-agent-" + uuid`，默认超时 `60_000ms`，硬上限 **50 turns**），受 `mbn` 节流；仅开放只读工具 + Bash 破坏性命令守卫 `bYi`/`C_o`；经 `StructuredOutput` 返回 `{ ok, reason? }`；REPL 外拒绝执行。
5. **`mcp_tool`（`A_o`, `shared-runtime.js:167230-167538`）**：
   - 调用已连接且非黑名单的 MCP 工具（支持 `server`, `tool`, `input`, `onFailure`），`SessionStart`/`Setup` 忽略 `onFailure: "block"`，返回文本走 `T8` 解析。
6. **`script`（构建期禁用）**：`yUi`（`chunk-s4cdpc70.js:11983`）直接抛错，引擎层保留脚手架。
7. **`function`（双形态）**：
   - 会话内存 Stop 函数钩子（`sessionHooksRegistry.addFunctionHook`，默认超时 `5000ms`，仅 REPL 内）；
   - **独立 `worker_threads` 插件 Function Hooks**（`uIi`, `shared-runtime.js:139320-139550`；`hooks-worker.js:1-800`）：每环境独立 `MessagePort`，双向支持 `dispatch`/`dispatch_stream`/`next`（洋葱链式传递）/`op`（受控宿主能力 RPC），并用 `SharedArrayBuffer` 原子 `stamp`/`marks` 实现零 IPC 延迟取消与存活探测。
8. **`callback` 与衍生注册形态**：
   - SDK Control Protocol `hook_callback`（`chunk-x387yk22.js:1875-2030`）；
   - Device Hooks（云会话反向转发到宿主设备，SHA-256 模板校验 + 事件白名单 `nO`/`oO`/`rO`）；
   - 内置内部回调：`registerSessionFileAccessHooks`（`52699-52731`）、`registerUltrareviewPostCommitHook`、`registerWebSetupPostPushHook`、`takeSessionEndHooks`（`mcp serve` `_meta` 透传，上限 `8 KiB`）；
   - Skill Frontmatter（`Kt` 校验配额后入 `sessionHooksRegistry`）、Subagent Frontmatter（`k3a` 将 `Stop` 自动转为 `SubagentStop`）、Main-Thread Agent Frontmatter（`E$t`）。

---

## 四、配置发现、快照冻结、去重、信任与托管治理

1. **多源汇集（`ux`, `chunk-4cq3zcen.js:100-185`；`TL`, `shared-runtime.js:170700+`）**：
   合并顺序：① 冻结的 Settings 快照（`policySettings` / `flagSettings` / `userSettings` / `projectSettings` / `localSettings`）→ ② 服务端远程下发设置 Hook（`W5t`）→ ③ 主线程 Agent Frontmatter（`allowManagedHooksOnly` 时跳过）→ ④ 插件/设备/内置/SDK 注册表（`getRegisteredHooks`）→ ⑤ `sessionHooksRegistry`（Skill / Subagent / 内存 Hook）。
2. **快照冻结与热刷新（`chunk-5hh7fzta.js:31-196`）**：
   启动捕获快照后仅在工作树切换、deep-link 切目录、信任切换与受控热重载（`lir` + `_Ba`）刷新；云会话中可写目录盘面变更被忽略并告警。
3. **跨源去重（`dAr`, `chunk-dqdanqvv.js:28-50`；`ose`, `shared-runtime.js:170750+`）**：
   按 `(type, if, 类型核心键)` 判等（`command` 含 `command`/`args`/`shell`；`http` 按 `url`；`mcp_tool` 含 `server`/`tool`/`input`/`onFailure=="block"`；`function` 按 `id`），同键冲突保留高权限/托管来源。
4. **治理开关优先级**：
   `policySettings.disableAllHooks`（关全部） > `policySettings.allowManagedHooksOnly` / `isRestrictedToPluginOnly("hooks")`（仅留托管层） > 非托管层 `disableAllHooks`（仅仓库层关闭且个人未关且策略可读时由 `keepsOwnHooksDespiteDisableAll` 保留个人/flag/policy 层） > `shouldSkipHookDueToTrust` > `CLAUDE_CODE_RESTRICT_PERSONAL_CONFIG`（个人层降权）。`hookTextLeavesThisMachine`（`Ncn`）在外发云端时用 `typeLabel` 替代敏感本地命令原文。
5. **插件 Hook 加载时序（`loadPluginHooks`/`kJ`, `shared-runtime.js:143617-143735`）**：
   以递增 `hookRegistrationEpoch`/`hookSwapEpoch` 防竞态；支持启动期预注册 `WorktreeCreate`/`WorktreeRemove`；`SessionStart`/`Setup` 前显式 `await loadPluginHooks` + `Dgt` 等待就绪。

---

## 五、匹配引擎、`if` 条件、`once` 与批处理工具展开

1. **`hookMatcherMatches`（`Use`, `chunk-mrfhadv7.js:1-193`）**：
   - 空串/`undefined`/`*` 全匹配；工具事件自动展开别名、底层 V1 工具名、族父名与归一化名 `Jl`；
   - 简单模式 `/^[a-zA-Z0-9_|, -]+$/` 按 `|`（`__n` 集合如 `FileChanged` 含 `,`）精确比对；
   - 正则模式：云/无盘会话强制走线性时间 Thompson NFA `iOo`，本地会话走 `new RegExp`（非法正则在 `C8` 阻塞集上 fail-closed）。
2. **`if` 条件过滤（`evaluateHookIfCondition`/`WDi`, `TXo`/`ZXo`/`QTe`）**：
   - 复用权限规则同源语法（如 `"Bash(git *)"`、`"Edit(*.ts)"`），与 `matcher` 串联求值，任一未中即跳过。
3. **`once: true` 消费语义（`chunk-82aeej95.js:164-174`, `shared-runtime.js:173575-173576`）**：
   - 仅当 Hook **实际启动（`!notStarted`）且 `outcome === "success"` 且非 `denyOnly` 降权态**时调用 `onHookSuccess` 从 `sessionHooksRegistry` 移除；失败、超时、中止均不消费。
4. **批处理展开**：
   - 声明式 `$I(tool)` 协议（`chunk-ax0es3j9.js:57-280`）：`perEntryHookInputs` 将批量 `tool_use` 拆为合成 `${id}_${idx}`（还原为 `v1Tool.name`）逐条跑完 `PreToolUse` / 权限 / `PostToolUse`，再经 `reassemble` 与 `LLl` 聚合（上限 1000 条）；失败回退单条 `${id}_0`。
   - 浏览器批处理 `JNo`（`chunk-vakx161a.js:1-81`）拆解 `browser_batch` 子步骤；整批结束另触发 `PostToolBatch`。

---

## 六、并发执行、Async / `asyncRewake` / `holdsTools` 与冲突裁决

### 6.1 并发模型与后台化机制

1. **流式并发 + 托管两段链**：同事件全部 Hook 并发启动，经异步生成器 `sVt` 按完成序流式 yield `hook_progress` 与结果；存在托管 `PreToolUse` 时先跑 `tOn`（`managedHooksOnly`），若 `deny` 短路，若产出 `updatedInput` 透传下游普通层 `eOn`，最终经 `Ogt` 融合（`shared-runtime.js:41335-41365`）。
2. **`async: true`（`Bwn`/`Gwn`/`B2i`, `shared-runtime.js:31940-32160,166201-166250`）**：配置声明或首行输出 `{"async": true, "asyncTimeout"?}` 即脱离后台；退出后结果入队，下回合收集附件时排空为 `async_hook_response`（`SessionStart` 经 `i5o` 去重）。
3. **`asyncRewake: true`（`uVt`/`ebr`, `32380+`）**：脱离后台运行，完成后按 `rewakeMessage`/`rewakeSummary` 推入会话队列，**即便会话空闲亦主动唤醒模型开启新一轮**；无头退出前经 `$Di`/`vbs` 排空。
4. **`holdsTools`（`mLe`/`OPi`/`heldPostToolHooks`, `32170+,133681-133749`）**：将 `PostToolUse` 延迟至整条 assistant 响应末或独立 `heldHookTurn` 统一冲刷回注 `hook_additional_context`。

### 6.2 多 Hook 冲突裁决与合并表

| 维度 / 事件 | 精确合并与优先级规则 | 源码定位 |
| :--- | :--- | :--- |
| **`PreToolUse` 决策** | **`deny` > `defer` > `ask` > `allow`**（`defer` 仅限非交互 print、非远端 served call、单回复仅 1 个 `tool_use`） | `j6i` (`shared-runtime.js:173499-173547`), `132579-132644` |
| **`PreToolUse` `updatedInput`** | 托管层 `tOn` 改写透传普通层 `eOn`；同层后者覆盖前者；最终必经 `zMt` + `checkRuleBasedPermissions`；auto-mode reissue 豁免态被改写则回退原输入并撤 `allow` | `shared-runtime.js:41348-41365,132563-132566,132669-132687` |
| **`PermissionRequest` 多面竞态** | 流式**首个明确 `allow`/`deny` 胜出**；`deny` + `interrupt: true` 立即 `abortController.abort()`；与 Dialog / Bridge / MCP Channel / ServerApprovalWatch 原子 `claim()` 竞态；若 `allow` 带 `updatedInput` 重校验命中新 `ask`，撤原弹窗触发 `onReprompt` 重弹确认框（无头强转 `deny`） | `chunk-2wz1brww.js:1409-1501,1681-1938`、`chunk-773hy4b9.js:1231-1338` |
| **`PostToolUse` 输出改写** | 后到覆盖先到，但保护托管改写 `Pw`（被覆盖时回退或重跑托管 `tNo`）；非 MCP 忽略 `updatedMCPToolOutput`；Schema/mapper 失败回滚原输出并丢弃配对 `classifierContext`（`dY = 2000` 码元上限） | `gdt` (`130262-130307`), `133530-133809` |
| **`continue: false` / `stopReason`** | 任一 Hook 置 `preventContinuation = true`（取首个非空 `stopReason`），发 `hook_stopped_continuation` 压过 `Stop`/`TeammateIdle` 续行 | `rse` (`169750+`), `query-runtime.js:6251-6296` |
| **`Stop` / `SubagentStop` / `TeammateIdle` / `Task*`** | 收集全部阻断文案：前三者注入续行（受 `CLAUDE_CODE_STOP_HOOK_BLOCK_CAP = 8` 封顶）；`TaskCreated` 回滚删任务、`TaskCompleted` 拒改完成态 | `query-runtime.js:5500-6335,13415`、`chunk-gnb0k6mq.js:6644-6654,7016-7041` |
| **`PreModelSwitch`** | 任一 `block` 短路 → 任一 `ask` 聚合 `ask` → 全 `proceed` 且全 `skipConfirm` 才免确认 | `chunk-fk1r9zp8.js:267-309` |
| **`additionalContext` / `suppressOutput` / `statusMessage`** | `additionalContext` 按产出序扁平收集（> 10,000 字符落盘截断）；`suppressOutput` 隐匿成功 UI 展示；`statusMessage` 驱动运行时进度文案 | `shared-runtime.js:62352,130289-130300`、`chunk-mb5gygac.js:720-801` |

---

## 七、错误分类、Telemetry 与 UI 展示

1. **三态错误分类**：
   - **Blocking Error**：exit 2（经 `exitTwoMeansMissingScript` 过滤缺脚本）、JSON `block`/`deny`、Prompt/Agent `{ ok: false }`、`onFailure: "block"`（非 `Fkr`）、`UK` 损坏配置 fail-closed；不可阻断事件转 `getNonBlockableHookErrorMessage`。
   - **Non-Blocking Error**：其余非零码、JSON 解析错、HTTP 非 2xx / SSRF / 网络错、MCP 失败、普通超时 → 不中断主流程。
   - **Cancelled**：`AbortSignal`、控制流关闭、`hook-agent-` 递归自检 → 不消费 `once`。
2. **Telemetry 与附件**：
   - 指标覆盖 `tengu_pre_tool_hook_deferred`、`tengu_post_tool_hook_error`、`tengu_sdk_hook_callback_timeout`、`tengu_stop_hook_error`、`tengu_skill_hooks_bounds_checked`、`emitHookMetrics`（`$Ct`）、慢钩子告警 `jHt` 及 `pre_tool_hook_duration_ms`。
   - 进度帧 `hook_progress` + 13 类结果附件（`hook_success`, `hook_additional_context`, `hook_blocking_error`, `hook_non_blocking_error`, `hook_error_during_execution`, `hook_stopped_continuation`, `hook_cancelled`, `hook_deferred_tool`, `hook_permission_decision`, `hook_plugin_listing`, `hook_system_message`, `async_hook_response`, `async_hook_response_batch`）。

---

## 八、核心源码路径与关键符号索引

| 领域 | 源码路径（相对 `J:\Analysis\CC\JS-project-restored\`） | 核心符号 |
| :--- | :--- | :--- |
| **门面与 Schema** | `src/hooks/execution-api.js`、`src/_unclassified/{chunk-jg2w779v.js, chunk-9y6ef7q8.js, chunk-s4cdpc70.js, chunk-wy1cc3fx.js}` | `Oc`, `Ged`, `UK`, `BPe`, `HM`, `executeHooks` (`XD`), `executeHooksOutsideREPL` (`zq`) |
| **快照与治理** | `src/_unclassified/{chunk-5hh7fzta.js, chunk-4cq3zcen.js, chunk-w93djqm5.js}`、`src/runtime/shared-functions/{shouldSkipHookDueToTrust.js, hookTextLeavesThisMachine.js}` | `Iea`, `fx`, `lw`, `lh`, `Qh`, `mLo`, `ux`, `_Ba`, `eV`, `Ncn`, `$X`, `IQe` |
| **注册表与 Frontmatter** | `src/_unclassified/{chunk-dqdanqvv.js, chunk-82aeej95.js, chunk-cch1ckp6.js, chunk-5dpm0a9v.js}`、`src/api/hooks/*` | `sessionHooksRegistry`, `dAr`, `Gt`, `Kt`, `k3a`, `E$t`, `runHookEdit`, `takeSessionEndHooks` |
| **匹配、NFA、`if` 与批展开** | `src/_unclassified/{chunk-mrfhadv7.js, chunk-63m9g8m3.js, chunk-ax0es3j9.js, chunk-vakx161a.js}`、`src/runtime/shared-functions/{hookMatcherMatches.js, evaluateHookIfCondition.js}` | `Use`, `S3i`, `iOo`, `O_e`, `WDi`, `TXo`, `$I`, `QOr`, `NLl`, `LLl`, `JNo` |
| **Handler 执行与安全** | `src/runtime/shared-runtime.js`、`src/_unclassified/{chunk-gdw4wjfk.js, chunk-dyh2r11d.js, chunk-mb5gygac.js}`、`src/runtime/shared-functions/guardHookUpdatedInput.js` | `HX`, `Ocn`, `R3o`, `eVt`, `A_o`, `zMt`, `QWt`, `Vri`, `gdt`, `CBn`, `Bwn`, `Gwn`, `mbn`, `ebr`, `OFi`, `qSo`, `vmn`, `Dpl`, `Lpl`, `Wve`, `adn` |
| **Worker / SDK / 竞态** | `src/plugins/functionHooks/hooks-worker/hooks-worker.js`、`src/_unclassified/{chunk-x387yk22.js, chunk-2wz1brww.js, chunk-773hy4b9.js}`、`src/agent/query-runtime.js` | `uIi`, `iXt`, `createHookCallback`, `ct`, `CMn`, `CLAUDE_CODE_STOP_HOOK_BLOCK_CAP` |
