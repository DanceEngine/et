# Aelita Tool 与 ToolExecutor 架构细化设计（零拷贝与高性能版）

- **状态**：细化设计中
- **日期**：2026-12-04
- **上层概念模型**：[AgentCore抽象概念模型_2026-11-29.md](AgentCore抽象概念模型_2026-11-29.md)（实体 11 `Tool`、实体 12 `ToolExecutor`、实体 13 `ToolPermission`）
- **关联设计**：[ToolExecutor细化设计_2026-11-30.md](ToolExecutor细化设计_2026-11-30.md)、[Compaction细化设计_2026-12-04.md](Compaction细化设计_2026-12-04.md)、[client-stream-zero-copy.md](client-stream-zero-copy.md)
- **三家调研基线**：[ClaudeCode_Tool与Executor机制分析.md](ClaudeCode_Tool与Executor机制分析.md)、[GrokBuild_Tool与Executor机制分析.md](GrokBuild_Tool与Executor机制分析.md)、[Codex_Tool与Executor机制分析.md](Codex_Tool与Executor机制分析.md)
- **落地 Crate**：`modules/aelita-tools`（联动 `aelita-types`、`aelita-protocol-serialization`、`aelita-events`、`aelita-permission`、`alieta-hooks`、`aelita-compaction`、`aelita-agent-loop`）

---

## 一、性能目标、职责边界与三家共识取舍

### 1.1 硬性能与零拷贝指标

对齐 `aelita-protocol-serialization`（AVX2/SSE2 零分配直写）与 `aelita-sampler`（`pin_project!` 零装箱拉式流）的工程标准，确立 7 条硬性能契约：

| 链路 | 零拷贝与高性能硬约束 | 实现手段 |
| :--- | :--- | :--- |
| **`AgentLoop ↔ ToolRuntime` 边界** | 零虚表分发、零每 Turn 堆装箱、零每结果 `BoxFuture` | GAT 静态分发（`type Defs<'a>` / `type Executor<'a>`）+ `pin_project!` 的 `poll_next_outcome` 拉式状态机；跨插件动态擦除仅在最外层由可选 `ErasedToolRuntime` 承载 |
| **工具定义 → LLM 请求体** | **单次 `memcpy` 直写，零 `serde_json::Value` 树遍历、零每 Turn `Vec` 重建** | 构建期把清洗/压缩后的 Schema 预编码入连续只读字节区 `schema_arena: Box<[u8]>`；`FastJsonSerializer` 新增 `RAW_JSON_TOKEN` 直拷字节；`ToolSessionState` 按 `(revision, discovered_hash, protocol)` 缓存槽位切片，99% Turn 零分配借用 `&[ProjectedToolSlot]` |
| **入参反序列化与校验** | **单遍解析、零重复反序列化、热路径零 `Value` 建树** | `TypedTool` 热路径直接从 `ToolUse.raw_arguments`（`&str`）单遍 `serde_json::from_str::<T::Input>` 完成反序列化与强类型校验，就地算 `concurrency_safe(&input)` 与 `validate(&input)` 后打包进 `PreparedCall` 移交执行；仅 `PreToolUse` 返回 `Rewrite` 时重跑 `prepare` |
| **观测/Hook/权限共享载荷** | 零 `serde_json::Value` 树深拷贝 | Hook 与权限层全部借用 `&str` / `&ToolInput`；`ToolInput` 共享只读 `Arc<Value>`（克隆降为 `O(1)` 原子加一），无订阅者时跳过事件构造 |
| **并发控制与状态管理** | **全链路零锁**（无 `Mutex` / `RwLock` / `parking_lot` / `DashMap`） | `ToolRegistry` 不可变 `Arc` 快照替换；`ToolSessionState` 单所有权 `&mut` 传入；`TurnToolExecutor` 单任务 `&mut` 独占 + 连续 `Vec<CallSlot>` 按 `ordinal: u32` 索引 + 单串行调用内联 poll 免 `tokio::spawn` |
| **Tool Search 检索** | **查询期零 per-doc 字符串分配** | 构建期/首次查询将全部词项小写切词写入扁平连续 Arena（`Box<str>` + `u32` 倒排 `Box<[Posting]>`）；查询期复用 `ToolSessionState.scratch_scores: Vec<f32>` |
| **输出截断与落盘** | **预算内 `O(1)` 零拷贝直通，落盘零中间 `Vec<u8>`** | `bytes.len() <= max_chars`（UTF-8 `chars <= bytes`）`O(1)` 直接放行 `Arc<str>`；落盘直借 `&[u8]`；回退截断单次 `String::with_capacity` + `O(1)` UTF-8 字符边界定位 |

### 1.2 面向 `AgentLoop` 的全 Trait 化隔离架构

`aelita-agent-loop` 泛型参数化为 `R: ToolRuntime`（编译期单态化零开销），仅依赖两条操作——**转为 LLM 请求数据**与**驱动流式执行**，不感知具体工具、注册表、MCP、Tool Search、Hook、权限、沙箱或落盘：

```mermaid
flowchart LR
  LOOP["aelita-agent-loop run_turn (R: ToolRuntime)\n泛型静态分发, 不感知具体工具/搜索/并发实现"]
  LOOP -- "1. plan_turn() 栈上按值返回" --> PLAN["TurnToolPlan (R::Defs)\n零拷贝借用 &[ProjectedToolSlot] + schema_arena"]
  PLAN -- "RAW_JSON_TOKEN 单次 memcpy" --> SER["aelita-protocol-serialization\nFastJsonSerializer (AVX2/SSE2)"]
  LOOP -- "2. begin_turn() 栈上 pin! 零装箱状态机" --> EXEC["R::Executor\npull: poll_next_outcome() 零 BoxFuture"]

  subgraph INTERNAL["aelita-tools 内部实现 (可整体替换)"]
    REG["不可变 ToolRegistry 快照\n(分段排序 + AHashMap + schema_arena)"]
    SEARCH["ToolSearchEngine\n(扁平 Arena BM25 + select: + 三模式投影)"]
    PIPE["单次调用流水线\n(单遍 PreparedCall -> Hook -> Permission -> 执行 -> O(1) 截断)"]
    TOOLS["TypedTool / DynTool\n(内置 / MCP / 插件 / 宿主动态工具)"]
  end

  PLAN -. "O(1) 借用" .-> REG
  PLAN -. "复用缓存槽位" .-> SEARCH
  EXEC --> PIPE
  PIPE --> REG
  PIPE --> TOOLS
  SEARCH --> REG
```

