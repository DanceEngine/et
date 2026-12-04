# Claude Code Permission（权限）机制分析

- **分析目标**：`J:\Analysis\CC\JS-project-restored`（Claude Code `v2.1.332`）
- **路径约定**：文中相对路径均相对于 `J:\Analysis\CC\JS-project-restored\`

---

## 一、核心权限架构共识与安全不变量

Claude Code 的权限体系以**最小特权、绝对 `deny` 优先、不可绕过熔断底线（Bypass-Immune Circuit Breakers）与全链路 Fail-Closed** 为核心共识，覆盖主会话、子代理、Fork、Teammate、Coordinator、MCP、远端宿主与 Hook 改写全部入口。

| # | 共识维度 | 核心不变量 | 实现机制与源码定位 |
| :--- | :--- | :--- | :--- |
| 1 | **绝对规则优先级 `deny > ask > allow`** | 任何来源的 `deny` 规则永久压过 `allow`/`ask`、全部权限模式（含 `bypassPermissions`/`auto`/`acceptEdits`）及 `PreToolUse`/`PermissionRequest` Hook 的 `allow` 放行 | `XNt`（`src/runtime/shared-runtime.js:114424-114552`）先 `cwo`（deny）→ `fwo`（整工具 ask）→ `tool.checkPermissions` → 最后模式旁路与 `allow`；`Vri`（`:130434-130660`）在 `PreToolUse` 返回 `allow` 后仍强跑 `checkRuleBasedPermissions` + `checkRuleBasedPermissionsOnToolHost` |
| 2 | **Bypass 免疫熔断底线** | 11 类 `CIRCUIT_BREAKER_TRAITS` 中 7 类标记 `bypassImmune: true`，即使在 `bypassPermissions` 模式下亦禁止旁路 | `src/_unclassified/chunk-mendj918.js:90-195`：`dangerousRemoval`（唯一 `waivableInBypass: true`，仅极端环境且无托管 PermissionRequest Hook 时可豁免）、`isolatePeerMachines`、`restrictedMode`、`outsideReadsBlocked`、`connectorFileSend`、`claudeChatsRead`、`unfinishedCheck` |
| 3 | **全链路 Fail-Closed** | 权限检查崩溃、路径规则/AST 解析异常或分类器故障绝不静默放行（唯一显式豁免为 `EndConversation` 工具 `kB(tool)` 确保可正常结束会话） | `YNt`（`shared-runtime.js:114380-114422`）调用 `tool.permissionCheckFailureDecision` 或标记 `checkIncomplete: true` 触发 `unfinishedCheck`（`bypassImmune: true, hostPersonOnly: true`）；无效 deny 退化为字面/`**`（`Tr`），无效 allow 直接丢弃；Bash `PARSE_ABORTED`/`too-complex` 拒绝静态放行；Auto 分类器失败返回 `shouldBlock: true` |
| 4 | **未受信任仓库与托管策略隔离** | 仓库级配置不可授予 `auto`/`bypassPermissions`；未信任工作区剥离项目与被 git 跟踪的 local allow/目录；托管锁开启时仅采信 `policySettings` 且禁止落盘 | `REPO_UNGRANTABLE_DEFAULT_MODES`（`chunk-jd269k0z.js:310`）；`isWorkspacePersistedTrusted`（`chunk-6a7n7m8a.js:287-428`）；`policySettings.allowManagedPermissionRulesOnly`（`chunk-6a7n7m8a.js:111-125, 511`） |
| 5 | **Hook 改写重校验与 TOCTOU 防护** | Hook 或审批应答改写的 `updatedInput` 必须剥除保留/未知键并重跑 Zod Schema、`validateInput` 与规则重检；文件写/发锁存解析拼写与 `dev:ino` 防软硬链接 TOCTOU | `zMt`（`shared-runtime.js:101340-101440`）+ `qbr`（`:132988-133040`）；`session.writePermissionStash`（`scc_00906-Iit.js:12`、`SendUserFileTool.js:600-606`）；`kft` 限权过滤远端 `updatedPermissions`（`chunk-s31gsyxc.js:106-174`） |
| 6 | **文件 `Tool(*)` 禁止折叠为全局放行** | 文件工具的 `allow` 规则 `Tool(*)`/`Tool()` 保留 `ruleContent: "*"` 且语义限定为**仅工作目录内**，防止意外放行工作目录外文件 | `EB`/`vh`/`yea`（`chunk-6a7n7m8a.js:56-84`）；`checkWritePermissionForTool`（`chunk-x9z8xenx.js:10936`） |

---

## 二、Permission Mode 全景、严格度矩阵与锁定降级

### 2.1 七种权限模式与严格度 `Cs`

源码定义于 `src/_unclassified/chunk-mendj918.js:67-80` 与 `src/_unclassified/chunk-8xe8mxcf.js:3115-3155`（源码确认**不存在**名为 `delegate` 的权限模式）：

| 模式名 | 归属 | 严格度 `Cs` | 核心语义 |
| :--- | :--- | :---: | :--- |
| `plan` | `EXTERNAL_PERMISSION_MODES` | `0` | 只读规划模式：禁止写入工作区（仅豁免计划文件 `wc(h)`、scratchpad、memory/workflow 脚本等内部安全路径）；受 `planModeWriteFloor` 保护，阻断 `PreToolUse` Hook `allow` 静默写盘 |
| `default` | `EXTERNAL_PERMISSION_MODES`（CLI 别名 `"manual"` 经 `normalizePermissionModeAlias` 映射） | `1` | 每次非只读、未命中 allow 规则的调用弹窗审批 |
| `dontAsk` | `EXTERNAL_PERMISSION_MODES` | `1` | 无弹窗模式：一切非 `allow` 决策（含 `ask`/`passthrough`）直接转 `deny`；同时屏蔽 `command` 来源授权（`ONr`） |
| `bubble` | **内部模式**（不在 `EXTERNAL_PERMISSION_MODES`，`getCoordinatorAgents.js:82`） | `1` | Coordinator / 后台 Worker 专用：解除后台静默拒绝，将审批请求冒泡至父会话/领导端 |
| `acceptEdits` | `EXTERNAL_PERMISSION_MODES` | `2` | 自动放行工作目录内安全文件写/编辑（`Edit`/`Write`/`NotebookEdit`）与安全文件类 Bash 命令（`mkdir`/`touch`/`rm`/`rmdir`/`mv`/`cp`/`sed`，`wms`），敏感路径与越界路径仍弹窗 |
| `auto` | `EXTERNAL_PERMISSION_MODES` | `3` | 自动审批模式：由服务端 Arbiter 或本地两阶段 XML 分类器（`T7e`）替代人类审查；自动剥离 `isDangerousClassifierPermission` 宽泛 allow 规则 |
| `bypassPermissions` | `EXTERNAL_PERMISSION_MODES` | `4` | 旁路普通 `ask`/`passthrough`，但仍受 `deny` 规则、`requiresUserInteraction`、组织 `ask` 上限 `kO`、7 类 `bypassImmune` 熔断器及 `excludedFromModeBypassAllow` 约束 |

> 云端 CCR 默认模式子集：`CCR_SUPPORTED_DEFAULT_MODES = ["acceptEdits", "plan", "default", "auto"]`（`chunk-mendj918.js:68`）。

### 2.2 窄化比较 `WE`、启动解析与模式叠加/单工具降级

1. **严格度窄化函数 `WE(candidate, ceiling)`**（`chunk-8xe8mxcf.js:3135-3148`）：
   - 仅当 `Cs[candidate] <= Cs[ceiling]` 时允许收窄，扩权返回 `undefined`；
   - **显式特例**：`if (ceiling === "auto" && candidate === "acceptEdits") return undefined` —— `acceptEdits` 不被视为 `auto` 的更窄子集（避免在 `auto` 上限下借 `acceptEdits` 跳过分类器写盘）。
2. **启动模式解析顺序 `X5n`**（`chunk-dfqwz3mf.js:244-411`）：
   - 若设置 `CLAUDE_CODE_SUBPROCESS_ENV_SCRUB` → 直接锁死 `"default"`；
   - 否则按序取首个合法值：`--dangerously-skip-permissions` → `--permission-mode` → Agent frontmatter `permissionMode`（受 `WE` 窄化）→ 项目 `pickedPermissionMode` → `settings.permissions.defaultMode`（**仓库源不可授予 `REPO_UNGRANTABLE_DEFAULT_MODES = ["auto", "bypassPermissions"]`**，且不可宽于继承模式）→ `--inherit-permission-mode` → 回退 `"auto"`（可用时）或 `"default"`。
3. **Plan 模式叠加与单工具有效模式降级**：
   - **Plan + Bypass（`FP` / `aZn`，`chunk-8xe8mxcf.js:3118-3126`）**：交互式 `plan` 保留 `isBypassPermissionsModeAvailable` 以免审只读工具；但由模型中途触发 `EnterPlanMode`（`planEnteredBy !== undefined`）时 `aZn` 强制剥离 `isBypassPermissionsModeAvailable: false`。
   - **Plan + Auto（`isAutoClassifierActive`，`chunk-9y6ef7q8.js:7506`）**：`auto` 中进入 `plan` 时安全读查仍由分类器自动放行，写入受 plan 门控。
   - **单工具降级 `Qi(tool, ctx)`（`chunk-8xe8mxcf.js:3071-3077`）**：应用 `ctx.mcpPermissionModeOverrides`；若工具命中 `excludedFromModeBypassAllow()`、`kd`/`H0e` 或 `chromeClassifierFloorEnabled` 下的 Chrome MCP 工具，且当前为 `bypassPermissions`/`auto`，强制降级为 `ctx.canAutoClassifierRun ? "auto" : "default"`。

### 2.3 强制锁定与禁止条件汇总

| 策略 / 开关 | 源码定位 | 强制约束效果 |
| :--- | :--- | :--- |
| `disableBypassPermissionsMode: "disable"` | `chunk-tmeen3kk.js:8-23`、`chunk-dfqwz3mf.js:244-411` | 彻底封禁 `bypassPermissions`，`isBypassPermissionsModeAvailable = false`，拒收 `setMode("bypassPermissions")` |
| `CLAUDE_CODE_BRIDGE_CHILD_HELD_TO_AUTO` | `chunk-tmeen3kk.js:8-23` | Bridge 子进程上限锁在 `auto`，禁入 `bypassPermissions` |
| 后台会话 bypass 确认（`UNr`） | `chunk-dfqwz3mf.js:686-690` | `isBgSession()` 启用 bypass 须已在受信任配置确认 `skipDangerousModePermissionPrompt` 或 `bypassPermissionsModeAccepted` |
| `disableAutoMode` / 服务端 killswitch / 模型不支持 | `chunk-dfqwz3mf.js:159-223` | `disableAutoMode: "disable"`、`tengu_auto_mode_config.enabled === "disabled"`、`isAutoModeCircuitBroken()`、`!modelSupportsAutoMode` 时关闭 `auto` 回退 `default` |
| `--restricted` 模式（`_El`/`YCr`） | `chunk-ngevhc9m.js:246-258`、`src/cli/program.js:2427` | 禁 `bypassPermissions`；未显式 `--tools` 时移除全部代码执行工具与 `WebFetch`；忽略 user/project/local 设置；锁定文件于工作目录；违规标 `circuitBreaker: "restrictedMode"`（`bypassImmune: true`） |
| `policySettings.allowManagedPermissionRulesOnly` | `chunk-6a7n7m8a.js:111-125, 511`、`shared-runtime.js:114554-114585` | 仅加载 `policySettings` 规则；同步清空非托管 allow；隐藏 Always-Allow 并禁写盘；屏蔽非托管 Skill `allowed-tools` |
| `CLAUDE_CODE_EVAL_CONFINED` | `chunk-6a7n7m8a.js`、`chunk-jjc9arej.js:393-395` | 丢弃磁盘全部 allow，仅保留 `cliArg` allow；禁用预批准 URL |
| 未受信任工作区（`!isWorkspacePersistedTrusted()`） | `chunk-6a7n7m8a.js:287-428` | 丢弃 `projectSettings`（不与 `userSettings` 重合时）及 git 跟踪的 `localSettings` 中 `permissions.allow` 与 `additionalDirectories` |

---

## 三、`ToolPermissionContext`、12 层规则来源与动态叠加层

### 3.1 `ToolPermissionContext` 数据模型

基础工厂 `md()`（`chunk-8wz0dhf8.js:1060-1068`）：
- `mode: PermissionMode`
- `additionalWorkingDirectories: Map<string, { path: string, source: RuleSource }>`
- `alwaysAllowRules / alwaysDenyRules / alwaysAskRules: Partial<Record<RuleSource, string[]>>`
- `isBypassPermissionsModeAvailable: boolean`
- `mcpPermissionModeOverrides: Record<string, PermissionMode>`

运行期扩展控制面字段：
- **Plan 状态**：`prePlanMode`、`planEnteredBy`（`"model" | "model_from_other_mode"`）、`planDoc`；
- **交互抑制**：`shouldAvoidPermissionPrompts`、`denyInsteadOfPrompting`、`avoidsPromptsByNature`、`awaitAutomatedChecksBeforeDialog`；
- **边界围栏**：`restricted`、`blockReadsOutsideWorkingDirectories`、`blockFileToolReadsOutsideWorkingDirectories`、`blockWritesOutsideWorkingDirectories`、`readBlockExemptPaths`、`trustedNetworkDirectories`、`sandboxAutoAllowSuspended`、`pollEventDeliveryGuard`；
- **规则快照与窄化**：`strippedDangerousRules`、`bashCommandClamps`（每 Agent 静态命令白名单夹具）、`toolAliases`、`toolsKeptByLaunchList`、`mcpDeniedTools`、`modeBeforeRewrite`、`sessionRulesFromRecord`；
- **分类器/浏览器门控**：`servedCall`、`canAutoClassifierRun`、`chromeClassifierFloorEnabled`、`chromeClickClassifierEnabled`。

### 3.2 12 类规则来源与动态 `permissionLayers` 叠算

定义于 `chunk-jd269k0z.js:171, 276-287`、`chunk-jjc9arej.js:359`、`chunk-x9z8xenx.js:7544-7558`：
- **5 类 Settings 磁盘源（`SETTING_SOURCES`）**：
  - 可交互落盘（`EDITABLE_SETTING_SOURCES` / `eMe`）：`userSettings`（`~/.claude/settings.json` / `cowork_settings.json`）、`projectSettings`（`<repo>/.claude/settings.json`）、`localSettings`（`<repo>/.claude/settings.local.json`，受 `localSettingsSeenGitTracked` 检测约束）；
  - 始终强制启用且不可交互写回：`flagSettings`（`--settings`）、`policySettings`（企业托管/MDM，最高优先级）。
- **7 类运行期/内存源**：`cliArg`（`--allowedTools`/`--disallowedTools`/`--add-dir`）、`command`（Slash Command / Skill frontmatter `allowed-tools`）、`session`（会话临时授权/降级规则）、`mcpMount`、`toolsNarrowing`（`--tools` 推导 deny）、`mcpServerPolicy`（服务端 MCP 策略）、`hostCredential`（宿主凭据隔离注入 deny）。
- **动态层叠 `getToolPermissionContext`**（`chunk-yrx4fbgw.js:385-796`）：在基础上下文之上按栈叠加 9 类 `permissionLayers`：`allowed_tools`、`disallowed_tools`、`bash_command_clamp`、`avoid_prompts`、`sandbox_auto_allow_suspended`、`permission_mode`、`working_directory`、`mod_own_call`，以及**最后执行的 `permission_mode_cap`（`se()` 封顶收窄）**。
- **场景级自动改写**：`pollEventDeliveryGuard` 剥离 `Skill` allow；`forRemoteExecution` 将 `acceptEdits`/`bypassPermissions` 降至 `default`；`forPromptShellCommand` 将 `auto` 降至 `default`；`isNobodyHere` 置 `shouldAvoidPermissionPrompts + denyInsteadOfPrompting`。

---

## 四、规则语法、匹配引擎与工具池装配过滤

### 4.1 语法解析、别名归一化与线性时间匹配

- **解析与序列化（`bD`/`ro`/`Cn`，`chunk-rpfx9vbs.js:64-236`）**：支持整工具 `ToolName` 与带参数 `ToolName(ruleContent)`；转义 `\`, `(`, `)`。
- **文件工具 `Tool(*)` 安全特例（`EB`/`vh`/`yea`，`chunk-6a7n7m8a.js:56-84`）**：普通工具将 `Tool()`/`Tool(*)` 折叠为整工具规则，但对文件工具 `[Read, Edit, Write, NotebookEdit, Glob, Grep, LSP, SendUserFile]` 的 **`allow`** 规则保留 `ruleContent: "*"`，运行期限定仅覆盖工作目录内路径。
- **工具别名归一化 `Jl()`**（`chunk-rpfx9vbs.js:64-74, 156-168`）：`Task→Agent`、`KillShell/KillBash→TaskStop`、`ListPeers→ListAgents`、`Brief→SendUserMessage`、`ListMcpResources→ListMcpResourcesTool`、`ReadMcpResource→ReadMcpResourceTool`、`ReadMcpResourceDir→ReadMcpResourceDirTool`、`ProposeGoal→SetGoal`、代码模式下 `Eval→REPL`。
- **KMP 线性通配匹配器 `fM`**（`chunk-rpfx9vbs.js:75-155`）：将 `*` 模式分段执行 $O(n)$ 子串匹配，根除正则 ReDoS。

### 4.2 分类匹配规则表

| 规则类别 | 语法示例 | 核心函数与定位 | 匹配语义要点 |
| :--- | :--- | :--- | :--- |
| **整工具规则** | `Bash`, `Edit`, `mcp__github__*`, `mcp__plugin_*_foo` | `jr`(deny), `Pi`(ask), `kj`(allow)（`chunk-jjc9arej.js:460-715`） | 匹配 `tool.name`、`familyParentToolName`、`toolAliases`（`cliArg`/`toolsNarrowing` 不展别名）与 `fM` 通配；`tNr` 将 `Bash(*)`/`Read(//**)`/`Edit(//**)` 的 deny/ask 提升为整工具拦截 |
| **Bash 规则** | `Bash(npm test)`, `Bash(git commit:*)`, `Bash(git * --force)` | `ZWt`/`vyt`（`chunk-8xe8mxcf.js:3501-3515`）、`GD`/`ane`（`shared-runtime.js:106207-106360`） | 三形态：① Legacy 前缀 `cmd:*`（兼容 `xargs cmd`）；② `*` 通配（allow 受 `szs` 防护禁止吞包装器/变量替换）；③ 精确匹配。`deny`/`ask` 自动剥离全部环境变量与包装器（`stripAllEnvVars: true`）并匹配复合命令任意子句；`allow` 不跨复合命令 |
| **文件路径规则** | `Read(//etc/passwd)`, `Edit(/src/**)`, `Write(~/a.md)`, `Read(./.env)` | `Fc`/`patternWithRoot`/`Dt`/`ic`（`chunk-x9z8xenx.js:9699-10364`） | Gitignore 语义：`//` 锚定文件系统根（Win `//c/x→C:\x`）、`~/` 锚定 homedir、`/` 锚定 `rootPathForSource`、`./` 或裸路径锚定相对根；**`deny`/`ask` 按 `(root, source)` 分桶独立建 `ignore` 实例，防止低优先级 `!negation` 穿透高优先级 deny** |
| **WebFetch / WebSearch** | `WebFetch(domain:*.google.com)`, `WebSearch(exact query)` | `EPt`/`XFl`（`chunk-c0v36tvp.js:6-58`）、`SXt`（`chunk-8xe8mxcf.js:3542-3569`） | `WebFetch` 仅认 `domain:` 前缀，子域通配拒 `..`/`:` 且至少匹配一段子域；`WebSearch` 禁 `*`/`?` 通配 |
| **MCP 规则** | `mcp__srv`, `mcp__srv__*`, `mcp__srv__tool` | `WZn`/`dme`/`Qje`/`XXt`/`Xwa`（`chunk-ykqdv336.js:1-1123`） | `Xwa`（`:1101-1103`）阻断 `mcp__foo` allow 误放行以 `foo__` 开头的另一台 Server；仿冒/同服重名/旧授权冲突强制 `ignoresWholeToolAllowRule` |
| **通用字段规则** | `Skill(pkg:name)`, `Agent(Explore)` | `pu`（`chunk-jjc9arej.js:720-765`） | 跳过工具声明的 `ruleContentField`（交工具自身处理），支持家族父工具 `toFamilyParentInput` 映射 |

### 4.3 运行期危险规则剥离与工具池构建期过滤

1. **Auto-Mode 实时剥离（`F(ctx, toolName)`，`chunk-jjc9arej.js:370-445`）**：当 `isAutoClassifierActive` 为真时，读取 `alwaysAllowRules` 会实时过滤所有命中 `isDangerousClassifierPermission`（`chunk-yrx4fbgw.js:189-336`）的宽泛 allow 规则（解释器前缀、无约束 `Agent`/`REPL` 等）；同步剥离 `ONr`（宿主机代理/`dontAsk` 下 `command` grant）等。
2. **工具池构建期剔除 `filterToolsByDenyRules`**（`chunk-ngevhc9m.js:268-390`）：
   - 构建期直接从可见工具池移除：整工具 `deny` 命中 `name`/`familyParentToolName`/`underlyingV1ToolName`、`mcpInfo.effectiveMaxPermission === "blocked"`、不在 `--tools` 列表内的内置工具；
   - **联动剔除**：整工具 `Bash` deny 同步移除 `TOOLS_RUNNING_CODE_AS_BASH`（REPL/CodeMode 等代码执行工具，`:319, 333`）；整工具 `Bash` ask 通过 `wholeBashRuleVerdict` 同步约束它们；
   - **带参数 `deny`**（如 `Bash(rm:*)`、`Read(.env)`）**不移除工具**，留待运行期 `XNt` 精确拦截。

---

## 五、工具级权限契约（Tool Permission Contract）

由 `defineTool`（`Tn`，`chunk-8wz0dhf8.js:900-1411`）统一定义，被 `XNt` / `Vri` / `D4s` / UI / SDK 消费：

| 契约字段 / 方法 | 职责与消费约束 |
| :--- | :--- |
| `checkPermissions(input, ctx)` | 工具专属裁决，返回 `allow` / `deny` / `ask` / `passthrough`（可附 `updatedInput`、`suggestions`、`decisionReason`、`blockedPath`、`suppressAlwaysAllowRule`、`personOnly`、`localDisplayOnly`、`checkIncomplete`、`orgLimit`） |
| `permissionCheckFailureDecision(input, ctx)` | `checkPermissions` 抛错时由 `YNt`→`nwo` 调用提供确定 fail-closed 决策（如 Bash 含 `bashCommandClamps` 直接 `deny`、`WebFetch` 拒未知 Hook 参数、`Edit`/`Write` 兜底检查 deny） |
| `getPath(input)` / `ruleContentField` | 提取路径供文件权限引擎/弹窗消费；声明主参数字段令通用匹配器 `pu` 跳过交由工具自身裁决 |
| `isReadOnly` / `isDestructive` / `isOpenWorld` | 驱动并发安全、`plan` 模式写门控（`VNt`/`USe`）、`QEt` 自动模式白名单、UI 警示与 MCP annotations 映射 |
| `requiresUserInteraction()` | 强制人工交互（`AskUserQuestion`、`ExitPlanMode`、角色选择、Chrome 安装引导、`PublishPlugin`、MCP `_meta["anthropic/requiresUserInteraction"]`）：在 `XNt` 第 7 步经 `hwo` 强制 `ask`，禁 `bypassPermissions`/分类器/`--permission-prompt-tool` 跳过（仅 `AskUserQuestion` 允许 `PreToolUse` 预填 `answers` 满足 `Z4s`） |
| `suppressesAlwaysAllowRule` / `suppressesAllPermissionUpdates` | 审批写入前分别经 `Tce`（剥离 allow 规则）或 `Ese`（剥离全部 `PermissionUpdate`，如远端执行态 `Sc(input)` 与 checked `mcp_call`）裁剪 |
| `ignoresWholeToolAllowRule(input)` | 屏蔽裸整工具 `Tool` allow 规则（仿冒/重名 MCP、Artifact/Project/CloudTrigger 写动作） |
| `toAutoClassifierInput(input)` / `classifierOnly` | 生成分类器语义载荷（`scc_03330-voo.js`）；`classifierOnly` 工具为空输入时直接 fail-closed 拒放行 |
| `excludedFromModeBypassAllow()` | 禁止 `bypassPermissions` 与 `plan+bypass` 旁路，并在 `Qi()` 强制降级有效模式（如 `remote-browser`） |
| `preparePermissionMatcher` / `inputsEquivalent` | 预编译规则匹配器；比对 `updatedInput` 是否实质变更触发重检 |
| `remoteExecution` / `admitCardAnswer` / `askInputPreparer` | 远端裁决字段声明；交互卡片防篡改校验；弹窗前附件锁定与输入哈希绑定 |

---

## 六、各类工具的专项权限处理机制

### 6.1 文件工具（`Read` / `Edit` / `Write` / `NotebookEdit` / `Glob` / `Grep`）

核心源码：`chunk-x9z8xenx.js:8126-11395`、`chunk-9ks6mwd4.js:1150-1416`、`scc_00906-Iit.js`。

1. **32 跳符号链接遍历 `walkPermissionCheckPaths`**（`chunk-9ks6mwd4.js:1152-1384`）：逐段 `lstat`/`opendirNofollow`/`readlink`/`realpath`（上限 `O = 32` 跳），收集请求路径、中间展开与最终 `landing` 组成 `spellings[]`；遇 `/dev/fd`、`/proc/self/.../(root|cwd|exe|fd|map_files)`、`\uFFFD`、不可读祖先（`UNVERIFIED_ANCESTRY`）、超 32 跳或 `ELOOP` 标 `unresolved: true` fail-closed；经 `normalizeTrustedSymlink` 归一 `/private/tmp→/tmp` 等并算物理双生与 WSL 双根。
2. **硬拒绝内部路径与硬链接反绕过（`Og` / `Di`/`Ti`/`ki`）**：阻断 `~/.claude/jobs/`、`adopt.json`、`daemon/`、`shell-snapshots/`、`session-env/`、`seed-admin`、`rm-guard`、OAuth/设备密钥/混合凭据/锁文件、`settings-review.json`、暂停期 memory 文件及跨 provider 转录；对敏感凭据对比 **`dev:ino`** 阻断硬链接逃逸。
3. **自动编辑安全检查 `checkPathSafetyForAutoEdit`（`acceptEdits` 下仍强制 `ask`）**：
   - **`DANGEROUS_DIRECTORIES`（10 类）**：`.git`, `.vscode`, `.idea`, `.claude`（多层嵌套 `.claude` 禁自动放行）, `.husky`, `.cargo`, `.devcontainer`, `.yarn`, `.mvn`, `.config/git`；
   - **`xDo`（39 个高危点文件/构建钩子，大小写不敏感）**：`.gitconfig`, `.gitmodules`, `.bashrc`/`.zshrc`/`.profile` 等 shell rc、`.envrc`, `.ripgreprc`, `.mcp.json`, `.claude.json`, `.npmrc`, `.yarnrc*`, `.pnp.*`, `.pnpmfile.cjs`, `bunfig.toml`, `.bazel*`, `.pre-commit-config.yaml`, `lefthook.*`, `gradle/maven-wrapper.properties`, `.devcontainer.json`, `pyrightconfig.json`；
   - **Claude Settings 文件（`isClaudeSettingsPath`）**：标 `circuitBreaker: "claudeSettingsFile"`（`hostPersonOnly: true`），符号链接落地目标置 `classifierApprovable: false`；
   - **Windows 异常路径（`classifySuspiciousWindowsPathPattern`）**：检 `\??\`、ADS（盘符后冒号）、8.3 短名、`\\?\`/`\\.\`、尾随点/空白、DOS 设备后缀、多点段 `...`、UNC/WebDAV → `circuitBreaker: "suspiciousWindowsPath"`（`classifierRouted: true`）；
   - **网络/自动挂载读安全（`checkReadNetworkPathSafety`）**：未列 `trustedNetworkDirectories` 的 Windows UNC、`/net`、`/Network`、macOS `/.vol`/`/.file`/`/.nofollow`/`/.resolve` 禁静默读。
4. **写前 TOCTOU 锁定与符号链接写拒绝（`Iit`，`scc_00906-Iit.js:9-16`）**：`Edit`/`Write`/`NotebookEdit` 先将 `spellings` 写入 `session.writePermissionStash`，再运行 `checkWritePermissionForTool`、`leafSymlinkWriteRefusal`（禁直接写叶节点软链）与 `linkedFolderWriteRefusal`（`auto` 模式下禁沿软链写到工作目录外）。
5. **内部豁免路径与 `planModeWriteFloor`**：当前计划文件 `wc(h)`、scratchpad、自身后台任务 `tmp/`、workflow 脚本、memory `.md`、非受限 `.claude/launch.json` 在 `plan` 模式下仍豁免可写；其余非只读操作即使 `PreToolUse` 返回 `allow` 亦被 `VNt`/`USe` 拦回 `ask`。`Glob`/`Grep` 针对 `path` 复调 `checkReadPermissionForTool`。

### 6.2 Bash（与 PowerShell）专项权限引擎

核心源码：`shared-runtime.js:101944-109725, 174658-174675, 189255-189582`、`chunk-azd8y64y.js:619-4509`、`chunk-z5c7qme6.js:4262-4520`。

1. **Tree-sitter AST 解析与词法差异拒绝（`chunk-azd8y64y.js:619-780`）**：
   - 带超时/超限保护（`PARSE_ABORTED`）；前置拒绝孤立代理项、控制字符、Unicode 空白、反斜杠转义空白、zsh 动态语法、异常反引号、解析器跳字节与嵌套替换校验失败（`kind: "too-complex"`）；
   - 检查 `for`/`while` 跨轮次差异与声明前缀展开组合（超 $2^3=8$ 标 `exhaustive: false` 回退 `ask`）。
2. **语义安全检查 `checkSemantics`（`chunk-azd8y64y.js:4083-4508`）**：
   - 剥离透明包装器（`time`/`nohup`/`timeout`/`nice`/`env`/`stdbuf`/`command`/`builtin`/`noglob`/`xargs`）；
   - 拦截数组下标算术注入（`test`/`[`/`[[`/`read`/`declare`/`export`/`printf` 含 `[`）；
   - 拦截 `set -o` 非白名单选项、`print -P`、`jobs -x`、zsh 危险内建、`eval`/`source`/`.`/`fc -e`/`compgen -C`、`/proc/*/environ` 与引号内 `\n#` 隐藏参数；
   - 专项拦截 `jq`（`system(`/模块/`-f`）、`awk`（管道/`system()`/`-f`）、`find`（`-exec`/`-delete`/`-fprint*`）、`sed`（禁 `e`/`w` 与运行时重定向）。
3. **内联 `sh -c` 递归审查与复合命令/管道治理**：
   - 识别 `sh`/`bash`/`zsh`/`dash`/`ksh -c`（含 `busybox`/`sudo`/`env` 包装），传播位置参数/`cd`/环境变量，在深度与字符预算（`Ido=32`, `Ddo=20000`, 嵌套 `jIt=2`）内递归检 `deny` 与 `dangerousRemoval`；无法分析但含 `rm` 特征触发 `dangerousRemoval`；
   - 子 shell `( ... )`/命令组 `{ ... }` 强制 `ask`（仍检查内部 deny/rm）；后台运算符 `&` 触发 `circuitBreaker: "backgroundOperator"`；多 `cd` 模拟目录栈检查；`cd && git` 核验同仓库与裸仓库/钩子安全；
   - 仅 38 个无代码执行风险环境变量（`oLt`/`a$`）可透明剥离匹配 allow，`GIT_SSH_COMMAND`/`GIT_CONFIG_*`/`SRT_SSH_PROXY_COMMAND` 标为危险变量；
   - **`bashCommandClamps`**：每代理静态命令夹具，任何 `too-complex` 或未命中直接硬 `deny`，崩溃兜底亦 `deny`。
4. **只读白名单、50+ 命令路径提取与危险 `rm` 自动加护**：
   - 只读判定（`ndn`/`A4t`）：要求 simple AST、无子 shell/`&`/非白名单 env/非 `/dev/null` 写重定向/`/dev/tcp`/`/dev/udp` 且全子句命中只读命令参数白名单；
   - **`jD`/`s$` 交叉文件权限**：对 50+ 文件命令及 `>`/`>>`/`<` 重定向提取目标路径，调用文件权限引擎复用 `Read`/`Edit` 规则与工作目录围栏；重定向头剥离复检 `oKs`；
   - **危险 `rm` 熔断 `aU` + 自动加护 `Xdo`**：拦截删根/家/`/tmp`/工作目录及祖先/挂载顶层/多级 glob/可空变量（`$DIR/*`）触发 `dangerousRemoval`（`bypassImmune: true, autoModeDeny: true`）；满足条件时 `Xdo` 自动将 `$VAR` 改写为 `${VAR:?}` 作为 `updatedInput` 呈交审批。
5. **沙箱自动放行与 `dangerouslyDisableSandbox`**：
   - 沙箱自动放行（`xDt`/`kdo`/`pwo`）：启用沙箱且开启自动放行且无禁用/危险 env/网络重定向/危险 `rm` 时，仍先经 `kdo` 校验全部子句 `deny`/`ask` 规则，通过后直接 `allow`（并在 `XNt` 压过非强制整工具 `Bash` ask）；
   - **`dangerouslyDisableSandbox: true`（`fhs`/`BJo`）**：剥离 `command` 来源与 `allowed_tools` 放行规则，强制降为 `ask`（`sandboxOverride`）；在 `blockReadsOutsideWorkingDirectories` 下升级为 `isSandboxOverrideUnderReadBlock` 压过 `bypassPermissions`；
   - **单命令网络白名单 `allowed_domains`（`Hte`）**：Auto-Mode 下强制送分类器联合审查命令与域名，批准后绑定 `toolUseId + command` 单次生效；
   - **Bash 建议生成（`TSr`）**：过滤 `j5n` 危险单命令前缀，安全子命令生成 `Bash(<prefix> *)`（复合命令最多 5 条），否则退化为精确匹配建议或空列表。
6. **PowerShell 对称引擎**（`chunk-z5c7qme6.js:4262-4520`）：基于 PowerShell AST `flt` 实现与 Bash 对称的 `PowerShell(cmd:*)` 匹配、只读白名单、危险 cmdlet 拦截与路径交叉文件权限校验。

### 6.3 其余专项工具权限速览

| 工具 | 源码定位 | 专项权限逻辑 |
| :--- | :--- | :--- |
| **`WebFetch`** | `shared-runtime.js:68270-69246`、`chunk-c0v36tvp.js` | Claude Artifact URL 同步查 Artifact deny/ask 与跨组织拒绝及首次读他人 Artifact `personOnly`；依次检 `WebFetch(domain:...)` deny → ask → 组织 `ZJ()` → allow → 预批准官方文档 URL（非 `EVAL_CONFINED`）；运行期查 Anthropic 域名黑名单，重定向经 `h1e` 锁同协议/端口/根域 |
| **`WebSearch`** | `chunk-gnb0k6mq.js:2320-2385` | 返回 `passthrough` 建议整工具 `WebSearch`；仅精确词项匹配 |
| **`MCP` & Checked `mcp_call`** | `chunk-4n98yq01.js:31-71`、`chunk-grymm0bj.js:8215-8460`、`headless-runtime.js:19983-20219` | 映射 annotations 与 `requiresUserInteraction`；仿冒/重名/旧授权冲突启 `ignoresWholeToolAllowRule + suppressesAlwaysAllowRule`；`effectiveMaxPermission` 区分 `blocked`/`ask`(`kO` 压过 bypass)/`allow`；宿主 `mcp_call(check_permissions:true)` 剥离 `command` grants、禁全部更新并在 `plan`/`dontAsk`/连拒超限时硬拒绝 |
| **`Agent`** | `chunk-z4y9y8fg.js:670-710, 2453-2510` | 支持 `Agent(<subagent_type>)` deny；非 Auto-Mode 返回 `allow`（下沉至子代理工具）；Auto-Mode 下除 1..8 个全部预允许 URL 的合法代理（降为 `dontAsk`）外，交分类器审查 `(<type>): <prompt>` |
| **`Skill`** | `chunk-jsh88ymm.js:1142-1370` | 规范名匹配 `Skill` deny/ask/allow（含 MCP Skill 地址级 deny）；含 shell 执行/高危特征强制 `ask` 并 `suppressAlwaysAllowRule`；`allowed-tools` 作为 `command` 来源注入（受托管锁门控） |
| **`AskUserQuestion` / `Enter/ExitPlanMode`** | `chunk-rxgsenmx.js:564-599`、`chunk-d5g7dr97.js:157-212`、`chunk-eszabwwv.js:242-318` | `AskUserQuestion` 恒 `requiresUserInteraction` + `admitCardAnswer`（仅 `PreToolUse` 预填 `answers` 可放行）；`EnterPlanMode` 仅主会话可调；`ExitPlanMode` 禁 Fork 调用，非 Teammate 强制 `requiresUserInteraction` |
| **Batch / 家族 / 扩展工具** | `chunk-8wz0dhf8.js:1401`、`SendFileTool.js:1032`、`SendUserFileTool.js:548`、`WorkflowTool.js:1090` | Batch（`$I`）按 `underlyingV1ToolName`、家族工具按 `familyParentToolName` 继承父规则；`SendFile`/`SendUserFile` 复跑 `checkReadPermissionForTool` + `writePermissionStash` 锁定（防 TOCTOU）；`CloudTriggers` 在 `call()` 复核决策来源必为 `user_temporary`/`user_permanent` 防 Hook 偷放 |

---

## 七、完整裁决管线、熔断器、Auto-Mode 与审批路由

### 7.1 端到端裁决管线（`executeToolWithPermissions` → `Vri` → `XNt`）

```mermaid
flowchart TD
  S1["1. Wbr: JSON解析 + coerceInput + Zod safeParse\n2. TBn: tool.validateInput (如 Read 前置 deny)"] --> S2["3. ABn: PreToolUse Hooks\n(preventContinuation / defer / updatedInput 经 zMt 重校验)"]
  S2 -- "deny" --> DENY["返回 Deny\n(endsTurn=true 时触发 permission-stop 中止兄弟工具)"]
  S2 -- "allow / ask" --> S3["4. Vri: 强制跑 checkRuleBasedPermissions(planModeWriteFloor)\n+ checkRuleBasedPermissionsOnToolHost"]
  S3 -- "命中 deny" --> DENY
  S3 -- "allow 且无 Auto/远端/底线约束" --> QBR["7. qbr 终审 Schema 重校验 -> tool.call()"]
  S3 -- "ask / 命中底线约束" --> XNT
  S2 -- "无决策" --> XNT["5. canUseTool -> XNt 12步规则引擎"]
  XNT -- "deny" --> DENY
  XNT -- "allow" --> QBR
  XNT -- "ask / passthrough" --> D4S{"6. Auto-Mode 分类器 (D4s) /\n审批表面路由"}
  D4S -- "Auto 拒绝" --> PD["PermissionDenied Hook\n(retry:true 注入重试引导)"] --> DENY
  D4S -- "审批表面批准" --> QBR
  D4S -- "审批表面拒绝 / dontAsk" --> DENY
```

**`XNt`（`shared-runtime.js:114424-114552`）精确 12 步求值顺序**：
1. 检查 `abortController.signal.aborted` 并初始化移除豁免状态；
2. **`cwo`（整工具 + 参数 `deny` 规则）**：含别名、家族父工具、`tNr`、`underlyingV1ToolName`、嵌套子调用 `uwo`、被移除插件工具 → 命中即 `deny`；
3. **`fwo`（整工具 `ask` 规则）**：除非命中沙箱自动放行 `pwo` 或远端豁免的 `mcpServerPolicy`，经 `iwo` 仍调用 `tool.checkPermissions` 以捕获更严 `deny`，结果不低于 `ask`；
4. **`GSe` + `tool.checkPermissions`**：`GSe` 隔离未知键时将 `allow` 降为 `passthrough + checkIncomplete: true`；异常由 `YNt` 交 `permissionCheckFailureDecision` 或 fail-closed；`VNt`/`USe` 强制执行 `planModeWriteFloor`；
5. **`mwo` + `Oio`（后置修饰器）**：`sSo`（`classifierOnly`）、`Hte`（Bash `allowed_domains`）、`v5n`（桌面守卫）、`Oio`（MCP 修饰器）→ 任一 `deny` 终止；
6. **`gwo`（参数级 `ask` 规则）**：`pu(..., "ask")` 升格为 `ask`；
7. **`requiresUserInteraction()`**：经 `hwo` 强制 `ask`；
8. **`serverHeldShellAllowSource`**：服务端裁决 Auto-Mode 下将本地 Shell 放行转为 `ask` 送审；
9. **`ywo`（组织 `ask` 上限 `kO`）**：`effectiveMaxPermission === "ask"` 或 `orgLimit === "ask"` 压制 allow 与模式旁路；
10. **模式旁路 `Ge = Y && GNt(...)`**（及 `XVe(o)` 拦截）：仅 `bypassPermissions` / 交互式 `plan+bypass` 可尝试旁路，但若命中 `bypassImmune` 熔断器（`dangerousRemoval` 仅当 `bypassPermissions` + 非 `hookAskFloor` + `ANs(Ce)` + `!Qx()` + `managedTierHooks("PermissionRequest") === "none"` 时可豁免）、`isSandboxOverrideUnderReadBlock` 或 `hookAskFloor` 下的 `sandboxOverride`，均拒绝旁路维持 `ask`；
11. **整工具 `allow` 规则 `A4s`**：受 `ignoresWholeToolAllowRule`、`classifierOnly`、`checkIncomplete` 及 Chrome/ComputerUse/Cowork 底线限制；
12. **`passthrough` 兜底转 `ask`**（崩溃时附 `dwo` 文案）。

### 7.2 11 类安全熔断器精确 Trait 矩阵（`CIRCUIT_BREAKER_TRAITS`）

源码核验：`src/_unclassified/chunk-mendj918.js:90-192`：

| `circuitBreaker` | `bypassImmune` | `waivableInBypass` | `classifierRouted` | `autoModeDeny` | `hostPersonOnly` | `localProjectionOnly` | `servedUnplaceable` | 典型触发场景 |
| :--- | :---: | :---: | :---: | :---: | :---: | :---: | :---: | :--- |
| `dangerousRemoval` | **true** | **true** | **true** | **true** | false | false | false | 危险 `rm`/`rmdir`（根/家/工作目录/空变量/未查 `sh -c`） |
| `backgroundOperator` | false | false | **true** | false | false | false | false | Bash `&` 后台延迟执行 |
| `suspiciousWindowsPath` | false | false | **true** | false | false | false | false | Windows ADS / 8.3 / `\??\` / UNC 异常路径 |
| `isolatePeerMachines` | **true** | false | false | false | false | false | false | 隔离模式跨机发送文件 |
| `restrictedMode` | **true** | false | false | false | false | false | false | `--restricted` 模式安全违规 |
| `outsideReadsBlocked` | **true** | false | false | false | false | false | false | 违反工作目录外禁读围栏 |
| `claudeSettingsFile` | false | false | false | false | **true** | false | false | 修改 `.claude/settings*.json` |
| `internalHardDeny` | false | false | false | false | false | false | **true** | Bash 重定向指向硬拒绝内部路径 |
| `connectorFileSend` | **true** | false | false | false | false | false | false | 连接器敏感文件外发 |
| `claudeChatsRead` | **true** | false | false | false | false | false | false | 读取跨会话聊天记录 |
| `unfinishedCheck` | **true** | false | false | false | **true** | **true** | false | 权限检查崩溃/未完成 |

### 7.3 Auto-Mode 分类器编排（`D4s` / `T7e`）与熔断

源码：`shared-runtime.js:47275-47420, 95500-96250, 110262-110296, 111751-113922`：
1. **快路径跳过**：① **`acceptEdits` 模拟快路径**（剥离危险规则后以 `mode: "acceptEdits"` 重跑 `checkPermissions`，通过且非服务端接管则 `allow`）；② **安全白名单 `QEt`**（`Read`/`Grep`/`Glob`/`LSP`/`ToolSearch` 等只读内置工具直接 `allow`）；③ 内生信任路径（`repl_inner`/`desktop_forward`/`harnessSynthesized`/`pluginOrigin`）。
2. **不可由分类器放行**：命中 `classifierApprovable: false`、`requiresUserInteraction()`、`personOnly` 或 `autoModeDeny` 时，交互端降级人工确认（`autoModeDeny` 附倒计时自动拒绝 `kko`），非交互/`dontAsk` 直接 `deny`。
3. **两阶段执行**：优先消费服务端 Arbiter `safeguard_results`；本地 `T7e` 经 `toAutoClassifierInput` + 裁剪转录调用 **Stage 1（`fast`）** 输出 `<block>yes/no</block>`，判定有风险时升 **Stage 2（`thinking`, `max_tokens: 8192`）** 深度推理；支持备选模型降级 `Moo`，任何解析错/超长/超时均 fail-closed 返回 `shouldBlock: true`。
4. **拒绝熔断 `pG`**：阈值 **`maxConsecutive = 3`**、**`maxTotal = 20`**、定时窗口 **`PDn = 120,000ms`**；交互端触顶触发 `denialLimitFallback` 转人工弹窗（人类批准清零连续计数）；Headless 直接抛 `AbortError`，`denyInsteadOfPrompting` 另设 `refusedStreak >= 20` 触发 `endsTurn: true`。

### 7.4 审批表面多面竞态与协议适配

| 运行形态 | 核心位置 | 处理机制 |
| :--- | :--- | :--- |
| **`dontAsk` / `shouldAvoidPermissionPrompts`** | `shared-runtime.js:111206-111443` | 非 `personOnly` 先咨询 `PermissionRequest` Hook，仍未放行则直接 `deny`（`NO_PROMPT_SURFACE_DENY_REASON`） |
| **交互式终端（多面原子竞态 `ct`）** | `chunk-2wz1brww.js:1260-2680` | `Les` 原子锁并发竞态最多 6 个审批源（先胜出者撤销其余）：① 终端 Dialog（`requestDialog`）；② IDE Diff；③ Remote Bridge（应答经 `kft` 限权）；④ MCP Channel Relay（**禁止来源服务器批准自身的 MCP Skill**）；⑤ Server Approval Watch（3s–15s 轮询，`plan` 挂起）；⑥ `PermissionRequest` Hook。同步监听 `permissionRecheckSignal`（`YH`），并发规则更新即自动重审放行 |
| **SDK Control Protocol (`--permission-prompt-tool stdio`)** | `chunk-773hy4b9.js:870-1330` | 发送 `subtype: "can_use_tool"` 控制请求，与 `PermissionRequest` Hook（`CMn`）及权限重检竞态；校验响应 schema、流关闭与中止 |
| **MCP 审批工具 (`--permission-prompt-tool <mcp_tool>`)** | `headless-runtime.js:30711, 40976-41145` | 启动期从模型工具池隐藏自身；禁 `remote-browser` 充当审批工具；阻断本地专属披露与仿冒/重名/`requiresUserInteraction` MCP 放行 |
| **Headless (`--permission-prompts none`)** | `headless-runtime.js:41116-41121` | 仅咨询 `PermissionRequest` Hook，未放行即 `deny` 并发射拒绝事件 |

---

## 八、`PermissionUpdate`、持久化红线与拒绝/中止语义

### 8.1 六类更新与四大落盘安全红线

源码：`chunk-x9z8xenx.js:7405-8065`、`chunk-s31gsyxc.js:106-174`。
- **6 类更新（内存纯函数 `dp`/`_j`）**：`setMode`（目标 `bypassPermissions` 时校验 `isBypassPermissionsModeAvailable`）、`addRules`、`replaceRules`、`removeRules`、`addDirectories`、`removeDirectories`。
- **入口清洗与抑制**：`ADo` 校验合法源/行为、`CDo` 拒不可 round-trip 的畸形规则、禁空串/`\0` 路径；写入前按工具契约执行 `Ese`/`Tce`/`A7e` 裁剪。
- **落盘函数 `up`/`UV` 四大安全红线**：
  1. 仅 `EDITABLE_SETTING_SOURCES`（`userSettings`/`projectSettings`/`localSettings`）写盘；
  2. **`setMode: "bypassPermissions"` 永不落盘**（`chunk-x9z8xenx.js:7928`，强保会话内存态）；
  3. **密钥扫描 + Git 跟踪降级（`dSn`/`Qie`/`np`/`yJi`）**：待落盘 `allow` 规则命中高熵凭据、API Key / Bearer / `curl -u` / `mysql -p` 等模式、扫描器异常或 `localSettings` 已被 git 跟踪时，**禁止落盘**并自动降级为 `destination: "session"`；
  4. **托管锁与远端防注入**：`shouldAllowManagedPermissionRulesOnly()` 阻断落盘；Bridge 远端回传的 `updatedPermissions` 必经 `kft` 过滤为原弹窗 `suggestions` 子集。

### 8.2 拒绝、取消与兄弟中止矩阵

源码：`shared-runtime.js:132249-133040, 190540-190920`、`chunk-2wz1brww.js:1319-1408, 1484-1498`：

| 拒绝来源 | 中止本轮 `abortController` | 中止兄弟工具 | 模型回传文案与继续行为 |
| :--- | :---: | :---: | :--- |
| **主会话用户拒绝（无反馈）** | **是**（`Nes === true`） | **是** | `zp`（明确告知未写入并 `STOP` 等待用户指示） |
| **主会话用户拒绝（带文字反馈/附件）** | 否 | 否 | `H8 + feedback`（允许模型同轮修正方案） |
| **子代理（`!!agentId`）用户拒绝** | **否**（永不中止父会话） | 否 | 无反馈用 `CJ`，带反馈用 `BCt + feedback` |
| **`PreToolUse` Hook `deny`** | 仅 `preventContinuation: true` | 若 `endsTurn: true` 触发 `permission-stop` | 回传 `hookMessage` / `stopReason` |
| **`PermissionRequest` Hook `deny`** | 仅 `interrupt: true` | 仅 `interrupt: true` | `message \|\| "Permission denied by hook"` |
| **Auto-Mode 分类器拒绝** | 仅 Headless 3/20 熔断或 `refusedStreak >= 20` | 仅 `endsTurn: true` | 可被 `PermissionDenied` Hook 置 `retry: true` 注入重试引导 `r7t` |
| **规则 `deny`** | 否 | 否 | 标准 `tool_result(is_error: true)` 标明命中规则 |

---

## 九、子代理、Fork、Coordinator、Teammate 与 Remote/Bridge 权限拓扑

1. **子代理与后台代理（`ma`，`chunk-6bhy6ybw.js:2307-2394`）**：
   - 继承父级模式并经 `WE` **严格只缩不扩**；申请 `bypassPermissions` 须满足父级 `Ku(parentCtx)`；落入 `plan` 强制剥离 `isBypassPermissionsModeAvailable`；
   - **后台代理（`isAsync: true`）**：除 `bubble` 模式、直连领导弹窗 `canRouteToLeaderDialog` 或 `--permission-prompt-tool` 外，自动置 `shouldAvoidPermissionPrompts: true, avoidsPromptsByNature: true`（免弹窗自动拒绝防死锁）；可路由弹窗时置 `awaitAutomatedChecksBeforeDialog: true`；
   - 显式 `allowedTools` 将 `alwaysAllowRules` 收窄为 `{ cliArg, mcpServerPolicy, session }`；`alwaysDenyRules` 完整继承；隔离 `worktreePath`（未禁工作区外写时）自动加入 `additionalWorkingDirectories`。
2. **Fork 代理**：经 `toolsAForkInherits`（`chunk-ngevhc9m.js:301-303`）继承已过滤工具集；硬禁止 Fork 调用 `ExitPlanMode`。
3. **Coordinator 与 `bubble`**：Worker 声明 `permissionMode: "bubble"`（`getCoordinatorAgents.js:77-86`）；父级为 `plan`/`dontAsk` 时降级遵循父级，否则解除后台弹窗抑制，将审批冒泡至 Coordinator。
4. **Teammate（独立进程 & 进程内）**：
   - **独立进程（`bVa`/`wVa`，`chunk-4mprr8ny.js:61-118`）**：透传策略锁环境变量，**强制清空 `CLAUDE_CODE_EVEN_MORE_DANGEROUSLY_SKIP_PERMISSIONS=`** 防极端绕过泄露；
   - **进程内冒泡（`Je`，`chunk-s8wgkyyz.js:56-240`）**：有直连领导弹窗时先跑 `PermissionRequest` Hook 再在领导终端弹窗，并**剥离 `setMode` 更新**防队友改领导模式；无直连弹窗时走邮箱防伪造协议——写入带 `inputDigest`（`i2n`）的 `permission_request`，每 **`500ms`** 轮询收件箱并校验 `RJe !== "forged"`、`from === "team-lead"` 与 `Cmr` 摘要一致后才放行。
5. **Remote / Bridge 服务端权限投影（`lar`/`VHa`，`chunk-szy46bn4.js:2758-2950`）**：
   - `stance.honorLocalRules === false` 时剔除 `projectSettings`/`localSettings`/`session` 的 allow 规则并仅保留非仓库 `deny`；剥离宽泛 Shell allow 与危险分类器规则；拒绝家目录与不可完整遍历符号链接进入 `additionalWorkingDirectories`；存在不信任条件时强制 `sandboxAutoAllowSuspended: true`；
   - `VHa` 监控检查崩溃（任意崩溃立即 fail-closed `deny`），并对 `auto_fast_path` 放行额外做 `mode: "default"` 声明式复查。

---

## 十、核心源码路径与关键符号索引

| 领域 | 源码路径（相对 `J:\Analysis\CC\JS-project-restored\`） | 核心符号 |
| :--- | :--- | :--- |
| **模式与熔断器** | `src/_unclassified/chunk-mendj918.js`、`chunk-8xe8mxcf.js`、`chunk-dfqwz3mf.js`、`chunk-tmeen3kk.js` | `EXTERNAL_PERMISSION_MODES`, `CIRCUIT_BREAKER_TRAITS`, `Cs`, `WE`, `X5n`, `Qi`, `FP`, `aZn` |
| **上下文与规则源** | `src/_unclassified/chunk-8wz0dhf8.js`、`chunk-jd269k0z.js`、`chunk-6a7n7m8a.js`、`chunk-yrx4fbgw.js` | `md`, `SETTING_SOURCES`, `REPO_UNGRANTABLE_DEFAULT_MODES`, `getToolPermissionContext`, `isDangerousClassifierPermission` |
| **解析与匹配引擎** | `src/_unclassified/chunk-rpfx9vbs.js`、`chunk-jjc9arej.js`、`chunk-ngevhc9m.js`、`chunk-ykqdv336.js` | `bD`, `ro`, `Cn`, `Jl`, `fM`, `jr`, `Pi`, `kj`, `pu`, `Xwa`, `filterToolsByDenyRules` |
| **文件权限引擎** | `src/_unclassified/chunk-x9z8xenx.js`、`chunk-9ks6mwd4.js`、`src/runtime/shared-functions/_unclassified/scc_00906-Iit.js` | `walkPermissionCheckPaths`, `DANGEROUS_DIRECTORIES`, `xDo`, `checkPathSafetyForAutoEdit`, `classifySuspiciousWindowsPathPattern`, `Iit`, `writePermissionStash` |
| **Bash / PS 引擎** | `src/runtime/shared-runtime.js`、`src/_unclassified/chunk-azd8y64y.js`、`chunk-z5c7qme6.js` | `parseForSecurity`, `checkSemantics`, `tVe`, `jD`, `aU`, `Xdo`, `xDt`, `BJo`, `Hte`, `TSr`, `bashCommandClamps` |
| **核心裁决与 Auto-Mode** | `src/runtime/shared-runtime.js` | `executeToolWithPermissions`, `Vri`, `XNt`, `YNt`, `cwo`, `fwo`, `mwo`, `gwo`, `hwo`, `ywo`, `GNt`, `A4s`, `D4s`, `T7e`, `QEt`, `pG` |
| **审批表面与更新落盘** | `src/_unclassified/chunk-2wz1brww.js`、`chunk-773hy4b9.js`、`src/session/headless-runtime.js`、`chunk-x9z8xenx.js`、`chunk-s31gsyxc.js` | `ct`, `Les`, `YH`, `dp`, `_j`, `ADo`, `up`, `dSn`, `Qie`, `kft`, `Nes`, `zp`, `H8`, `CJ`, `BCt` |
| **多代理与远端投影** | `src/_unclassified/chunk-6bhy6ybw.js`、`chunk-4mprr8ny.js`、`chunk-s8wgkyyz.js`、`chunk-szy46bn4.js`、`src/api/public/getCoordinatorAgents.js` | `ma`, `bVa`, `Je`, `i2n`, `RJe`, `lar`, `VHa` |
