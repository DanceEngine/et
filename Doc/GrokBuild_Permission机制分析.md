# Grok Build Permission（权限）机制分析

- **分析目标**：`G:\BACK\code\agent\grok-build`（主线官方 108-crate Rust Workspace；附辅线 TypeScript 重构分支 `grok-bot-0.18-reconstructed/` 核心差异对照）
- **路径约定**：除显式标注 `grok-bot-0.18-reconstructed/...` 外，文中相对路径均相对于 `G:\BACK\code\agent\grok-build\`

---

## 一、主辅线边界、核心架构共识与安全不变量

### 1.1 主辅线架构边界

| 维度 | 主线官方 Rust Workspace（`crates/`，108 crates） | 辅线 TypeScript 重构分支（`grok-bot-0.18-reconstructed/source/`） |
| :--- | :--- | :--- |
| **核心载体** | `xai-grok-permission-rules`、`xai-grok-workspace/src/permission`、`xai-grok-config`、`xai-grok-tools`、`xai-grok-hooks`、`xai-grok-sandbox`、`xai-grok-egress-proxy`、`xai-grok-shell`、`xai-tool-{protocol,runtime}` | `packages/cursor-config`、`packages/agent/{tools,utils,smart-mode-*}`、`packages/agent-exec`、`packages/hooks*`、`packages/local-exec`、`packages/shell-exec/sandbox`、`host/{extensions,runner,local-exec,box}` |
| **执行模型** | 单进程 `PermissionManager` Actor + ACP / Hub HITL；Auto Mode 内置确定性启发式预通道 + 会话侧向 LLM（`ClassifyTextChannel`） | 5 端分离（UI / Host / Backend / Box / Local-Exec Daemon）；`SmartModeClassifier` 完全托管于远端后端 RPC `DashboardService.classifySandAutoReview` |
| **规则与隔离** | `CompiledPolicy` + Tree-sitter Bash AST + libgit2 环境扫描 + symlink escalate-only；双架构沙箱（CLI `nono`+`bwrap`+seccomp / Daemon Seatbelt+`EgressProxy`） | JSONC allowlist + Protobuf 逆向预检 RPC + fail-closed `AdminCommandDenylist` + 宿主机 3 态账本；外部原生 sandbox helper + 3 层策略合并格 |

### 1.2 核心安全不变量

1. **顺序无关三元优先级 `Deny > Ask > Allow` + CWE-1188 默认拒绝**：`CompiledPolicy` 合并跨层规则后恒满足 `Deny > Ask > Allow`；`RuleAction::default()` 硬编码为 `RuleAction::Deny`（`xai-grok-config-types/src/permission.rs:8-15`）。
2. **`PolicyDeny` 与强制提示底线绝对压过 YOLO**：`PermissionManager` 在 `yolo_mode` 检查前执行 `PolicyDeny`；即便开启 YOLO，`shell_forced_prompt`（Bash 门控 `Ask` / Shell 文件访问 `Ask` / `native_symlink_fail_closed`）与 `hook_forced_prompt`（`PreToolUse` 返回 `Ask`）仍阻断 YOLO 自动放行（`xai-grok-workspace/src/permission/manager/mod.rs:762-787`）。
3. **Plan Mode 写门控在 YOLO 下仍强制生效**：`plan_mode_edit_gate` 运行在 `PermissionManager::request` 之前（`xai-grok-shell/src/session/acp_session_impl/tool_calls.rs:1713-1729`）；`PlanModeState::Active` 下仅允许精确编辑 `<session_dir>/plan.md`、`ApplyPatch` 无条件拒绝，YOLO 无法绕过。
4. **`yolo_pin` 全局封锁绕过面**：`requirements.toml` 设置 `[ui] disable_bypass_permissions_mode = true` 或旧 `[ui] yolo = false` 时，锁死 YOLO 为 `false`、钳制 `allow_bash_execute = false`（热重载不可抬升）、剥离非 admin catch-all `Allow` 与 CLI catch-all `--allow`，并禁用 `defaultMode = "bypassPermissions"` 与 `startupHints.permissionMode = "alwaysAllow"`（`xai-grok-permission-rules/src/resolution.rs:846-934`）。
5. **Workspace Trust 阻断全部 12 类项目配置面**：未受信任工作区屏蔽仓库内 MCP（连带阻断同名用户/客户端 MCP）、权限规则、`.claude/settings*.json`、`.envrc`、Hook、Plugin、Agent、Role/Persona/Workflow、Instruction、Skill 与 LSP，唯独读取 `<ws>/.ocra/workspaced.toml` 的 `[sandbox].mode` 且该字段只紧不松（`xai-grok-workspace/src/folder_trust.rs:433-552`）。
6. **Symlink Escalate-Only（只升不降）**：原生 `Read`/`Edit`/`Grep` 与 Shell 路径检查按 `MAX_SYMLINK_DEPTH = 40` 追踪目标，目标命中的 `Deny`/`Ask` 升级原判决，但目标 `Allow` 永不采用；存在激活 `Deny`/`Ask` 规则时，不可解符号链接 fail-closed 为 `Decision::Ask` 并置 `native_symlink_fail_closed = true` 压过 YOLO（`policy.rs:228-264`、`shell_access.rs:213-238`）。
7. **Protected Target Floor（10 类受保护目标底线）**：对 Hook 目录、`.git/hooks`、`.ssh`、17 种 shell rc、`/etc`、Grok 配置/权限/沙箱文件、`.claude/settings*.json`、`.cursor/hooks.json` 及 fail-closed `Sensitive` 同时做词法与物理校验，压制 `allow_edits_for_session`、策略 `Allow`、沙箱自动放行与 Auto Mode fast-path（`shell_access.rs:378-625`、`grants.rs:822-858`）。
8. **防客户端伪造持久化键**：`record_prompt_outcome` 永远从服务端权威 `AccessKind` 重新派生持久化键，不信任客户端回传的 MCP 服务器前缀、域名或 Bash glob（`grants.rs:1015-1094`、`grants/bash_grants.rs:13-162`）。
9. **Fail-Closed 与 Fail-Open 精确边界**：
   - **Fail-Closed**：`RuleAction::default() == Deny`；未知模式串回退 `Ask`/`Default`；`env_overlay` 仅放通 `OVERLAY_ALLOW_PATHS`（≤ 4 MiB）；Ed25519 验签（`identity_ok` 先于 `fail_closed` 短路、`rollback_floor` 防回拨、`clear_orphan` 在 `fail_closed` 时拒清盘）；`ManagedPolicy` 任一损坏/冲突层锁死全部 MCP/marketplace/3 项 bool pin；`sandbox_grants.toml` 不可读仅共享 `Deny` 抑制全部 `Allow`；不可解 Shell / `cd` 污染 / `env -S` / libgit2 异常均 fail-closed；文件型 MCP 拒收 `Decision::Ask`；存在 `security_findings` 时分类器不可用或松散 `"shouldBlock": false` 禁放行；per-command 沙箱硬链接别名扫描未通过或 git 元数据不可读拒跑且**不提供 unsandboxed 绕过按钮**。
   - **Fail-Open**：`xai-grok-hooks` 超时/spawn 失败/非 2 非零退出码/HTTP 错误/SSRF 拦截/畸形 JSON 均 fail-open（唯命令退出码 `2` 无条件拒绝，`HookHealth::Broken` 剥离 `updatedInput`/`additionalContext`）；`Remote` 来源 `SandboxMode::Enforce` 在无后端主机（Linux/Windows v1）降级为 `Off` + `ModeDegradation::EnforceWithoutBackend`（本地开发者显式 `Enforce` 保持 fail-closed）。

---

## 二、权限模式体系、启动优先级与强制锁定

### 2.1 核心权限枚举体系

| 枚举与源码位置 | 变体与精确语义 |
| :--- | :--- |
| `xai_grok_telemetry::enums::PermissionMode` (`xai-grok-telemetry/src/enums.rs:36-63`) | `#[default] Ask` / `AlwaysApprove`（`"always-approve"`）/ `Auto`（`"auto"`）；`from_flags(yolo, auto)` 中 `yolo` 压过 `auto` |
| `xai_grok_agent::config::PermissionMode` (`xai-grok-agent/src/config.rs:918-943`) | CLI `--permission-mode` 与 `AgentDefinition.permission_mode`（`camelCase`）：`Default` / `AcceptEdits` / `Auto` / `DontAsk` / `BypassPermissions` / `Plan` |
| `DefaultPermissionMode` (`xai-grok-permission-rules/src/rules.rs:8-63`) | Claude `permissions.defaultMode` 同构 6 变体：`AcceptEdits` 合成 `Allow Edit`、`DontAsk` 置 `PromptPolicy::Deny`、`BypassPermissions` 合成 `Allow Any`（受 `yolo_policy_lock()` 拦截） |
| `PromptPolicy` (`xai-grok-permission-rules/src/types.rs:97-105`) | `#[default] Ask` / `Deny`（`dontAsk`）/ `Auto` / `Allow`（`startupHints.permissionMode = "alwaysAllow"`） |
| `EditPolicy` (`xai-grok-permission-rules/src/types.rs:38-75`) | `#[default] Ask` / `Allow`（历史落盘值启动时强制迁移回 `Ask`）/ `Reject` |
| `ToolApprovalPolicy` (`xai-tool-runtime/src/context.rs:269-282`) | Hub 审批上限：`AlwaysPrompt`（每次必问，禁持久授权与 YOLO）/ `#[default] GrantsAllowed`（允许文件夹授权，禁 YOLO 与毯式 Bash）/ `UnattendedAllowed` |
| `SessionMode` ↔ `PromptMode` (`xai-grok-tools/src/types/session_mode.rs:11-33`) | `Default`/`Plan`/`Ask` ↔ `Agent`/`Plan`/`Ask`；`PromptMode::is_read_only()` 对 `Ask \| Plan` 为真 |
| `PlanModeState` (`xai-grok-shell/src/session/plan_mode.rs:10-26`) | `Inactive` / `Pending` / `Active` / `ExitPending`（持久化至 `plan_mode.json`）；`[ui].require_plan_approval` 在 YOLO 下也强制退出计划审批 |
| `SandboxMode` & `ProfileName` (`xai-grok-config-types/src/sandbox.rs:109-121`, `xai-grok-sandbox/src/profiles.rs:69-84`) | 命令级有序模式 `Off < Observe < Enforce`；CLI 进程级 6 Profile：`Workspace`（默认）/ `Devbox` / `ReadOnly` / `Strict` / `Off` / `Custom(String)` |