### 1.3 三家共识对比与 Aelita 取舍矩阵

| 维度 | Claude Code | Grok Build | Codex | Aelita 选型 |
| :--- | :--- | :--- | :--- | :--- |
| **Tool 抽象** | `defineTool` 工厂 + 参数感知 `isConcurrencySafe(input)` | 双层 `Tool` + `ToolDyn` + `ToolMetadata` | `ToolExecutor` + `CoreToolRuntime` + 6 态 `ToolExposure` | **双层 Trait + 单遍 `PreparedCall`**：Rust 工具实现强类型 `TypedTool`（直解 `raw_arguments` 免建 `Value` 树），MCP/动态工具实现 `DynTool`；参数感知 `concurrency_safe(&input)` 默认 `false` |
| **注册与缓存稳定** | 分段排序（内置 → MCP → 插件）+ 首轮 `heldInlineTools` 锁存 | `ToolRegistryBuilder` 静态校验 + 隐藏全部 MCP | `IndexMap` 双通道（trusted/external）+ 每步重建 | 不可变 `Arc<ToolRegistry>` 快照；**四段字典序** + `AHashMap` `&str` 零分配查找 + 预编码 `schema_arena`；热更新 Turn 边界替换快照，**零锁** |
| **Schema 序列化** | 每次遍历对象转 Messages | 按 `TypeId` 缓存 `Value`；Anthropic 隐藏 `oneOf` | 严格清洗 + 超 `5KB` 4 阶段压缩 | 构建期清洗 + 4 阶段压缩 + **预编码合法 JSON 字节入 `schema_arena`**，发包走 `FastJsonSerializer` 单次 `memcpy` |
| **并发安全与屏障** | 流式队列 + 全批独占屏障（上限 10） | 批处理 + 同路径写 `Mutex` | 流式派发 + `RwLock` 读写屏障 + `FuturesOrdered` | **零锁单所有权 `pin_project!` 状态机**：`Vec<CallSlot>` 按 `ordinal: u32` 寻址，并发安全流式预跑（上限可配默认 10）+ 独占写屏障 + 单串行调用内联 poll 免 spawn |
| **Tool Search** | 原生 `defer_loading` + `tool_reference` + 5000 条 LRU | 协议无关 `search_tool` + `use_tool` + FNV-1a Delta | Responses 原生 `ToolSearchOutput` + 4 KiB 预算 Diff | **三模式自适应投影**（默认 `UniversalMetaTools` 全协议零依赖，原生支持切 `AnthropicNativeDeferred` / `ResponsesNativeToolSearch`）+ 扁平 Arena BM25 索引 |
| **输出截断与预算** | 单条 50K 落盘 + Turn 200K 三桶重放 | Bash 20K / MCP 20K 先抽图后截头 | 对称 50%/50% UTF-8 头尾截断 | `bytes.len() <= max_chars` `O(1)` 零拷贝直通；超限 `OutputSpillStore` 借用 `&[u8]` 落盘 + 2K 预览；回退单次分配 UTF-8 头尾截断；200K 三桶重放保 KV Cache |
| **1:1 配对与邻接性** | `ensureToolResultPairing` 双向修复 | `deferred_followups` 批末统一追加 | `normalize.rs` 确定性 UUIDv5 合成补全 | 批末统一追加 `SmallVec<[UserItem; 2]>` 保邻接性；8 态全路径 1:1 产出 + 出站确定性 UUIDv5 补齐 |

---

## 二、面向 `AgentLoop` 的零装箱静态 Trait 边界

本层是 `aelita-agent-loop` 唯一可见的工具接口面，位于 `aelita-tools::runtime`。

### 2.1 `ToolRuntime`（GAT 零堆装箱门面）

```rust
/// 模型与协议能力画像（决定工具投影与原生延迟加载策略）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolModelProfile {
    pub protocol: ApiProtocol,
    pub model_id: ModelId,
    pub context_window: u64,
    pub supports_vision: bool,
    pub supports_strict_schema: bool,
    pub deferred_capability: NativeDeferredCapability,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NativeDeferredCapability {
    /// 走协议无关双元工具投影（适配全协议与第三方代理）。
    None,
    /// 支持 Anthropic `defer_loading: true` 与 `tool_reference`。
    AnthropicDeferLoading,
    /// 支持 OpenAI Responses 原生 `ToolSearchCall` / `ToolSearchOutput`。
    ResponsesToolSearch,
}

/// 单 Turn 发往 LLM 的零拷贝工具投影产物（全栈值类型，零 Box 堆分配）。
#[derive(Debug)]
pub struct TurnToolPlan<'a, D: ToolDefSource + 'a> {
    /// 栈上零拷贝 `ToolDefSource`，无堆装箱、无虚表间接跳转。
    pub custom_tools: Option<D>,
    /// 零拷贝借用服务端托管工具切片。
    pub hosted_tools: &'a [HostedTool<'a>],
    pub choice: Option<ToolChoice>,
    pub parallel_tool_calls: Option<bool>,
    /// 本轮发包前需注入上下文的系统提醒（无注入时零堆分配）。
    pub pre_turn_injections: SmallVec<[UserItem; 2]>,
}

impl<'a, D: ToolDefSource + 'a> TurnToolPlan<'a, D> {
    /// 直接构造 `aelita-protocol-serialization` 所需的 `ToolsConfig`（零拷贝借用 `&self`）。
    pub fn as_tools_config(&self) -> Result<Option<ToolsConfig<'_>>, ConfigError> {
        let custom: Option<&dyn ToolDefSource> = self
            .custom_tools
            .as_ref()
            .map(|defs| defs as &dyn ToolDefSource);
        if custom.is_none_or(|c| c.tool_len() == 0) && self.hosted_tools.is_empty() {
            return Ok(None);
        }
        ToolsConfig::try_new(
            custom,
            self.hosted_tools,
            self.choice.as_ref(),
            self.parallel_tool_calls,
        )
        .map(Some)
    }
}

/// AgentLoop 唯一依赖的顶层工具运行时 Trait（GAT 静态分发，零锁 `Send + Sync`）。
pub trait ToolRuntime: Send + Sync {
    type Defs<'a>: ToolDefSource + 'a
    where
        Self: 'a;

    type Executor<'a>: TurnToolExecutor + 'a
    where
        Self: 'a;

    /// 1. 转为 LLM 请求数据：按当前模型能力与会话状态零分配借用投影视图。
    fn plan_turn<'a>(
        &'a self,
        model: &ToolModelProfile,
        context: &Context,
        state: &'a mut ToolSessionState,
    ) -> TurnToolPlan<'a, Self::Defs<'a>>;

    /// 2. 创建单 Turn 独占的工具执行器状态机（栈上返回，零 Box 分配）。
    fn begin_turn<'a>(
        &'a self,
        turn_ctx: TurnExecContext<'a>,
        state: &'a mut ToolSessionState,
    ) -> Self::Executor<'a>;

    /// 3. 上下文压缩完成回调：保留已激活动态工具并产出压缩后重注提醒。
    fn on_compacted(
        &self,
        context: &Context,
        state: &mut ToolSessionState,
    ) -> SmallVec<[UserItem; 2]>;
}
```

