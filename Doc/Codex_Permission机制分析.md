# OpenAI Codex Permission（权限）机制分析

- **分析目标**：`D:\Code\Github\codex`（核心 Rust 实现 `codex-rs/`，附顶层 `sdk/typescript/` 透传层）
- **路径约定**：除显式标明 `sdk/typescript/...`（相对于 `D:\Code\Github\codex\`）外，文中相对路径均相对于 `D:\Code\Github\codex\codex-rs\`

---

## 一、核心权限架构共识与安全不变量

OpenAI Codex 的工具权限体系并非单一的“是否弹窗”门控，而是由 **托管约束与信任基线（Requirements + Trust + PermissionProfile）→ 静态规则与危险启发式（ExecPolicy）→ Hook 拦截/改写（PreToolUse / PermissionRequest）→ 沙箱优先执行（Sandbox-First）→ 拒绝启发式检测与二次提权重试（ToolOrchestrator）→ 分层审核路由（Hook / Guardian / Human）** 构成的纵深防御管线。

源码层面强制维持以下十条核心安全不变量：

| # | 共识维度 | 核心不变量 | 实现机制与源码定位 |
| :--- | :--- | :--- | :--- |
| 1 | **沙箱优先 + 拒绝启发式 + 二次提权重试** | 命令与补丁默认先在平台强沙箱内执行；仅当执行失败被判定疑似沙箱拒绝且策略允许提权（或托管网络拒绝）时，才发起二次审批并按需提权重试 | `ToolOrchestrator::run`（`core/src/tools/orchestrator.rs:114-566`）；`is_likely_sandbox_denied`（`sandboxing/src/denial.rs:13-72`） |
| 2 | **`denied_read` 绝不移除沙箱** | 存在任何读拒绝规则（`has_denied_reads`）时，全链路永不退化为 `SandboxType::None` 无沙箱执行 | ① `sandbox_override_for_first_attempt`（`core/src/tools/sandboxing.rs:261-294`）永不返回 `BypassSandboxFirstAttempt`，仅走 `EscalatedSandboxWithRestrictions`（`for_approved_command` 放宽写根但保留读拒绝，校验 `ensure_native_sandbox` 与远端 `linux_approved_root_write_preserves_restrictions`）；② 重试阶段（`orchestrator.rs:437-446, 481-501`）非网络失败直接拒试，网络重试复用 `initial_attempt` 原沙箱；③ `preparation.rs:110-129` 在 `has_denied_reads` + Guardian + `RequireEscalated` 下对已存 `Skip { bypass_sandbox: true }` 强制重审；④ `ConfigRequirements` 禁止 `DangerFullAccess`/`ExternalSandbox`；⑤ `write_stdin` 硬拒绝已绕过沙箱或策略漂移的终端写入 |
| 3 | **Guardian 沙箱批准绝不预批无沙箱重试** | Guardian 判决仅覆盖当时被审查的沙箱权限边界；一旦命令在沙箱内失败并尝试升级为无沙箱重试，必须重新审核且禁读异步缓存 | `orchestrator.rs:459-467`：`retry_preapproved` 显式只认 `ApprovalResolutionSource::User \| Hook`，排除 `Guardian`；重试强制 `require_fresh_review` |
| 4 | **目标执行环境在 `PreToolUse` 前锁定** | 确定工具目标执行环境先于 `PreToolUse` Hook 运行，禁止 Hook 通过参数改写偷换执行环境（本地 ↔ 远端/容器） | `ToolRegistry::dispatch_any_with_state`（`core/src/tools/registry.rs:899-906`）；`with_updated_hook_input` 保留环境绑定 |
| 5 | **Hook 改写参数必须清空预审与探针缓存** | 一旦 `PreToolUse` 通过 `updatedInput` 修改载荷，立即清空服务端预评分、观测探针与密文载荷，杜绝“旧参数预审、新参数执行” TOCTOU | `core/src/tools/registry.rs:907-928, 1209-1251`：`serving_assessment = None`、`guardian_probe = None`、`encrypted_content = None` |
| 6 | **`NeedsHumanApproval` 不可绕过** | 托管规则 `prompt-user`（`Decision::PromptUser`）触发的人工检查点，严禁被 Hook `Allow`、Guardian 自动审核或 `ApprovalStore` 缓存旁路 | `core/src/tools/approvals.rs:527-642, 695-706, 810-872`：忽略 Hook `Allow`（仍接受 `Deny`）；禁走 Guardian；禁读写缓存；发 `ExecApprovalKind::HumanCommand` + 全新 UUID 并剥离 `network_approval_context`/`proposed_execpolicy_amendment`，限定 `[Approved, Denied, Abort]`；审批前后双跑 `check_approval_requirement`，批准后若 `cancellation_token` 已触发则强转 `Abort` |
| 7 | **环境侧 Hook 只能收紧不可放行** | 来自远端/受管执行环境的 `PermissionRequest` Hook 仅允许 `Deny`，其返回的 `Allow` 会被控制器强制剥离 | `hooks/src/events/permission_request.rs:235-243`（`HandlerSourcePath::Environment` 禁 `Allow`） |
| 8 | **无沙箱 `apply_patch` 禁止跟随符号链接** | 绕过沙箱直接落盘修改文件时，强制关闭符号链接跟踪，防止工作区内软链越权覆盖外部敏感文件 | `core/src/tools/runtimes/apply_patch.rs`：`ApplyPatchOptions { follow_symlinks: false }` |
| 9 | **动态授权与 `strict_auto_review` 原子绑定** | `request_permissions` 授予的额外权限与强制自动审核标志共享同一互斥体，禁止调用方观测到新授权却漏掉审核要求 | `core/src/session/turn_context.rs:547-632, 1039-1042`（`TurnGrants` 原子提交） |
| 10 | **子代理权限单调非增与根授权防伪造** | 子代理角色只能禁用工具/能力不可扩张权限；历史子代理恢复时与父级实时权限取交集；子代理 Guardian 使用宿主机独立投影的根用户授权快照 | `core/src/agent/{child_config.rs, role.rs, control/spawn.rs, control/user_authorization.rs}`；`intersect_effective_permission_profiles`；`GuardianRootSnapshot` |

---

## 二、权限模型、策略体系与配置约束

### 2.1 `AskForApproval` 与 `ApprovalsReviewer`

1. **`AskForApproval`**（`protocol/src/protocol.rs:1173-1236`，`#[serde(rename_all = "kebab-case")]`）：
   - **`UnlessTrusted`**（序列化 `"untrusted"`）：未信任项目策略。除显式 ExecPolicy `allow` 规则放行外，所有命令均需审批。
   - **`OnRequest`**（序列化 `"on-request"`，**默认变体**，兼容别名 `#[serde(alias = "on-failure")]`）：历史 `on-failure` 已合并入 `OnRequest`。在受限沙箱下常规命令免弹窗直接入沙箱执行；仅在模型显式要求提权、命中规则/危险命令启发式或托管网络拦截时触发审批。
   - **`Granular(GranularApprovalConfig)`**（序列化 `"granular"`）：按审批通道细粒度控制；任一字段为 `false` 时，对应通道不再弹窗而是直接自动拒绝：
     - `sandbox_approval: bool`：沙箱提权、内联 `with_additional_permissions` 与 `require_escalated`；
     - `rules: bool`：ExecPolicy `prompt` / `prompt-user` 规则触发的审批；
     - `skill_approval: bool`（默认 `false`）：技能脚本执行审批（`allows_skill_approval()`）；
     - `request_permissions: bool`（默认 `false`）：`request_permissions` 工具审批；
     - `mcp_elicitations: bool`：MCP Elicitation 弹窗。
   - **`Never`**（序列化 `"never"`）：永不向用户发起审批请求；命中需要审批的规则、提权或危险命令直接转为 `Forbidden` 并向模型返回失败信息。
2. **`ApprovalsReviewer`**（`protocol/src/config_types.rs:195-202`）：
   - **`User`**（`"user"`）：路由至人工交互审批；
   - **`AutoReview`**（`"auto_review"`，兼容别名 `#[serde(alias = "guardian_subagent")]`）：路由至 Guardian 自动审核子系统。