### 2.2 启动解析顺序、Headless 与运行时切换

- **YOLO 裁决 `effective_yolo_for_launch`**（`xai-grok-shell/src/util/config/permissions.rs:29-256`）：
  1. `--permission-mode`（`"bypassPermissions"|"always-approve"` 为真，其余任何值含 `"auto"`/`"plan"`/未知值均为假且**覆盖 `--yolo`**）；
  2. `--yolo` / `--always-approve` / `--dangerously-skip-permissions`；
  3. overlay-free `[ui]` TOML（`permission_mode > approval_mode > yolo`）；
  4. `remote_permission_mode`；
  5. 最终被 `yolo_disabled_by_policy()` 钳制：`yolo = requested && policy_block.is_none()`。
- **Auto Mode 裁决 `effective_auto_for_launch`**（`permissions.rs:29-256`、`resolve/auto_mode.rs:43-161`）：
  - 门控优先级：`requirements [auto_mode].enabled > GROK_AUTO_PERMISSION_MODE > user > managed > remote > true`；
  - `auto_mode_session_active = gate_enabled && requested_auto && !session_yolo`（`--yolo` 胜过 `auto`）；TUI 缺省读 `GROK_DEFAULT_PERMISSION_MODE`（显式忽略 `"always-approve"`），Headless/Agent 缺省固定 `Ask`。
- **Headless 模式**（`xai-grok-pager/src/headless.rs:484-489, 1806-1826`）：`handle_headless_acp_message` 收到 `RequestPermission` 时，若 `options.yolo == true` 选首个 `AllowOnce`/`AllowAlways`，否则立即回 `Cancelled` 防死锁。
- **运行时切换**：`x.ai/yolo_mode_changed`（`yolo` 与 `auto` 互斥，`SetYoloMode(true)` 受 `yolo_pin` 钳制）、`x.ai/permissions/reset`（全量覆盖不合并）、`session/set_mode` / `x.ai/toggle_plan_mode` / Pager `Shift+Tab`。

---

## 三、配置治理、Ed25519 签名、`ManagedPolicy`、Trust 与持久存储

### 3.1 `ConfigLayers` 7 层合并、Ed25519 签名与 `ManagedPolicy`

1. **`ConfigLayers` 7 层（低 → 高）**（`xai-grok-config/src/config_layers.rs:18-254`）：
   `/etc/grok/managed_config.toml` → `$GROK_HOME/managed_config.toml` → `$GROK_HOME/config.toml` → `env_overlay`（`GROK_CONFIG`/`GROK_CONFIG_PATH`，≤ 4 MiB，按 `OVERLAY_ALLOW_PATHS` 严格白名单过滤，**禁止触碰 `ui`/`permission`/`auto_mode`/`mcp_servers`/`auth*`/`endpoints`/`hooks`**）→ `$GROK_HOME/requirements.toml` → `/etc/grok/requirements.toml` → macOS MDM（`ai.x.ocra:requirements_toml_base64`，不做 `$VAR` 展开）。