### 2.2 `TurnToolExecutor`（`Pin<&mut Self>` 零 `BoxFuture` 拉式状态机）

仿照 `client-stream-zero-copy.md` 的 `SseStream` 拉式状态机，消除每次 `next_outcome` 的 `BoxFuture` 堆分配：

```rust
/// 单个工具调用的结算终态（与 `ToolExecutor细化设计_2026-11-30.md` §七 全路径 1:1 对齐）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolResultStatus {
    Success,
    Error,
    Denied,
    Deferred,
    Cancelled,
    TimedOut,
    Backgrounded,
    CompletionUnknown,
}

/// 单次结算产出（大变体 `Box` 压小栈枚举体积）。
#[derive(Debug)]
pub enum ToolBatchOutcome {
    Result {
        ordinal: u32,
        status: ToolResultStatus,
        item: ToolResultItem,
    },
    Deferred(Box<DeferredToolOutcome>),
}

#[derive(Debug)]
pub struct DeferredToolOutcome {
    pub ordinal: u32,
    pub tool_call: ToolUse,
    pub placeholder: ToolResultItem,
}

/// 批次收尾产物：严守 `tool_use` 与 `tool_result` 邻接性，空时零堆分配。
#[derive(Debug, Default)]
pub struct TurnBatchTail {
    pub followup_items: SmallVec<[UserItem; 2]>,
    pub stop_turn: bool,
}

/// AgentLoop 驱动单 Turn 本地工具执行的唯一 Trait（单所有权 `&mut`，零锁、零每帧 BoxFuture）。
pub trait TurnToolExecutor: Send {
    /// 流式解析完一个完整 `ToolUse` 立即提交；符合条件时内部立刻并发预跑。
    fn push_call(&mut self, call: ToolUse);

    /// 模型响应流正常闭合，通知无新调用并放行独占屏障与挂起的人工审批。
    fn finish_stream(&mut self);

    /// 拉式驱动内部状态机产出下一条结算结果；全部排空返回 `Poll::Ready(None)`。
    fn poll_next_outcome(
        self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> Poll<Option<ToolBatchOutcome>>;

    /// 模型响应流异常断开（`StreamBroken`）：取消全部在途预跑并排空丢弃，不误杀外层 turn_token。
    fn poll_discard_stream(
        self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> Poll<()>;

    /// 全部 `ToolResultItem` 写入 Context 后取回伴生消息。
    fn take_batch_tail(&mut self) -> TurnBatchTail;
}

/// 零成本扩展方法（`std::future::poll_fn` 栈上组合，零堆分配）。
pub trait TurnToolExecutorExt: TurnToolExecutor {
    fn next_outcome(self: Pin<&mut Self>) -> NextOutcomeFuture<'_, Self>
    where
        Self: Sized;

    fn discard_stream(self: Pin<&mut Self>) -> DiscardStreamFuture<'_, Self>
    where
        Self: Sized;
}
```

- **动态插件宿主兼容**：当外层宿主（如 Cordis 运行时）确需动态替换异构 `ToolRuntime` 时，通过可选适配器 `ErasedToolRuntime` 一次性擦除；核心 `aelita-agent-loop::run_turn<R: ToolRuntime>` 默认静态单态化，零虚表、零堆装箱。

### 2.3 `AgentLoop::run_turn` 调用侧全貌

```text
1. plan = tool_runtime.plan_turn(&model_profile, &ctx, &mut tool_state)
   - 追加 plan.pre_turn_injections 到 ctx（空时零分支开销）
   - tools_cfg = plan.as_tools_config()? -> 直接传入 SerializationRequest (单次 memcpy 序列化)
2. let executor = tool_runtime.begin_turn(turn_ctx, &mut tool_state);
   tokio::pin!(executor); // 栈上固定，零堆分配
3. 消费模型响应流：
   - 每收到完整 ToolUse -> executor.as_mut().push_call(tool_use)
   - 非阻塞 poll 就绪的 executor.as_mut().poll_next_outcome() 暂存于 pending_results
   - 若流异常断开 -> executor.as_mut().discard_stream().await; 丢弃 pending_results
   - 若流正常闭合 -> executor.as_mut().finish_stream()
4. 将 AssistantItem 写入 ctx
5. while let Some(outcome) = executor.as_mut().next_outcome().await { ... }
6. tail = executor.as_mut().take_batch_tail(); 追加 tail.followup_items 到全部 ToolResultItem 之后
```

---