### 2.2 沙箱与规范权限模型（`PermissionProfile` / `FileSystemSandboxPolicy` / `NetworkSandboxPolicy`）

1. **传统兼容层 `SandboxPolicy`**（`protocol/src/protocol.rs:1260-1308`）：
   - `DangerFullAccess`（`"danger-full-access"`）：全盘读写 + 全网络访问；
   - `ReadOnly { network_access: bool }`（`"read-only"`）：全盘只读，默认断网；
   - `ExternalSandbox { network_access: NetworkAccess }`（`"external-sandbox"`）：宿主外容器已提供 FS 隔离，Codex 不再叠加本地 FS 沙箱，仅约束网络（`Restricted | Enabled`）；
   - `WorkspaceWrite { writable_roots, network_access, exclude_tmpdir_env_var, exclude_slash_tmp }`（`"workspace-write"`）：默认含 `cwd`、Unix `/tmp` 与 `$TMPDIR`，自动通过 `default_read_only_subpaths_for_writable_root` 对工作区敏感元数据目录降为只读。
2. **规范统一模型 `PermissionProfile`**（`protocol/src/models.rs:416-442`、`protocol/src/permissions.rs:51-105, 265-269, 1035-1116`）：
   - 顶层变体：`Managed { file_system: FileSystemPermissions, network: NetworkSandboxPolicy }` | `Disabled` | `External { network: NetworkSandboxPolicy }`。
   - **`FileSystemSandboxPolicy`**：
     - `kind`：`Restricted | Unrestricted | ExternalSandbox`；
     - `entries: Vec<FileSystemSandboxEntry>`：路径支持 `FileSystemPath::{Path, Special(Root|Cwd|ProjectRoots|Tmpdir|SlashTmp|CodexHome|...), Glob}`（带 `glob_scan_max_depth`）；访问级别为 `FileSystemAccessMode::{None, Read, Write}`；
     - **规则冲突裁决优先级**：按 `lexical_depth` 路径更深者胜出；同深度严格 **`Deny (None) > Write > Read`**；
     - **受保护工作区元数据目录**：`PROTECTED_METADATA_PATH_NAMES = &[".git", ".agents", ".codex", ".aws"]`（`protocol/src/permissions.rs:51-90`）。在 `Restricted` 策略下，即使落于可写根内，`forbidden_agent_metadata_write()` 仍默认阻断写入，除非策略显式为该路径配置了 `Write` 权限，防止通过 `.git/hooks`、`.codex/config.toml` 或凭证目录提权。
   - **内置与自定义命名 Profile**（`config/src/permissions_toml.rs:40-108`、`core/src/config/permission_profile_catalog.rs`）：
     - 内置 ID：`":read-only"`、`":workspace"`、`":danger-full-access"`；
     - 支持在 `[permissions.<id>]` 定义并经 `extends` 继承（加载期做环检测），由 `default_permissions` 选用；
     - 提供 `intersect_effective_permission_profiles`（`protocol/src/permission_profile_intersection.rs`）与 `intersect_with_read_only()` 计算权限交集，供子代理恢复与 Guardian 审核器降权使用。

### 2.3 企业/托管强制约束（`ConfigRequirements`）、项目信任与工具准入

1. **四层 Requirements 合并栈**（`config/src/requirements_layers/stack.rs`、`config/src/loader/managed_requirements.rs`、`config/src/constraint.rs:63-184`）：
   - 从低到高叠加：**`System` → `Cloud` → `Legacy` → `Admin`（如 macOS MDM）**；
   - 所有受控字段包装在 `ConstrainedWithSource<T>` 中，阻止用户配置、CLI 参数或会话/Turn 覆盖突破边界。
   - 核心强制项（`config/src/config_requirements.rs`、`core/src/config/requirements.rs`）：
     - `allowed_approval_policies`、`allowed_approvals_reviewers`、`allowed_permission_profiles`；
     - `allowed_sandbox_modes`（**必须始终包含 `read-only`** 作为不可移除的降级安全底线）；
     - `filesystem.deny_read`（非空时自动封锁 `DangerFullAccess` 与 `ExternalSandbox`）；
     - `windows`：`allowed_sandbox_implementations` / `allow_mxc` / `require_mxc`；
     - `allow_managed_hooks_only`（开启后彻底丢弃用户、项目与插件层 Hook）；
     - `mcp_servers`（托管 MCP 白名单）与 `apps.<id>.tools.<tool>.approval_mode`；
     - `rules`（`RequirementsExecPolicy`）：托管 TOML 命令规则，**显式禁止 `decision = "allow"`**，仅允许 `prompt` / `prompt-user` / `forbidden`；
     - `network`（托管网络代理策略、域名/端口白黑名单、`dangerously_allow_all_unix_sockets` 等）；
     - `auto_review`：`required_on_models`（命中模型强制启用 Guardian 且不可退回人工）、`ignore_rules`（命中模型忽略全部用户 `allow` 前缀规则）；
     - `guardian_policy_config` / `guardian_extra_policy`（托管 Guardian 附加安全策略提示与阈值）。
2. **Workspace / Project Trust**（`config/src/project_trust.rs`、`config/src/loader/mod.rs:104-117, 390-453`）：
   - 信任查找顺序：`cwd canonical` → `cwd original` → `git repo_root canonical` → `git repo_root original`；
   - 未信任项目（`Untrusted`）**直接跳过仓库内 `.codex/config.toml` 与 `.rules` 层**；
   - 即便项目受信任，项目本地配置仍经 `PROJECT_LOCAL_CONFIG_DENYLIST` 剥离可引发命令执行或沙箱逃逸的高危键。
3. **`ToolPolicy` 与 `strict_3p_tools`**（`ext/extension-api/src/tool_policy.rs:10-44`、`core/src/tools/spec_plan.rs:191-197, 243-253, 602-624`）：
   - `ToolPolicy` 在工具注册/路由期限定 `allowed_tools`、`require_managed_sandbox` 与 `expose_additional_permissions`；
   - `strict_3p_tools` 强制将 `is_third_party_tool() == true` 的 MCP 与 Dynamic Tools 压入 `ToolExposure::Deferred` 或按准入计划过滤。

---

## 三、`ExecPolicy`（Starlark 规则引擎）与命令安全分析

### 3.1 决策格（Decision Lattice）与规则语法

- **四态偏序 `Decision`**（`execpolicy-rules/src/decision.rs:9-19`）：
  $$\text{Allow} < \text{Prompt} < \text{PromptUser}\ (\text{"prompt-user"}) < \text{Forbidden}$$
  多条规则命中或多段子命令合并时统一以 `.max()` 保守折叠为最严格裁决。`PromptUser` **仅**可由托管 `RequirementsExecPolicy`（TOML）声明，普通 Starlark `.rules` 无法构造或覆盖托管检查点。
- **Starlark Builtins**（`execpolicy/src/parser.rs:332-461`、`execpolicy-rules/src/{rule.rs, policy.rs, executable_name.rs}`）：
  1. `prefix_rule(pattern=[...], decision="allow"|"prompt"|"forbidden", justification=..., match=[...], not_match=[...])`：
     - 支持字面量 token 与联合数组 `["a", "b"]`；
     - 可执行名支持 `canonical_matching`（Unicode NFD 规范化 + casefold + 路径剥离）；
     - **解析期自检**：`match` 与 `not_match` 断言在规则文件加载阶段即强制运行，任一失败直接拒载整份规则文件。
  2. `network_rule(host=..., protocol="http"|"https"|"socks5_tcp"|"socks5_udp", decision="allow"|"forbidden", justification=...)`：
     - 仅接受精确主机名，**严禁通配符**。
  3. `host_executable(name=..., paths=[...])`：将规则逻辑名映射至宿主机允许的真实绝对路径（配合 `MatchOptions { resolve_host_executables: true }` 校验）。