2. **Ed25519 签名治理**（`xai-grok-config/src/signed_policy.rs:1-729`、`xai-grok-cloud-config/src/managed_config/`）：
   - 内嵌公钥 `EMBEDDED_DEPLOYMENT_CONFIG_PUBKEYS`（SHA-256 锚定）；`managed_config_cache.json` 维护单调 `rollback_floor` 防时钟回拨重放；`signed_requirements_attest` 直接对内存字节验签消除 TOCTOU；
   - 启动期在 `apply_sandbox()` 之前执行 `ensure_managed_policy_present` 与 `managed_policy_gate()`（`managed_config.lock` 排他 `flock`，2s 超时）；`fail_closed` 激活或 `requirements.toml` 不可读时 `clear_orphan()` 拒绝登出清盘。
3. **规则源 8 层加载序**（`xai-grok-permission-rules/src/resolution.rs:488-591`）：
   `requirements.toml` → Claude `managed-settings.json`（macOS/Linux，admin 级）→ `managed_config.toml` → `~/.ocra/config.toml` →（仅 `project_trusted`）git root 到 `cwd` 逐级 `.ocra/config.toml` →（未设 `[claude_compat].imported`）`.claude/settings(.local).json`（未受信任仅读 `~/.claude/`）→ CLI `--allow`/`--deny`（经 `drop_cli_catchall_allows(yolo_pin)` 清洗）→ `startupHints.permissionMode`。
4. **`ManagedPolicy` 6 级权威引擎**（`xai-grok-permission-rules/src/managed_policy/`）：
   - 6 级 Tier：`Mdm < SystemRequirements < SystemManaged < UserRequirements < UserManaged < Vendor`；
   - `Vendor`（`managed-settings.json`）属 `Advisory` 仅约束 `Foreign` 客体；`Admin` 级限制仅接受 `Admin` 层白名单豁免；
   - 覆盖 16 项 `MANAGED_POLICY_CONFIG_KEYS`（MCP 白黑名单、`allowManagedMcpServersOnly`、`allowManagedHooksOnly`、Marketplace 等）；URL 匹配采用**非对称模型**：`AllowUrlMatcher` 严格匹配（解析失败返 `false`），`DenyUrlMatcher` 宁枉勿纵（忽略 scheme/端口、归一化 IPv4-mapped IPv6、损坏 glob 拒整机、解析失败返 `true`）。

### 3.2 Workspace Trust 与持久化存储热重载

- **Folder Trust**（`permission-rules/src/{trust.rs, folder_trust.rs}`、`xai-grok-workspace/src/folder_trust.rs:433-552`）：
  - `workspace_key` 将 Grok 托管 worktree 与 Git linked worktree 折叠回主仓库根，拒绝 `/` 与 `$HOME`（`is_unsafe_trust_root`）；持久化至 `<grok_home>/trusted_folders.toml`（`0600` + `fs2` 排他锁）；嵌套子仓库不继承父信任，同深度冲突 fail-closed；
  - 无项目配置时返回 `Trusted / Provisional` 且**不入进程缓存**防 `git pull` 后 TOCTOU；未信任阻断全部 12 类项目配置及与项目同名的用户/客户端 MCP；GUI 经 `x.ai/folder_trust/request`（30m 超时）确认后校验 `workspace_key` 一致并热重载 MCP/Plugins/Hooks。
- **持久授权与热重载**（`xai-grok-workspace/src/permission/{state.rs, grants.rs}`、`xai-grok-sandbox/src/command/grant_store.rs`）：
  - 存储于 `$GROK_HOME/sessions/<encode_cwd_dirname(permission_scope_root(cwd))>/permission[_<client>].toml`（仓库级共享，启动异步清理 >30 天陈旧文件；`VALIDATED_MCP_SERVER_GRANTS_VERSION = 1` 丢弃旧整服授权）；
  - `Plain` 模式在 `Bash`/`MCPTool`/`WebFetch` 评估前按 `(mtime, len)` 调用 `reload_if_changed()` 并 `merge_grants_from`（**永不从磁盘抬升 `allow_bash_execute`**）；`DaemonOwned` 模式（`SandboxMode != Off`）经 `HeldDir` `openat` 校验 `FileOwner::Daemon`、拒符号链接/FIFO 与 >1 MiB 文件；
  - `sandbox_grants.toml` 分工作区与全局两文件，任一不可读时 `live_shared` 仅共享 `Deny` 行抑制全部 `Allow` 行。

---

## 四、`xai-grok-permission-rules` 规则语法与匹配引擎

源码：`crates/codegen/xai-grok-permission-rules/src/{rules.rs, policy.rs, policy/path_match.rs, policy/bash_commands.rs}`。

### 4.1 规则语法与跨生态别名归一化

格式为 `ToolName` 或 `ToolName(pattern)`（支持 `\(`、`\)`、`\\` 转义）：

| 前缀 / 别名 | 归并 `ToolFilter` | 特殊语义与联动 |
| :--- | :--- | :--- |
| `*` / `**` / `Any` | `ToolFilter::Any` | 全工具通配 |
| `Bash` | `ToolFilter::Bash` | 兼容 Claude `Bash(cmd:*)` 剥离 `:*` 转前缀匹配 |
| `Edit` / `Write` | `ToolFilter::Edit` | 工具级 `Deny`/`Ask`（无 pattern/`*`/`""`）同步覆盖 `AccessKind::Tool(_)` |
| `Read` | `ToolFilter::Read` | **同步覆盖 `AccessKind::Read` 与 `AccessKind::Grep`**（防 Grep 绕过 Read 拒绝） |
| `Grep` / `Glob` | `ToolFilter::Grep` | — |
| `Mcp` / `MCPTool` / `mcp__<srv>[__<tool>]` | `ToolFilter::Mcp` | `mcp__foo` → `Mcp(foo__*)`；`mcp__foo__bar` → `Mcp(foo__bar)` |
| `WebFetch` / `WebSearch` | `WebFetch` / `WebSearch` | `WebFetch(domain:...)` 走 `PatternMode::Domain`，其余走 `Glob` |
| `AgentMessage` / `SendSubagentMessage` / `SendAgentMessage` | `ToolFilter::AgentMessage` | 仅匹配 `subagent_id`，不含消息正文 |
| `EnterWorktree` / `NotebookEdit` / `NotebookRead` | `UnsupportedToolPrefix` | 显式拒绝并记日志跳过 |

### 4.2 双上下文编译、Bash 合取允许与 `AllowRuleScope::NarrowOnly`