## 三、单遍直解 Tool 定义体系（`TypedTool` + `DynTool` + `PreparedCall`）

### 3.1 元数据与策略结构（公开字段 + `SmallVec` 零堆分配）

```rust
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ToolSource {
    /// 系统固定核心工具（排在最前段，禁止被外部工具覆盖）。
    Core,
    /// 低频内置延迟工具。
    BuiltinDeferred,
    /// MCP 服务器工具（命名规范 `mcp__<server>__<tool>`）。
    Mcp { server: Arc<str> },
    /// 插件贡献工具。
    Plugin { plugin_id: Arc<str> },
    /// 宿主运行期注入动态工具。
    Dynamic,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolExposure {
    /// 直接进入顶层 `tools[]`（受首轮 `held_inline_tools` 锁存保护）。
    Direct,
    /// 默认不进入顶层 `tools[]`，通过 Tool Search 发现。
    Deferred,
    /// 仅注册在表内响应直调/历史回调，不向模型暴露且强制独占屏障。
    Hidden,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum BackgroundingPolicy {
    #[default]
    Never,
    Detach,
    SelfManaged,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ToolKind {
    Read,
    Write,
    Edit,
    Search,
    Execute,
    Network,
    Subagent,
    Control,
    MetaSearch,
    MetaInvoke,
    Mcp,
    Other,
}

/// 工具静态描述元数据（构建期冻结，全运行期零分配只读借用）。
#[derive(Debug, Clone)]
pub struct ToolDescriptor {
    pub name: ToolName,
    /// 99% 工具含 0~2 个别名，内联存储零堆分配。
    pub aliases: SmallVec<[ToolAlias; 2]>,
    pub description: Arc<str>,
    pub source: ToolSource,
    pub exposure: ToolExposure,
    pub kind: ToolKind,
    pub backgrounding: BackgroundingPolicy,
    pub starts_after_response: bool,
    pub timeout: Option<Duration>,
    /// 单条结果文本字符上限；`Some(usize::MAX)` 表示豁免单条截断。
    pub max_result_chars: Option<usize>,
    pub skip_aggregate_budget: bool,
    pub search_hint: Option<Arc<str>>,
    pub strict_schema: bool,
    pub requires_user_interaction: bool,
    pub namespace: Option<Arc<str>>,
    pub namespace_description: Option<Arc<str>>,
}
```

### 3.2 零深拷贝上下文与输出载体

```rust
/// 基于 `TypeId` + `FxHashMap`（快速整数哈希，已在根 Cargo.toml）的只读服务容器，零锁。
pub struct ServiceMap {
    entries: FxHashMap<TypeId, Arc<dyn Any + Send + Sync>>,
}

impl ServiceMap {
    pub fn insert<T: Send + Sync + 'static>(&mut self, service: Arc<T>) {
        self.entries.insert(TypeId::of::<T>(), service);
    }

    #[must_use]
    pub fn find<T: Send + Sync + 'static>(&self) -> Option<&T> {
        self.entries
            .get(&TypeId::of::<T>())
            .and_then(|any| any.downcast_ref::<T>())
    }
}

/// 单次工具执行期透传的上下文（全借用，零分配、零锁）。
pub struct ToolCallContext<'a> {
    pub session_id: SessionId,
    pub turn: TurnIndex,
    pub call_id: &'a ToolCallId,
    pub ordinal: u32,
    pub cancel: CancellationToken,
    pub background_signal: Option<CancellationToken>,
    pub progress: ToolProgressSink<'a>,
    pub services: &'a ServiceMap,
}

/// 单个工具返回的结构化输出（单块返回零 Vec 堆分配）。
#[derive(Debug, Clone)]
pub struct ToolOutput {
    pub content: SmallVec<[ToolExecOutput; 2]>,
    pub is_error: bool,
    pub background_task_id: Option<TaskId>,
    pub followup_items: SmallVec<[UserItem; 1]>,
    pub skip_truncation: bool,
}
```

### 3.3 单遍解析契约：`TypedTool` + `DynTool` + `PreparedToolCall`

彻底根除“校验反序列化一次 + 并发判定反序列化一次 + 执行再反序列化一次”的三遍解析开销：

```rust
/// 单遍解析完成后打包好的可执行句柄（持有已解析强类型 `T::Input`，执行时直接 move 零重解）。
pub struct PreparedToolCall {
    pub concurrency_safe: bool,
    pub inner: Box<dyn PreparedExecution>,
}

pub trait PreparedExecution: Send {
    fn execute<'a>(
        self: Box<Self>,
        ctx: ToolCallContext<'a>,
    ) -> BoxFuture<'a, Result<ToolOutput, ToolExecError>>;
}

/// Layer 1：面向 Rust 工具开发者的强类型 Trait。
pub trait TypedTool: Send + Sync + std::fmt::Debug + 'static {
    type Input: DeserializeOwned + JsonSchema + Send + 'static;

    fn descriptor(&self) -> ToolDescriptor;

    /// 参数感知并发安全判定：在单遍解析出的 `&Self::Input` 上直接判定，保守默认 `false`。
    fn concurrency_safe(&self, _input: &Self::Input) -> bool {
        false
    }

    /// 语义级参数校验（复用同一次解析的 `&Self::Input`，零重复解析）。
    fn validate(
        &self,
        _input: &Self::Input,
        _ctx: &ToolCallContext<'_>,
    ) -> Result<(), ToolValidationError> {
        Ok(())
    }

    fn execute<'a>(
        &'a self,
        input: Self::Input,
        ctx: ToolCallContext<'a>,
    ) -> BoxFuture<'a, Result<ToolOutput, ToolExecError>>;
}

/// Layer 2：对象安全擦除 Trait（MCP / 动态工具直连；TypedTool 经适配器自动适配）。
pub trait DynTool: Send + Sync + std::fmt::Debug {
    fn descriptor(&self) -> &ToolDescriptor;

    /// 构建期清洗/压缩并预编码好的紧凑 JSON Schema 切片（用于 `RAW_JSON_TOKEN` 单次 memcpy）。
    fn raw_schema_json(&self) -> &str;

    /// 构建期清洗/压缩后的只读 `Value`（仅用于冷路径校验或兼容视图）。
    fn schema_value(&self) -> &serde_json::Value;

    /// 单遍解析、校验并计算并发安全属性，产出可直接执行的 `PreparedToolCall`。
    /// - `TypedToolAdapter`: 优先直解 `raw_arguments` (`&str`)，绕过 `serde_json::Value` 建树与 `jsonschema` 二次遍历；
    /// - `McpDynTool`: 运行预编译 `jsonschema::Validator` 校验后直接打包。
    fn prepare(
        self: Arc<Self>,
        raw_arguments: Option<&str>,
        input: &ToolInput,
        services: &ServiceMap,
    ) -> Result<PreparedToolCall, ToolValidationError>;
}
```

