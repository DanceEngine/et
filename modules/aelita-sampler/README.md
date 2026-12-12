# aelita-sampler

高性能、无锁的 LLM 采样与传输层，覆盖 **Anthropic Messages**、**OpenAI Chat Completions** 与 **OpenAI Responses** 三套协议的流式（SSE）和非流式（Unary）调用，输出统一的协议无关数据结构与正交实时事件。

---

## 核心架构与设计决策

### 1. 双层协同：纯函数式三协议入口 + `SamplerActor` 并发调度与传输治理

本 crate 同时提供两种互补的使用形态，底层共享同一套零拷贝 `SseStream`、三协议帧状态机（`AnthropicStreamDecoder` / `OpenAiChatStreamDecoder` / `OpenAiResponsesStreamDecoder`）、统一错误模型（`TransportError`）与延迟观测（`LatencyTracker`）：

1. **纯函数式三协议直调与统一入口（无状态、拉取式 `Stream`）**：
   - **三协议单函数**：每个协议仅需调用一个独立函数即可发起流式或非流式采样：
     - Anthropic Messages：`anthropic::stream` / `anthropic::complete`（路径后缀 `/v1/messages`）
     - OpenAI Chat Completions：`openai_chat::stream` / `openai_chat::complete`（路径后缀 `/chat/completions`）
     - OpenAI Responses：`openai_responses::stream` / `openai_responses::complete`（路径后缀 `/responses`）
   - **协议无关统一入口**：`query_stream(LlmTarget, &body) -> Result<UnifiedStream, TransportError>` 与 `query_unary(LlmTarget, &body) -> Result<UnaryResponse, TransportError>` 负责按协议分发；仅在 `query_stream` 出口处做一次类型擦除与装箱。
   - **请求构建**支持 `aelita-protocol-serialization` 的 `ProtocolRequestView` 与 `aelita-protocol` 强类型请求。用 `LlmTarget::build_request(mode, &body)` 可以在发送前检查生成请求的 URL、请求头和正文，并取得凭据状态。直调先序列化一次，Actor 接收已序列化的字节。两者共享同一套协议处理，只在需要增删字段时重写顶层 JSON。

2. **完整的 `SamplerActor` 并发调度与生产级传输管道（全部保留、全程无锁）**：
   - **Actor 并发调度与环形队列**：`SamplerActor` / `SamplerMailAddr` + `RequestRingBuffer`（`Reject` / `EvictOldest` 溢出策略、并发上限 `MaxConcurrency`、请求取消与优雅停机、`JoinSet` 任务隔离）。
   - **传输连接治理**：`TransportRegistry`（HTTP/2 优先 + HTTP/1.1 故障自动回退、源站连接预热 `prewarm`、mTLS 身份缓存与 LRU 淘汰、动态凭据每轮刷新 `CredentialSource`、大请求体单次 Zstd 压缩 `compression`）。
   - **重试与异常处理**：`RetryPolicy`（指数退避 + 抖动、`Retry-After` / `x-should-retry` 尊重、429 硬配额/消费上限短路、HTTP/2 流错误自动切 HTTP/1.1 重试、错误体与非流式响应体有界读取、空闲超时 `IdleTimeout`）。
   - **Doom-Loop 服务端检测与提前熔断**：`DoomLoopDetector` 自动注入检测头、吞吐检测事件不重置空闲计时器、实时发出 `StreamEvent::DoomLoopSignals`，并在非终态帧置信触发时立即断开 TCP 流并回报 `TransportError::DoomLoopAborted`。
   - **四阶段性能与延迟观测**：`LatencyTracker` 与 `InferenceLatencyStats`（`queue_wait_ms`、`request_build_us`、`response_headers_ms`、TTFT、ITL p50/p99/max/mean、TTLB 与 `tracing` 四阶段 Span）。

---

### 2. 正交实时事件模型（`src/event.rs`）

`StreamEvent` 彻底拆除旧的套壳变体（不再有 `Complete(CompleteEvent)` 套壳，也不在事件枚举中套壳 `Failed`），采用扁平具名结构体变体，明确区分**前端打字机增量**、**流中途实时完整内容块**与**整轮终态消息**：