### 3.2 加载层次、原子写回、模型隔离与策略继承

1. **规则加载**（`core/src/exec_policy.rs:288-342`）：按启用配置层（未信任项目层自动剔除）加载 `<layer_dir>/rules/*.rules`，叠加托管 `requirements.exec_policy` 与环境级 `environment_policy`（`current_for_environment`）。
2. **Amendment 持久化与严格时序不变量**（`core/src/exec_policy.rs:519-809`、`execpolicy/src/amend.rs:152-198`）：
   - `ExecPolicyManager` 使用 `ArcSwap<Policy>` + 进程内 `Semaphore(1)` + OS 文件锁（`file.lock()`）追加写入 `$CODEX_HOME/rules/default.rules`；
   - **安全写盘时序**：网络拒绝（`NetworkPolicyRuleAction::Deny` → `Decision::Forbidden`）**先更新内存 `ArcSwap` 立即生效，再写盘**（fail-closed）；`Allow` 规则（命令前缀或网络允许）**先落盘成功，再更新内存 `ArcSwap`**（防写盘失败产生幽灵放行）。
3. **模型隔离与继承校验**：
   - `AllowPrefixRules::IgnoreForCyberModel`（`core/src/exec_policy/model_policy.rs`、`core/src/session/turn_context.rs:802-818`）：当前模型属于 `MODEL_SPECIALTY_CYBER` 或命中 `requirements.auto_review.ignore_rules` 时，运行期剥离全部 `Allow` 前缀规则，并置 `auto_amendment_allowed = false`；
   - `InheritedExecPolicy`（`core/src/exec_policy/inheritance.rs`、`execpolicy-rules/src/policy.rs:199-257`）：通过 `preserves_managed_requirements()` 确保继承链不削弱托管策略。

### 3.3 命令拆解、未匹配回退、危险启发式与禁用前缀黑名单

1. **AST 命令拆解与非纯结构降级**（`core/src/exec_policy.rs:974-1014`、`shell-command/src/{bash.rs, powershell.rs}`、`core/src/exec_policy/executable_identity.rs:15-102`）：
   - **POSIX**：`parse_shell_lc_plain_commands`（`tree-sitter-bash`）仅拆解纯字面量词序列及 `&&` / `||` / `;` / `|`；凡含重定向、命令替换 `$(...)`/反引号、变量展开、子 shell、函数定义等非纯结构，一律放弃拆分并将完整 shell 命令整体评估；
   - **Windows**：按 `DangerousCommandPlatform::Windows` 调用 `extract_powershell_command` + `parse_powershell_script_into_plain_commands`（PowerShell tree-sitter），区分 `PowerShellLiteral` 与 `PowerShell`；
   - 解析首词真实可执行身份（`executable_identity.rs`）防二进制伪装。
2. **无“已知安全命令白名单”与未匹配回退矩阵**（`core/src/exec_policy.rs:446-515, 868-953`）：
   - Codex 不维护静态安全命令白名单。未显式命中的子命令进入 `render_decision_for_unmatched_command_for_platform`：
     - 命中危险命令启发式或 Windows 受限 FS 下 `WindowsSandboxLevel::Disabled` → `Never` 返回 `Forbidden`，其余策略返回 `Prompt`；
     - 否则：`Never` → `Allow`（交沙箱兜底）；`UnlessTrusted` → `Prompt`；`OnRequest` / `Granular` → 若 FS 为 `Unrestricted | ExternalSandbox` 则 `Allow`，若 `Restricted` 则看 `sandbox_permissions.requests_sandbox_override()`（请求提权则 `Prompt`，否则 `Allow` 入沙箱）。
   - **全段显式命中才允许 `bypass_sandbox`**：仅当拆分出的**全部子命令**均命中显式 ExecPolicy `Allow` 规则时，才产出 `ExecApprovalRequirement::Skip { bypass_sandbox: true }`；任意一段靠回退放行则 `bypass_sandbox = false`。
   - **`Granular { sandbox_approval: false }` 下的危险命令保护**：允许在当前权限内就危险命令本身弹窗确认，但强制置 `proposed_execpolicy_amendment = None`，阻断由此生成绕过沙箱的持久 `allow` 规则。
3. **危险命令启发式**（`shell-command/src/command_safety/{mod.rs, is_dangerous_command.rs, windows_dangerous_commands.rs}`）：
   - 递归剥离 `sudo`/`env`/`timeout` 等包装器（最大深度 8）并展开 `bash -lc`；
   - POSIX 识别 `rm -f/-rf`、破坏性 `git reset --hard` / `git clean -fd` / `git checkout --` 等；Windows 识别 `Remove-Item -Force`、`del /f`、`rd /s /q`、`Start-Process`/URL ShellExecute 等。
4. **`BANNED_PREFIX_SUGGESTIONS` 与 Amendment 推导**（`core/src/exec_policy.rs:64-153, 1026-1120`）：
   - 静态禁止 **88 个宽泛壳/解释器/包管理器前缀**，包含：`/bin/bash`, `/bin/sh`, `/bin/zsh`, `bash`, `sh`, `zsh`, `dash`, `fish`, `ksh`（含 `-c`/`-lc`）、`cmd`/`cmd.exe`（含 `/c`/`/k`）、`powershell`/`powershell.exe`/`pwsh`（含 `-Command`/`-EncodedCommand`/`-File`/`-c`/`-e`/`-ec`/`-f`）、`python`/`python3`/`py`/`pypy`/`pypy3`/`pythonw`/`pyw`（含 `-`/`-c`/`-3`）、`node`/`nodejs`/`bun`/`deno`（含 `-e`/`eval`/`run`）、`npm run`/`pnpm run`/`yarn run`、`perl`/`php`/`ruby`/`lua`/`julia`/`Rscript`/`osascript`、`env`、`git`、`rm`、`sudo`。
   - 模型通过 `prefix_rule` 提议规则时，须通过 `derive_requested_execpolicy_amendment_from_prefix_rule` 校验不在黑名单且确能覆盖所有子命令、不冲突更严规则；无显式规则命中时按场景由 `try_derive_execpolicy_amendment_for_prompt_rules` 或 `try_derive_execpolicy_amendment_for_allow_rules` 推导安全前缀。

---

## 四、`ToolOrchestrator`、`ToolRuntime` 与平台沙箱架构

### 4.1 核心 Trait、状态与 `ApprovalStore` 会话缓存

1. **`ExecApprovalRequirement`**（`core/src/tools/sandboxing.rs:164-201`）：
   - `Skip { bypass_sandbox: bool, proposed_execpolicy_amendment: Option<ExecPolicyAmendment> }`
   - `NeedsApproval { reason: Option<String>, proposed_execpolicy_amendment: Option<ExecPolicyAmendment> }`
   - `NeedsHumanApproval { reason: Option<String> }`
   - `Forbidden { reason: String }`
2. **三大执行期 Trait**（`core/src/tools/sandboxing.rs:345-425`）：
   - `Approvable<Req>`：`sandbox_permissions`、`should_bypass_approval`、`exec_approval_requirement`、`wants_no_sandbox_approval`（默认：`UnlessTrusted => true`、`Granular(c) => c.sandbox_approval`、`OnRequest => false`、`Never => false`）、`approval_action`；
   - `Sandboxable`：`sandbox_preference() -> SandboxablePreference`（`Auto | Require | Forbid`）、`escalate_on_failure() -> bool`（默认 `true`）；
   - `ToolRuntime<Req, Out>: Approvable<Req> + Sandboxable`：`command_approval`、`turn_environment`、`uses_executor_managed_process_sandbox`、`network_approval_spec`、`sandbox_cwd`、`run(req, attempt, ctx)`。
