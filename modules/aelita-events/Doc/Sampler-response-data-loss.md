# Sampler 服务端响应与统一结果对照

2026-12-12 核对，源码基线 `d7599e21774d`。范围包括 Chat Completions、Responses、Anthropic Messages 的 HTTP 正文和 SSE、两种压缩路径、直调和 SamplerActor。OpenAI 引用标注详见[`AssistantItem` 没有 `annotations` 字段](AssistantItem-annotations.md)。

## 判定依据

[统一上下文的职责](../../aelita-types/README.md#L3)是跨协议表达会话与内容。[Sampler 的约定](../../aelita-sampler/README.md#L48)把可关闭的展示增量、已完成内容块、整轮消息、错误分开交付。**判断内容是否保留，要看消费者能否从相应返回值取得同一信息。** 对应字段改名、多个事件合成同一块，或上下文没有重复保存协议字段，均不足以判为缺陷。

| 分类 | 判定与例子 |
| --- | --- |
| 已保留 | 正文转成 Text，完整推理项保存在 `Thinking.responses`，Anthropic 图片、引用、MCP 结果等保存在 `messages_content`。缺少同名通用字段不影响从已交付的原生块取回。 |
| 归一化 | 工具请求数相加后仍有总数，多个停止原因合并后仍有统一分类，同一正文的重复快照只需交付一次。调用方无法从总数反推出各项明细。 |
| 仅部分路径可见 | 流式完整块已交付但终帧缺该项，或 OpenAI 的结构化标注只通过展示增量交付。网页链接仍可能直接出现在正文里，文件引用的文件 ID 则可能仅存在于标注中。 |
| 独立结果未交付 | 仅在服务端**实际返回**相应内容时成立。例如生成图像的结果非空，完整块、最终消息及其他解码事件都取不到图像。调用次数或文字描述无法替代原始结果。是否要求统一接口支持该能力，需另看功能契约。 |
| 协议和诊断信息未透传 | 配置回显、内部序号、概率、计费细分、审核及网关诊断等按字段列出。不能凭未透传认定统一上下文缺字段。 |
| 条件性风险或错误退出 | 截断、前后快照不同、未知类型和解析失败等单独列条件。不把异常路径记作正常回复缺失。 |

### 官方定义、项目类型和实际交付

官方文档说明服务端允许返回哪些内容，仓内协议类型说明哪些值可以解码，Sampler 的转换代码决定调用方实际能取到什么。要认定某次调用漏掉了结果，还需要该次响应中确有此值的证据。要认定实现有缺陷，还需要统一接口对这项语义有明确承诺。

| 对照 | 官方或仓内定义 | Sampler 路径和结论 |
| --- | --- | --- |
| Responses 图片与审批 | [OpenAI Responses](https://developers.openai.com/api/reference/resources/responses/methods/create/) 和仓内[生成图片结果](../../../Doc/References/openai/crate_responses.md#L14819)、[MCP 审批请求](../../../Doc/References/openai/crate_responses.md#L15485)有独立载荷。 | [图片类型](../../aelita-protocol/src/openai/responses/items.rs#L411)和[审批请求](../../aelita-protocol/src/openai/responses/items.rs#L485)可解码。[实时块](../../aelita-sampler/src/openai_responses.rs#L1084)和[终态](../../aelita-sampler/src/openai_responses.rs#L1533)均跳过两类项。若已完成的普通响应只含生成图片项，[创建条目的条件](../../aelita-sampler/src/openai_responses.rs#L1575)不成立，结果可为 `complete=true` 且 `messages` 为空。若含待审批项，无法从这些解码结果提取审批 ID 和参数。 |
| Responses 搜索 | [可选的来源及命中结果](../../../Doc/References/openai/crate_responses.md#L103)在 [WebSearchToolCall](../../aelita-protocol/src/openai/responses/items.rs#L382) 中可表示。 | [调用点](../../aelita-sampler/src/openai_responses.rs#L1518)没有传 `results` 给[格式化函数](../../aelita-sampler/src/openai_responses.rs#L1794)，该函数也忽略 `action.sources`。动作描述仍在，独立的搜索命中列表未交付。 |
| Chat 音频 | [OpenAI Chat](https://developers.openai.com/api/reference/resources/chat/subresources/completions/methods/create/) 定义音频 ID、数据、过期时间和转写。[响应](../../aelita-protocol/src/openai/completions/types.rs#L135)包含四项，[回传引用](../../aelita-protocol/src/openai/completions/input.rs#L221)只有 ID。 | [流式](../../aelita-sampler/src/openai_chat.rs#L790)与[非流式](../../aelita-sampler/src/openai_chat.rs#L1171)均只填引用。下一轮引用该音频所需的 ID 保留。若要播放音频、展示独有转写或查询过期时间，解码结果没有这些值。 |
| Anthropic 工具次数和容器 | [Claude Messages](https://platform.claude.com/docs/en/api/messages/create) 分别列出工具请求数和容器信息。[统一 Usage](../../aelita-types/src/protocol.rs#L143)定义服务端工具总数。 | [两种请求数相加](../../aelita-sampler/src/anthropic.rs#L1473)符合总数语义。容器 ID 是另一种信息，[流式消息更新](../../aelita-sampler/src/anthropic.rs#L703)和[非流式转换](../../aelita-sampler/src/anthropic.rs#L1354)都没有传出消息级容器。若调用方只有该结果，无法据此填写暂停续传的容器 ID。 |

### 请求能否启用这些能力

[Responses 序列化](../../aelita-protocol-serialization/src/openai_responses/mod.rs#L540)接收额外工具和 [`include`](../../aelita-protocol-serialization/src/openai_responses/mod.rs#L575)，[工具枚举](../../aelita-protocol/src/openai/responses/tools.rs#L525)含 MCP 和图片生成。[Chat 序列化](../../aelita-protocol-serialization/src/openai_completions/mod.rs#L498)可传音频配置、模态与概率选项。[Sampler 请求检查](../../aelita-sampler/src/outbound.rs#L92)允许这类请求通过。只有启用相应功能且服务端实际给出非空值时，才有对应结果可核对。Chat 多候选则被请求端明确限制。WebSocket 指令由 [HTTP 入口](../../aelita-sampler/src/outbound.rs#L184)拒绝，未列作 HTTP 漏收事件。

### 统一上下文和采样结果的关系

- [`ConversationItem`](../../aelita-types/src/context/mod.rs#L44) 可以持有 [`ResponsesOutputHistory.output` 和 `MessagesPauseHistory.container_id`](../../aelita-types/src/context/history.rs#L11)，也能持有 [`BackendToolKind`](../../aelita-types/src/context/backend_tool.rs#L71)。这些类型可保存原生输出、容器和托管工具信息。[请求序列化](../../aelita-protocol-serialization/src/openai_responses/input.rs#L318)也能使用调用方提供的历史。
- [Sampler 的终态](../../aelita-sampler/src/event.rs#L294)是 `CompletedMessage`，其中 `messages` 是 `Vec<AssistantItem>`。[`AssistantItem`](../../aelita-types/src/context/assistant.rs#L14) 是 `ConversationItem::Assistant` 的载荷。Sampler 不同时构造它的同级历史变体。[通用内容类型](../../aelita-types/src/basic_types/content.rs#L17)有 Image 和 Audio，也要有实际创建这些块的解码分支，消费者才能取得。
- 本文检查 [所有已解码事件及失败信封](../../aelita-sampler/src/event.rs#L29)、[展示增量](../../aelita-sampler/src/event.rs#L159)、原生嵌套内容以及非流式返回。原始帧和错误体另列。界面无需通过增量重建最终消息。[事件库](../src/sampling.rs#L24)原样移交已有结果。
- 以下各表按协议字段列出 Sampler 的处理结果。表中“未转交”指无法从所述路径取回原值。25 种输出和 43 种事件是分支覆盖数，两者有重叠，不能相加得到缺陷数。仓内录制和仅经源码核实的情形在末节分列。

## OpenAI Responses

### 普通生成的 6 种有转换的输出项

按 [`OutputItem`](../../aelita-protocol/src/openai/responses/items.rs#L590) 对照 [流式完整块](../../aelita-sampler/src/openai_responses.rs#L948)、[流式终态](../../aelita-sampler/src/openai_responses.rs#L1146) 和[非流式终态](../../aelita-sampler/src/openai_responses.rs#L1242)。两种终态共用 [`convert_output_items`](../../aelita-sampler/src/openai_responses.rs#L1413)。

| 输出项 | 保留 | 合并、改变或未转交的值 |
| --- | --- | --- |
| `message` | 非空 `content[type=output_text].text`、`content[type=refusal].refusal` 和条目 `phase`。只有 phase 也可以产生条目。 | 未转交项级 `id`、`role`、`status`、空段和段索引。[消息内容](../../aelita-protocol/src/openai/responses/items.rs#L311)中的 `summary_text`、`reasoning_text` 整段跳过。输出文本的 `logprobs`、`annotations` 不进入通用文本块。 |
| `reasoning` | [`Thinking.responses`](../../aelita-types/src/basic_types/thinking.rs#L41) 持有原生 `ReasoningItem`，包括 `id`、`summary`、`content`、`encrypted_content`、`status`。 | 展示字符串会简化结构，原生项仍可读。不同快照之间的补齐规则见下文。 |
| `function_call` | `call_id`、`name`、解析后的 `arguments` 和非空参数原文。 | 未转交项级 `id`、`async`、`caller` 及其中的 `caller_id`、`namespace`。原始 `status` 参与筛选后未保留。缺失参数与空串都可变成空对象。 |
| `custom_tool_call` | `call_id`、`name`、解析后的 `input` 和非空输入原文。 | 同样未转交 `id`、`async`、`caller`、`namespace`。两种调用都成为 `ToolUse`，没有原始调用种类。 |
| `web_search_call` | `id` 作为工具结果 ID。[格式化文本](../../aelita-sampler/src/openai_responses.rs#L1794)包含动作、状态和 ID。搜索优先写 `queries`，再取 `query`。打开页面写 URL，页内查找写 pattern 及可用 URL。 | [`action.sources`、`results`](../../aelita-protocol/src/openai/responses/items.rs#L229) 未转交，包括来源类型和 URL、标题、摘要、图片地址、来源站、说明、缩略图及尺寸。两种查询同时有值时舍弃单数项。未知或缺失动作写成 search，缺失状态写成 completed。调用失败也走 `ok_text`，没有结构化失败标记。 |
| `compaction` 或 `compaction_summary` | [`NativeCompaction`](../../aelita-sampler/src/openai_responses.rs#L1319) 保留 `id` 与 `encrypted_content`。 | 未转交 `created_by` 和原始别名。来源模型取请求配置。独立压缩端点见后文。 |

### 普通生成中未转成内容的 25 种仓内输出变体

仓内[官方文档快照的响应 `output` 区段](../../../Doc/References/openai/crate_responses.md#L12045)列出 26 类，其中 6 类有上述转换，另 20 类在下表。另有 `local_shell_call`、`local_shell_call_output`、`agent_message`、`multi_agent_call` 和 `multi_agent_call_output` 这 5 类，仓内协议定义了相应分支，本次未在该快照的响应枚举里找到。以下将它们计入代码覆盖范围，实际可用性取决于提供方和版本。

[完整块分支](../../aelita-sampler/src/openai_responses.rs#L1084)和[终态分支](../../aelita-sampler/src/openai_responses.rs#L1533)都跳过下表各项。第二列是[协议声明](../../aelita-protocol/src/openai/responses/items.rs#L349)的全部直接字段，这些项的嵌套数据也没有交付。“计数”表示在使用这份 `output` 转换 `usage` 时，该项为 `server_tool_calls` 贡献 1，无法从总数反查具体调用。没有 `usage` 时不会仅为计数创建用量。

| 服务端 `type` | 未交付字段 | 计数 | 直接影响 |
| --- | --- | --- | --- |
| `function_call_output` | `id`、`call_id`、`output`、`status`、`caller`、`created_by`、`name`、`namespace` | 否 | 函数结果文本和多模态输出 |
| `file_search_call` | `id`、`queries`、`status`、`results` | 是 | 查询、命中文件 ID、文件名、属性、分数和正文 |
| `computer_call` | `id`、`call_id`、`pending_safety_checks`、`status`、`action`、`actions` | 是 | 单个或批量动作、待确认检查 |
| `computer_call_output` | `id`、`call_id`、`output`、`status`、`acknowledged_safety_checks`、`created_by` | 否 | 截图、文件引用、已确认检查 |
| `code_interpreter_call` | `id`、`code`、`container_id`、`outputs`、`status` | 是 | 代码、容器 ID、日志、图片 URL |
| `image_generation_call` | `id`、`result`、`status`、`action`、`background`、`error`、`output_format`、`quality`、`revised_prompt`、`size`、`svg_usage` | 是 | 图片结果、重写提示词、格式、错误及审核详情、SVG 用量 |
| `local_shell_call` | `id`、`action`、`call_id`、`status` | 是 | 命令、环境变量、用户、工作目录和超时 |
| `local_shell_call_output` | `id`、`output`、`status` | 否 | 本地命令输出 |
| `shell_call` | `id`、`action`、`call_id`、`environment`、`status`、`caller`、`created_by` | 是 | 命令列表、超时、输出上限和执行环境 |
| `shell_call_output` | `id`、`call_id`、`output`、`max_output_length`、`status`、`caller`、`created_by` | 否 | 每条命令的 stdout、stderr、退出码或超时和创建者 |
| `apply_patch_call` | `id`、`call_id`、`operation`、`status`、`caller`、`created_by` | 是 | 文件路径、创建、更新或删除操作及差异内容 |
| `apply_patch_call_output` | `id`、`call_id`、`status`、`output`、`caller`、`created_by` | 否 | 补丁执行状态和回执 |
| `mcp_call` | `id`、`arguments`、`name`、`server_label`、`approval_request_id`、`error`、`output`、`status` | 是 | 服务、工具、参数、审批关联、输出和错误 |
| `mcp_list_tools` | `id`、`server_label`、`tools`、`error` | 否 | 工具名、描述、输入模式、标注和列举错误 |
| `mcp_approval_request` | `id`、`arguments`、`name`、`server_label` | 否 | 待审批的工具、服务和参数 |
| `mcp_approval_response` | `id`、`approval_request_id`、`approve`、`reason` | 否 | 审批关联、决定和原因 |
| `custom_tool_call_output` | `call_id`、`output`、`id`、`status`、`caller`、`created_by` | 否 | 自定义工具的文本或多模态结果 |
| `program` | `id`、`call_id`、`code`、`fingerprint` | 是 | 程序源码和指纹 |
| `program_output` | `id`、`call_id`、`result`、`status` | 否 | 程序结果和状态 |
| `tool_search_call` | `id`、`arguments`、`execution`、`call_id`、`status`、`created_by` | 否 | 发现工具的参数和执行方 |
| `tool_search_output` | `id`、`execution`、`tools`、`call_id`、`status`、`created_by` | 否 | 发现的工具定义和执行方 |
| `additional_tools` | `id`、`role`、`tools` | 否 | 新增工具定义和所属角色 |
| `agent_message` | `id`、`author`、`content`、`recipient`、`agent` | 否 | 作者、接收者、Agent 名以及文本、文件、图片、拒绝或加密内容 |
| `multi_agent_call` | `id`、`action`、`arguments`、`call_id`、`agent` | 是 | 对其他 Agent 的动作、参数及目标 |
| `multi_agent_call_output` | `id`、`action`、`call_id`、`output`、`agent` | 否 | 其他 Agent 的输出文本、标注和概率 |

[`count_server_tools`](../../aelita-sampler/src/openai_responses.rs#L1683) 还计入 `web_search_call` 和 `custom_tool_call`，合计 12 种。这里统计输出项，和服务端报告的实际请求数可能不同。协议的 `Unknown` 另计。[`OutputItem` 的历史表示](../../aelita-protocol/src/openai/responses/items.rs#L626)没有随普通生成结果整体返回。

### 仓内 Response 的 42 个顶层字段和用量明细

[Response 定义](../../aelita-protocol/src/openai/responses/types.rs#L346)与[模型信息提取](../../aelita-sampler/src/openai_responses.rs#L533)、[终态构造](../../aelita-sampler/src/openai_responses.rs#L1173)、[推理强度](../../aelita-sampler/src/openai_responses.rs#L1665)、[用量转换](../../aelita-sampler/src/openai_responses.rs#L1726)逐项对照如下。

| 字段 | Sampler 的处理结果 |
| --- | --- |
| `id`、`model`、`metadata`、`reasoning` | 保留合法响应 ID 和模型。只从 metadata 提取 `system_fingerprint`，其余键值未保留。只从 reasoning 读取可识别的 `effort` 作为 `reply_reasoning_effort`，缺失或解析失败回退请求值。未转交 `context`、`generate_summary`、`mode`、`summary` 配置。实际推理内容见上表。 |
| `output`、`output_text` | 按上面两表转换 `output`。[官方定义](../../../Doc/References/openai/crate_responses.md#L17062)把顶层 `output_text` 列为 SDK 汇总属性。仓内协议兼容该字段，Sampler 读取消息段文本。正常响应的正文由消息段提供，此项不计作丢正文。 |
| `status`、`incomplete_details`、`error`、`end_turn` | 归一化为完成标志、停止原因或错误，规则见下。服务端的 end_turn 没有直接使用。非失败响应附带的 error 不独立交付。 |
| `usage` | 保留 `input_tokens`、`output_tokens`、`total_tokens`、`input_tokens_details.cached_tokens`、`cache_write_tokens`、`output_tokens_details.reasoning_tokens`。未转交 [`cache_write_tokens_details`](../../aelita-protocol/src/openai/responses/types.rs#L266) 下的 `ttl_12h_tokens` 和 `ttl_30m_tokens`。缺失明细可与零合并。 |
| `tool_usage` | [协议声明](../../aelita-protocol/src/openai/responses/types.rs#L322)的工具用量明细未进入统一用量。未转交 `web_search.num_requests`，`image_gen` 的输入、输出、总计、缓存 token 数，输入输出图像与文本各自用量及 `cached_image_tokens`、`cached_text_tokens`。 |
| `object`、`created_at`、`completed_at`、`conversation`、`previous_response_id` | 不保留对象标签、服务端创建和完成时间、会话 ID 或上一个响应 ID。本地接收时间和本次响应 ID 不能替代这些字段。 |
| `input_transformations`、`moderation` | 未转交输入变换的 `id`、`action`、`reason`、`type`，以及输入输出审核明细，内容同下文 Chat。 |
| `prompt_cache_diagnostics`、`prompt_cache_key`、`prompt_cache_options`、`prompt_cache_retention` | 未转交命中、未命中、无法比较等诊断，含 `cache_missed_tokens`、`reason`、`comparison_reusable_tokens`。缓存键、模式、TTL、比较响应 ID 和保留策略均未传递。 |
| `tools`、`tool_choice`、`parallel_tool_calls`、`max_tool_calls`、`instructions`、`prompt` | 不返回工具定义、选择方式、并行及上限、指令和提示模板的 ID、版本、变量。 |
| `temperature`、`top_p`、`top_logprobs`、`max_output_tokens`、`text`、`truncation`、`image` | 不返回采样参数、输出上限、格式和详细程度、截断策略和图像上下文压缩设置。 |
| `service_tier`、`background`、`store`、`user`、`safety_identifier`、`access_programs` | 未转交实际服务档位及这些运行、存储、身份和访问配置的回显。 |

[停止判断](../../aelita-sampler/src/openai_responses.rs#L1605)有以下信息合并。

- 正常转换时仅 `status=completed` 的 `complete` 为真。有可执行工具时归入 `ToolUse`，否则有拒绝且没有正文才是 `Refusal`，其余为 `EndTurn`。
- `incomplete` 下的 `max_output_tokens`、`content_filter` 分别成为 `MaxTokens`、`ContentFilter`。`max_messages`、`steered`、缺失或其他未知原因都成为 `EndTurn`，同时 `complete=false`。[`max_prompt_tokens` 和 `context_length_exceeded`](../../aelita-sampler/src/openai_responses.rs#L1113)转为上下文溢出错误，原因留在错误文本中，无终态消息。
- 非流式 `queued`、`in_progress`、未知或未给状态都可得到 `complete=false` 且无停止原因，原状态无法区分。非流式失败、取消以及流式对应事件走错误路径。流式由外层事件决定是否收口，成功收口后的完成标志取内层 `response.status`。

### Responses 协议层声明的 61 种流事件

按[协议的事件定义](../../aelita-protocol/src/openai/responses/events.rs#L44)计数，包含 Metadata，不重复计算别名和 Unknown。下表按事件名分组。前 18 种有专门处理，其余 43 种都进入[只报告流有进展的分支](../../aelita-sampler/src/openai_responses.rs#L898)。这里统计的是事件处理方式，同一份正文可能在多个快照里重复出现。

| 有专门处理的事件 | 使用情况 |
| --- | --- |
| `response.created`、`response.queued`、`response.in_progress` | 只尝试发一次模型或指纹信息，转换并保存最近一次用量。无独立排队或运行事件，不缓存这里的响应 ID、输出快照和其他字段。 |
| `response.completed`、`response.incomplete` | 保存终帧响应并结束读取，按终态规则转换。 |
| `response.failed`、`response.cancelled` | 更新可用用量后返回错误，响应中的部分输出和 ID 不组成终态。 |
| `error` | 别名 `response.error`。保留消息、可用错误码及可解析重试时间，未转交 `param` 等详情。 |
| `response.output_item.added` | 只缓存函数或自定义调用的非空 `call_id`、`name` 给后续参数增量。初始参数及其他项内容没有作为终态后备保存。 |
| `response.output_item.done` | 按 `output_index` 保存最后一次完成项，尝试发送 6 类完整块。没有独立的原生完成项事件。 |
| `response.output_text.delta`、`response.refusal.delta` | 非空内容触发首字统计，可选发正文或拒绝增量。词元概率不转交。 |
| `response.reasoning_text.delta`、`response.reasoning_summary_text.delta` | 两者都变成 `ThinkingDelta`，看不到是推理原文还是摘要。 |
| `response.function_call_arguments.delta`、`response.custom_tool_call_input.delta` | 都变成可选 `ToolInputJsonDelta`，带输出索引和当时已知的调用 ID、名称。自定义输入可以是纯文本。 |
| `response.function_call_arguments.done` | 只缓存非空 `name`，不取完整 `arguments`，也不据此修补最终调用。 |
| `response.output_text.annotation.added` | 开启增量时转换可识别标注，不保留所属项、段或标注序号。 |

| 未转交载荷的事件 | 影响 |
| --- | --- |
| `codex.response.metadata` | 别名 `response.metadata`。未转交嵌入的 `headers.x-codex-turn-state`。同名 HTTP 头若另有返回，仍在响应头列表中。 |
| `response.content_part.added`、`response.content_part.done` | 忽略内容段快照 `part`，其中独有的文本、拒绝、标注和概率无法从这些事件获得。 |
| `response.output_text.done`、`response.refusal.done` | 忽略完整正文、概率及拒绝文本。 |
| `response.reasoning_summary_part.added`、`response.reasoning_summary_part.done`、`response.reasoning_summary_text.done`、`response.reasoning_text.done` | 忽略摘要段、状态和两类最终文本。 |
| `response.custom_tool_call_input.done` | 忽略完整自定义工具输入。 |
| `response.audio.delta`、`response.audio.done`、`response.audio.transcript.delta`、`response.audio.transcript.done` | 音频数据、转写文本和各自的结束信号均未交付。 |
| `response.web_search_call.in_progress`、`response.web_search_call.searching`、`response.web_search_call.completed` | 无单独网页搜索进度，完成项可有动作简述。 |
| `response.file_search_call.in_progress`、`response.file_search_call.searching`、`response.file_search_call.completed` | 无文件搜索进度。 |
| `response.code_interpreter_call.in_progress`、`response.code_interpreter_call.interpreting`、`response.code_interpreter_call.completed`、`response.code_interpreter_call_code.delta`、`response.code_interpreter_call_code.done` | 无执行进度、代码分片和完整代码。 |
| `response.compaction.compacting` | 无正在压缩的状态事件，完成的压缩项可保留。 |
| `response.image_generation_call.in_progress`、`response.image_generation_call.generating`、`response.image_generation_call.completed`、`response.image_generation_call.partial_image` | 未转交进度和 `partial_image_b64`、`partial_image_index`、`background`、`output_format`、`quality`、`size`。 |
| `response.mcp_call.in_progress`、`response.mcp_call.completed`、`response.mcp_call.failed`、`response.mcp_call_arguments.delta`、`response.mcp_call_arguments.done` | 无调用进度、成功失败、参数分片和完整参数。 |
| `response.mcp_list_tools.in_progress`、`response.mcp_list_tools.completed`、`response.mcp_list_tools.failed` | 无工具列举进度和成败。 |
| `response.shell_call_command.added`、`response.shell_call_command.delta`、`response.shell_call_command.done` | 未转交命令、分片及命令索引。 |
| `response.shell_call_output_content.delta`、`response.shell_call_output_content.done` | 未转交命令索引、stdout、stderr 分片及带退出结果的完整输出。 |

[流事件转换](../../aelita-sampler/src/openai_responses.rs#L560)没有把 `sequence_number`、`item_id`、`content_index`、`summary_index`、`annotation_index`、`obfuscation` 作为原始位置和附加信息交付。`output_index` 在工具输入增量、完整块和内部状态使用。一个消息有多个段时，多个完整块可共用同一索引。正文、思考和拒绝增量只带字符串，块边界另行编号，到终帧才统一关闭。同一输出项内同类段无法按原分段区分。

### 哪些条件会让实时块和终态不同

1. [终帧 output 为空](../../aelita-sampler/src/openai_responses.rs#L1157)时，按索引顺序取已收到的 `output_item.done`。同索引后到的完成项覆盖前一项。只有段快照、文本完成事件或展示增量时，终态没有相应内容。索引有空洞时，重新枚举还会压紧索引。
2. [终帧 output 非空](../../aelita-sampler/src/openai_responses.rs#L1361)时，只补回缺席的推理项和压缩项。同一推理项只在终帧缺 `encrypted_content` 时补这一字段，不补摘要、正文或状态。其他早先完成但终帧缺失的项可能只存在于已发的完整块。已有块按输出索引去重，终帧新增段、修改内容或调整顺序时不一定补发对应的实时块。
3. [函数和自定义调用已提前解析](../../aelita-sampler/src/openai_responses.rs#L991)时，[终态按 call_id 取缓存](../../aelita-sampler/src/openai_responses.rs#L1482)。同一调用若终帧改了参数，`ToolUse.input` 可保留旧解析值，`raw_arguments` 却来自终帧。终帧给空串时不填原文。这是条件性不一致，不能据此推断某次服务端改过参数。
4. `function_call` 的实时块跳过 `incomplete`、`in_progress`，身份不全、参数缺失或解析失败则暂缓。若整个响应是 `incomplete`，[终态只收 status 明确为 completed 的函数调用](../../aelita-sampler/src/openai_responses.rs#L1450)。无状态的调用可能已发块却未进终态。其他响应状态下不做同样过滤。自定义调用没有该状态检查。终态中缺少必要身份、身份校验失败、重复调用 ID 或未能解析参数时可整次报错。
5. `[DONE]` 在此协议不算终态。未收到可结束的协议事件就遇到 [EOF](../../aelita-sampler/src/openai_responses.rs#L336)，返回 `IncompleteStream`。成功路径在首个 `response.completed` 或 `response.incomplete` 收口，之后的帧不再进入协议结果。

### 独立压缩 /responses/compact

[协议 CompactedResponse](../../aelita-protocol/src/openai/responses/types.rs#L368) 声明 8 个字段。[Sampler 实际读取 CompactedWindow](../../aelita-sampler/src/openai_responses.rs#L104) 的 `id`、`object`、`output`、`usage`。未转交 `created_at`、`image`、`safety_identifier`、`service_tier`。object 只校验 `response.compaction`。用量同普通 Responses，工具计数传 0。模型和推理强度取请求配置，成功固定为 `complete=true`、`EndTurn`。

- [原生压缩窗口](../../aelita-types/src/context/compaction.rs#L44)保存整组 [CompactItem](../../aelita-protocol/src/openai/responses/compaction.rs#L64)，包括 `compaction`、`message`、`reasoning`、`function_call`、`function_call_output`。这里的函数结果、输出文本的标注和概率、图片和文件引用可随窗口保留。
- 这个类型只接受上述 5 类项及 [CompactContentBlock](../../aelita-protocol/src/openai/responses/compaction.rs#L21) 支持的段。压缩项不带 `created_by`，调用和结果缺少普通输出中的 `caller` 等扩展字段，输入文件或图像不保留所有普通项的缓存设置。遇到不支持的标签会解码失败。缺少非空加密压缩项时[返回协议错误](../../aelita-sampler/src/openai_responses.rs#L1337)，不会发残缺窗口。

## OpenAI Chat Completions

[非流式响应和流式块](../../aelita-protocol/src/openai/completions/types.rs#L57)各有 10 个顶层字段。以下同时核对了[流式选择与用量](../../aelita-sampler/src/openai_chat.rs#L229)、[增量处理](../../aelita-sampler/src/openai_chat.rs#L708)、[流式终态](../../aelita-sampler/src/openai_chat.rs#L905)和[非流式终态](../../aelita-sampler/src/openai_chat.rs#L1059)。

| 数据 | 处理结果 |
| --- | --- |
| `id`、`model`、`system_fingerprint` | 合法值保留。SSE 逐字段取首个可用值，后来的不同值不再更新。正文元数据事件只发一次，较晚才到的指纹仍可进入条目。 |
| `created`、`object`、`service_tier`、非流式 `metadata`、流式 `obfuscation` | 没有交付。服务端创建时间、实际服务档位和自定义元数据无法从本地计时或请求值确定。 |
| `moderation` | Chat 和 Responses 都未转交[审核对象](../../aelita-protocol/src/openai/utils.rs#L29)。`input`、`output` 下的单项或多项结果、模型、类型、`flagged`、`categories`、`category_scores`、`category_applied_input_types`，以及审核错误的 `code`、`message` 均未转交。停止原因 `content_filter` 只表达停止分类。 |
| `choices[].index` | [协议请求只允许一个候选](../../aelita-sampler/src/outbound.rs#L117)。若服务端仍返回多个，非流式只取第一个 index 0，无 0 则报错。流式跳过非 0 的整条候选，同一帧多个 0 会共用状态。额外候选的内容、工具和结束原因均无法读取。 |
| `choices[].logprobs` | 正文 `content` 和拒绝 `refusal` 的逐 token 数据未转交，包括 `token`、`bytes`、`logprob` 和候选 `top_logprobs`。Responses 的 [LogProb](../../aelita-protocol/src/openai/responses/items.rs#L190) 同样未进入消息或展示增量。 |
| `message` 或 `delta` 的 `role`、`content`、`refusal`、`annotations` | 非空正文和拒绝文字进入对应内容块。角色归为 Assistant，原始角色标签、空串与缺失的区别、分片边界和不同通道的逐帧交错顺序不保留。可识别的流式引用可作展示增量。 |
| `reasoning_content`、`reasoning`、`reasoning_text` | [依次选择首个非空值](../../aelita-sampler/src/openai_chat.rs#L572)，同时有值时其余内容不进入推理块。流式按每个 delta 选择。累计模式只追加去掉上一段前缀后的后缀，前缀不符时整段追加，无法表示对旧文的删除或改写。 |
| `audio` | [流式](../../aelita-sampler/src/openai_chat.rs#L790)取最后一个非空 `id`，[构造条目](../../aelita-sampler/src/openai_chat.rs#L1022)时写入。[非流式](../../aelita-sampler/src/openai_chat.rs#L1171)也只存非空 `id`。两者均未转交 `data`、`transcript` 和 `expires_at`，无音频或转写增量。 |
| `tool_calls`、`function_call` | 有效调用成为 [ToolUse](../../aelita-types/src/basic_types/tool.rs#L70)，带 ID、名称、解析输入及非空参数原文。`function.arguments` 和 `custom.input` 没有独立种类字段。旧式 function_call 使用本地固定 ID `fn_call`。其余条件见下。 |
| `finish_reason` | [映射规则](../../aelita-sampler/src/openai_chat.rs#L1188)合并 `tool_calls` 与 `function_call` 为 `ToolUse`。`length` 为 `MaxTokens`，`content_filter` 为 `ContentFilter`。`stop`、未知字符串变为 `EndTurn`，若有工具或拒绝则依次改判 `ToolUse`、`Refusal`。原始值未保留。 |
| `usage` | [保留](../../aelita-sampler/src/openai_chat.rs#L1208) `prompt_tokens`、`completion_tokens`、`total_tokens`、`completion_tokens_details.reasoning_tokens` 和读写缓存量。SSE 后一个用量对象整体替换前一个。早期转换值仅可能从可选用量增量看到。 |
| `usage.prompt_tokens_details` 和顶层缓存别名 | [读取优先级](../../aelita-protocol/src/openai/completions/types.rs#L179)为 `prompt_tokens_details.cached_tokens`、`cached_tokens`、`prompt_cache_hit_tokens`，只留首个存在的数值。写入取 `cache_write_tokens`。未转交 `prompt_cache_miss_tokens`、输入的 `audio_tokens`、`image_tokens`、`text_tokens` 和冲突的低优先级值。 |
| `usage.completion_tokens_details` | 未转交输出的 `accepted_prediction_tokens`、`rejected_prediction_tokens`、`audio_tokens`、`text_tokens`。缺失推理数和缓存数折合为 0。Chat 的 `server_tool_calls` 固定为 0。 |

### Chat 工具与流收口

- [非流式](../../aelita-sampler/src/openai_chat.rs#L1098)只要 `tool_calls` 有值，即使为空数组，也不会读取同时出现的旧式 `function_call`。未知工具变体跳过。缺字段或不符合严格工具结构时可整次解码失败。
- [流式](../../aelita-sampler/src/openai_chat.rs#L796)按 `tool_calls[].index` 组装。同一索引保留首个非空 ID，冲突 ID 被忽略。名称按相同、前缀扩写或拼接的规则合并。若一块同时带 function 和 custom，名称与参数先取 function，但 custom 存在也会开启自定义解析。原始 `type` 和索引不写入最终 ToolUse。旧式调用另行累积，无专门参数增量，缺名时只有参数也不会形成工具块。
- [提前交付](../../aelita-sampler/src/openai_chat.rs#L658)可能发生在看到更大索引时。先前某一函数参数已可解析并发出后，若同一索引又有修订，终态会跳过已发项，原块不会被修订。工具按完成时点及索引处理，不能由最终数组恢复原始交错次序。
- [流式长度截断](../../aelita-sampler/src/openai_chat.rs#L918)时，缺 ID、缺名或参数无法解析的待处理函数调用会被跳过，旧式调用解析失败也会被跳过。有效的已完成调用仍保留。其他停止情形的同类错误可直接终止请求。身份有值但校验失败仍会报错。非流式没有同一套跳过逻辑。
- [结束条件](../../aelita-sampler/src/openai_chat.rs#L243)包括 `[DONE]`、结束原因与用量同帧、已有结束原因后收到空 choices 的用量帧。后续帧不会再读。单有 `[DONE]` 可合成 `EndTurn`。[见过结束原因后 EOF](../../aelita-sampler/src/openai_chat.rs#L360) 仍可得到 `complete=true`，否则报不完整。非流式以是否有停止原因为完成依据。仅看完成标志无法知道哪种结束信号到达。

## Anthropic Messages

### 消息级字段

[RawMessage 的 13 个字段](../../aelita-protocol/src/anthropic/types/content.rs#L134)及[流式消息事件](../../aelita-protocol/src/anthropic/types/event.rs#L29)分别经过 [message_start](../../aelita-sampler/src/anthropic.rs#L523)、[message_delta](../../aelita-sampler/src/anthropic.rs#L703)、[流式终态](../../aelita-sampler/src/anthropic.rs#L1214)和[非流式终态](../../aelita-sampler/src/anthropic.rs#L1354)。

| 数据 | 处理结果 |
| --- | --- |
| `id`、`model`、`role`、`type` | 合法 ID 和模型可读，角色及对象类型由统一消息表达，不再携带原始标签。 |
| `content` | 非流式读取数组。流式 `message_start.message` 只取 ID、模型和用量。若起始快照本身带内容、停止原因或停止序列，且后续未单独发送，这些值不会补入终态。 |
| `container` | 未转交容器的 `id`、`expires_at` 和 `skills[].skill_id/type/version`，包括 `message_delta.delta.container` 的更新。内容块内的上传文件 ID 仍在。 |
| `stop_details` | 未转交拒绝的 `type`、`category`、`explanation`、`fallback_credit_token`、`fallback_has_prefill_claim`、`recommended_model`，包括 `message_delta.delta.stop_details`。原生 fallback 块若另有返回，仍含其自身的触发信息。 |
| `context_management.applied_edits` | 未转交清理工具和思考的操作类型、`cleared_input_tokens`、`cleared_tool_uses`、`cleared_thinking_turns`。流式 message_delta 同名字段也未读。 |
| `diagnostics.cache_miss_reason` | 未转交模型、系统、工具、消息变化等原因、`cache_missed_input_tokens`、未找到前一消息或不可用等状态。 |
| `input_transformations` | [思考被删除或允许不匹配](../../aelita-protocol/src/anthropic/types/content.rs#L278)的操作类型、路径 `path` 与原因 `reason` 未保留。流式 message_delta 同名字段也未读。 |
| `stop_reason`、`stop_sequence` | [停止原因转换](../../aelita-sampler/src/anthropic.rs#L1507)把 `end_turn`、`stop_sequence`、`compaction`、未知值合入 `EndTurn`。`max_tokens` 与 `model_context_window_exceeded` 合入 `MaxTokens`。保留 `tool_use`、`pause_turn` 和 `refusal` 的区别。停止序列保留非空值，流式取最后一个非空值。 |
| `usage` | 汇总为通用用量，明细如下。 |

### 用量合并会隐藏哪些数据

[Usage 及 MessageDeltaUsage](../../aelita-protocol/src/anthropic/types/usage.rs#L24) 经[汇总和覆盖](../../aelita-sampler/src/anthropic.rs#L1405)后有以下变化。

- `iterations` 非空且类型均已识别时，逐次累加 `message`、`compaction`、`advisor_message`、`fallback_message` 的 `input_tokens`、`output_tokens`、`cache_read_input_tokens` 和 `cache_creation_input_tokens`。原先顶层这四个值、各次类型、顺序、模型及独立用量不可再取。遇未知迭代则改用顶层四个值，已识别迭代明细也不会保留。
- `prompt_tokens` 是输入、缓存读、缓存写之和，后两项另存。`completion_tokens` 取输出，`total_tokens` 再求和。保留顶层 `output_tokens_details.thinking_tokens`。所有加法使用饱和运算。顶层和每次迭代的 `cache_creation.ephemeral_5m_input_tokens`、`ephemeral_1h_input_tokens` 均未转交。
- `server_tool_use.web_search_requests` 与 `web_fetch_requests` 只留合计 `server_tool_calls`。未转交 `service_tier`、`speed`、`inference_geo`、`fallback_credit.status`，包括是否已抵扣、未应用原因和 `remove_to_redeem` 列表。
- 流式 message_delta 必定覆盖输出总数，其他已处理可选项有值才整体替换，包含迭代数组、思考明细和服务端工具对象。若旧迭代仍在，汇总仍优先用它，更新过的顶层数可能无法从最终用量读到。增量里的 `fallback_credit` 从未合入。

### 19 种内容块中哪些仍可取回

[内容块类型](../../aelita-protocol/src/anthropic/types/content.rs#L352)经过[通用转换](../../aelita-sampler/src/anthropic.rs#L1101)后，正常完成的已知原生块还进入 [SSE 的 messages_content](../../aelita-sampler/src/anthropic.rs#L1302) 或 [Unary 的 messages_content](../../aelita-sampler/src/anthropic.rs#L1383)。下表对照每种块的通用内容与原生内容。

| 类型 | 通用内容和原生内容的差异 |
| --- | --- |
| `text`、`thinking`、`redacted_thinking`、`tool_use` | 非空文本、思考及签名、脱敏思考数据、工具 ID、名称与输入进入通用块。空文本、`citations`、`cache_control`、工具的 `caller` 与 `toolset_name` 等可从原生块读。 |
| `web_search_tool_result`、`web_fetch_tool_result`、`code_execution_tool_result`、`container_upload` | 通用结果分别为标题和链接、抓取 URL、返回码及可见标准流、文件 ID 文本。原生块仍含搜索的 `encrypted_content` 和 `page_age`、抓取文档与 `retrieved_at`、产物文件、`encrypted_stdout` 及结构化错误等。三种工具的错误也被格式化为 [ok_text](../../aelita-types/src/basic_types/tool.rs#L191)，通用结果的 `is_error` 为空，真实状态看原生块。 |
| `image`、`server_tool_use`、`bash_code_execution_tool_result`、`text_editor_code_execution_tool_result`、`tool_search_tool_result`、`advisor_tool_result`、`mcp_tool_use`、`mcp_tool_result`、`mcp_tool_listing`、`compaction`、`fallback` | 这 11 种没有对应通用完整块。图片源、服务端调用、文件和执行结果、工具列表、MCP 成败、摘要及签名、`tool_changes`、回退模型和触发原因等仍在原生块。 |

### 流事件、截断和压缩的例外

- [8 类事件和 6 类块增量](../../aelita-protocol/src/anthropic/types/event.rs#L47)中，`message_start`、`message_delta`、`message_stop` 驱动消息状态，`content_block_start`、`content_block_delta`、`content_block_stop` 驱动块状态。`ping` 不交付，`error` 走错误路径。[`server_content_block_start`](../../aelita-sampler/src/anthropic.rs#L226) 按普通块开始处理。未知事件、未知增量和未知块的具体内容不保留。
- [块增量写回](../../aelita-sampler/src/anthropic.rs#L751)独立于界面增量开关。`text_delta`、`thinking_delta`、`signature_delta`、`citations_delta`、`compaction_delta` 的正文、思考、签名、引用、压缩明文或密文都写回相应原生块。签名和压缩没有专门的展示增量。网页引用的 `encrypted_index` 仅在原生引用中。已知增量与块类型不符会报协议错误。
- `input_json_delta` 给本地、服务端和 MCP 三类调用累计 `partial_json`。[收块时](../../aelita-sampler/src/anthropic.rs#L1044)非空片段串解析后整体替换起始 `input`，没有合并起始对象独有的键。进程内原生块保留累计字符串。本地工具另带 `raw_arguments`。非流式直接读结构化 input，原始 JSON 的排版和重复键不可恢复。
- [块停止](../../aelita-sampler/src/anthropic.rs#L635)时按关闭顺序追加原生块，原始索引不写入数组。通用完整块保留 stop 的索引。[界面块边界](../../aelita-sampler/src/anthropic.rs#L1529)把两类思考都标为 Thinking，三类工具调用都标为 ToolUse，其余都标为 Text。单靠边界无法知道图像、工具结果或压缩等原始种类。
- [结束时仍有未闭合块](../../aelita-sampler/src/anthropic.rs#L1221)，通常报协议错误。停止原因归为 MaxTokens 时只补非空文本和有签名的思考，其余未闭合块被跳过。未闭合本地工具或已闭合但无输入的本地工具会在这一停止原因下触发 `MaxTokensTruncation`。已有开始和停止原因但缺 `message_stop` 时，[EOF 可返回部分消息](../../aelita-sampler/src/anthropic.rs#L260)，`complete=false`。收到 message_stop 可为真，即使没有停止原因。非流式用是否有停止原因判断。
- [按需压缩](../../aelita-sampler/src/anthropic.rs#L1329)检查的是原生块与原始停止原因。非空结果要求唯一的 compaction 块、有内容和签名、停止原因为 compaction。流中起始块还会单独校验类型。不满足时可整次失败。空结果且原因为非 compaction 时该校验放行。成功的压缩块可从原生内容读取，停止原因已并到 EndTurn。

## 同一数据在不同入口的可见性

| 入口 | 用户能取得的响应 | 可见范围 |
| --- | --- | --- |
| [直调流](../../aelita-sampler/src/lib.rs#L141) | 协议事件流或错误 | 可以先收到已完成块。收口失败时，已交付的内容仍在调用方手里。 |
| [直调非流式](../../aelita-sampler/src/lib.rs#L164) | 成功时返回开始、可选元数据、整轮消息和结束统计 | 意外收到 SSE 时，除独立 Responses 压缩外，[按流收集](../../aelita-sampler/src/task.rs#L205)并关闭展示增量，不交付实时内容块和首字事件。反过来，流式入口没有自动改为 JSON 正文解码的逻辑。 |
| [Actor 非流式](../../aelita-sampler/src/task.rs#L1012) | 协议模式可在解码前另发 RawBody，成功后可发用量增量和终态 | 即使内容类型是 SSE 也先收完整正文。Raw 模式只给正文和传输事件。 |
| [Actor 流式](../../aelita-sampler/src/task.rs#L1214) | 协议模式可额外交付 RawSse，含普通帧、收口帧或导致协议解码出错的帧 | 协议收口后停止读帧。Raw 模式通常持续读到 EOF，不产生协议消息。检测器、分帧失败与取消的例外见下。 |

[Actor 选项](../../aelita-sampler/src/request.rs#L65)的默认解码是 Raw。`RequestOptions::for_protocol` 选择协议解码，`emit_raw_frames` 默认关闭。[原始事件](../../aelita-sampler/src/event.rs#L137)提供字节，不能据此认为协议解码后的 `Message` 已经包含同一数据。启用原始帧后，调用方可从收到的正文或帧数据另行取值。

### HTTP、分帧与检测信号

- [直调](../../aelita-sampler/src/client.rs#L492)和 [Actor](../../aelita-sampler/src/task.rs#L449) 的成功响应将状态和响应头列表放入 StreamStarted。[头值](../../aelita-sampler/src/error.rs#L718)转成字符串，非 UTF-8 字节可能被替换。[模型元数据](../../aelita-sampler/src/metadata.rs#L41)另取 `x-grok-context-window`、`x-grok-max-completion-tokens` 和 `x-models-etag`，其余头可查列表。[直调默认跟随重定向](../../aelita-sampler/src/client.rs#L193)，中间响应不单独上报。[Actor 不跟随重定向](../../aelita-sampler/src/transport.rs#L45)。
- [非流式成功正文](../../aelita-sampler/src/client.rs#L264)最多 64 MiB，超限报错，未交付部分正文。直调非流式识别为 SSE 后走分帧路径。Actor 非流式仍受整段上限约束。
- [SSE 解析器](../../aelita-sampler/src/sse.rs#L84)的事件可含 `id` 和 `retry`。RawSse 只带 `event`、`data` 和本地 `frame_index`。[解析时](../../aelita-sampler/src/sse.rs#L261)处理首个 BOM、字段值前的可选空格和换行，多行 data 用 LF 合并。空事件名和 message 都变成 None。注释、未知字段、无 data 事件和 [EOF 前未用空行结束的待处理帧](../../aelita-sampler/src/sse.rs#L460)不交付。[单行和事件数据各限 10 MiB](../../aelita-sampler/src/sse.rs#L16)。超限或分帧错误发生在 RawSse 之前。
- 配置 [Actor 流式检测器](../../aelita-sampler/src/task.rs#L1218)后，独立 `response.doom_loop_check` 帧即使在 Raw 模式下也会被消费。嵌套的 `response.doom_loop_check.triggers` 通常随原帧继续传递。提前中止时可能在交付该帧前退出。[信号](../../aelita-sampler/src/doom_loop.rs#L258)按原文去重，跳过非字符串和超过 256 字节的值。[累计信号与中止触发列表](../../aelita-sampler/src/doom_loop.rs#L428)各限 64 条。直调和非流式路径不做这一步。

### ID、时间和工具参数

- [空白或非法的服务端 ID、指纹](../../aelita-sampler/src/metadata.rs#L146)不进相应字段，缺失或非法的模型名可回退到请求模型。`CompletedMessage.id` 与 `AssistantItem.id` 放提供方的消息或响应 ID。`AssistantItem.response_id` 为本地生成的 UUID，`received_at` 取本地时间。Responses 的消息项 ID 和响应 ID 含义不同。
- [普通工具参数解析](../../aelita-sampler/src/metadata.rs#L257)把空白输入当空对象，先把弯双引号改成直单引号，解析失败后还会[尝试修复引号或控制字符](../../aelita-sampler/src/metadata.rs#L351)。因此合法字符串值中的弯双引号也可能改变。对象无法表达原排版与重复键。保留了 `raw_arguments` 的调用仍可读原文。[自定义输入](../../aelita-sampler/src/metadata.rs#L282)无法解析成对象时通常放到 `input` 字符串中。
- 参数解析失败的 `InvalidToolArguments` 可带用量和[预处理后文本的前缀](../../aelita-sampler/src/metadata.rs#L370)。[上限为 2048 字节](../../aelita-sampler/src/metadata.rs#L23)，超出时附总字节数，剩余参数无法从错误本身取回。

### HTTP 错误、流内错误和中断

| 路径 | 可以取得 | 不能直接取得 |
| --- | --- | --- |
| [最终 HTTP 非成功状态](../../aelita-sampler/src/error.rs#L734) | [HttpStatus](../../aelita-sampler/src/error.rs#L250) 带状态、头、错误正文、凭据发送状态、重试提示、分类码和可选模型元数据。 | 只保留正文前 2 MiB，读取失败时可能为空。Raw 选项不另发这份错误体。未单独映射的字段仍可能在保留的正文内。 |
| [Actor 中间重试](../../aelita-sampler/src/task.rs#L889) | [Retrying](../../aelita-sampler/src/task.rs#L973) 带原因、尝试次数和等待时间。429 会先读错误体判断是否应因额度限制而终止。 | 继续重试时不向用户交付每次失败的完整头与体。其他可重试的 HTTP 响应可直接释放。[Actor](../../aelita-sampler/src/retry.rs#L94) 把毫秒向上取整到秒并限制为 120 秒，[直调](../../aelita-sampler/src/error.rs#L664)没有该上限。 |
| [一般流内错误](../../aelita-sampler/src/error.rs#L905) | StreamError 有类型、消息、可选错误码、是否可重试和可选延迟。提取码时按 `details.error_code`、`code`、`type`、`metadata.error_type` 等取值，数字转文本。部分提供方和详情并入消息。 | [OpenAI 错误对象](../../aelita-protocol/src/openai/errors.rs#L22)中的参数名、`misalignment` 的解释、错误类型、审核目标和引导消息，以及限流重置头等没有独立结果。嵌入头只提取可解析的重试时间。 |
| [Responses 错误事件](../../aelita-sampler/src/openai_responses.rs#L854) | [failed](../../aelita-sampler/src/openai_responses.rs#L1641) 提取码、消息和重试信息。 | 失败类型固定。cancelled 使用固定错误。error 事件的 `param` 未转交。失败时没有最终消息形式的部分输出。 |
| [Anthropic 错误事件](../../aelita-sampler/src/anthropic.rs#L438) | 可取类型、消息和 `details.error_code`。无法识别的错误帧可能以有损 UTF-8 文本进入消息。 | 识别成标准错误后，外层 `request_id` 等字段不会随结构化错误返回。 |
| 解码失败、超时、断流或取消 | [Actor 失败信封](../../aelita-sampler/src/event.rs#L62)可带已获用量、统计和检测信号。直调可看 [TransportError](../../aelita-sampler/src/error.rs#L494)，其中只有工具参数错误自带用量。 | [直调非流式](../../aelita-sampler/src/lib.rs#L213)只返回错误本体。未发出的块或增量不能靠错误取回。[显式取消](../../aelita-sampler/src/task.rs#L581)尝试即时投递，通道已满时可能收不到取消通知。接收方已关闭时不会再投递。 |

### 在进入统一转换之前

[开放字符串枚举](../../aelita-protocol/src/macros.rs#L33)能保留未知字符串。[带标签的联合类型](../../aelita-protocol/src/macros.rs#L111)若落入无载荷 Unknown，已经不能恢复新增变体的字段。普通对象可能忽略未声明字段，标注 `deny_unknown_fields` 的严格结构可直接拒绝解码。[带空值兼容的字段](../../aelita-protocol/src/macros.rs#L203)会把 null 归为默认值。各类变化发生在构造协议值时。

仓内协议测试会先排除特定网关的遥测字段，再比较对象往返结果。下面五个用量扩展是 `prefix_tokens`、`state_source`、`lost_state`、`reuse_end`、`reuse_end_tokens`。这些过滤规则只能证明相应测试没有校验它们。

| 过滤方法 | 排除的键与位置 |
| --- | --- |
| [Chat](../../aelita-protocol/tests/completions_tests.rs#L582) | `metrics`、`timings` 和 `usage.prompt_tokens_details` 内的[五个扩展](../../aelita-protocol/tests/completions_tests.rs#L488)。 |
| [Responses](../../aelita-protocol/tests/responses_doc_spec_tests.rs#L819) | `timings` 和 `usage.input_tokens_details` 内的五个扩展，同样处理嵌套 response。 |
| [Messages](../../aelita-protocol/tests/messages_tests.rs#L792) | `timings` 和 `usage` 内的[五个扩展](../../aelita-protocol/tests/messages_tests.rs#L694)，同样处理嵌套 message。 |

## 证据与可复查样本

### 仓内保存的响应

下表第一列定位原始值，第二列只写样本能直接证明的内容，第三列依据当前源码判断交付情况。三套协议的外部采集路径均未配置，本次未调用在线模型，也未把协议反序列化测试当作 Sampler 运行结果。

[Chat 录制集](../../aelita-protocol/tests/fixtures/openai_chat_recorded_cassettes.json)各条包含来源仓库、提交和文件路径。共 24 条，20 条非流式含 1 条 HTTP 400，4 条流式共 37 个块。按请求去重，19 条含非空服务档位，3 条含审核，4 条含 obfuscation。所有非空候选的索引都是 0。

| 位置 | 样本中的值 | 经源码核对的结果 |
| --- | --- | --- |
| Chat `moderation_unary_block_policy_flagged` | `response.moderation.input.results[0].flagged=true`，同时 `choices[0].finish_reason=stop`。 | [非流式转换](../../aelita-sampler/src/openai_chat.rs#L1059)不传审核对象。只看停止分类无法得知审核标记。 |
| Chat `moderation_stream` | `chunks[5].moderation` 含 input 和 output。 | [流式处理](../../aelita-sampler/src/openai_chat.rs#L229)不投递这组审核结果。 |
| Chat `refusal_logprobs_unary`、`refusal_logprobs_stream` | 非流式有 11 条拒绝词元概率。流式第 1 至 10 号块各有 1 条，索引从 0 起。 | 拒绝文字可读，词元和概率没有映射。两条录制来自不同请求。 |
| Chat `service_tier_fast` | 响应的 `service_tier` 为 fast。 | 不进入模型信息或消息。 |
| Chat `prompt_cache_explicit_write`、`prompt_cache_explicit_hit` | 写入条目的 `cache_write_tokens` 与命中条目的 `cached_tokens` 分别为 4012。 | [用量转换](../../aelita-sampler/src/openai_chat.rs#L1208)分别写入 `cache_creation_prompt_tokens` 和 `cached_prompt_tokens`，原数值保留。 |
| [Responses 推理流快照](../../aelita-protocol/tests/types_tests.rs#L16) | [终帧](../../aelita-protocol/tests/types_tests.rs#L28)带推理项 r1 和消息项 msg_2。顶层 output_text 与消息段文字相同。 | 保留 r1 的原生推理、正文和响应 ID。无法从消息取得 msg_2 和它的项级状态。没有正文缺失的证据。 |
| [Responses 非流式样本](../../aelita-protocol/tests/lossless_real_responses_tests.rs#L183) | 有 `created_at`、`completed_at`、消息项 ID 与状态。 | 可取正文和响应 ID，不能用本地时刻还原服务端创建或完成时刻。 |
| [Messages 工具录制](../../aelita-protocol/tests/messages_tests.rs#L29) | 有工具调用、缓存创建明细与 `service_tier=standard`。 | 保留工具调用和缓存总量，未带 TTL 分布和实际服务档位。 |

### 核对过的公开录制

[网页和文件引用的逐帧核对](AssistantItem-annotations.md)显示，网页链接已经在正文里，结构化标注另带标题和位置。文件检索回答可以只有纯文字，标注另带文件身份。标注与正文的先后顺序也会随协议和响应不同。

[Responses 检索录制](https://github.com/pydantic/pydantic-ai/blob/39066b9fe7e908d5691d89b7751d9ca0de19ef3b/tests/models/cassettes/test_openai_responses/test_openai_responses_model_file_search_tool_with_results.yaml)明确请求了 `file_search_call.results`，实际返回 1 个命中。`file_id` 与正文的 `file_citation` 一致。命中还带有 `vector_store_id`，仓内 [FileSearchResult](../../aelita-protocol/src/openai/responses/items.rs#L183) 没有这个字段。已建模的命中属性、文件 ID、文件名、分数和文本也未进入普通采样的[完整块](../../aelita-sampler/src/openai_responses.rs#L1085)或[最终消息](../../aelita-sampler/src/openai_responses.rs#L1534)。这份录制能证明存在非空结果，下面的官方示例只展示空结果。

### 官方示例与协议用例

- [官方文件搜索示例](../../../Doc/References/openai/crate_responses.md#L17834)里有查询、ID 和完成状态，`results=null`。转换没有交付这条搜索记录，随后消息的正文仍在。该示例没有非空命中列表。[网页搜索示例](../../../Doc/References/openai/crate_responses.md#L18396)只给调用 ID、状态和带引用的正文，没有给独立搜索结果。不能用这两个示例证明有命中列表被删。
- [Chat 综合用例](../../aelita-protocol/tests/completions_tests.rs#L158)含音频、引用和两种工具表示。[Responses 的压缩样例](../../aelita-protocol/tests/types_tests.rs#L350)、[各输出变体](../../aelita-protocol/tests/types_tests.rs#L372)与[额外流事件](../../aelita-protocol/tests/types_tests.rs#L537)覆盖协议反序列化。[Messages 综合用例](../../aelita-protocol/tests/messages_tests.rs#L110)和[拒绝详情事件](../../aelita-protocol/tests/event_tests.rs#L253)包含更多可选字段。它们用于核对结构和分支，不能当作一次在线采样的完整过程。
- [Responses 用量用例](../../aelita-protocol/tests/types_tests.rs#L188)中，`tool_usage.web_search.num_requests=3`，`output` 只有消息。[按输出项计数](../../aelita-sampler/src/openai_responses.rs#L1683)会得到 `server_tool_calls=0`。缓存写入 300 保留，12 小时的 200 与 30 分钟的 100 合并。前者说明两种计数来源可能不一致，后者只涉及明细。
- [Messages 用量用例](../../aelita-protocol/tests/messages_tests.rs#L289)顶层输入 1000、输出 350、缓存读 200、写 100。唯一的 advisor_message 迭代输入 400、输出 80、缓存读写均为 0。[按汇总代码计算](../../aelita-sampler/src/anthropic.rs#L1413)，输入 400、输出 80、总数 480、读写均为 0，思考数仍取顶层 120，搜索 2 次和抓取 1 次合计 3 次。这个用例说明不同来源的数值可能同时出现在统一用量中，不能据此认定线上服务计算错误。