| 顶层变体 | 类别 | 发送策略 | 语义与消费方 |
| --- | --- | --- | --- |
| `StreamStarted(StreamStarted)` | 生命周期 | 始终发送（1 次） | HTTP 2xx 响应头到达，提供状态码、响应头、`started_at`、`queue_wait_ms`、`response_headers_ms` 与 `attempt`（UI 请求耗时起点） |
| `ModelMetadata(ModelMetadata)` | 元数据 | 非空时发送 | HTTP 响应头能力元数据（`context_window` / `max_completion_tokens` / `models_etag`）及协议首帧返回的 `model_id` / `model_fingerprint`（模型指纹扩展） |
| `FirstToken(FirstToken)` | 性能指标 | 首字到达时发送（至多 1 次） | 首个文本/思考/拒绝/工具参数增量到达，提供 `timestamp` 与 `ttft_ms`（前端首字延迟展示） |
| `Delta(DeltaEvent)` | 消息事件（增量） | 由 `StreamOptions { emit_deltas }` 显式控制 | 面向前端打字机实时展示；`emit_deltas = false` 时完全不构造也不发送 |
| `ContentBlock(StreamContentBlock)` | 消息事件（实时完整块） | **始终发送（流中途即刻发出）** | **不等服务器流结束**：每当单个内容块（`Thinking` / `RedactedThinking` / `Text` / `Refusal` / `ToolUse` / `ToolResult`）在协议边界收口便立即发出，供 Agent 实时流式执行工具或处理思考/文本 |
| `Message(CompletedMessage)` | 消息事件（整轮终态） | **始终发送** | 整轮采样协议终态到达时发出，携带完整 `Vec<AssistantItem>`、`id`、`complete`、`stop_reason`、`stop_sequence` 与 `usage` |
| `Retrying(RetryEvent)` | 传输运维 | Actor 重试时发送 | 响应体建立前发生自动重试时的重试次数、退避时长与原因 |
| `DoomLoopSignals(DoomLoopSignalsEvent)` | 安全检测 | 检测到新信号时实时发送 | 服务端 Doom-Loop 检测器上报的新信号 |
| `RawSse(RawSseEvent)` | 原始透传 | `ResponseDecode::Raw` 或 `emit_raw_frames = true` | 原始 SSE 帧字节透传 |
| `RawBody(RawBodyEvent)` | 原始透传 | `ResponseDecode::Raw` 或 `emit_raw_frames = true` | 原始非流式响应体字节透传 |
| `StreamEnded(StreamEnded)` | 生命周期/性能 | 始终发送（终态 1 次） | 流结束时间戳、`Box<InferenceLatencyStats>`（TTLB / TTFT / ITL 分位 / 帧数）与累计 `doom_loop_signals`（UI 请求耗时终点） |

#### 关键设计决策说明

1. **`Delta` 与 `ContentBlock` / `Message` 双轨正交**：
   - **`Delta(DeltaEvent)`（可关闭）**：仅用于前端打字机逐字渲染、引用标注与实时用量展示（`ContentBlockStart` / `ContentBlockEnd` / `TextDelta` / `ThinkingDelta` / `RefusalDelta` / `ToolInputJsonDelta` / `AnnotationDelta` / `Stop` / `Usage`）。后台批处理或无 UI 场景通过 `StreamOptions::disabled()` 关闭后，解码器直接跳过增量事件构造与分配。
   - **`ContentBlock(StreamContentBlock)`（始终实时发送，绝不等流结束）**：
     - Anthropic Messages：每次收到 `content_block_stop` 即刻发出对应完整 `ContentBlock`（Thinking / RedactedThinking / Text / ToolUse / ToolResult 等）；
     - OpenAI Responses：每次收到 `response.output_item.done` 即刻发出对应完整 `ContentBlock`（Thinking / Text / Refusal / ToolUse / ToolResult）；
     - OpenAI Chat Completions：在通道切换（Reasoning -> Text -> Refusal -> ToolCalls）、工具索引推进（`tool_calls[index]` 切换）以及 `finish_reason` 到达（早于尾随 usage 块与 `[DONE]`）时即刻发出已收口的完整 `ContentBlock`。
   - **`Message(CompletedMessage)`（始终发送，终态汇总）**：汇总整轮完整 `Vec<AssistantItem>`、停止原因与最终 `Usage`，用于上下文入栈与审计结算（例如满足 OpenAI Chat 同一轮多工具调用归属同一 `AssistantItem` 的协议序列化不变量）。