- **冷热路径分离**：
  - **热路径（99% 调用，Hook 未改写参数）**：`prepare` 从 `raw_arguments: &str` 单遍反序列化出 `T::Input` → 立即算 `concurrency_safe(&parsed)` + `validate(&parsed)` → 打包为 `TypedPrepared<T> { tool: Arc<T>, input: T::Input }` → 权限通过后直接 `tool.execute(input, ctx)` 移动所有权，**全程 1 遍解析、0 次 `Value` 遍历、0 次字符串深拷贝**；
  - **冷路径（`PreToolUse` 返回 `Rewrite(new_input)`）**：丢弃旧 `PreparedToolCall`，用新参数重调一次 `prepare` 完成重校验与并发安全重判。

---

## 四、零锁不可变注册表与预编码 `schema_arena`

### 4.1 预编码连续内存布局（`ToolRegistry`）

```rust
/// 单工具在 `schema_arena` 中的零拷贝切片区间。
#[derive(Debug, Clone, Copy)]
struct ArenaSpan {
    offset: u32,
    len: u32,
}

/// 不可变只读工具注册表快照（构建期冻结，全运行期零锁、零拷贝借用）。
#[derive(Debug)]
pub struct ToolRegistry {
    /// 单调递增代次，用于投影槽位缓存与 ToolSearch 索引 O(1) 命中判定。
    pub revision: u64,
    /// 按四段确定性排序存储的全部工具条目（Core -> BuiltinDeferred -> Mcp -> Plugin/Dynamic）。
    pub entries: Box<[Arc<dyn DynTool>]>,
    /// 所有工具预编码后的紧凑 JSON Schema 拼接在同一块连续只读内存中（高缓存局部性）。
    schema_arena: Box<[u8]>,
    schema_spans: Box<[ArenaSpan]>,
    /// 快速哈希索引（ahash），按 `&str` 借用直接 O(1) 查表零分配。
    name_index: AHashMap<ToolName, u32>,
    alias_index: AHashMap<ToolAlias, u32>,
    /// 命名空间 -> 工具下标区间（扁平存储）。
    namespace_groups: IndexMap<Arc<str>, SmallVec<[u32; 8]>>,
    /// 预计算的延迟命名空间确定性 FNV-1a 指纹表（用于 O(1) Delta 对比）。
    pub namespace_fingerprints: AHashMap<Arc<str>, NamespaceFingerprint>,
}
```

### 4.2 构建期一次性预计算（`ToolRegistryBuilder::build`）

1. **双通道防抢占与策略裁剪**：
   - `register_core` 重名硬报错；`register_external` 严禁抢占 `Core` 与保留元工具名（`tool_search`/`use_tool`），外部碰撞按策略报错或追加 12 位 `blake3` 哈希消歧（总名长 `<= 128` 字节）；
   - `ToolFilterPolicy` 整工具 `denylist` 在建索引前剔除，不可调用亦不可被检索。
2. **Schema 清洗、4 阶段压缩与预编码入 `schema_arena`**：
   - 执行 `sanitize_json_schema`；超 `DEFAULT_MAX_SCHEMA_BYTES = 5_000 B`（MCP/插件 `8_000 B`）按序执行 4 阶段压缩（剥描述 → 删 `$defs` → 折叠深度 `> 3` → 剪 `anyOf/oneOf/allOf`）；
   - 若声明 `strict_schema == true`，在构建期一次性完成 `validate_openai_strict_schema` / `validate_anthropic_strict_schema` 预校验，**请求序列化期不再重复递归遍历校验树**；
   - 序列化为紧凑无空白合法 UTF-8 JSON 字节顺序写入 `schema_arena`，记录 `ArenaSpan { offset, len }`。
3. **四段确定性排序（Prompt Cache 锚点）**：
   - 按 `(source_rank, name.as_str())` 排序：`Core (0)` → `BuiltinDeferred (1)` → `Mcp (2)` → `Plugin / Dynamic (3)`；
   - 热更新时外圈构造新 `Arc<ToolRegistry>` 并在 Turn 边界替换，正在运行的 Turn 持旧快照收尾，全程零锁。

### 4.3 `FastJsonSerializer` 零拷贝直写协议对接

`aelita-protocol-serialization` 仅做 2 处极小、100% 向后兼容的增强，即可把每 Turn 工具序列化降至 **单次 `memcpy`**：

1. **`ToolDefinition<'a>` 扩展借用 Schema 形态与可选延迟标记**：
   ```rust
   #[derive(Debug, Clone, Copy)]
   pub enum ToolSchemaRef<'a> {
       /// 兼容旧路径：借用 `&serde_json::Value`。
       Value(&'a serde_json::Value),
       /// 零拷贝热路径：借用已预编码且校验合法的紧凑 JSON 字节切片（直通 `schema_arena`）。
       RawJson(&'a str),
   }

   #[derive(Debug, Clone, Copy)]
   pub struct ToolDefinition<'a> {
       pub name: &'a ToolName,
       pub description: Option<&'a str>,
       pub parameters: ToolSchemaRef<'a>,
       pub cache_control: Option<&'a CacheControl>,
       pub strict: Option<bool>,
       /// 仅在 `Some(true)` 时于支持协议写出 `"defer_loading": true`。
       pub defer_loading: Option<bool>,
   }
   ```