3. **`ApprovalStore` 缓存与失效规则**（`core/src/tools/sandboxing.rs:49-126`、`core/src/tools/approvals.rs:170-175, 285-323, 858-871, 929-945`、`core/src/command_canonicalization.rs:1-38`）：
   - **支持缓存**：
     - `ExecCommand`：键为 `(ApprovalCacheKey::ExecCommand(UnifiedExecApprovalKey), Option<exec_policy.fingerprint()>)`。命令先经 `canonicalize_command_for_approval` 规范化（纯 bash 去壳展开；复杂 bash/PowerShell 包装为 `["__codex_shell_script__", mode, script]` / `["__codex_powershell_script__", script]`）；绑定环境托管 `RequirementsExecPolicy::fingerprint()`，托管规则变化即自动失效；
     - `ApplyPatch`：拆分为逐路径 `ApprovalCacheKey::ApplyPatch { environment_id, path }`，所有受影响路径均命中 `ApprovedForSession` 方免弹窗，一次会话批准拆解写入所有路径供后续子集复用。
   - **明确不走通用 `ApprovalStore`**：`NeedsHumanApproval`（禁缓存）、`WriteStdin`（永不缓存）、`RequestPermissions`（写入 `TurnGrants`）；`McpToolCall` 使用专用 `McpToolApprovalKey`；`NetworkAccess` 使用 `NetworkApprovalService` 专用集合。

### 4.2 `SandboxOverride` 与四类平台沙箱后端

1. **`SandboxOverride`**（`protocol/src/sandbox.rs`、`core/src/tools/sandboxing.rs:261-294`）：
   - `NoOverride`：遵守环境有效 `PermissionProfile`；
   - `BypassSandboxFirstAttempt`：仅当 `!has_denied_reads` 且（`Skip { bypass_sandbox: true }` 或 `RequireEscalated`）时首次尝试置 `SandboxType::None`；
   - `EscalatedSandboxWithRestrictions`：当 `has_denied_reads && RequireEscalated && already_approved` 时，以 `baseline.for_approved_command(&policy_context)` 放宽写权限但完整保留所有 `deny_read` 条目，强制经 `ensure_native_sandbox` 运行于原生沙箱。
2. **平台沙箱后端矩阵**：

| 平台 | 沙箱后端 | 源码位置 | 核心隔离机制与安全边界 |
| :--- | :--- | :--- | :--- |
| **macOS** | Seatbelt (`/usr/bin/sandbox-exec`) | `sandboxing/src/seatbelt.rs` | 硬编码绝对路径防 PATH 劫持；基于 `.sbpl` 模板与参数化路径绑定生成 `Process` / `ProcessWithInheritedTerminal` / `FileSystemHelper` Profile；托管网络下仅放通本地代理环回端口及白名单 `AF_UNIX` socket |
| **Linux** | Bubblewrap (`bwrap`) + Seccomp-BPF（+ Legacy Landlock） | `sandboxing/src/{linux.rs, bwrap.rs}`、`linux-sandbox/src/seccomp.rs` | 自调用 `codex-linux-sandbox`；默认用 `bwrap`（mount/user/net/pid namespace，WSL1 报 `Wsl1UnsupportedForBubblewrap`）实现细粒度 FS（含 `deny_read` 遮蔽）与网络隔离；叠加 `PR_SET_NO_NEW_PRIVS` + Seccomp-BPF（覆盖 x86_64 x32 位 `0x4000_0000`）封锁 `ptrace`、`process_vm_{readv,writev}`、`request_key`、`io_uring_*`（防绕过 `socket()` 建 `AF_VSOCK`）及非代理网络，并在受限 FS 下拦截 VM sockets（防 WSL2 interop 逃逸）；`--use-legacy-landlock` 仅兼容保留，**不支持**托管网络或受限读 |
| **Windows (MXC)** | Process Container (`mxc-sandbox`) | `sandboxing/src/windows_mxc.rs`、`mxc-sandbox/src/policy.rs` | 基于 Windows PSEC / `mxc_sdk::v1::ContainerRequest` 原生进程容器，直接映射内核级 `FilesystemPolicy` + 独立监听代理 `NetworkPolicy`（`DedicatedListeners`）；对不存在的 `deny_read` 父目录先创建并写入 `.chatgptcreated` 哨兵标记防容器内先建后读 |
| **Windows (Token / Elevated)** | RestrictedToken / Elevated ACL | `sandboxing/src/windows.rs`、`windows-sandbox-rs/src/deny_read_acl.rs` | 非提权 `WindowsRestrictedToken`（`WRITE_RESTRICTED` + 能力 SID）在存在任何 `deny_read` 或受限读策略时**直接 fail-closed 拒跑**；提权模式 `WindowsSandboxLevel::Elevated` 通过 `apply_deny_read_acls` 对词法路径与 canonical 重解析点双目标加 deny-read ACE（缺失路径物化为目录、失败回滚、禁对卷根加 ACE） |

### 4.3 `ToolOrchestrator::run` 全链路裁决与沙箱拒绝启发式

```mermaid
flowchart TD
  A["1. 解析环境 & 计算 ExecApprovalRequirement"] --> B{"requirement?"}
  B -- "Forbidden" --> E1["返回 ToolError::Rejected"]
  B -- "Skip && !strict_auto_review" --> S1["免首次审批 (记 Config 遥测)"]
  B -- "NeedsApproval / NeedsHumanApproval / strict_auto_review" --> AP1["Session::request_approval()"]
  AP1 --> S1
  S1 --> OVR["计算 SandboxOverride\n(has_denied_reads 永不 Bypass)"]
  OVR --> R1["Attempt 1: run_attempt (绑定 NetworkApproval)"]
  R1 -- "Ok(out)" --> OK["返回 OrchestratorRunResult"]
  R1 -- "Err != SandboxErr::Denied" --> E2["记录 sandbox_outcome, 返回错误"]
  R1 -- "Err(SandboxErr::Denied)" --> C1{"escalate_on_failure()\n&& (wants_no_sandbox_approval\n|| OnRequest网络拦截)?"}
  C1 -- "否" --> E3["直接返回沙箱拒绝错误"]
  C1 -- "是" --> C2{"has_denied_reads &&\n!network_approval?"}
  C2 -- "是" --> E4["硬拒无沙箱重试 (守护 deny_read)"]
  C2 -- "否" --> P{"bypass_retry_approval?\n(!human_once && !strict_auto_review &&\n!network && source in {User, Hook})"}
  P -- "否 (含 Guardian 首次批准)" --> AP2["二次审批\n(!has_denied_reads 时改置 RequireEscalated;\nhuman_once+network 先审网络再审人)"]
  P -- "是" --> R2
  AP2 --> R2["Attempt 2:\n!has_denied_reads -> SandboxType::None\nhas_denied_reads(网络) -> 复用原沙箱"]
  R2 --> OK
```

- **沙箱拒绝启发式 `is_likely_sandbox_denied`**（`sandboxing/src/denial.rs:13-72`）精确求值顺序：
  1. `sandbox_type == SandboxType::None || exec_output.exit_code == 0` → `false`；
  2. `is_likely_executor_managed_sandbox_denied`：检查 `stderr` / `stdout` / `aggregated_output`（转小写）是否包含 7 关键词之一：`"operation not permitted"`, `"permission denied"`, `"read-only file system"`, `"seccomp"`, `"sandbox"`, `"landlock"`, `"failed to write file"` → 命中即返回 `true`；
  3. 命中快速排除码 `QUICK_REJECT_EXIT_CODES = [2, 126, 127]`（语法错/不可执行/命令不存在）→ `false`；
  4. Unix 下 `sandbox_type == SandboxType::LinuxSeccomp && exit_code == 128 + libc::SIGSYS` → `true`；
  5. 其余返回 `false`。命中拒绝后经 `record_filesystem_sandbox_violation`（`sandboxing/src/violation.rs:11-288`）提取违例路径上报遥测。
- **二次审批一致性保障**（`orchestrator.rs:481-516`）：
  - `!has_denied_reads` 重试前将 `ApprovalAction::ExecCommand` 原地覆写为 `sandbox_permissions = RequireEscalated` 且 `additional_permissions = None`，确保审核对象、缓存键与最终无沙箱执行完全一致；
  - `human_once && network_approval_context.is_some()` 时拆分两步审批：先以 `exec_requirement = None` 审网络规则，再以 `NeedsHumanApproval` 要求人工批准命令。