2. **错误通过 `Result::Err` 返回，不套壳在 `StreamEvent` 中**：
   - 纯函数直调流：`Stream<Item = Result<StreamEvent, TransportError>>`；
   - Actor 通道投递：`SamplerEnvelope { request_id, outcome: Result<StreamEvent, Box<RequestFailure>> }`（失败时在 `RequestFailure` 中一并保留已收到的 `received_usage`、`metrics` 与 `doom_loop_signals`）。
3. **零 `ConversationItem` 遍历、直接复用冻结库类型**：
   - 终态消息直接产出 `Vec<aelita_types::context::AssistantItem>`，采样器内不存在任何 `ConversationItem` 遍历或镜像转换层；直接复用 `aelita_types::basic_types::{ContentBlock, ToolUse}`、`aelita_types::protocol::{ApiProtocol, StopReason, Usage}` 与 `aelita-protocol` 线格式结构。

---

## 模块结构

- [src/lib.rs](./src/lib.rs)：统一入口 `query_stream` / `query_unary`、`LlmTarget`、`UnifiedStream` 与全量公共重导出。
- [src/client.rs](./src/client.rs)：纯函数路径 HTTP 客户端构造（`create_client` / `parse_proxy`）、`ProviderConfig`、`Auth`、`StreamOptions`、`DecodeContext`、`RequestConfig`。
- [src/outbound.rs](./src/outbound.rs) 负责直调和 Actor 共用的请求模式检查、协议字段处理与 Anthropic 头合并。
- [src/anthropic.rs](./src/anthropic.rs)：Anthropic Messages 单函数流式/非流式采样与可复用 `AnthropicStreamDecoder`。
- [src/openai_chat.rs](./src/openai_chat.rs)：OpenAI Chat Completions 单函数流式/非流式采样与可复用 `OpenAiChatStreamDecoder`。
- [src/openai_responses.rs](./src/openai_responses.rs)：OpenAI Responses 单函数流式/非流式采样与可复用 `OpenAiResponsesStreamDecoder`。
- [src/event.rs](./src/event.rs)：`StreamEvent`、`DeltaEvent`、`StreamContentBlock`、`CompletedMessage`、`UnaryResponse`、`SamplerEnvelope`、`RequestFailure`。
- [src/error.rs](./src/error.rs)：`TransportError`、`ApiErrorCode`、`CanonicalErrorKind`、`SentCredentialState`、`CredentialError`、`ProxyError` 与 HTTP/流内错误解析。
- [src/sse.rs](./src/sse.rs)：零拷贝有界 `SseStream<S>`（SWAR 换行扫描、跨 chunk UTF-8 BOM 剥离、10 MiB 缓冲上限）。
- [src/actor.rs](./src/actor.rs) & [src/task.rs](./src/task.rs)：`SamplerActor` 并发调度与单请求 `TaskRunner` 执行管道。
- [src/ring_buffer.rs](./src/ring_buffer.rs)：有界请求环形队列（`Reject` / `EvictOldest`）。
- [src/doom_loop.rs](./src/doom_loop.rs)：服务端 Doom-Loop 检测器与信号解析。
- [src/metrics.rs](./src/metrics.rs)：四阶段 `LatencyTracker`、`InferenceLatencyStats` 与分位数统计。
- [src/transport.rs](./src/transport.rs)、[src/retry.rs](./src/retry.rs)、[src/compression.rs](./src/compression.rs)、[src/endpoint.rs](./src/endpoint.rs)：HTTP/2 + HTTP/1.1 回退传输池、连接预热、重试策略、Zstd 压缩、mTLS 与动态凭据端点。
- [src/request.rs](./src/request.rs)、[src/types.rs](./src/types.rs)、[src/metadata.rs](./src/metadata.rs)：强类型请求选项、领域标量类型、响应头元数据与工具参数 JSON 安全解析。

---

## URL 路径约定（纯函数直调入口）

| 协议 | `base_url` 示例 | 请求路径 |
| --- | --- | --- |
| Anthropic Messages | `https://api.anthropic.com` | `{base_url}/v1/messages` |
| OpenAI Chat Completions | `https://api.openai.com/v1` | `{base_url}/chat/completions` |
| OpenAI Responses | `https://api.openai.com/v1` | `{base_url}/responses` |
| OpenAI Responses 独立压缩 | `https://api.openai.com/v1` | `{base_url}/responses/compact` |