1. **`MatchContext::Path` vs `Freeform`**：`Read`/`Edit`/`Grep` 启用 `require_literal_separator: true`，`path_match_forms` 生成词法绝对路径及词法/物理 cwd 相对路径（输入含 `..` 时暂抑物理变体，留待 symlink escalate-only 复查；保留前导 `~` 为字面量）。
2. **Bash 跨段合取**：`bash_chain_fully_allowed` 要求复合命令（`&&`/`||`/`;`/`|`）剥离包装器后的**每一段**均命中 `Allow`，并对 `bash -c` / `sh -c` 递归校验至 `MAX_INLINE_SHELL_DEPTH = 8`。
3. **`AllowRuleScope::NarrowOnly`**：
   - 使用探针 `rule_is_catchall`（`bash_probes`/`mcp_probes`/`webfetch_probes`/`agent_message_probes`）剔除 `*`/`Bash(*)`/`Bash(?*)` 等宽规则；
   - 剔除匹配 **32 个 `EXEC_VEHICLE_HEADS`**（`sh`/`bash`/`zsh`/`dash`/`ksh`/`fish`/`deno`/`bun`/`julia`/`rscript`/`awk`族/`nodejs`/`luajit`/`phpdbg`/`php-cgi`/`pythonw`/`npx`/`bunx`/`pipx`/`uvx`/`uv`/`xargs`/`find`/`sudo`/`doas`/`su`/`ssh`/`watch`/`setsid`/`flock`/`chroot`/`nsenter`/`docker`/`podman`）及 **6 族 `EXEC_VEHICLE_HEAD_FAMILIES`**（`python`/`node`/`ruby`/`perl`/`php`/`lua` + 版本号与自由线程 `t` 后缀）的规则。

---

## 五、工具级契约、`AccessKind` 映射与专项权限机制

### 5.1 工具契约与 `AccessKind` 九变体映射

- **契约层**：`ToolCapabilities`（`xai-tool-protocol/src/capabilities.rs:9-51`）声明 `is_read_only`、`tool_scope: Option<ToolScope>`（`Read`/`Write`，Hub 中 `Write` 独占路由 leader）、`hooks`、`max_frame_bytes`（16 MiB）、`timeout_ms`（60s）；`ToolKind::is_read_only()` 划分 12 种只读与 25 种非只读工具（`WRITING_TOOL_WIRE_NAMES` 仅用于 UI spinner）。
- **`ToolInput` → `AccessKind`（9 变体）**（`xai-grok-tools/src/permission_access.rs:5-117`）：
  - `Read(Some(path))`（`ReadFile`/`ListDir`/`MemoryGet`/`Lsp`/文件型 `UseTool` 源文件）、`Read(None)`（`TodoWrite`/`TaskOutput`/`WaitTasks`/`KillTask`/`Skill`/`MemorySearch`/`SearchTool`/`SchedulerList`/`EnterPlanMode`/`ExitPlanMode`/`AskUserQuestion`/`UpdateGoal`）、`Grep { path, glob }`、`Edit(path)`（`SearchReplace`/`HashlineEdit`/`Write`，仅内存会话授权）、`Bash(cmd)`（`Bash` + `Monitor`）、`MCPTool { name, input }`（`MCPTool` + 内联 `UseTool`）、`WebFetch(url)`、`WebSearch(query)`、`AgentMessage { subagent_id }`（剥离正文，禁持久授权）、`Tool(name)`（`Task`/`ApplyPatch`/`SchedulerCreate|Delete`/`Workflow`/媒体生成/`SendFeedback`/未分类兜底，禁持久授权且受 tool-wide `Edit(*)` `Deny`/`Ask` 覆盖）。

### 5.2 `prepare_tool_call` 14 步流水线与专项工具机制

```mermaid
flowchart TD
  B0["execute_tool_calls\n1. reject_excess_media_gen_calls\n2. split_exit_plan_tail (ExitPlan 独立尾部批)"] --> P1
  P1["Phase 1: 批内串行 prepare_tool_call\n1. 预解析 UseTool -> 2. 发 Pending 卡片 -> 3. mcp_server_dispatchable -> 4. JSON 解析"] --> P2
  P2["5. 文件型 UseTool 双重 Read 权限 (logical -> ReadPolicy -> physical, <=8MiB/16MiB/32MiB)\n6. dispatch_target_name -> 7. PreToolUse Hook (validate_hook_rewrite 防改目标/转文件型)"] --> P3
  P3["8. MCP 参数 Coercion (depth<=32, nodes<=10k) -> 改写且有 Hook 时强制重跑 PreToolUse\n9. plan_mode_edit_gate (先于 YOLO; 仅放行 plan.md, ApplyPatch 全拒)"] --> P4
  P4["10. 发预览 -> 11. plan.md 免审旁路 (仅当 hook_ask.is_none())\n12. PermissionManager::request (PolicyDeny/Reject 触发 PermissionDenied; 文件型 MCP 拒 Ask)\n13. ExitPlan 拦截 (读 plan.md + x.ai/exit_plan_mode 逆向审批)"] --> P5
  P5["Phase 2: FuturesUnordered 并发执行 (非只读按规范路径加写互斥锁)\nPhase 3: PostToolUse/Failure + 严格 1:1 tool_result + deferred_followups"]
```

1. **文件工具与受保护目标**：
   - `.claude/settings.json` 中的 `additionalDirectories` 显式不支持（跳过）；原生文件工具边界由 `CompiledPolicy`（含 `DenyReadGlobs` 注入 ripgrep 末尾 `!{deny}`）、`ReadPolicy`（`validate_memory_v2_read` + `GitignoreFilter`）与 **`ProtectedEditReason` 10 类受保护目标**共同控制：`HookRoot`、`.git/hooks`、`.ssh`、17 种 shell `StartupFile`、`/etc`、`GrokConfig`、`GrokSandbox`、`ClaudeSettings`、`CursorHooks`、`Sensitive`（含 `cd` 后相对路径创建 fail-closed）。
   - `ApplyPatch` 预检 MemoryV2 增改并拒绝触及 MemoryV2 根的删除/移动，且在 Plan Mode 下无条件拒绝；注：`opencode::{GrepTool, GlobTool}` 未接 `DenyReadGlobs`/`validate_memory_v2_read`。