---

## 五、各类工具的专项权限处理机制

### 5.1 Shell / `exec_command` 与 `write_stdin`（Unified Exec）

- **`exec_command`**（`core/src/tools/handlers/unified_exec/{preparation.rs, exec_command.rs}`、`core/src/tools/runtimes/unified_exec.rs`）：
  - 解析 `sandbox_permissions`（`UseDefault | WithAdditionalPermissions | RequireEscalated`）、`additional_permissions`、`justification`、`prefix_rule`；
  - 若请求的附加权限已被 `request_permissions` 预先授予（`apply_granted_turn_permissions` / `implicit_granted_permissions`），置 `permissions_preapproved` 并按 `UseDefault` 送入 ExecPolicy；
  - `UnifiedExecRuntime` 采用默认 `wants_no_sandbox_approval`（`OnRequest` 返回 `false`，沙箱失败不自动弹无沙箱重试，除非显式提权或托管网络拦截）；
  - 启动 PTY 时将宿主机权威的 `TerminalPermissions` / `TerminalPolicy`（启动沙箱状态、附加/授予权限、策略快照）绑定至进程表。
- **`write_stdin` 非空写入复审**（`core/src/unified_exec/stdin_approval.rs`、`core/src/unified_exec/process_manager.rs:888-971`、`core/src/tools/approvals.rs:578-593, 873-907`）：
  - 受 `Feature::WriteStdinApproval` 门控；空 `chars` 轮询直接放行，非空输入触发复审检查：
    1. **硬拒绝**：`has_denied_reads` 且 PTY 已绕过沙箱或 FS 策略漂移；或负载含 `NUL` 字节 / 超过 **`MAX_STDIN_APPROVAL_BYTES = 8_000`**（防审核器截断绕过）；或保留权限越界且 `AskForApproval::Never`（无 `strict_auto_review`）/ `Granular { sandbox_approval: false }`；
    2. **复审触发**：目标 PTY 为提权/无沙箱终端、携带额外/Agent 授予权限，或当前会话权限较 PTY 启动时发生**策略漂移（Policy Drift）**；
    3. **防 TOCTOU 与禁缓存**：发出 `ExecApprovalKind::WriteStdin`、`available_decisions = [Approved, Abort]`、**永不缓存**；批准后必经 `Arc::ptr_eq` 确认 `process_id` 仍是同一进程句柄实例，防止等待审批期间进程退出与 ID 复用导致误注入。

### 5.2 `apply_patch`

- 源码：`core/src/safety.rs`、`core/src/apply_patch.rs`、`core/src/tools/handlers/apply_patch.rs`、`core/src/tools/runtimes/apply_patch.rs`。
- **Shell 劫持拦截**：`intercept_apply_patch` 将 shell 命令内直接调用 `apply_patch` 重定向至补丁专用管线，防止绕过路径级安全审计。
- **路径安全评估 `assess_patch_safety`**：展开所有 Add / Delete / Update（含 `move_path`），逐路径校验 `PatchPolicyMatcher::can_write_path`（含 `PROTECTED_METADATA_PATH_NAMES` 防护）；全部在可写范围内则 `SafetyCheck::AutoApprove { sandbox_type }`，否则 `SafetyCheck::AskUser` 或 `Reject`。
- **与 Shell 的关键差异**：
  - `ApplyPatchRuntime` 覆写 `wants_no_sandbox_approval`：**`AskForApproval::OnRequest` 返回 `true`**，允许沙箱写阻断时直接发起提权审批；
  - 发出专用 `ApplyPatchApprovalRequestEvent`（`protocol/src/approvals.rs:504-520`，含 `changes` 与可选 `grant_root`）；
  - 无沙箱写盘强制 `ApplyPatchOptions { follow_symlinks: false }`；
  - 会话缓存按单文件路径粒度拆存 `ApprovalStore`。

### 5.3 `request_permissions`（模型主动按需申请权限）

- 源码：`protocol/src/request_permissions.rs`、`core/src/tools/handlers/request_permissions.rs`、`core/src/tools/handlers/mod.rs:320-422`、`core/src/session/turn_context.rs:547-632, 1039-1042`。
- 允许模型在运行期申请 `RequestPermissionProfile`（附加文件读写/网络权限），支持 `PermissionGrantScope::Turn` / `Session` 及 TUI `GrantForTurnWithStrictAutoReview`；
- 受 `AskForApproval::Granular { request_permissions }` 门控；申请权限先规范化并对照 `ConfigRequirements`（尤其 `deny_read`）校验，越界直接拒绝；
- 批准后写入 `TurnContext` 的 `TurnGrants` 互斥体，与 `strict_auto_review` 原子提交；后续 `preapproved_permission_profile` 校验采用**精确物化等价比对**。

### 5.4 MCP 工具与 MCP Elicitations

1. **MCP 工具审批**（`core/src/mcp_tool_call.rs`、`connectors/src/app_tool_policy.rs`、`codex-mcp/src/mcp/mod.rs`、`codex-mcp/src/trusted_access.rs`）：
   - **配置优先级**：托管 `requirements.apps.<app>.tools.<tool>.approval_mode` → 用户单工具 → Link 默认 → App 默认 → 全局 Apps 默认 → 回退 `Auto`；
   - **`AppToolApproval` 四模式**：
     - `Approve`：免审放行；
     - `Prompt`：每次必审；
     - `Writes`：`!readOnlyHint` 时审批；
     - `Auto`（默认）：`readOnlyHint == Some(true)` 免审；否则 `destructiveHint.unwrap_or(true) || openWorldHint.unwrap_or(true)` 触发审批（缺省 annotation 保守按危险处理）；
   - **自动放行特例**：`approval_mode == Approve`，或 `approval_policy == AskForApproval::Never` 且环境具备全盘写权限（`Disabled | External | Unrestricted`）；
   - **缓存与持久化**：会话缓存在 `SessionServices::tool_approvals` 存 `McpToolApprovalKey`；持久化 `ApprovedMcpPolicyAmendment` 写回 `config.toml` 的 `approval_mode = "approve"` 并重载，但对选中插件、环境级 MCP server 及 `Prompt`/`Writes` 模式工具禁用持久化选项；
   - **子代理与可信元数据**：子代理（`root_capabilities_restricted == true`）禁走 `request_user_input` 交互审批；`TrustedAccessContext` 仅对已安装选中的本地 stdio 插件“只读 + 零参数”工具签发 `cyber_trusted_access`。
2. **MCP Elicitations**（`codex-mcp/src/elicitation.rs`、`core/src/elicitation.rs`、`core/src/session/mcp.rs:1010-1382`）：
   - `ElicitationRequestRouter` 签发独立响应令牌 `codex-mcp-elicitation-<seq>` 隔离上游 ID，句柄丢弃时立即发射 `ElicitationAbandonedEvent` 清理前端弹窗；
   - 受 `Granular { mcp_elicitations }` 门控；`tool_suggestion` 一律自动 decline；`strict_auto_review: true` 强制走 `ApprovalsReviewer::AutoReview` 否则直接 decline；
   - `GuardianMcpElicitationReviewer` 将 `approval_request` 形态空 schema Form 路由给 Guardian；带 `sensitive_action` 时强制 `require_synchronous_review = true`。

### 5.5 托管网络内联审批（`NetworkApprovalService`）

- 源码：`core/src/tools/network_approval.rs`、`core/src/network_policy_decision.rs`、`core/src/unified_exec/process_manager.rs`。
- **缓存键与并发治理**：
  - 缓存键 `(environment_id, host.to_ascii_lowercase(), protocol, port)`，分离 `session_approved_hosts` 与 `session_denied_hosts`；
  - 同命令并发打向同 host 的请求经 `PendingHostApproval { decision: SyncOnceLock, notify: Notify }` + drop-guard 合并去重；
  - 跨请求按每 host 独立 `Semaphore(1)` 串行化弹窗；一旦获得会话允许或持久化规则，直接关闭该 host 信号量瞬时唤醒全部等待者复用缓存。