2. **`FastJsonSerializer` 新增 `RAW_JSON_TOKEN` 直写通道**：
   - 在 `fast_json.rs::serialize_newtype_struct` 中，命中内部常量 `RAW_JSON_TOKEN` 时直接执行 `self.buf.extend_from_slice(raw.as_bytes())`，零字符转义、零递归、零中间分配；
   - `capacity.rs` 对 `ToolSchemaRef::RawJson(s)` 直接 `O(1)` 累加 `s.len()`，彻底消除预估阶段对 `Value` 树的遍历！
3. **零分配槽位缓存（`ProjectedToolDefs<'a>`）**：
   - `ToolSessionState` 持有 `cached_plan_key: (u64 /* revision */, u64 /* discovered_hash */, ApiProtocol)` 与 `cached_slots: Vec<ProjectedToolSlot>`；
   - 仅当注册表代次、已发现集合或目标协议发生变化时才重算 `cached_slots`；其余 99% Turn 直接借用切片 `&state.cached_slots`，**`plan_turn` 全程 0 次堆分配**！

```rust
#[derive(Debug, Clone, Copy)]
pub struct ProjectedToolSlot {
    pub entry_index: u32,
    pub defer_loading: Option<bool>,
    pub cache_control_ephemeral: bool,
}

#[derive(Debug, Clone, Copy)]
pub struct ProjectedToolDefs<'a> {
    registry: &'a ToolRegistry,
    slots: &'a [ProjectedToolSlot],
}

impl ToolDefSource for ProjectedToolDefs<'_> {
    #[inline]
    fn tool_len(&self) -> usize {
        self.slots.len()
    }

    #[inline]
    fn tool_at(&self, index: usize) -> ToolDefinition<'_> {
        let slot = self.slots[index];
        let idx = slot.entry_index as usize;
        let desc = self.registry.entries[idx].descriptor();
        ToolDefinition {
            name: &desc.name,
            description: Some(desc.description.as_ref()),
            parameters: ToolSchemaRef::RawJson(self.registry.raw_schema_at(idx)),
            cache_control: slot.cache_control_ephemeral.then_some(&EPHEMERAL_CACHE),
            strict: desc.strict_schema.then_some(true),
            defer_loading: slot.defer_loading,
        }
    }
}
```

---

## 五、高性能 Tool Search 与三模式自适应投影

### 5.1 三模式自适应投影

| 模式 | 适用场景 | 顶层 `tools[]` 内容 | 激活方式与 KV Cache 保障 |
| :--- | :--- | :--- | :--- |
| **`UniversalMetaTools`**（默认） | 全部协议与第三方代理 | `Core` 内联 + 静态 `tool_search`（+ 可选 `use_tool`） | 延迟工具永不进 `tools[]`；FNV-1a Delta 提醒（预算 `4 KiB`、单描述 `250 chars`、先保名再 round-robin 分描述）；`tool_search` 返回命中完整 Schema；支持直调恢复或 `use_tool` 路由 |
| **`AnthropicNativeDeferred`** | 原生支持 `defer_loading` 的 Anthropic 模型 | 首轮锁存 `held_inline_tools` + 已发现延迟工具（`defer_loading: true`） | 已发现集合从历史纯函数推导；晚到达工具强制延迟；离场已引用工具从有界 5000 条 LRU 原地回填防 400 |
| **`ResponsesNativeToolSearch`** | 原生支持 `tool_search` 的 Responses 模型 | `Direct` 工具 + `tool_search`（永不改写） | 搜索结果以 `ToolSearchOutput` 写历史尾部由服务端原生识别，本地表全量预注册免白名单 |

### 5.2 扁平 Arena 倒排索引（查询期零 per-doc 分配）

```rust
/// 可替换的工具检索引擎 Trait。
pub trait ToolSearchEngine: Send + Sync {
    fn search(
        &self,
        registry: &ToolRegistry,
        query: &ToolSearchQuery,
        eligible_mask: &[u64], // 位图过滤，O(1) 判定是否可选
        scratch_scores: &mut Vec<f32>,
        out: &mut SmallVec<[ToolSearchHit; 8]>,
    );
}
```

默认实现 `ArenaBm25SearchIndex`（懒构建并绑定 `registry.revision`，单所有权缓存在 `ToolSessionState` 中，零锁）：
1. **扁平 Arena 内存布局**：构建期把全部延迟工具的 `name`、`coarse_parts`、`search_hint`、Schema 属性键与 `description` 一次性按 `"__"`/`"_"`/`"-"`/空白/`camelCase` 切词并小写，存入连续 `term_arena: Box<str>` 与紧凑倒排表 `postings: Box<[Posting]>`（每条 `Posting { doc_id: u32, field_mask: u8, tf: u16 }` 仅 8 字节，完全契合 CPU L1/L2 Cache Line）。
2. **零分配查询流程**：
   - 查询串裁剪（`<= 16,384` chars，`select:` 最多 64 项，关键词最多 32 项）；
   - 精确全名匹配或 `select:` 走 `AHashMap` `&str` `O(1)` 快路径；`mcp__` 前缀走命名空间组直滤；
   - 关键词打分先 `scratch_scores.fill(0.0)` 复用预分配浮点数组，遍历匹配词项的连续 `Posting` 切片就地累加 BM25 与字段加权分（`name` 精确 > `name` 子串 > `search_hint` > Schema 键名 > `description`），支持 `+term` 必选位掩码过滤，用局部堆/部分排序取 Top `max_results`（默认 5），**单次搜索零 per-doc 堆分配**。
3. **直调兜底与 `use_tool` Coercion**：
   - 未加载延迟工具被直调时若校验失败，附加 `tool_search("select:<name>")` 提示，且 `raw_schema_json().len() <= 10_000` 时直接切片拼入报错；
   - `use_tool` 仅在参数 JSON 校验失败的冷路径触发 Schema Coercion（深度 `<= 32` / 节点 `<= 10,000`），改写后重走 `PreToolUse` 与权限裁决。

---

## 六、零锁流式 `DefaultTurnToolExecutor` 与单次调用流水线

