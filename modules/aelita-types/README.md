# aelita-types

跨层共享的强类型领域数据模型，统一会话内各模块与上下游协议之间的数据口径。

## 内部依赖

无。

## 职责与模块

- **强类型标识与数值（`id`）**：基于 `nutype` 集中定义 `SessionId`、`PromptId`、`ToolCallId`、`ToolName`、`ModelId`、`TurnIndex`、`TokenCount`、`DurationMs`、`HttpStatusCode`、`ChannelCapacity` 等，在构造与反序列化边界完成非空与合法性校验。
- **协议无关内容与工具原语（`basic_types`）**：提供 `ContentBlock`、`Text`、`Thinking`、多模态媒体（`Image` / `Audio` / `Video` / `File`）及工具定义、调用、结果与拒绝来源（`ToolSpec`、`ToolUse`、`ToolCallResult`、`ToolChoice`、`ToolInput`、`ToolExecOutput`、`ToolDenialSource`）。
- **外部输入与系统提示词（`prompt`）**：定义 `Prompt`（含 `PromptSource`、`Delivery`、`TrustLevel`、`PromptContent`）及跨模块共享的冻结 `SystemPrompt` / `SystemPromptSegment`。
- **会话上下文模型（`context`）**：提供工作窗口 `Context`（支持显式 `fork` 与图片原地剥离）及扁平同级 `ConversationItem` 序列（`System`、`User`、`Assistant`、`ToolResult`、`BackendToolCall`、`Reasoning`、`ResponsesOutput`、`MessagesPause`、`Compaction`），兼顾前缀 KV-Cache 稳定与多协议高保真状态保留。
- **跨协议语义与专属回传结构（`protocol` / `anthropic` / `openai` / `error`）**：定义统一的 `ApiProtocol`、`ReasoningEffort`、`ReasoningSummary`、`AssistantPhase`、`Usage`、`StopReason`、`ModelStreamDelta`，以及 Anthropic 缓存控制/思考块/压缩块与 OpenAI Responses 输出/工具/压缩条目等回传类型。
