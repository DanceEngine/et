# aelita-events

GUI 和 TUI 通过有界通道接收单个会话的进程内强类型 [Event](src/event.rs)。宿主合并多个会话时，在外层附加 `SessionId`。事件库不读写历史文件，无需将事件转换为 JSON。

## 采样

[Sampling](src/sampling.rs) 给 [Sampler 原生信封](../aelita-sampler/src/event.rs) 加上轮次。界面用 `request_id` 关联同一次请求的事件。同一轮可以发起多个请求。

| 入口 | 如何投递到 `Event::Sampler` |
| --- | --- |
| `SamplerActor` | 用 `Sampling { turn, envelope }` 移交收到的信封。提交前失败时，用请求原有的 ID 和 `Sampling::from_stream(turn, request_id, Err(error))` 报告。 |
| `query_stream` | 将建流错误或每个流项交给 `Sampling::from_stream`。 |
| `query_unary` | 遍历 `Sampling::from_unary`。成功时依次得到响应开始、可选元数据、终态消息、传输结束。失败时只得到一次错误。 |

`ModelRequestStarted` 表示 Agent 发起请求。`StreamStarted` 表示收到成功响应头。`ModelMetadata` 和 `FirstToken` 分别提供模型信息和首字耗时。

| Sampler 内容事件 | 界面如何使用 |
| --- | --- |
| `Delta` | 可选的打字机展示、引用提示和实时用量。关闭增量不影响内容块或终态消息。 |
| `ContentBlock` | 流中单个块已完整，可以显示思考、正文、拒绝或工具调用等内容。模型提出调用时，本地工具可能还未获准执行。 |
| `Message` | 一次采样的终态。用 `CompletedMessage.messages` 中的 `Vec<AssistantItem>` 确认本次回复，避免把已显示的片段和完整块再次追加。保留 `complete`、可选的服务端 ID、停止原因、停止序列和用量。 |
| `RawSse`、`RawBody` | 仅在 Sampler 提供时转交。原始模式可能只有这些响应内容。 |

`complete = false` 表示 Sampler 未将该回复标为完成，例如 Responses 返回 `incomplete`。界面结合 `stop_reason` 判断停止原因。`StreamEnded` 交付传输统计与累计检测信号。失败走 `envelope.outcome` 的 `Err` 分支，Actor 提供的部分用量、计时和检测信号随 `RequestFailure` 一同保留。`DoomLoopSignals` 用于实时提示。

`Retrying` 表示 Sampler 在同一请求内重试传输。`ModelRequestRetrying` 关联导致 Agent 重采样的上一个请求，下一次采样分配新的 ID。`ModelCancellationRequested` 记录发起取消的原因，实际取消结果以采样器返回值为准。

三套协议的响应内容、统一结果和原始帧可见范围见[采样结果对照](Doc/Sampler-response-data-loss.md)。OpenAI 引用标注另有单独记录，[助手消息 `AssistantItem` 没有 `annotations` 字段](Doc/AssistantItem-annotations.md)。

## 会话和循环

| 阶段 | 事件与关联方式 |
| --- | --- |
| [会话](src/session.rs) | 新建、恢复或启动失败。恢复时带回来源、下一轮、累计用量、历史修复标记和待处理调用。分叉结果由父会话报告。淘汰与关闭分开报告。 |
| 配置和输入 | 区分模式、权限模式、模型、配置和工具目录的变更与拒绝。队列操作按 `PromptId` 关联，`PromptAdded` 使用写入上下文的 `UserItem` 表达用户输入、系统注入及代理来信。 |
| 循环和轮次 | `AgentLoopStarted` 至 `AgentLoopFinished` 之间可包含多轮 `TurnStarted` / `TurnEnded`。`LoopContinued` 指明跨轮续跑原因。轮次可完成、中断或失败。循环可自然结束、达到上限、由 Hook、工具或模型停止、挂起、中断或失败。 |
| 回复采纳 | `AssistantCommitted` 确认该请求的回复已写入上下文。自然结束时用 `AssistantPosition` 的请求 ID 和 `messages` 下标定位最终回复。无最终回复时位置为空。 |
| [工具](src/tool.rs) | `ToolCallPrepared` 将实际参数与轮次、请求 ID、批内序号关联。后续审批、撤回、执行、进度、后台任务、结果和中断沿用该位置。`ToolPermissionDecided` 复用权限库的 `Decision` 和 `ToolPermissionError`，保留拒绝来源与是否结束本轮。审批答复通过权限库的专用通道提交。 |
| 结果写回 | 工具执行完成后，`ToolResultCommitted` 确认写回，首次提供结果或替换结果时携带新内容。放弃提前执行的结果用 `ToolResultDiscarded`。跨重启的挂起与恢复按原轮次和工具调用 ID 配对。 |
| 上下文维护 | 压缩记录触发原因与成功、跳过、Hook 中止、取消或失败。成功时从 `CompactionOutcome` 提取方式、前后 token 数、替换条数和用量。剥图复用 `StripImagesOutcome`。Hook 故障记录拦截点、名称和原因。 |

采样用量、轮次合计、循环和会话累计值各自用于对应层级的显示，不能互相累加。请求错误的展示摘要使用 [ModelError](src/error.rs)。响应头、原始帧与完整错误可能含有敏感信息，界面应按需展示。

## 投递

[observation_channel](src/lib.rs) 由调用方指定容量。`emit_observation` 等待空位，接收端关闭时通过 `ObservationSendError` 交还未发送的事件。

`Event::is_persistable` 供会话转发时判断是否必须等待空位。允许跳过的只有 `Delta` 和工具的输出分片、进度状态。工具转入后台、采样内容块、终态、原始响应和错误都要求保留。序列化与存储由需要它们的宿主自行处理。
