# aelita-sampler

网络采样 Actor 层：出站发送原始 `HttpRequestSpec`，入站提供有界零拷贝 `SseStream` 与三协议统一解码。

## 结构

- **调度**：单线程 `SamplerActor` + `SamplerMailAddr` + 固定容量 `RequestRingBuffer`，按 `MaxConcurrency` 派发。
- **SSE 分帧**：拉取式 `SseStream<S>`，基于 `incoming: Bytes` + `BytesMut` + `DataAcc` 切片解码，单行与单事件上限 10 MiB。
- **协议解码**：`ResponseDecode::Protocol` 将 OpenAI Chat Completions / Anthropic Messages / OpenAI Responses 解码并字段移动转换为 `aelita-types`（`AssistantItem`、`ConversationItem`、`ReasoningItem`）；`ResponseDecode::Raw` 透传 `Bytes`。
- **传输保障**：共享 HTTP/2 连接池与无池 HTTP/1.1 回退、mTLS LRU 缓存与 origin 预热、动态凭据刷新、Zstd 请求压缩、响应体前退避重试、双时钟空闲超时、Doom-Loop 检测中止及 TTFT / TTLB / ITL 统计。