拼接路径时保留部署前缀和查询参数。若端点已经以 `/v1` 结尾，相对路径开头的 `/v1/` 只拼接一次。同名查询参数按 `Endpoint.query_params`、相对路径、基础 URL 的顺序取值。

## 出站代理与混沌测试

保留真实服务的 `base_url`。直调时在 `create_client` 前设置 `ClientConfig.proxy`，Actor 在提交请求前设置 `Endpoint.proxy`。两者都接受 `Some("http://127.0.0.1:8080".to_owned())`，也支持 HTTPS、SOCKS5 和 SOCKS5H 代理地址。`None` 表示直连。Actor 按代理地址隔离连接池，重试和 HTTP/1.1 回退沿用该请求的代理。

在仓库根目录执行以下 PowerShell 命令。测试使用 `AELITA_LIVE_BASE_URL`、`AELITA_LIVE_API_KEY`、`AELITA_LIVE_MODEL` 指向的真实服务，自动启动并回收本地代理。正文故障用例需要 HTTP 网关。HTTPS 经 CONNECT 时只能观察建连和加密字节流。

```powershell
Push-Location modules/aelita-chaos-proxy
cargo build --locked --target-dir ../../target
Pop-Location
$env:AELITA_CHAOS_PROXY_BIN = (Resolve-Path target/debug/aelita-chaos-proxy.exe).Path
cargo test -p aelita-sampler --test live_model chaos:: -- --ignored --nocapture --test-threads=1
```

整组用例会发出真实请求。内核丢包用例还需要 Linux 支持非特权用户网络命名空间、`sch_netem`、`unshare`、`ip`、`tc` 和 Python 3。Windows 使用示例中指定的 WSL 发行版 Ubuntu。只跑跨平台用例时，在上方测试命令末尾加 `--skip kernel_`。

手动启动代理可执行 `& $env:AELITA_CHAOS_PROXY_BIN modules/aelita-chaos-proxy/examples/outage.json`。同目录提供三份配置。

| 配置 | 经过代理时的行为 |
| --- | --- |
| `chaos.json` | 以 20% 概率选择 HTTP 状态、延迟、正文停顿、截断、断流、损坏或分片，其余请求直通。 |
| `outage.json` | 先直通一次，接着连续三次转发前静默、两次延迟真实响应头、一次 503，再直通两次。随后按概率注入双向抖动、限速、连续重传等待、断流或停顿。 |
| `netem.json` | 每条代理连接的上下行分别经过临时 Linux 网络命名空间内的 TCP 链路。首批数据先经历 115 ms 全丢包，再施加相关丢包、抖动、限速、乱序和重复。只操作私有回环接口。 |

`schedule` 按符合过滤条件的请求计数，`fault: null` 表示直通。阶段执行完后才按 `rules` 抽签。相同 `seed` 和请求顺序可重放抽签序列。`network` 在字节流上模拟丢失后的等待和有序重传，达到重传上限时断流。`netem` 在 HTTP 解析前作用于整条连接，内核独立随机丢包，无法通过代理的 `seed` 重放具体包序列。

按请求 `id` 关联 `request`、`upstream`、`injected` 和 `link` 可确认抽签、源站状态、实际注入和各方向的模拟重传。内核统计按 `connection` 和 `direction` 取最后一条 `netem` 的累计值。`drops` 来自队列统计，`retransmits` 来自 TCP 统计。上行全丢包可能早于 HTTP 请求行，此时只有连接事件。可设 `netem.first_connections` 将损伤限制在前几条 TCP 连接，后续新连接自动恢复，便于验证重连。

## 请求与回放

