# aelita-protocol-serialization

协议无关的零拷贝、SIMD 加速 LLM 请求体序列化引擎。

修改字段投影、历史回放或错误处理时，请先查阅[三协议请求序列化契约](Doc/序列化契约.md)。其中列出官方依据、公共入口的映射规则和对应回归测试。

## 内部依赖

- [`aelita-json`](../aelita-json/) 提供 JSON 编码、工具参数格式化、语法与 Schema 校验。
- `aelita-protocol`
- `aelita-types`

## 职责与模块

- **三协议请求视图序列化（`ProtocolRequestView`）**：将 `aelita-types` 中的 `Context`、`SystemPrompt` 与强类型请求配置（`SerializationRequest`、`InferenceConfig`、`ToolsConfig`、`ToolDefSource`、`ToolDefinition`、`ToolSchemaRef`、`HostedTool`、`ReasoningConfig`、`OutputFormat`、`WebSocketFrame` 等）直接序列化为 OpenAI Chat Completions、OpenAI Responses（HTTP 与 WebSocket 帧，含原生压缩与重放）和 Anthropic Messages JSON 载荷。
- **零中间 DTO 与预编码 Schema 直通**：通过栈上只读借用视图直接实现 `serde::Serialize`，不构造中间 Wire DTO；工具参数支持 `ToolSchemaRef::RawJson` 预编码紧凑 JSON 切片直通单次拷贝，并支持工具级 `defer_loading` 标记。
- **请求写入**由本库估算容量，`aelita_json::serialize_into` 直接写入新建或复用的缓冲区，失败时恢复原有前缀。`serialize_request_to_writer` 使用 `aelita_json::to_writer` 分段写入外部流，保留原始 I/O 错误。
