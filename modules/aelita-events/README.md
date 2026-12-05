# aelita-events

全链路统一观测事件模型、有界背压观测通道与协议语义层模型错误定义。

## 内部依赖

- `aelita-types`

## 职责与模块

- **统一事件模型（`event`）**：定义可克隆、可序列化的 `Event` 枚举及相关状态枚举（`ApprovalStage`、`CancelReason`、`CompactionKind`、`CompactionTrigger`、`ConfigChange`、`HookPoint`、`LoopOutcome`、`PermissionActor`、`PermissionDecision`、`RetryReason`、`SessionCloseReason`、`TurnInterruptReason` 等），覆盖会话生命周期、AgentLoop、Turn、Prompt 注入、模型流式增量、上下文压缩与图片剥离、工具审批/执行以及钩子故障；通过 `Event::is_persistable` 区分需持久化的权威事件与瞬态事件（`ModelStreamDelta`、`ModelRawFrame`、`ToolCallProgress`）。
- **有界背压观测通道**：提供基于 `tokio::sync::mpsc` 的 `Observation`、`ObservationReceiver`、`observation_channel` 与 `emit_observation`。
- **统一模型错误分类（`error`）**：定义协议语义错误 `ModelErrorKind`（含 `is_transient` 瞬态判定）、跨层共用 `ModelError` 与 `ObservationSendError`。