2. **Bash 与 `Monitor` 深度安全分析**（`xai-grok-permission-rules/src/{bash_command_splitting, bash_permission_script, env_risk, exec_risk, git_content_filters, shell_access}.rs`）：
   - **AST 拆解与包装器剥离**：tree-sitter 拆解 `&&`/`||`/`;`/`|`，遇 `&`/`$(...)`/反引号/进程替换/`$'...'`/控制流 fail-closed；交错剥离 `timeout`/`nice`/`ionice`/`chrt`/`stdbuf`/`env`（深 8）与 `exec`/`command`/`builtin`（深 8，总 16 轮）；递归展开 `bash -c`（深 8）与 `env -S`（始终 `AskFailClosed` + 递归检 `Deny`）。
   - **变量恢复与环境/Git 风险**：`PermissionScript::analyze` 仅对已审计读命令恢复受证路径变量，否则标 `UnresolvedArgument`；`EnvRisk`（去引号防 `env "LD_PRELOAD=..."`）拦截 9 个注入键 + `DYLD_`/`GIT_CONFIG` + `env -*`；`PermissionManager` 通过 `spawn_blocking` 调 libgit2 扫描 `AmbientScanPlan`（追踪 `cd`/`pushd`/`git -C` 目录的 `.git/config` `core.fsmonitor`/`diff.*`/`filter.*`/`alias.*=!`），异常或不支持 `includeIf` 产出 `ExecOrAmbientGit`。
   - **Shell 文件门控 `evaluate_shell_file_access_gate`**：策略存在任意 `Read`/`Edit`/`Any` 的 `Deny`/`Ask` 时激活，覆盖重定向、45+ 读命令、写/路径变更/递归搜索命令（安全写汇仅 `/dev/null|stdout|stderr`）；同作用域 `cd`/`pushd`/`popd` 置后续相对路径为 `cwd_poison_positions` → `AskFailClosed`，叠加 symlink escalate-only。
   - **安全/危险命令与防伪造授权**：`rm`/`chmod`/`chown`/`kill`/`git push`/`sed` 与全部执行载具的 `minimum_always_allow_scope` 锁至完整精确命令；`gh` 至少锁 3 词；`bash_grant_segments` 上限 5 段且拒为危险/执行载具拆段；弹窗前 `always_allow_row_is_effective` 模拟验证生效性，无效则隐藏该选项。
3. **MCP 工具与 `use_tool` 文件双层鉴权**：
   - `UseToolInput::{ArgumentsFile, InvocationFile}` 先对 `logical` 路径过 `Read` 权限 #1 → `ReadPolicy`（10s 超时）解析 `physical` → 若 `physical != logical` 对 `physical` 过 `Read` 权限 #2 → 限长读入（单文件 `8 MiB` / 批源 `16 MiB` / 快照 `32 MiB`）校验非原生工具借壳 → 过 `PreToolUse` → 过 MCP 权限（拒收 `Decision::Ask`）；
   - `mcp_argument_coercion`（深 ≤ 32、节点 ≤ 10k、`UniqueObjectKeys`）改写参数且存在 `PreToolUse` Hook 时**强制重跑 `apply_pre_tool_use_gate`**。
4. **`WebFetch` / `Task` / `Workflow` / `AskUserQuestion`**：
   - `WebFetch`：`disallowed_web_fetch_domains` > 静态 ~85 项 `DEFAULT_ALLOWED_DOMAINS`（Auto Mode 跳过默认列表送分类器）> `allowed_web_fetch_domains`；限 URL ≤ 2,000 字符、禁凭据/单标签 host、强制升 HTTPS、全段 IPv4/IPv6 SSRF 校验（每跳复查，上限 10 跳）、**永不跟随跨 host 重定向**、拒 `image/svg+xml`、响应 ≤ 10 MiB；
   - `AskUserQuestion` 默认 30m 超时，子代理硬禁用，Auto Mode 强转 `PromptUser`；`Workflow` 强制 `SubagentDepthCounter == 0` 且子代理无条件剥离。

---

## 六、`PermissionManager` 17 步决策瀑布与 Auto Mode 分类器

### 6.1 `PermissionManager` 17 步决策瀑布

源码：`xai-grok-workspace/src/permission/manager/mod.rs:676-1488`、`xai-grok-permission-rules/src/gate_preflight.rs:28-133`：

```mermaid
flowchart TD
  S1["1. respond_to.is_closed()? -> Cancelled\n2. Bash/MCP/WebFetch: store.reload_if_changed() (禁抬升 allow_bash_execute)"] --> S2
  S2["3. Bash: evaluate_bash() + spawn_blocking libgit2 ambient scan\n4. protected_target() -> Option<ProtectedEditReason>\n5. GatePreflight::evaluate() (policy / shell_forced_prompt / defers_gate_ask)\n6. hook_forced_prompt = hook_ask.is_some()"] --> S7
  S7{"7. policy_decision == Reject?"} -- Yes --> D1["PolicyDeny (压过 YOLO)"]
  S7 -- No --> S8{"8. yolo_mode && !shell_forced_prompt && !hook_forced_prompt?"}
  S8 -- Yes --> D2["Allow (YOLO)"]
  S8 -- No --> S9{"9. !pre_classifier_forced_prompt && protected_edit.is_none()\n-> session_grant_pre_decision()"}
  S9 -- "Deny / Allow (未受 recovered 拦截)" --> D3["RETURN Decision"]
  S9 -- None --> S10{"10. Auto Mode 窄策略前置 Allow?\n(narrow_allow / covering_filename_allow / clear)"}
  S10 -- Yes --> D4["Allow (Policy)"]
  S10 -- No --> S11{"11. auto_mode && preflight.admits_auto_classifier()?"}
  S11 -- Yes --> AUTO["auto_mode_fast_path -> Allow / PromptUser / Classify\n(Heuristic 预通道 -> LLM Side-Query)"]
  AUTO -- "Allow (!hook_forced) / PolicyDeny" --> D5["RETURN Decision"]
  AUTO -- "PromptUser / Block(交互或熔断) / Unavailable" --> S12
  S11 -- No --> S12{"12. CLI SANDBOX_AUTO?\n(Bash & 无 forced/protected/floor/recovered)"}
  S12 -- Yes --> D6["Allow (SANDBOX_AUTO)"]
  S12 -- No --> S13["13. 非 Auto 策略 Allow -> 14. 常规 pre_decision\n15. PromptPolicy::Deny -> PolicyDeny\n16. PromptPolicy::Allow -> Allow\n17. AcpPrompter / Hub HITL (重派生键落盘 + 记决策 + 清零 auto 计数)"]
```

- **关键门控 `defers_gate_ask`**（`gate_preflight.rs:28-133`）：在 `auto_mode && fail_closed_ask && !rule_match_ask` 时，未命中显式 `Ask` 规则、仅因静态解析 fail-closed 产生的 `Ask` 会附带 `ClassifierSecurityFinding::FailClosedPolicy` 交给 Auto 分类器，而非直接打断；但显式配置的 `Ask` 规则绝不交分类器。

### 6.2 Auto Mode 快速路径、两阶段分类器与熔断机制

源码：`xai-grok-workspace/src/permission/auto_mode/{mod.rs, routine_git.rs, security_findings.rs}`、`manager/mod.rs:940-1083`。

1. **`auto_mode_fast_path`**（`auto_mode/mod.rs:1007-1109`）：
   - `PromptUser`：`protected_edit.is_some()` 或交互式工具（`ask_user`/`askuserquestion`/`user_question`、MCP 含 `ask_user` 或 `confirm+human`）；
   - `Allow`（非 `hook_forced_prompt`）：`Read`/`Grep`/`WebSearch`、26 个协调/元数据工具名、**全部非受保护 `AccessKind::Edit(_)`**（不限工作区，故意宽于 `acceptEdits`）、强类型 `AgentMessage`、精确无操作 Bash（`true`/`:`/`false`）；
   - `Classify`：其余全部动作进入分类器。
