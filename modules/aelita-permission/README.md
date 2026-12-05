# aelita-permission

单所有权零锁工具权限裁决引擎、分层规则匹配器、可插拔分析器/持久化授权存储/自动审查器契约与子代理权限单调收紧。

## 内部依赖

- `aelita-events`
- `aelita-tools`
- `aelita-types`
- 可选（feature `llm-reviewer`）：`aelita-protocol-serialization`、`aelita-sampler`

## 职责与模块

- **裁决引擎与核心契约（`engine` / `lib` / `mode` / `error`）**：定义 `ToolPermission` trait、`PermissionEngine`、`PermissionConfig`、`PermissionMode`、`PolicyLock` 及 `AdmissionDecision`（`Allow` / `Ask` / `Deny` / `Failed`）与交互审批回执（`PermissionRequest` / `PermissionAnswer` / `AnswerResolution`）。
- **分层规则编译与匹配（`rule`）**：支持多层规则（`RuleLayer`、`PermissionRule`、`CompiledPolicy`），按工具选择器（`ToolSelector` / `ToolSourceKind`）与边界前缀目标匹配器（`TargetMatcher`、`matches_boundary_prefix`）执行确定性裁决。
- **工具分析与授权持久化（`analyzer` / `store`）**：通过 `ToolAnalyzer` / `AnalyzerRegistry` 提取工具风险目标与授权候选（`GrantOffer` / `GrantScope`）；`PermissionStore` 管理跨会话持久化授权（`PersistedGrant`），内置敏感凭据拦截（`contains_secret_material` / `is_offer_persistable`）。
- **自动审查与 LLM 审查器（`review` / `llm_reviewer`）**：定义 `AutoReviewer`、`AutoReviewBreaker` 熔断器与受控转录投影（`project_review_context`、`neutralize_boundary_tags`）；启用 `llm-reviewer` feature 时提供基于 `aelita-sampler` 的 `SamplerAutoReviewer`。
- **子代理单调权限收紧（`subagent`）**：提供 `SubagentPermissionSpec`、`resolve_subagent_mode`、`narrow_tool_sets` 与 `sanitize_subagent_rule`，确保子代理权限只收缩不扩张。
