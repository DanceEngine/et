# aelita-tools

工具作者声明输入和输出，宿主装配目录，搜索方与请求构建方借用同一份定义。生产代码只直接依赖一个项目库 `aelita-types`。完整边界见[重写设计](../../Doc/Design/aelita-tools重写设计_2026-12-12.md)。

## 定义和装配

1. 内置工具实现 `ToolContract`，使用 `Input: DeserializeOwned + JsonSchema` 和 `Output` 声明业务类型。`ToolDescriptor::from_contract::<D>` 从输入类型生成参数 Schema。工具提供方在库外用关联类型约束业务函数签名。
2. 动态来源将完整清单转换成 `ToolSpec` 与 `ToolMetadata`，逐条交给 `ToolDescriptor::from_spec`。两种入口都检查 Schema，返回的 `DefinitionError` 包含工具名、来源、JSON Pointer 和具体原因。省略 `$schema` 时按 Draft 2020-12 检查。引用限定在本地资源，目录不请求外部文档。
3. `ToolRegistry::build` 消费定义并返回 `Arc<ToolRegistry>`。规范名和别名共用名称表。`get` 未命中返回 `None`，重名返回包含冲突键和双方身份的 `RegistryError::Conflict`。
4. `replace_source` 接收指定来源及其**完整新清单**。成功后由宿主切换目录。仅顺序变化时返回原目录，局部变更时复用未变化条目。来源不符或名称冲突时旧目录仍然有效。只有明确撤回时才提交空清单，拉取失败直接向上返回错误。

`iter()` 按规范名遍历全部条目。`direct()` 和 `deferred()` 分别借出常驻候选和延迟候选，两者均排除 `Hidden`。`spec()` 保留原始字段说明、约束和引用，`metadata()` 提供来源、别名、暴露类别、命名空间与检索提示。

工具执行、调用参数校验、授权、搜索排序和协议投影归消费方。宿主可以固定常驻入口，将动态命中放在后续消息中。目录的稳定顺序只保证相同候选以相同次序输出，服务端缓存复用还取决于实际请求和模型。

## 验证

[两个本地工具库](tests/support/libraries.rs)演示关联类型声明、装配和普通函数调用。[目录测试](tests/tools_and_registry.rs)使用 Playwright MCP 1.64.1 以 `mcp --headless --isolated` 启动时[实际返回的清单](tests/fixtures/playwright-tools-list.json)。资源统计覆盖已构造定义的目录装配、重复查找和单来源刷新，分配字节按当前线程请求量累计。

```powershell
cargo test -p aelita-tools -- --nocapture --test-threads=1
cargo test -p aelita-tools --test tools_and_registry sampler_calls_both_libraries -- --ignored --nocapture --test-threads=1
```

第二条命令运行[真实模型测试](tests/support/live.rs)。它从进程环境或工作区 `.env` 读取 `AELITA_LIVE_BASE_URL`、`AELITA_LIVE_API_KEY` 和 `AELITA_LIVE_MODEL`。设置 `AELITA_TOOLS_LIVE_PROFILE=2` 可选择同名变量带 `2` 后缀的配置。

模型分别查询 `src/lib.rs` 的字节数和行数，每次都从两个候选中自行选择工具。测试解析模型实际参数，直接调用本地函数，独立核对数值，并按原始调用 ID 回传。最终可见回答去除首尾空白后必须与本地结果逐字一致，额外工具调用或拒答会使测试失败。

随后在[连续对话](tests/support/discovery.rs)中固定 `tool_search` 和 `use_tool` 两个入口。先查询空目录，再接入源码统计工具，按名称发现后统计两个不同文件，撤回后重新查询。测试逐阶段比较常驻定义字节并打印请求大小、模型用量与可见回答。两组场景共发送 13 次真实请求。文件内容和 Playwright 清单都留在本机。