2. **两阶段推理 `LlmPermissionClassifier::classify()`**：
   - **阶段 A — 确定性启发式预通道（`HeuristicPermissionClassifier`）**：扫描 36 项高危模式 + 7 项 `hostile_intent`；Bash 要求纯 AST、`EnvRisk::Safe`、仅安全写汇，并校验包管理器白名单（封禁 `npx`/`uvx`/`dlx` 等远程执行）、只读 `find`、`routine_git`、`gh` 只读子命令及 59 项 `ROUTINE_PREFIXES`。**仅当 `heuristic == Allow && security_findings.is_empty()` 时零延迟放行**；存在任意静态告警必进阶段 B。
   - **阶段 B — 可信/不可信隔离消息与 LLM 侧向推理**：
     - 4 档 `ClassifierPromptType`（`Full`[默认] / `NoUserToolPrefix` / `BareInstructions` / `JustCommand`），默认超时 **`30_000ms`**（钳制 `[1s, 120s]`），默认 `ReasoningEffort::Low`；
     - **System 消息（可信面）**：系统提示词 + 规范排序的 **10 项静态 `ClassifierSecurityFinding` 词表**（`fail_closed_policy` / `unparseable_shell` / `unresolved_argument` / `opaque_shell` / `exec_or_ambient_git` / `env_injection` / `unvetted_env` / `file_write` / `dangerous_command` / `special_exec_surface`，**永不嵌入命令原文防注入**）+ 最近最多 **12** 条 `ClassifierTurn::PermissionDecision`；
     - **User 消息（不可信面）**：经 `neutralize_headings`（转义行首 `#`）处理的 `AGENTS.md`（显式声明非授权）、近期对话与待审动作（MCP 参数截断 `1024` 字符）；
     - **严格 Schema 解析**：`{thinking, shouldBlock, reason}`（`additionalProperties: false`）；拒绝从松散 `"shouldBlock": false` 推断 `Allow`；存在 `security_findings` 且解析失败时保持 `Unavailable` 禁回退启发式。
3. **交互端 vs 非交互端处置与熔断**：
   - `Allow`：清零 `auto_consecutive_denials`；
   - `Block`：交互端（除 `ClientType::Generic` 外）立即降级至步骤 17 弹人工确认；非交互端（`ClientType::Generic`）在连拒 **`< 3`** 且累计 **`< 20`** 时自增双计数并返回带 `AUTO_DENY_GUIDANCE` 的 `PolicyDeny` 引导模型改道，达到阈值即熔断强制转人工；任意非错人工回应清零双计数。

---

## 七、Hooks（`xai-grok-hooks`）与权限交互

源码：`crates/codegen/xai-grok-hooks/src/{dispatcher.rs, matcher.rs, discovery.rs, runner/{command.rs, http.rs}}`、`xai-grok-workspace/src/permission/managed_hooks.rs`。

- **工具侧事件与限额**：`PreToolUse`（默认 `5s`）、`PermissionDenied`（默认 `5s`，仅观察，**仅在 `PermissionManager` 返回 `PolicyDeny` 或 `Reject` 时触发**）、`PostToolUse`/`PostToolUseFailure`（默认 `600s`，输出替换上限 **`64 KiB`**）；载荷上限 `128 KiB`，Runner 输出上限 `1 MiB`，客户端 Hook（`x.ai/hooks/run`）超时 `30s`/`600s`。
- **`PreToolUse` 顺序聚合与反重定向守卫**：
  - 首个 `Deny` 或**命令退出码 `2`**（无视 stdout JSON）立即短路返回 `ToolLoop::HookDenied`；其余按 `Ask > Defer > Allow` 合并；
  - 其余全部故障（超时/非 2 非零退出/HTTP 错/SSRF 拦截/畸形 JSON）**fail-open**，但 `HookHealth::Broken` 剥离其 `updatedInput` 与 `additionalContext`；
  - **`validate_hook_rewrite`**（`tool_calls.rs:1386-1444`）：重解析改写参数，禁止修改 `dispatch_target_name` 或改写为文件型 `UseTool`（防绕过步骤 5 双重 `Read` 校验），违规转 `HookDenied`；
  - `PreToolUse` 返回 `Ask` 形成 `hook_forced_prompt`，压过 `plan.md` 免审、YOLO、Auto Mode、沙箱自动放行与持久化授权。
- **信任、权威秩与托管锁**：项目 Hook 仅 `Trust::Trusted` 加载；8 级 `HookProvenance`（`SystemManaged(7) > Requirements(6) > SignedRequirements(5) > Managed(4) > UserRequirements(3) > User(2) > File|Plugin(1) > Unknown(0)`）防低权威遮蔽；前 3 级不可禁用；`allowManagedHooksOnly` 跳过全部非托管策略 Hook。

---

## 八、OS 沙箱（`xai-grok-sandbox`）与出口代理（`xai-grok-egress-proxy`）

### 8.1 双沙箱架构与强制只读 `Protected` 底线

| 维度 | 进程级 CLI 沙箱（`xai-grok-sandbox/src/{lib,profiles,deny,hook_write_deny,child_net}.rs`） | 命令级 Daemon 沙箱（`xai-grok-sandbox/src/command/*` + `xai-grok-egress-proxy`） |
| :--- | :--- | :--- |
| **隔离粒度** | 启动期不可逆沙箱化整个 CLI 进程（`nono = "=0.53.0"`） | 从不沙箱化 `workspaced`，经 `SandboxLaunch` 逐条包裹命令子进程 |
| **平台后端** | macOS `nono` Seatbelt；Linux `nono` Landlock + `bwrap` + `TSYNC` 命名空间 seccomp + 子进程网络 seccomp（封 `io_uring_*`）；Windows no-op | **v1 仅实现 macOS `/usr/bin/sandbox-exec`**（SBPL + `pre_exec` 设 `FD_CLOEXEC`）；Linux/Windows v1 为 `Unavailable`（Windows Job Object 仅清理进程树，非隔离） |
| **权限联动** | `SANDBOX_ACTIVE && AUTO_ALLOW_BASH` 在瀑布步骤 12 放行（受 6 重底线压制） | `SandboxPath::Gated`（`Execute + Enforce + 非立即后台`）在 `ToolApprovalPolicy != AlwaysPrompt` 时跳过运行前弹窗，改由 `SandboxCard` 与出口代理按需授权 |