- **拒绝即刻取消 + 100ms 竞态宽限**：
  - 代理回调拒批立即取消 `ActiveNetworkApproval::cancellation_token` 终止运行中的命令进程；
  - 退出回收路径预留 **`LATE_NETWORK_DENIAL_GRACE_PERIOD = 100ms`** 捕获退出竞态的迟到网络拒绝事件，避免误报普通命令失败；
  - 持久化经 `ReviewDecision::NetworkPolicyAmendment` 追加 `network_rule(...)` 至 `default.rules`（遵守 3.2 节 fail-closed 写盘顺序）。

### 5.6 Skills、Dynamic Tools、Code Mode、Multi-Agent 与 `NativeReview::Required`

| 工具 / 机制 | 源码定位 | 权限处理机制 |
| :--- | :--- | :--- |
| **Skills & MCP 依赖安装** | `core/src/mcp_skill_dependencies.rs:40-324`、`ext/skills/src/tools/{read.rs, installations.rs}` | `Granular::skill_approval` 控脚本审批；MCP 依赖安装仅限第一方 originator，弹窗前与写盘前**两次**调用 `admit_mcp_dependencies` 对照 `ConfigRequirements` 校验并按 canonical key 会话去重，`AskForApproval::Never` 直接拒绝；技能读取经受沙箱约束的 `ToolEnvironment::fs()` |
| **Dynamic Tools** | `core/src/tools/handlers/dynamic.rs` | 标为 `is_third_party_tool() == true` 受 `strict_3p_tools` 管控；经 `ServerRequest::DynamicToolCall` 交宿主执行，不走本地 Orchestrator，但执行成功后运行 `PostToolUse` Hooks |
| **Code Mode (V8)** | `core/src/tools/code_mode/{mod.rs, delegate.rs, execute_handler.rs}` | V8 隔离进程内所有嵌套工具调用经 `CodeModeDispatchBroker` → `submit_nested_tool`（**硬禁递归 `exec`**）→ `ToolCallRuntime::handle_tool_call_with_source` 完整回流主 `ToolRegistry` / Hook / Guardian / 审批 / 沙箱管线 |
| **Multi-Agent 子代理** | `core/src/agent/{child_config.rs, role.rs, control/spawn.rs, control/user_authorization.rs, host/guardian.rs}` | `apply_spawn_agent_runtime_overrides` 强制传递父级实时 `approval_policy`/`approvals_reviewer`/`cwd`/`permission_profile`，符合条件时共享 `Arc<ExecPolicyManager>`；Role 只允许关闭特性/裁剪技能；恢复历史子代理时与父级权限做交集；宿主机维护不可伪造的 `GuardianRootSnapshot` 投影给子代理 Guardian |
| **`NativeReview::Required`** | `core/src/tools/registry.rs:956-969`、`core/src/tools/native_tool_review.rs:17-104` | 高风险原生工具在 `PreToolUse` 后、handler 前强制执行同步 Guardian 审核，**禁降级人工弹窗**；若 `PreToolUse` 改写参数则已清空 `serving_assessment`/`encrypted_content` 强制重审 |

---

## 六、Guardian 自动安全审核子系统

### 6.1 路由门控与四层审核架构

- **路由条件**（`ext/guardian-reviewer/src/routing.rs:64-160`、`core/src/guardian/decision.rs:124-239`）：
  - `routes_approval_policy_to_guardian`：`approval_policy` 为 `OnRequest | Granular(_)` 且 `approvals_reviewer == ApprovalsReviewer::AutoReview`；
  - `require_guardian` 强制锁死（三选一）：`strict_auto_review == true`、`requirements.auto_review_required_for_model(model_slug)`、或 `requirements.approvals_reviewer` 禁止 `User`。
- **触发入口**：`ToolRegistry` 的 `NativeReview::Required`、`Session::request_approval`、`GuardianMcpElicitationReviewer` 及 `NetworkApprovalService`。

```mermaid
flowchart LR
  REQ["ApprovalAction"] --> L0{"Layer 0: Serving Assessment\n(服务端预评分 + ScoreAuthorization 校验)"}
  L0 -- "当前有效 & 低风险" --> OK["ReviewDecision::Approved"]
  L0 -- "失效 / 缺失 / 需新鲜审核" --> L1{"Layer 1: Guardian V2 Async Scorer\n(Adaptive 后台二分类 low=0.0 / high=1.0)"}
  L1 -- "缓存有效 & retained_context_complete\n& !require_fresh_review & score < threshold" --> OK
  L1 -- "在途异步与同步竞速 / 未命中" --> L2["Layer 2: Guardian V1 Sync Reviewer\n(Trunk+Fork 只读沙箱会话池 + Layer 3 V3 SQLite 证据板)"]
  L2 -- "outcome=allow" --> OK
  L2 -- "outcome=deny\n(首拒触发 DenialResample 复核 1 次)" --> NO["ReviewDecision::Denied\n(计入 CircuitBreaker)"]
```

1. **Layer 0 — `serving_assessment` 与 `guardian_probe`**（`core/src/guardian/score_authorization.rs`、`decision.rs:159-188`）：
   - `ScoreAuthorization` 绑定 `permissions`、`settings`、`environments`、本地与根 `GuardianAuthorizationVersion`、`review_context_revision`、`model`；任一变化即标 `StaleScore` 失效；
   - `guardian_probe` 仅为观测遥测，**永不作为放行依据**。
2. **Layer 1 — Guardian V2 异步评分器**（`ext/guardian-v2/src/async_scorer/{approval.rs, classification.rs}`、`ext/guardian-reviewer/src/review.rs:158-188`）：
   - 后台异步打分（`"low" -> 0.0` / `"high" -> 1.0`），对照 `config.review_threshold` 与 `max_tool_call_lag`；
   - 存在在途异步评分时与 V1 同步审核竞速；
   - 强制走新鲜同步审核（`require_fresh_review`）场景：沙箱失败重试、显式提权、前次审核取消、`require_synchronous_review`、`sensitive_action`。
3. **Layer 2 — Guardian V1 同步审核会话池**（`ext/guardian-reviewer/src/{pool.rs, review.rs, settings.rs}`、`core/src/guardian/{review.rs, review_session.rs, review_session_setup.rs}`）：
   - `ReviewerPool` 用 `Semaphore(1)` 串行推进可复用主干（Trunk），并发请求从主干派生轻量分支（Ephemeral Fork）；
   - **审核器自身严格降权锁定**：`reviewer_tool_policy()` 白名单仅含 `["exec_command", "write_stdin", "view_image", "exec", "wait"]`、`require_managed_sandbox = true`、`expose_additional_permissions = false`；`reviewer_permission_profile()` 与只读取交集（`intersect_with_read_only()`）；审批策略锁死 `AskForApproval::Never` 且不继承用户 ExecPolicy。
4. **Layer 3 — Guardian V3 附加证据板**（`ext/guardian-v3/src/lib.rs`、`core/src/guardian/review_request.rs:233-269`）：
   - 基于 SQLite 的 `LocalBoard`（`"guardian"` 命名空间），Housekeeper 按主题分发原始消息，V3 审核器借只读 `guardian_board.*` 工具按需查证长会话证据。

### 6.2 上下文预算、结构化判决、重采样、熔断与 Fail-Closed 降级

- **上下文预算与优先级驱逐**（`guardian-context/src/{budget.rs, enforcement.rs}`）：
  - `DEFAULT_MAX_INPUT_TOKENS = 128_000`、`IMAGE_TOKEN_RESERVATION = 10_000`、`MIN_HISTORICAL_TEXT_TOKENS = 32`；
  - 条目分级：`Protected`（待审动作精确载荷与安全框架，**永不截断**）→ `Required` → `Historical` → `Optional(BudgetPriority)`（驱逐序：`ToolDescription < Commentary < Tool < SelectedExecResult < AudioTranscript < Image`）；仍超限则报 `InputBudgetExceeded`。
