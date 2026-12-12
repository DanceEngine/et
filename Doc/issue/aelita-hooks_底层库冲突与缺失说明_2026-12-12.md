# `aelita-hooks` 重写过程中发现的底层库冲突与缺失说明

- **日期**：2026-12-12
- **已清洗并冻结的底层库**：`aelita-types`、`aelita-token-estimation`、`aelita-protocol`、`aelita-protocol-serialization`
- **本次授权范围**：仅 `modules/aelita-hooks`（未改动上述冻结库与其余未清洗/下游库）

---

## 一、底层与同级库编译冲突

### 1. `aelita-events` 与冻结库 `aelita-types` 编译不兼容
- **冲突位置**：`modules/aelita-events/src/event.rs:13`
- **冲突事实**：
  - `aelita-events` 导入 `aelita_types::protocol::AssistantPhase`，但冻结库 `aelita-types` 已在 commit `b61b2cd` 中移除该重复定义，统一归口至 `aelita_protocol::openai::responses::items::AssistantPhase`。
  - `aelita-events::HookPoint` 仍保留 23 个旧版膨胀 Hook 点位（含 `BeforeStop`、`PermissionRequest`、`PostToolUseFailure`、`PostToolBatch`、`BeforeRequest`、`AfterRequest`、`StreamEvent`、`TurnInterrupt` 等），且 `Event` 枚举含大量 C12 违规内联结构体。
- **处理方式**：`aelita-hooks` 按 Aelita 实体 14（`Observation`）与实体 15（`Hook`）正交边界彻底移除对 `aelita-events` 的依赖。

### 2. `aelita-tools` 因传递依赖 `aelita-events` 编译失败
- **冲突位置**：`modules/aelita-tools/Cargo.toml:8`、`modules/aelita-tools/src/context.rs:3`
- **冲突事实**：
  - `aelita-tools` 依赖未清洗且编译失败的 `aelita-events`。
  - 旧版 `aelita-hooks` 仅为了 `ServiceMap`、`ToolDescriptor`、`ToolResultStatus` 拉入了 `aelita-tools` 全量依赖树（连带拉入 `aelita-events`、`aelita-protocol-serialization`、`aelita-token-estimation`）。
- **处理方式**：`aelita-hooks` 移除对 `aelita-tools` 的依赖，工具拦截与工具表更新直接复用冻结库 `aelita-types` 强类型（`ToolCallId`、`ToolName`、`ToolInput`、`ToolExecOutput`、`ToolDenialSource`）。

---

## 二、冻结库 `aelita-types` 缺失内容与遗留冲突

对照 `CODING_GOLD_RULE.md` C7（跨 crate 通用类型统一归口 `aelita-types`），以下跨 crate 共享语义类型目前在冻结库 `aelita-types` 中缺失或存在遗留冲突：

### 1. 会话关闭原因与配置变更类型未归口 `aelita-types`
- **现状**：`SessionOrigin`、`SessionCloseReason`、`ConfigChange` 当前定义在未清洗且编译失败的 `aelita-events/src/event.rs`，未归口 `aelita-types`。
- **影响**：`Hook` 的 `on_session_start` / `on_session_end` / `on_config_change` 无法直接从 `aelita-types` 复用这些跨层类型。
- **当前处理**：在 `aelita-hooks::action` 定义精简强类型 `SessionStartSource`、`SessionCloseReason`、`ConfigChangeSource` 与借用视图 `ConfigChangeEntry<'a>`（避免 `serde_json::Value` 滥用，符合 C3）；若后续解冻 `aelita-types` 统一上提，可直接替换复用。

### 2. 压缩触发原因与策略类型未归口 `aelita-types`
- **现状**：`CompactionTrigger` 与 `CompactionKind` 目前定义在未清洗且编译失败的 `aelita-events/src/event.rs:38-39`，而非 `aelita-types`。
- **影响**：`BeforeCompactParams` 与 `AfterCompactParams` 无法在不依赖 `aelita-events` 的前提下携带压缩触发源与压缩方式枚举。
- **当前处理**：`BeforeCompactParams` / `AfterCompactParams` 仅携带 `aelita-types` 已提供的强类型字段（`session_id`、`turn`、`tokens_before`、`tokens_after`、`compacted_items`、`custom_instructions`、`summary`、`context`），不在 `aelita-hooks` 中私造镜像枚举（遵循 C7）。

### 3. 缺失跨 crate 共享的模型/回合错误基型
- **现状**：`ModelError` / `TurnFailure` 位于未清洗的 `aelita-events/src/error.rs`，`LoopError` 位于下游 `aelita-agent-loop/src/error.rs`，冻结库 `aelita-types` 中无跨层共享的循环或模型错误类型。
- **当前处理**：`TurnErrorParams.error` 与 `LoopEndParams.error` 使用 `&'a (dyn std::error::Error + Send + Sync + 'static)`，既避免循环依赖与 C7 镜像类型，又保留完整错误链与 `downcast_ref` 能力。

### 4. 冻结库 `aelita-types` 残留旧 Hook / StopHook 遗留符号
- **残留清单**：
  - `modules/aelita-types/src/context/origin.rs:37`：`SyntheticReason::StopHookFeedback`（旧版 `before_stop` / `StopGuard` 续跑机制遗留；Hook 已严禁控制续跑）。
  - `modules/aelita-types/src/id.rs:105`：`HookRegistrationId(u64)`（旧版动态 Hook 注册表遗留）。
- **当前处理**：因 `aelita-types` 已冻结未作修改，留待后续解冻时统一清理。

### 5. 冻结库 `aelita-types` 内存在 C12 内联结构体枚举（仅记录备查）
- **位置**：`modules/aelita-types/src/context/origin.rs:130-134`（`InputSource::Agent { .. }`）、`modules/aelita-types/src/basic_types/tool.rs:122`（`ToolChoice::Function { .. }`）、`modules/aelita-types/src/protocol.rs:201-207`（`ModelStreamDelta`）。
- **当前处理**：`aelita-hooks` 不改动冻结库，也未依赖这些变体。

---

## 三、下游受影响库清单（不在本次授权范围）

本次重写将核心契约收口为统一单所有权 `Hook`（16 个真实拦截点覆盖 Session / Loop / Prompt / Turn / Compaction / Tool），移除旧版 26 点膨胀设计、`AgentLoopHook` 命名耦合、`HookChain` / `HookPointSet` / `HookHealth` / `HookFailurePolicy` / `merge` / `sanitize`、`StopGuard` / `TurnEndClaim`、`before_stop` / `on_subagent_stop`、`on_permission_request`、`on_stream_event`、`on_before_request` / `on_after_request`、`on_notification`、`on_turn_interrupt`、`on_session_start` `initial_prompt`、`TurnEnd` 续跑注入与 `TurnError` 重试动作，以下下游库在各自清洗前存在预期编译错误：
- `modules/aelita-agent-loop`
- `modules/aelita-session`