- **不可授权的强制读拒绝与 `Protected` 只读底线**（`command/{policy.rs, protected.rs, git_config.rs}`）：
  - 永不放行读：`.ssh`/`.aws`/`.gnupg`/`Keychains`/浏览器配置、`.netrc`/`.npmrc`/`.pypirc`/`.docker/config.json`/`.kube/config`/`.git-credentials`（原名+软链双封）、`$GROK_HOME/{auth*,credentials*}`、`sandbox_grants.toml.lock` 及其他会话目录；
  - 永不可写 `Protected`（SBPL 末尾渲染）：`.ocra`/`.cursor`/`.claude`/`.vscode`/`.idea`、`.git/{hooks,config,config.worktree,info}` 与子模块/worktree 元数据（递归解析 `core.hooksPath` 及 `[include]`/`[includeIf]`，上限深 10 / 64 文件 / 1 MiB，不可读直接 `GitMetadataUnread` fail-closed）、`$GROK_HOME` 26 项保护名与 `permission*.toml`、`$HOME` 29 个 rc/配置 + 12 目录 + 6 工具链目录；
  - **硬链接别名扫描**：Unix `Enforce` 扫描最多 `4096` 个受保护文件，检测可写根同 `st_dev` 下 `st_nlink > 1` 硬链接别名，未通过拒跑；
  - **环境变量与 Socket 过滤**（`command/env.rs`、`runtime_sockets.rs`）：剥离 10 个大小写不敏感模式（`*KEY*`/`*SECRET*`/`*TOKEN*`/`*PASSWORD*`/`*CREDENTIAL*`/`*_PAT`/`LD_PRELOAD`/`LD_LIBRARY_PATH`/`DYLD_*`），非 `Devbox` 封 D-Bus/systemd，`restrict_network` 封容器引擎 socket。

### 8.2 出口代理、实时 Hold 审批与无绕过单次重放

- **`xai-grok-egress-proxy`**（`command/policy.rs`、`xai-grok-egress-proxy/src/`）：
  - 命令级 `NetworkPolicy` 仅 `Off` 与 `Proxy { port }` 两态；监听 `127.0.0.1:0`（最大 64 并发），每命令动态签发 32B `ProxyToken`（常量时间比对，命令终结立即吊销）；
  - Plain HTTP 拒 `TRACE`/`Transfer-Encoding`/`Expect`/`Content-Length > 0` 与流水线；CONNECT 拒 IP 字面量，解析 ≤ 64 KiB TLS ClientHello **拒收 ECH 扩展 `0xfe0d`（403）** 并强校验唯一匹配 SNI；全段公网 IP 校验（含 IPv4-mapped IPv6 与 NAT64 `64:ff9b::/96` SSRF 阻断）；
  - 实时暂停审批 `SandboxNetworkDecider`：每调用最多挂起 8 条 / 全局 16 条 / 最长 `600s`，按 `(call, host, port)` 合并；裁决序 `DenyRow > WebFetchDenylist > AllowRow/allowed_web_fetch_domains > SandboxCard`。
- **违例单次重放且无 unsandboxed 绕过**（`sandbox_gate.rs`、`result_path.rs`）：
  - 命令非零退出后经 `violation/coarse.rs` 解码与归因；`Protected`/`ProfileDeny`/`Setuid`/`Unattributed` 仅返回说明文本；可授权违例发 `SandboxCard`（作用域受 `ToolApprovalPolicy` 钳制：`AlwaysPrompt` 仅 `Call`、`GrantsAllowed` 限 `Call|Session|Workspace` 且 TTL ≤ 7 天、`UnattendedAllowed` 才开放 `Global`/`Never`）；
  - 批准后最多执行**单次重放（`ReplayBudget::One`）**，二次违例终止为 `RefusedUnderGrant`，**全链路不存在脱离沙箱绕过选项**；`Enforce` 下对 `workspaced.toml` 的编辑由 `refuse_mode_layer_write` 拦截。

---

## 九、审批交互、批内 1:1 配对与子代理权限传播

### 9.1 `AcpPrompter` 与批内残余处置

- **`AcpPrompter`**（`xai-grok-workspace/src/permission/prompter.rs:1-1057`）：`[ui].remember_tool_approvals == false`（默认）时剥离全部 8 个持久化选项；`AgentMessage`/`Tool` 仅展示 `allow-once`/`reject-once` 且 manager 强制降级伪造 always；Pager 支持 `Options` / `FollowupInput` / `PatternEdit`（Bash 按 `e` 编辑 glob，禁 catch-all，按 `Left`/`Right` 步进合法持久化词数）。
- **批内截断与严格 1:1 配对矩阵**（`tool_calls.rs:484-605, 1920-1985`）：

| 权限/门禁结果 | `ToolLoop` | 截断批内剩余工具 | `PermissionDenied` Hook | 残余工具与轮次行为 |
| :--- | :--- | :---: | :---: | :--- |
| `Decision::PolicyDeny` | `Continue` | **否** | **触发** | 当前推送失败 `tool_result`，后续照常执行，继续采样 |
| `PreToolUse` `Deny` / 改写非法 | `HookDenied` | **否** | 否 | 推送 `"Hook denied: ..."`，后续照常执行，继续采样 |
| `plan_mode_edit_gate` 拒绝 | `Continue` | **否** | 否 | 推送 plan 拒绝模板，后续照常执行，继续采样 |
| `Decision::Reject` | `PermissionReject` | **是** | **触发** | 跳过后续工具并逐个合成 `tool_result` 保持 1:1 配对，终止 Turn |
| `Decision::Cancelled` | `Cancelled` | **是** | 否 | 逐个合成取消 `tool_result` 保持 1:1 配对，终止 Turn |
| `Decision::FollowupMessage` | `FollowupMessage` | **是** | 否 | 逐个合成 `tool_result` 后注入用户纠偏轮继续采样 |

### 9.2 Subagent 共享 Actor 串行化与单调收窄

源码：`xai-grok-shell/src/agent/{subagent/mod.rs, subagent/handle_request.rs, config.rs}`、`xai-grok-subagent-resolution/src/{definition.rs, overrides.rs}`：
1. **复用父 `PermissionHandle::Actor` 天然串行化**：子代理克隆父 `permission_handle`（`owns_permission_manager = false`），共享 `yolo_state`/`auto_state`/`deny_read_globs`/会话授权与持久化存储；由于父 `PermissionManager` 单循环串行消费 `PermissionCommand`，多并发子代理审批天然串行化为单弹窗，并携带 `subagent_type`/`subagent_description`/`RequestPathContext`（如 worktree cwd）。
2. **安全降级与插件隔离**：插件来源子代理（`plugin_name.is_some()`）强制剥离非默认 `permissionMode`、`hooks` 与自建 `mcpServers`；未信任项目忽略内联 `hooks`；`yolo_disabled_by_policy()` 降级 `BypassPermissions → Default`；子代理因共享父 Actor 无法单方面越权开启 YOLO。
3. **能力交集与工具裁剪**：`intersect_capability_modes` 对运行时/角色/定义三层能力模式求交（`ReadOnly ∩ * = ReadOnly`、`ReadWrite ∩ Execute = ReadOnly`）；`apply_child_tool_policy` 按能力裁剪 `ToolKind`，超深度剥离 `Task`（及孤立后台工具），无条件剥离 `Workflow` 与 `ask_user_question`，workflow 子代理另剥离 `scheduler_*`；MCP 经 `McpInheritance` 过滤。

