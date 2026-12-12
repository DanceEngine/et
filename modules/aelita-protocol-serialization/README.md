# aelita-protocol-serialization

协议无关的零拷贝、SIMD 加速 LLM 请求体序列化引擎。

修改字段投影、历史回放或错误处理时，请先查阅[三协议请求序列化契约](Doc/序列化契约.md)。其中列出官方依据、公共入口的映射规则和对应回归测试。

## 内部依赖

- `aelita-protocol`
- `aelita-types`

## 职责与模块

- **三协议请求视图序列化（`ProtocolRequestView`）**：将 `aelita-types` 中的 `Context`、`SystemPrompt` 与强类型请求配置（`SerializationRequest`、`InferenceConfig`、`ToolsConfig`、`ToolDefSource`、`ToolDefinition`、`ToolSchemaRef`、`HostedTool`、`ReasoningConfig`、`OutputFormat`、`WebSocketFrame` 等）直接序列化为 OpenAI Chat Completions、OpenAI Responses（HTTP 与 WebSocket 帧，含原生压缩与重放）和 Anthropic Messages JSON 载荷。
- **零中间 DTO 与预编码 Schema 直通**：通过栈上只读借用视图直接实现 `serde::Serialize`，不构造中间 Wire DTO；工具参数支持 `ToolSchemaRef::RawJson` 预编码紧凑 JSON 切片直通单次拷贝，并支持工具级 `defer_loading` 标记。
- **SIMD 加速 JSON 写入（`FastJsonSerializer`）**：面向 `&mut Vec<u8>` 的零分配 SIMD（AVX2 / SSE2）加速 JSON 序列化器，支持容量预估、调用方缓冲复用（`serialize_request_into` 失败回滚）以及直写 `Vec<u8>` / `Bytes` / `Write`。