- **传输模式**由直调入口或 Actor 的 `ResponseMode` 决定。流式请求缺少 `stream` 时补 `true`，显式冲突在发送前报错。OpenAI 非流式请求省去 `stream_options`。网关对非流式生成请求返回 `text/event-stream` 时，采样器从本次响应汇总终态，不会重新请求。Actor 的 `ResponseDecode::Raw` 保留原始正文，跳过协议字段处理。
- **Chat Completions** 的统一消息只承载一个候选。采样器省去显式 `n=1`，拒绝多候选以及同时设置 `max_tokens` 和 `max_completion_tokens` 的请求。流式用量由调用方通过 `stream_options.include_usage` 请求。
- **Messages** 默认发送 `anthropic-version: 2023-06-01`。可在 `AnthropicConfig.api_version` 或 Actor 请求头中指定 `2026-10-21`。原生请求中的 `betas`、`workspace_id`、`user_profile_id` 迁移到对应 HTTP 头。若序列化视图已省略这些字段，请通过 `ProviderConfig.extra_headers` 或 `HttpRequestSpec.headers` 提供自定义值。采样器会从正文推导线程、压缩等功能所需的 Beta，并合并去重。
- **Messages 按需压缩**使用 `RequestMode::Compact` 和普通 `/v1/messages` 入口。成功时以返回的 `AssistantItem.messages_content` 取代已摘要的历史，保留首块签名。若因截断或拒绝等原因没有摘要，继续使用原历史。阈值压缩使用 `context_management.edits`，与按需压缩分开配置。
- **Responses 压缩**有两种调用方式。`RequestMode::CompactTrigger` 经普通 `/responses` 入口发送，触发项须在输入末尾。`RequestMode::Compact` 通过 `openai_responses::compact` 发送，Actor 则使用 `/v1/responses/compact`、`ResponseMode::UnaryBytes` 和 Responses 协议解码。独立压缩返回的整个 `output` 窗口按顺序保存到一个 `ContentBlock::Compaction`。回放时用返回的消息替换被压缩的历史，并在 `InferenceConfig::with_endpoint_url` 中传入与原请求相同的基础端点。

---

## 三协议 SSE 特殊点与边界处理

- **公共 SSE 层（`src/sse.rs`）**：跨 TCP 块多字节 UTF-8 完整性、UTF-8 BOM 跨 chunk 剥离、`\r\n`/`\n`/`\r` 兼容、仅剥离 `data:` 后单个前导空格、多行 `data:` 换行拼接、`:` 注释心跳忽略且不重置空闲超时、10 MiB 单事件缓冲上限。
- **Anthropic Messages（`src/anthropic.rs`）**：不依赖 `[DONE]`（以 `message_stop` 终结）；`ping` 与未知事件可出现在任意位置（含 `message_start` 前）且不重置空闲超时；未知未来 `content_block` 收到增量时宽容忽略且不污染回放 `messages_content`；保留空文本带 `signature` 的 `thinking` 块；支持 `server_content_block_start`；按 `input_tokens + cache_creation_input_tokens + cache_read_input_tokens` 汇总输入 Token；导出 `DEFAULT_ANTHROPIC_VERSION`（`2023-06-01`）与 `ANTHROPIC_VERSION_2026_10_21`（`2026-10-21`）。
- **OpenAI Chat Completions（`src/openai_chat.rs`）**：先截获 `data: [DONE]` 与流内 HTTP 200 错误帧；区分 `choices: []` 空元数据帧（`usage: null` 不提前结束）与尾随 `usage` 帧；按 `tool_calls[].index` 独立累加并支持并行交错分片（首帧 `arguments: ""` 与 `type: "custom"` 非自定界自由文本不提前按空对象发射）；兼容网关重复回显 `id`/`name` 与 `name` 增量分片；`custom` 工具自由文本/语法入参保留原文并封装 `{"input": raw}`；推理三字段按优先级单选并支持累积模式去重。
- **OpenAI Responses（`src/openai_responses.rs`）**：按具名事件与 `response.completed`/`incomplete`/`failed`/`cancelled` 驱动（容忍可选尾随 `[DONE]`）；忽略 `obfuscation`/`sequence_number` 等未知字段与未知事件；完整支持 `custom_tool_call`（`output_item.added` / `custom_tool_call_input.delta` / `output_item.done` / `response.completed` / Unary）自由文本入参；从 `output_item.done` 回填被终态省略的 `reasoning` 与 `encrypted_content`；纯 `refusal` 响应正确映射 `StopReason::Refusal`；细分 `vector_store_timeout`（可重试 `ServerError`）与 `bio_policy`/`misalignment_policy_violation`（不可重试 `ContentPolicy`）。