---

## 十、辅线 TypeScript（`grok-bot-0.18-reconstructed/`）权限差异对照

| 对比维度 | 主线官方 Rust（`crates/`） | 辅线 TypeScript（`grok-bot-0.18-reconstructed/`） |
| :--- | :--- | :--- |
| **执行形态与规则** | 单进程 `PermissionManager` + `CompiledPolicy`（Tree-sitter AST + libgit2 + symlink escalate-only） | 5 端分离 + Protobuf 逆向预检 RPC + fail-closed `AdminCommandDenylist`（防 `$'...'`/零宽字符绕过） |
| **宿主机工具双端校验** | 统一由 `PermissionManager` 管控，无独立宿主机/容器双控制器 | 严分 Box 工具与宿主机工具（`ExternalShell`/`ExternalRead`/`Copy*`）；宿主机由 3 态 `SandLocalToolPermissionController`（`never < ask < always`、10m TTL、`sha256(target)` 拒绝记忆 epoch）+ `local-exec-daemon` 磁盘账本双端校验 |
| **Auto 分类器与 TOCTOU** | 本地启发式预通道 + 侧向 LLM（`30s` 超时），4 档 Prompt + 10 项静态 `ClassifierSecurityFinding`，非交互 `3` 连/`20` 总熔断 | 纯远端后端 RPC `DashboardService.classifySandAutoReview`（`10s` 超时，覆盖 7 表面）；执行前瞬间二次核验 `package.json`/脚本哈希 + `executionStateIdentity` + Chrome `displayStateIdentity` 防 TOCTOU；支持模型二阶段 `request_smart_mode_approval` 重试（24h MCP 审批缓存）与桌面挂起卡片 |
| **Plan Mode 白名单** | 仅精确 `<session_dir>/plan.md`（`ApplyPatch` 全禁，YOLO 下生效） | 允许全部 6 种 Markdown 后缀及 `.cursor/projects/*/canvases/*.canvas.tsx` |
| **Hooks 故障语义** | 全局 fail-open（唯退出码 `2` 无条件拒绝，`Broken` 剥离 `updatedInput`） | 按条配置 `failClosed: boolean`；远端 `preToolUse` `"ask"` 直接阻断；Shell `"ask"` 走 `ShellArgs.hookApprovalRequirement` |
| **OS 沙箱与降级** | CLI `nono`+`bwrap`+seccomp / Daemon macOS Seatbelt + `EgressProxy`，单次重放且**无 unsandboxed 绕过** | 外部原生 sandbox helper + 3 层合并格（`teamAdmin > perRepo > perUser + hardcoded`）+ `CURSOR_FORCED_SHELL_EGRESS`；升级目标含 `INSECURE_NONE` 脱沙箱路径 |

---

## 十一、核心源码路径与关键符号索引

| 领域 | 源码路径（相对 `G:\BACK\code\agent\grok-build\`） | 核心符号 |
| :--- | :--- | :--- |
| **配置与 Ed25519 签名治理** | `crates/codegen/xai-grok-config/src/{config_layers, env_overlay, signed_policy, config_requirements, macos_managed, sandbox_mode}.rs`、`crates/codegen/xai-grok-cloud-config/src/managed_config/` | `OVERLAY_ALLOW_PATHS`, `EMBEDDED_DEPLOYMENT_CONFIG_PUBKEYS`, `rollback_floor`, `managed_policy_gate`, `SandboxMode` |
| **规则引擎、Trust 与 Bash AST** | `crates/codegen/xai-grok-permission-rules/src/{types, rules, resolution, policy, gate_preflight, trust, folder_trust, bash_command_splitting, bash_permission_script, env_risk, exec_risk, git_content_filters, shell_access}.rs`、`managed_policy/` | `AccessKind`, `RuleAction`, `PromptPolicy`, `CompiledPolicy`, `GatePreflight`, `yolo_policy_lock`, `EXEC_VEHICLE_HEADS`, `ProtectedEditReason`, `ManagedPolicy`, `workspace_key` |
| **PermissionManager 与 Auto Mode** | `crates/codegen/xai-grok-workspace/src/permission/{manager/mod, grants, grants/bash_grants, state, prompter, hub_gate, hub_permission, sandbox_gate, sandbox_network, managed_hooks}.rs`、`auto_mode/{mod, routine_git, security_findings}.rs` | `PermissionManager`, `auto_mode_fast_path`, `HeuristicPermissionClassifier`, `LlmPermissionClassifier`, `ClassifierSecurityFinding`, `AUTO_DENY_CONSECUTIVE_LIMIT`, `AUTO_DENY_TOTAL_LIMIT`, `AcpPrompter`, `ToolApprovalPolicy` |
| **工具流水线、Plan 与 Subagent** | `crates/codegen/xai-grok-shell/src/session/acp_session_impl/{tool_calls, mcp_file_input, mcp_argument_coercion, spawn, child_tool_projection}.rs`、`xai-grok-shell/src/agent/subagent/{mod, handle_request}.rs`、`xai-grok-subagent-resolution/src/{definition, overrides}.rs`、`xai-grok-tools/src/{permission_access, tool_taxonomy, util/read_policy}.rs` | `plan_mode_edit_gate`, `validate_hook_rewrite`, `McpFileBatchBudget`, `access_kind_for_resolved_tool`, `intersect_capability_modes`, `apply_child_tool_policy` |
| **Hooks 与 OS 沙箱 / 出口代理** | `crates/codegen/xai-grok-hooks/src/{dispatcher, matcher, discovery, runner/{command, http}}.rs`、`crates/codegen/xai-grok-sandbox/src/{lib, profiles, hook_write_deny, runtime_sockets, command/{policy, protected, git_config, env, grant_store}}.rs`、`crates/codegen/xai-grok-egress-proxy/src/` | `HookHealth::Broken`, `HookProvenance`, `SandboxLaunch`, `HARD_LINK_SCAN_LIMIT`, `ProxyToken`, `SandboxNetworkDecider`, `ReplayBudget::One` |
| **辅线 TypeScript** | `grok-bot-0.18-reconstructed/source/{packages/local-exec/services/admin-command-denylist.ts, host/extensions/local-tool-permission/local-tool-permission-controller.ts, host/extensions/auto-review/sand-backend-smart-mode-classifier-exec.ts, packages/agent/tools/sand-shell-auto-review-enrichment.ts, packages/shell-exec/sandbox/}` | `AdminCommandDenylist`, `SandLocalToolPermissionController`, `SmartModeClassifier`, `executionStateIdentity`, `displayStateIdentity` |