### 6.1 连续槽位表 + 零锁屏障状态机

```rust
struct CallSlot {
    ordinal: u32,
    call: ToolUse,
    /// 流打开入队时即完成单遍 `prepare`（仅对并发安全/可预跑工具），免后续重解析。
    prepared: Option<PreparedToolCall>,
    concurrency_safe: bool,
    starts_after_response: bool,
    state: SlotState,
}

enum SlotState {
    Queued,
    PausedAwaitingStreamClose,
    Running,
    Completed(ToolBatchOutcome),
    Yielded,
}
```

- **零锁单所有权内存与调度优化**：
  1. 全部调用按到达顺序存入单个连续 `slots: Vec<CallSlot>`，通过 `ordinal: u32` 直接下标访问，**零 `HashMap<ToolCallId, _>` 查表开销**；
  2. `pump_queue(&mut self)` 严格按队列头顺序推进：
     - `in_flight_exclusive == true` → 返回；
     - `stream_open && (!slot.concurrency_safe || slot.starts_after_response)` → 立即 **`break`**（流未闭合禁止启动独占工具并阻断后续并发安全工具，维持读写因果序）；
     - `slot.concurrency_safe && in_flight_count < max_concurrency`（默认 `10`）→ 启动并发执行；
     - `!slot.concurrency_safe`（此时必有 `!stream_open`）→ 仅当 `in_flight_count == 0` 时独占启动并置 `in_flight_exclusive = true`，否则 **`break`**；
  3. **单串行工具内联快路径**：当 `!stream_open` 且 `in_flight_count == 0` 且待执行队列仅剩 1 个独占调用时，允许直接在 `DefaultTurnToolExecutor` 内部内联槽位 `Option<Pin<Box<dyn Future<Output = CompletedSlot> + Send>>>` poll，免除 `tokio::spawn` 跨线程任务调度开销；多并发调用统一由 `FuturesUnordered` 驱动；
  4. **流回退双层取消**：`discard_stream()` 先触发独立 `discard_token.cancel()` 切断级联信号，再取消全部在途预跑子 token 并通过 `poll_discard_stream` 排空，**绝不取消外层 `turn_token`**；
  5. **结果保序与邻接性**：支持 `CompletionOrder` 与 `SubmissionOrder`（按 `next_yield_ordinal: u32` 顺序从 `slots` 直接 `O(1)` 交付）；所有工具与 Hook 伴生提醒统一收集进 `tail_followups: SmallVec<[UserItem; 2]>`，待全部 `ToolResultItem` 写入 `Context` 后再追加。

### 6.2 单次调用 9 步流水线

```mermaid
flowchart TD
  S1["1. ToolRegistry::find_by_str(&name) (AHashMap 零分配 O(1))\n未知 -> 诊断报错产出 Error"] --> S2["2. 单遍 DynTool::prepare(raw_arguments, &input)\n热路径直解 &str 绕开 Value 树; 失败且延迟工具<=10K 直联 raw_schema_json"]
  S2 --> S3["3. Hook::on_pre_tool_use (零拷贝借用 &str / &ToolInput)\n放行 / Rewrite(ToolInput) / Deny / Defer"]
  S3 -- "Deny" --> DENY["Hook::on_tool_call_deny -> 发 ToolCallDenied -> 产出 Denied"]
  S3 -- "Defer" --> DEF_CHK{"!stream_open 且\n本批调用总数 == 1?"}
  DEF_CHK -- "是" --> DEF["保留原参产出 Deferred 占位并上报"]
  DEF_CHK -- "否" --> ASK_WAIT["挂起 PausedAwaitingStreamClose 待流闭合转人工审批"]
  S3 -- "Rewrite (冷路径)" --> REVAL["重调 DynTool::prepare 重校验 + 重算 concurrency_safe"]
  REVAL -- "校验失败" --> ERR["产出 Error"]
  REVAL -- "降级为非并发安全且流开/并行态" --> REQUEUE["退回队列等待流闭合与独占屏障后再进步骤 4"]
  REVAL -- "通过" --> S4
  S3 -- "原参放行 (热路径)" --> S4["4. ToolPermission::request_tool_call (借用引用, Deny 压过 Hook Allow)"]
  REQUEUE --> S4
  S4 -- "Deny" --> DENY
  S4 -- "Ask" --> ASK["发 ToolPermissionRequested -> oneshot 等待 PermissionAnswer\n(并发安全不阻塞兄弟; 非安全持屏障阻塞后续)"]
  ASK -- "Allow" --> S5
  ASK -- "Deny" --> DENY
  ASK -- "Cancel / turn_token 取消" --> WITHDRAW["发 ToolApprovalWithdrawn -> 产出 Cancelled"]
  S4 -- "Allow" --> S5["5. 主流程同步发 ToolCallStarted\n-> move PreparedToolCall 执行 (零重解, 挂超时/取消/转后台/30s 心跳)"]
  S5 -- "超时/信号转后台" --> BG["产出 Backgrounded (含 task_id)"]
  S5 -- "超时未转后台" --> TO["产出 TimedOut"]
  S5 -- "取消宽限期外" --> UNK["产出 CompletionUnknown"]
  S5 -- "正常/错误返回" --> S6["6. O(1) 零拷贝截断判定 -> 超限 OutputSpillStore 借用 &[u8] 落盘\n+ Turn 200K ContentReplacementState 三桶预算"]
  S6 --> S7["7. Hook::on_post_tool_use (上限 64 KiB 脱敏/改写/伴生提醒)"]
  S7 --> S8["8. 发 ToolCallCompleted -> poll_next_outcome 交付\n9. 批末 take_batch_tail 统一追加 followup_items"]
```

### 6.3 `O(1)` 零拷贝截断、落盘与三桶聚合预算

```rust
/// 可插拔的超大工具输出落盘存储契约（直接借用 `&[u8]`，零中间拷贝）。
pub trait OutputSpillStore: Send + Sync {
    fn spill<'a>(
        &'a self,
        session_id: SessionId,
        tool_call_id: &'a ToolCallId,
        extension: &'static str,
        payload: &'a [u8],
    ) -> BoxFuture<'a, Result<Arc<str>, SpillError>>;
}
```