- **结构化判决 Schema**（`ext/guardian-reviewer/src/assessment.rs:77-116`、`protocol/src/approvals.rs:89-121`）：`outcome`（`"allow" | "deny"`）、`risk_level`（`"low" | "medium" | "high" | "critical"`）、`user_authorization`（`"unknown" | "low" | "medium" | "high"`）、`rationale`。
- **首拒复核 `DenialResample`**（`ext/guardian-reviewer/src/reconsideration.rs:21-104`）：首次 `deny` 自动重采样复核 **1 次**，复核失败/超时保留原 `deny`。
- **重试与超时**（`ext/guardian-reviewer/src/{lib.rs:90-92, retry.rs, deadline.rs}`）：`MAX_REVIEW_ATTEMPTS = 3`，默认 **`REVIEW_TIMEOUT = 90s`**（远端网络回调另加 `REMOTE_NETWORK_POLICY_DECISION_MARGIN = 10s` + Hook 上限）；针对 `Parse`、`StaleAuthorization` 及 408/429/5xx 瞬时错按 `200ms * 2^(attempt-1)` (±10% 抖动) 退避重试。
- **熔断器 `CircuitBreaker`**（`ext/guardian-reviewer/src/circuit_breaker.rs:3-98`）：
  - 标准阈值：连续 **3** 次拒绝 **或** 最近 **50** 次窗口内累计 **10** 次拒绝；CyberModel 阈值为 **1 / 1**；
  - 熔断后中止当前 Turn 并抛出 `CodexErrorInfo::TooManyDenials`（`CircuitBreakAction::Strict` 发射终止 `ErrorEvent`）。
- **失败降级矩阵（Fail-Closed 主导）**（`ext/guardian-reviewer/src/completion.rs:92-182`）：
  - **唯一回退人工审批情形**：`InputBudgetExceeded` **且** `!require_guardian`；
  - `Timeout` → `ReviewDecision::TimedOut`；
  - `Cancelled` → `ReviewDecision::Abort`（网络审批转 `ToolError::Rejected("automatic approval review was cancelled")`）；
  - 其余全部异常（`StaleAuthorization`、`PromptBuild`、`Session`、`Parse`、或 `require_guardian` 下超预算）一律返回 `ReviewDecision::Denied`。

---

## 七、Hooks 与权限管线的精确交互

源码：`core/src/hook_runtime.rs`、`core/src/tools/hook_names.rs`、`hooks/src/events/{pre_tool_use.rs, permission_request.rs, post_tool_use.rs}`、`hooks/src/engine/{dispatcher.rs, discovery.rs, plugin_trust.rs, output_parser.rs}`。

### 7.1 精确执行顺序

```text
ToolRegistry::dispatch_any_with_state
  1. 解析并锁定 invocation.environments（禁止 Hook 篡改目标环境）
  2. 运行 PreToolUse Hooks
     ├─ 任一阻断 -> 立即中止并取消全部 updatedInput，返回拒绝给模型
     └─ 参数改写 (updatedInput) -> 清空 serving_assessment / guardian_probe / encrypted_content
  3. NativeReview::Required -> Guardian 同步审核（禁降级人工）
  4. Handler -> ToolOrchestrator::run
     └─ 需要审批 -> Session::request_approval
        ├─ 校验 NeedsHumanApproval 策略合法性
        ├─ 运行 PermissionRequest Hooks（先于 Guardian 与 User）
        │   ├─ 任一 Deny -> 立即拒绝（对 NeedsHumanApproval 同样生效）
        │   ├─ Allow && !NeedsHumanApproval && 源非 Environment -> 直接批准 (source=Hook)
        │   └─ None 或 NeedsHumanApproval -> 路由 Guardian 或 User 审批
        └─ 执行工具（重试时的 permission_request_run_id 为 "<call_id>:retry"）
  5. 运行 PostToolUse Hooks（工具完成后拦截 / 注入 additionalContext / 触发 continue:false）
```

### 7.2 合并规则、安全边界与插件完整性校验

| Hook 事件 | 触发时机 | 合并语义与强制约束 |
| :--- | :--- | :--- |
| **`PreToolUse`** | 环境锁定后、工具评估前 | ① 阻断信号：`permissionDecision: "deny"`、legacy `decision: "block"` 或退出码 `2`；② 改写仅 `permissionDecision: "allow"` **且携带 `updatedInput`** 时生效，并发竞争按最后完成者胜出（`latest_updated_input`），任一阻断取消全部改写；③ 裸 `allow`（无 `updatedInput`）或 `ask` 视作无效决策被忽略，**不能跳过后续审批**；④ 改写后强制清空评估缓存 |
| **`PermissionRequest`** | `Session::request_approval` 内，先于 Guardian 与人工弹窗 | ① `resolve_permission_request_decision` 保守合并：**任意 `Deny` 胜出**，否则取最后一个 `Allow`，否则 `None`；② **`HandlerSourcePath::Environment` 剥离 `Allow`**；③ **`NeedsHumanApproval` 忽略 `Allow`**；④ 拒绝 `updatedInput`、`updatedPermissions` 与 `interrupt: true`；⑤ 远端执行动作强制将 `tool_cwd` 置 `None` |
| **`PostToolUse`** | 工具调用执行完成后 | 支持阻断输出、`continue: false` 终止后续循环、退出码 `2` 报错、或通过 `PostToolUseFeedbackOutput` 替换模型可见输出（日志与 Code Mode 保留原输出） |

- **托管隔离与插件防篡改**：`requirements.allow_managed_hooks_only == true` 时仅执行托管层 Hook；插件 Hook 在执行前由 `PluginHookTrust::verify` 校验整个插件目录/脚本的 **SHA-256 哈希**，篡改即拒跑。
- **规范 Hook 工具名与别名**（`core/src/tools/hook_names.rs`）：`Bash`（shell / unified_exec / network_access）、`apply_patch`（别名 `Write` / `Edit`）、`spawn_agent`（别名 `Agent`）、`write_stdin`、`request_permissions` 及各 MCP 工具规范名。

---

## 八、审批交互协议、客户端退化与拒绝回传

### 8.1 `ReviewDecision` 八态决策模型（`protocol/src/protocol.rs:4625-4696`）

| 变体 | 序列化名 | 生效范围与持久化动作 |
| :--- | :--- | :--- |
| `Approved` | `"approved"` | 单次放行当前动作 |
| `ApprovedExecpolicyAmendment { proposed_execpolicy_amendment }` | `"approved_execpolicy_amendment"` | 放行并追加 `prefix_rule(..., decision="allow")` 至 `$CODEX_HOME/rules/default.rules` 后原子更新 `ArcSwap` |
| `ApprovedForSession` | `"approved_for_session"` | 放行并写入内存 `ApprovalStore` / `NetworkApprovalService` 会话缓存 |
| `ApprovedMcpPolicyAmendment` | `"approved_mcp_policy_amendment"` | 放行 MCP 工具并写入 `approval_mode = "approve"` 至 `config.toml` 重载 |
| `NetworkPolicyAmendment { network_policy_amendment }` | `"network_policy_amendment"` | 追加 `network_rule(..., decision="allow"\|"forbidden")` 至 `default.rules`（拒绝先更新内存，允许先写盘） |
| `Denied { rejection: String }` | `{"denied": {"rejection": ...}}` | 拒绝本次动作，将 `rejection` 回传模型继续当前 Turn 调整策略 |
| `TimedOut` | `"timed_out"` | 自动审核超时，向模型返回 `auto_review().timeout_instructions` |
| `Abort` | `"abort"` | 拒绝并立即中止当前 Turn（`ToolError::Codex(CodexErr::TurnAborted)`），等待用户新指令 |

### 8.2 Session `Op` 处理、多端协议与非交互退化

