# `AssistantItem` 没有 `annotations` 字段

**OpenAI 网页引用的链接可以直接写在正文中。** 核对的 Chat 和 Responses 网页搜索录制中，正文已包含 Markdown 链接，`url_citation` 另外提供标题、URL 和链接在原文中的范围。Sampler 保留正文，GUI/TUI 能从正文读到这些链接。只看 `AssistantItem` 无法还原服务端给出的结构化标注。

文件引用有不同的行为。实录中的正文只有回答，文件名和文件 ID 只出现在 `file_citation` 或另行返回的检索结果中。界面只保存普通采样的 `AssistantItem` 时，无法从该条目确定引用了哪个文件。

## 网页引用

[OpenAI 网页搜索文档](https://developers.openai.com/api/docs/guides/tools-web-search/)说明默认回复包含行内引用，标注另带来源信息。以下区间以原始正文为准，从 0 开始，包含起点、不含终点。在这些录制中按 Unicode 码点截取，取到的都是整个 Markdown 引用链接及外层圆括号。该范围没有覆盖链接前面的论述。

| 真实响应录制 | 原文区间 | 核对结果 |
| --- | --- | --- |
| [Chat 录制集](../../aelita-protocol/tests/fixtures/openai_chat_recorded_cassettes.json) 的 `annotations_unary` | `[119, 205)` | 正文里已有链接，`message.annotations` 中的 URL 与链接目标一致。 |
| 同一录制集的 `annotations_unary_non_ascii` | `[114, 187)` | 正文前面有 emoji 和带重音字符。直接按 UTF-8 字节或 UTF-16 码元截取都会错位。 |
| 同一录制集的 `annotations_stream` | `[249, 335)` | 第 0、1 号块各给 76、259 个字符，已包含完整链接。第 2 号块只在 delta 内给出标注，同时结束候选。第 3 号块给用量。 |
| [Responses 非流式](https://github.com/pydantic/pydantic-ai/blob/39066b9fe7e908d5691d89b7751d9ca0de19ef3b/tests/models/cassettes/test_citations/test_web_citations%5Bopenai%5D.yaml)、[含非 ASCII 的非流式](https://github.com/pydantic/pydantic-ai/blob/39066b9fe7e908d5691d89b7751d9ca0de19ef3b/tests/models/cassettes/test_citations/test_web_citations%5Bopenai-non-ascii%5D.yaml) | `[70, 143)`、`[69, 142)` | 正文和 `annotations` 同处一个 `output_text` 内容段。 |
| [Responses 流式](https://github.com/pydantic/pydantic-ai/blob/39066b9fe7e908d5691d89b7751d9ca0de19ef3b/tests/models/cassettes/test_citations/test_web_citations%5Bopenai-stream%5D.yaml) | `[71, 144)` | 序号 9 至 11 为文字，序号 12 为 `response.output_text.annotation.added`。序号 13 的 `output_text.done` 只有完成文本及相关信息。序号 14 至 16 的 `content_part.done`、`output_item.done`、`response.completed` 都含同一条标注。 |

在这条 Responses 流中，四次出现的标注对应同一个链接。界面如果已经渲染正文里的 Markdown 链接，再把每次收到的标注追加成新链接，就会重复显示。标注范围指向渲染前的原文。

## 文件引用

- [Responses 文件检索流](https://github.com/pydantic/pydantic-ai/blob/39066b9fe7e908d5691d89b7751d9ca0de19ef3b/tests/models/cassettes/test_openai_responses/test_openai_responses_model_file_search_tool_stream.yaml)的回答共 31 个字符。第 15 号事件传出 `file_citation`，含 `file_id`、`filename` 和 `index=30`。当时正文已有 30 个字符，第 16 号事件再给句号。这条标注只有一个位置。第 18 至 20 号事件都保留同一条标注，正文里没有文件名、文件 ID 或下载链接。
- [非流式文件检索](https://github.com/pydantic/pydantic-ai/blob/39066b9fe7e908d5691d89b7751d9ca0de19ef3b/tests/models/cassettes/test_openai_responses/test_openai_responses_model_file_search_tool.yaml)同一次录制的两个响应中，第一次有文件搜索且标注数组为空，第二次有一条文件引用。不能从调用过文件搜索推断回答里一定有引用。
- [明确请求检索结果的录制](https://github.com/pydantic/pydantic-ai/blob/39066b9fe7e908d5691d89b7751d9ca0de19ef3b/tests/models/cassettes/test_openai_responses/test_openai_responses_model_file_search_tool_with_results.yaml)中，`file_search_call.results` 有一条命中，文件 ID 和正文标注相同。检索结果还含命中文本、分数等信息。[文件搜索文档](https://developers.openai.com/api/docs/guides/tools-file-search/)也将检索结果和正文引用分开描述。
- [代码执行生成图片的流](https://github.com/pydantic/pydantic-ai/blob/39066b9fe7e908d5691d89b7751d9ca0de19ef3b/tests/models/cassettes/test_openai_responses/test_openai_responses_code_execution_return_image_stream.yaml)有两条 `container_file_citation`，正文是指向 `sandbox:/mnt/data/…` 的 Markdown 链接。结构化标注另含容器 ID 和文件 ID，正文里的路径不能代替这两个值。仓内还定义了 `file_path`，本次未在这些录制中核实此变体。

## Sampler 如何交付

[流式的 `StreamEvent::Message` 和非流式的 `UnaryResponse.message`](../../aelita-sampler/src/event.rs#L294) 都包含 `CompletedMessage.messages: Vec<AssistantItem>`。[`AssistantItem`](../../aelita-types/src/context/assistant.rs#L14) 和通用文本块 [`Text`](../../aelita-types/src/basic_types/text.rs#L8) 都没有 `annotations` 字段。开关 `emit_deltas` 只控制增量显示。

| 协议 | 实时显示 | 采样完成后从消息还可读取什么 |
| --- | --- | --- |
| OpenAI Chat | [处理标注](../../aelita-sampler/src/openai_chat.rs#L782)时可发 `AnnotationDelta`。带结束原因的块会[先处理 delta，再结束文本块](../../aelita-sampler/src/openai_chat.rs#L305)。 | [完整文本块](../../aelita-sampler/src/openai_chat.rs#L609)和[非流式消息](../../aelita-sampler/src/openai_chat.rs#L1059)保留正文，包括其中已有的链接。没有保存独立的标注对象。 |
| OpenAI Responses | [单独的标注事件](../../aelita-sampler/src/openai_responses.rs#L829)可转成[网页、文件等展示增量](../../aelita-sampler/src/openai_responses.rs#L1747)。 | [完整块](../../aelita-sampler/src/openai_responses.rs#L959)与[最终消息](../../aelita-sampler/src/openai_responses.rs#L1434)都从 `output_text` 取正文，跳过同段的 `annotations`。 |
| Anthropic Messages | [文档引用录制](https://github.com/pydantic/pydantic-ai/blob/39066b9fe7e908d5691d89b7751d9ca0de19ef3b/tests/models/cassettes/test_citations/test_document_citations%5Banthropic-document-stream%5D.yaml)里，`citations_delta` 在该块第一个 `text_delta` 之前到达。[解析器](../../aelita-sampler/src/anthropic.rs#L959)把引用写入原生块，可另发展示增量。 | [流式](../../aelita-sampler/src/anthropic.rs#L1303)和[非流式](../../aelita-sampler/src/anthropic.rs#L1389)都保留 `AssistantItem.messages_content`，可读取原生 `citations`。[非流式录制](https://github.com/pydantic/pydantic-ai/blob/39066b9fe7e908d5691d89b7751d9ca0de19ef3b/tests/models/cassettes/test_citations/test_document_citations%5Banthropic-document%5D.yaml)可核对原始字段。 |

## 历史消息

[网页引用回传录制](https://github.com/pydantic/pydantic-ai/blob/39066b9fe7e908d5691d89b7751d9ca0de19ef3b/tests/models/cassettes/test_citations/test_native_citation_replay_after_persisted_history%5Bopenai-responses%5D.yaml)和[文件引用回传录制](https://github.com/pydantic/pydantic-ai/blob/39066b9fe7e908d5691d89b7751d9ca0de19ef3b/tests/models/cassettes/test_openai_responses/test_openai_responses_file_citation_context_replay.yaml)的第二次请求都带回了前一次助手消息的标注。这能证明这些客户端曾经回传标注，不能据此推断每次续聊都必须回传。

在本项目中，[`ConversationItem::Assistant`](../../aelita-types/src/context/mod.rs#L47) 使用上述 `AssistantItem`，由通用文本构造 [Responses 输出段](../../aelita-protocol-serialization/src/openai_responses/input.rs#L591)时写入空标注数组。若调用方另有 [`ResponsesOutputHistory.output`](../../aelita-types/src/context/history.rs#L12)，[原生历史序列化](../../aelita-protocol-serialization/src/openai_responses/replay.rs#L209)可以保留已识别的标注。普通采样返回的 `CompletedMessage` 没有这个历史项。

2026-12-12 核对。响应内容和顺序来自仓内录制及同一版本的 Pydantic AI 公开录制，交付行为来自当前源码。未调用在线模型或运行 GUI/TUI。其他响应字段见[三协议对照](Sampler-response-data-loss.md)。