1. **单条 `O(1)` 快路径（默认上限 `50,000` chars）**：
   - 利用 UTF-8 恒等式 `text.chars().count() <= text.len()`：只要 **`text.len() <= limit`**，直接 `O(1)` 放行原始 `Arc<str>`，**零字符扫描、零分配、零字节复制**；
   - 仅当 `text.len() > limit` 时才计数确认是否真超字符限；真超限时直接借用 `text.as_bytes()` 调用 `OutputSpillStore::spill`（拒绝 symlink/hardlink，1 GiB 硬顶），并用单次 `String::with_capacity` 构造 `2,000` 字符预览（后半段逆向扫描字节 `b'\n'` 对齐行尾）；
   - 写盘失败或未配置落盘器时，回退对称 50%/50% UTF-8 字符边界头尾截断（`floor_char_boundary` / `ceil_char_boundary` 均 `O(1)`，单次 `String::with_capacity` 拼接，中间插 `…N chars truncated…`）。
2. **Turn 聚合预算（`200,000` chars）与三桶保缓存**：
   - `ContentReplacementState` 在 `ToolSessionState` 中按 `AHashSet<ToolCallId>` + `AHashMap<ToolCallId, Arc<str>>` 单所有权维护；
   - `mustReapply`（`O(1)` 复用 `Arc<str>` 零拷贝重放）、`frozen`（永不回溯改写）、`fresh`（按字节/字符降序贪心落盘至总额 `<= 200,000`）；图片/文件块与 `skip_aggregate_budget` 豁免。

---

## 七、与现有 Crate 的最小增量集成清单

| 现有 Crate | 精确增量改动 | 零拷贝收益 |
| :--- | :--- | :--- |
| **`modules/aelita-tools`**（新建） | 加入根 `Cargo.toml` workspace，落地上述全部 Trait、`ToolRegistry`（`schema_arena`）、`ArenaBm25SearchIndex`、零锁 `DefaultTurnToolExecutor`、`OutputSpillStore` 与内置元工具 | 全工具子系统零锁、零装箱、单遍解析 |
| **`modules/aelita-protocol-serialization`** | 1. `ToolDefinition.parameters` 扩展为 `ToolSchemaRef<'a>::{Value, RawJson}` 并增 `defer_loading: Option<bool>`；<br>2. `fast_json.rs::serialize_newtype_struct` 识别 `RAW_JSON_TOKEN` 直走 `buf.extend_from_slice`；<br>3. `capacity.rs` 对 `RawJson` `O(1)` 计长 | 50 个工具每 Turn 序列化从数千次树节点访问降至单次连续 `memcpy` |
| **`modules/aelita-types`** | 1. `ToolInput(pub Arc<Value>)`（或提供零深拷贝共享视图）；<br>2. `ToolExecOutput` 预留 `ToolReference { tool_name: ToolName }` 供 Anthropic 原生延迟模式使用 | 观测事件、Hook、权限与执行共享只读输入零深拷贝 |
| **`modules/aelita-permission`** | 补全 `ToolPermission::request_tool_call` 借用请求结构（`&str` / `&ToolInput` / `&ToolDescriptor`）及 `AdmissionDecision::Defer` / `Deny { why, ends_turn }` | 权限判定零参数克隆 |
| **`modules/alieta-hooks`** | 补全 `on_pre_tool_use`（借用输入，返回 `Proceed`/`Rewrite`/`Deny`/`Defer`）、`on_post_tool_use`、`on_tool_call_deny`、`on_tools_update` 强类型签名 | Hook 放行热路径零克隆 |
| **`modules/aelita-agent-loop`** | `run_turn<R: ToolRuntime>` 泛型化接入 `plan_turn`、`tokio::pin!(begin_turn)`、`poll_next_outcome`、`take_batch_tail` | `AgentLoop` 零实现耦合、零堆装箱、全内联 |
| **`modules/aelita-compaction`** | 压缩收尾调 `ToolRuntime::on_compacted`，将返回 `SmallVec<[UserItem; 2]>` 合入状态重注入段 | 压缩后动态工具零丢失 |

---

## 八、必测不变式与性能基准门禁

1. **零分配热路径断言（计分配器单测）**：
   - `plan_turn` 在未发生注册表/发现态变更的连续 Turn 中，断言堆分配次数为 **`0`**；
   - `FastJsonSerializer` 使用 `ToolSchemaRef::RawJson` 序列化 50 个工具，通过 `criterion` 对比 `Value` 路径，验证零中间分配且吞吐显著领先；
   - 单条输出 `<= 50,000` 字节时，断言截断模块堆分配次数为 **`0`**（原样透传 `Arc<str>`）；
   - `ArenaBm25SearchIndex` 对 200 个 MCP 工具执行 1,000 次查询，断言稳定态每次查询 per-doc 分配次数为 **`0`**。
2. **单遍解析断言**：用自定义 `Deserialize` 计数器验证 `TypedTool` 从 `push_call` 到 `execute` 仅反序列化 **`1`** 次（仅在 `PreToolUse::Rewrite` 路径变为 `2` 次）。
3. **零锁并发屏障与 `discard_stream` 隔离**：验证 `Read1, Read2, Write1, Read3, Read4` 严格读写因果序、单串行工具内联执行路径，以及 `discard_stream()` 不误杀外层 `turn_token`。
4. **Hook 改写安全闭环与 1:1 配对**：验证 `PreToolUse::Rewrite` 重跑 `prepare` 并在并发安全降级时退回屏障、权限 `Deny` 压过 Hook `Allow`、全部 8 种 `ToolResultStatus` 严格 1:1 配对且 `followup_items` 严守批末邻接性。
5. **Tool Search 前缀缓存字节级稳定**：在 `UniversalMetaTools` 下动态增删 20 个 MCP 工具并执行 `tool_search`/`use_tool`，断言出站 `tools[]` 原始字节序列 100% 逐字节相等。