1. **Session `Op` 校验**（`core/src/session/handlers.rs:189-315, 959-1041`）：
   - `Op::ExecApproval` 强校验返回决策位于请求下发的 `available_decisions` 白名单内；
   - `Op::PatchApproval` / `Op::CancelPatchApproval`、`Op::RequestPermissionsResponse`、`Op::ResolveElicitation`、`Op::UserInputAnswer` 唤醒对应挂起通道；
   - `Op::ApproveGuardianDeniedAction` 允许用户事后人工覆写 Guardian 拒绝，注入 `GuardianApprovedAction` developer 消息引导模型重做。
2. **AppServer JSON-RPC v2**（`app-server-protocol/src/protocol/common.rs:1952-2016, 2140-2167`）：
   - 审批 `ServerRequest`：`"item/commandExecution/requestApproval"`、`"item/fileChange/requestApproval"`、`"item/permissions/requestApproval"`、`"mcpServer/elicitation/request"`、`"item/tool/requestUserInput"`、`"item/tool/call"`（及 legacy v1 `ExecCommandApproval` / `ApplyPatchApproval`）；
   - 审批 `ServerNotification`：`"item/autoApprovalReview/started"`、`"item/autoApprovalReview/completed"`、`"autoApprovalReview/strictReviewRequired"`、`"serverRequest/resolved"`、`"guardianWarning"`。
3. **TUI 与非交互 `codex exec` 与 TS SDK**：
   - **TUI**（`tui/src/bottom_pane/approval_overlay.rs`）：统一 `ApprovalOverlay` 队列化承接全部审批类型，`Esc` 保守映射为 `Cancel` / `Deny`；
   - **Headless `codex exec`**（`exec/src/approval_warning.rs`、`exec/src/lib.rs:1238-1244, 2322-2530`）：`approvals_reviewer == User && approval_policy != Never` 时输出告警；运行期收到 MCP elicitation 自动回复 `Cancel`（工具审批类附 `cancellation_reason = NonInteractive`），其余所有审批 `ServerRequest` 一律以 JSON-RPC 错误码 **`-32000`** 立即拒绝防死锁；
   - **TypeScript SDK**（`D:\Code\Github\codex\sdk\typescript\src\{threadOptions.ts, exec.ts}`）：`ApprovalMode` / `SandboxMode` 通过 `--sandbox`、`--add-dir`、`--config approval_policy=...` 透传给原生 `codex exec --experimental-json`，全部权限由 Rust 侧统一执裁。

### 8.3 拒绝与取消错误回传模型

- **`FunctionCallError`**（`tools/src/function_call_error.rs:5-10`、`core/src/function_tool.rs:15-24`）：收敛为 `RespondToModel(String)`（写回工具错误让模型纠偏继续）与 `Fatal(String)`（直接终止）。
- **规范化与截断保护**（`core/src/tools/approvals.rs:492-523`、`core/src/tools/events.rs:37-41, 401-482`）：
  - `Denied { rejection }` / `TimedOut` / `NetworkPolicyAmendment(Deny)`（按来源映射 `"rejected by configuration"` / `"automatic approval review denied the action"` / `"rejected by user"`）→ `ToolError::Rejected` → 细化文案（如 `"exec command rejected by user"` / `"patch rejected by user"`）→ 经严格截断（**`REJECTION_MESSAGE_MAX_TOKENS = 900`**；`exec_command` 用 **`EXEC_COMMAND_REJECTION_MAX_BYTES = 900`**）防恶意 Hook 或超长拒绝文案污染上下文 → `FunctionCallError::RespondToModel`；
  - `ReviewDecision::Abort` → `ToolError::Codex(CodexErr::TurnAborted)`，直接中止本轮 Turn 并发射 `TurnAbortedEvent`；
  - `CancellationToken` 触发 → `FunctionCallError::RespondToModel("tool call cancelled")`。

---

## 九、核心源码路径与关键符号索引

| 领域 | 源码路径（相对 `codex-rs/`） | 核心符号 |
| :--- | :--- | :--- |
| **审批与策略协议** | `protocol/src/protocol.rs`、`protocol/src/approvals.rs`、`protocol/src/config_types.rs` | `AskForApproval`, `GranularApprovalConfig`, `ApprovalsReviewer`, `SandboxPolicy`, `ReviewDecision`, `ApplyPatchApprovalRequestEvent` |
| **规范权限与元数据防护** | `protocol/src/permissions.rs`、`protocol/src/models.rs`、`protocol/src/permission_profile_intersection.rs` | `PermissionProfile`, `FileSystemSandboxPolicy`, `NetworkSandboxPolicy`, `PROTECTED_METADATA_PATH_NAMES`, `forbidden_agent_metadata_write`, `intersect_effective_permission_profiles` |
| **Requirements 与信任** | `config/src/{config_requirements.rs, constraint.rs, project_trust.rs, permissions_toml.rs}`、`config/src/requirements_layers/stack.rs` | `ConfigRequirements`, `ConstrainedWithSource`, `PROJECT_LOCAL_CONFIG_DENYLIST` |
| **ExecPolicy 与命令安全** | `execpolicy-rules/src/{decision.rs, policy.rs, rule.rs}`、`execpolicy/src/{parser.rs, amend.rs}`、`core/src/exec_policy.rs`、`shell-command/src/{bash.rs, powershell.rs, command_safety/}` | `Decision`, `prefix_rule`, `network_rule`, `host_executable`, `ExecPolicyManager`, `BANNED_PREFIX_SUGGESTIONS`, `AllowPrefixRules::IgnoreForCyberModel` |
| **Orchestrator 与审批路由** | `core/src/tools/{orchestrator.rs, approvals.rs, sandboxing.rs, events.rs, registry.rs}` | `ToolOrchestrator`, `ExecApprovalRequirement`, `Approvable`, `Sandboxable`, `ToolRuntime`, `ApprovalStore`, `SandboxOverride`, `Session::request_approval` |
| **平台沙箱与拒绝检测** | `sandboxing/src/{denial.rs, violation.rs, seatbelt.rs, linux.rs, bwrap.rs, windows.rs, windows_mxc.rs}`、`linux-sandbox/src/seccomp.rs`、`windows-sandbox-rs/src/deny_read_acl.rs` | `is_likely_sandbox_denied`, `record_filesystem_sandbox_violation`, `apply_deny_read_acls`, `mxc_sdk::v1::ContainerRequest` |
| **专项工具权限** | `core/src/unified_exec/{stdin_approval.rs, process_manager.rs}`、`core/src/tools/runtimes/apply_patch.rs`、`core/src/tools/handlers/request_permissions.rs`、`core/src/tools/network_approval.rs`、`core/src/mcp_tool_call.rs`、`core/src/session/mcp.rs`、`core/src/mcp_skill_dependencies.rs` | `MAX_STDIN_APPROVAL_BYTES`, `assess_patch_safety`, `TurnGrants`, `NetworkApprovalService`, `PendingHostApproval`, `AppToolApproval`, `ElicitationRequestRouter`, `admit_mcp_dependencies` |
| **Guardian 审核器** | `core/src/guardian/{decision.rs, score_authorization.rs, review.rs, review_session.rs}`、`ext/guardian-reviewer/src/{routing.rs, pool.rs, review.rs, reconsideration.rs, circuit_breaker.rs, completion.rs}`、`ext/guardian-v2/`、`ext/guardian-v3/`、`guardian-context/src/` | `ScoreAuthorization`, `ReviewerPool`, `DenialResample`, `CircuitBreaker`, `DEFAULT_MAX_INPUT_TOKENS`, `REVIEW_TIMEOUT`, `MAX_REVIEW_ATTEMPTS` |
| **Hooks 与子代理/客户端** | `core/src/hook_runtime.rs`、`hooks/src/events/{pre_tool_use.rs, permission_request.rs, post_tool_use.rs}`、`hooks/src/engine/plugin_trust.rs`、`core/src/agent/{child_config.rs, role.rs, control/user_authorization.rs}`、`tui/src/bottom_pane/approval_overlay.rs`、`exec/src/lib.rs` | `HandlerSourcePath::Environment`, `PluginHookTrust::verify`, `GuardianRootSnapshot`, `ApprovalOverlay`, `handle_server_request` |
