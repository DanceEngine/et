# aelita-tools

零拷贝 Trait 化工具定义、预编码 Schema Arena 注册表与面向 `aelita-agent-loop` 的工具运行时边界契约。

## 内部依赖

- `aelita-events`
- `aelita-protocol-serialization`
- `aelita-token-estimation`
- `aelita-types`

## 职责与模块

- **双层工具契约与单遍解析（`tool` / `context` / `descriptor` / `error`）**：提供面向 Rust 工具开发者的强类型 `TypedTool` 与对象安全擦除契约 `DynTool`（经 `TypedToolAdapter` / `JsonSchemaDynTool` 适配），通过 `PreparedToolCall` / `PreparedExecution` 实现单遍反序列化、语义校验与参数感知并发安全判定；提供零锁只读 `ServiceMap`、`ToolCallContext`、`ToolProgressSink`、`ToolOutput` 及冻结元数据 `ToolDescriptor`（四段排序 `ToolSource`、`ToolExposure`、`BackgroundingPolicy`、`ToolKind`）。
- **Schema 清洗压缩与校验（`schema`）**：支持从 `JsonSchema` 或外部原始 JSON Schema 执行协议清洗、多阶段体积压缩（默认 5,000 / 外部 8,000 字节上限）、紧凑 JSON 预编码及 `jsonschema::Validator` 预编译。
- **不可变工具注册表（`registry`）**：`ToolRegistry` / `ToolRegistryBuilder` 在构建期冻结快照，按 `Core -> BuiltinDeferred -> Mcp -> Plugin/Dynamic` 四段确定性排序，将预编码 Schema 拼入连续 `schema_arena` 供零拷贝直写，提供按名称/别名的零分配 `O(1)` 查表、`ToolFilterPolicy` 过滤及延迟命名空间 FNV-1a 指纹（`NamespaceFingerprint`）。
- **AgentLoop 运行时边界（`runtime`）**：定义零锁静态分发 `ToolRuntime` 与拉式状态机 `TurnToolExecutor`（流式提交、并发预跑、流中断排空与伴生尾部消息），以及跨 Turn 单所有权 `ToolSessionState`（槽位缓存、发现集、离场 Schema 有界缓存、聚合预算替换状态 `ContentReplacementState` 与超大输出落盘接口 `OutputSpillStore`）。
