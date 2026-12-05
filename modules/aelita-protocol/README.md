# aelita-protocol

上游 LLM 厂商 HTTP / SSE 协议的线格式（wire format）数据结构库。

## 内部依赖

无。

## 职责与模块

- **三协议响应与流式事件模型**：定义 **OpenAI Chat Completions**（`openai::completions`）、**OpenAI Responses**（`openai::responses`）与 **Anthropic Messages**（`anthropic::types`）的响应对象、流式事件、内容块、Token 用量、模型元信息与错误响应体。
- **前向兼容反序列化**：通过开放字符串枚举（open string enum）与兼容性反序列化宏，在厂商新增枚举值或扩展字段时保持向后兼容与无损反序列化。
