//! 面向 `aelita-agent-loop` 的极简零装箱 Trait 边界与单所有权无锁会话态。

use std::any::Any;
use std::fmt::{self, Debug, Formatter};
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context as TaskContext, Poll};

use aelita_events::Observation;
use aelita_protocol_serialization::{
    ApiProtocol, ConfigError, HostedTool, ToolChoice, ToolDefSource, ToolsConfig,
};
use aelita_token_estimation::BYTES_PER_TOKEN;
use aelita_types::basic_types::ToolUse;
use aelita_types::context::{Context, ToolResultItem, UserItem};
use aelita_types::id::{ModelId, SessionId, ToolCallId, ToolName, TurnIndex};
use ahash::{AHashMap, AHashSet};
use futures::future::BoxFuture;
use indexmap::{IndexMap, IndexSet};
use serde::{Deserialize, Serialize};
use smallvec::SmallVec;
use tokio_util::sync::CancellationToken;

use crate::context::ServiceMap;
use crate::error::SpillError;
use crate::registry::{NamespaceFingerprint, ProjectedToolSlot, ToolRegistry, fnv1a_hash_str};

/// 离场延迟工具历史 Schema LRU 缓存上限（对齐 Claude Code `aj()` 5,000 条）。
pub const MAX_DEPARTED_SCHEMAS: usize = 5_000;

/// 模型原生延迟工具加载能力档位。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NativeDeferredCapability {
    /// 走协议无关双元工具投影（全协议兼容，不改顶层 `tools[]`）。
    #[default]
    None,
    /// 支持 Anthropic `defer_loading: true` 与 `tool_reference`。
    AnthropicDeferLoading,
    /// 支持 OpenAI Responses 原生 `ToolSearchCall` / `ToolSearchOutput`。
    ResponsesToolSearch,
}

/// 模型与协议能力画像（决定工具投影与延迟策略）。
#[derive(Debug, PartialEq, Eq)]
pub struct ToolModelProfile {
    pub protocol: ApiProtocol,
    pub model_id: ModelId,
    pub context_window: u64,
    pub supports_vision: bool,
    pub supports_strict_schema: bool,
    pub deferred_capability: NativeDeferredCapability,
}

/// 单 Turn 发往 LLM 的零拷贝工具投影产物（栈上值类型，零 Box 分配）。
#[derive(Debug)]
pub struct TurnToolPlan<'a, D: ToolDefSource + 'a> {
    pub custom_tools: Option<D>,
    pub hosted_tools: &'a [HostedTool<'a>],
    pub choice: Option<ToolChoice>,
    pub parallel_tool_calls: Option<bool>,
    pub pre_turn_injections: SmallVec<[UserItem; 2]>,
}

impl<'a, D: ToolDefSource + 'a> TurnToolPlan<'a, D> {
    /// 零拷贝构造 `aelita-protocol-serialization::ToolsConfig`。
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

/// 单个工具调用的 8 态结算终态（对齐 `ToolExecutor细化设计_2026-11-30.md` §七）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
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

/// 命中 `Defer` 挂起时的结构化载荷（`Box` 包装防止撑大 `ToolBatchOutcome` 栈体积）。
#[derive(Debug)]
pub struct DeferredToolOutcome {
    pub ordinal: u32,
    pub tool_call: ToolUse,
    pub placeholder: ToolResultItem,
}

/// 单次调用结算产出。
#[derive(Debug)]
pub enum ToolBatchOutcome {
    Result {
        ordinal: u32,
        status: ToolResultStatus,
        item: ToolResultItem,
    },
    Deferred(Box<DeferredToolOutcome>),
}

/// 批次收尾伴生消息（严守所有 `ToolResultItem` 写入后再追加，保护协议邻接性）。
#[derive(Debug, Default)]
pub struct TurnBatchTail {
    pub followup_items: SmallVec<[UserItem; 2]>,
    pub stop_turn: bool,
}

/// 创建单 Turn 工具执行器所需的只读上下文。
pub struct TurnExecContext {
    pub session_id: SessionId,
    pub turn: TurnIndex,
    pub turn_token: CancellationToken,
    pub observation: Option<Observation>,
    pub services: Arc<ServiceMap>,
}

impl Debug for TurnExecContext {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_struct("TurnExecContext")
            .field("session_id", &self.session_id)
            .field("turn", &self.turn)
            .field("has_observation", &self.observation.is_some())
            .finish()
    }
}

/// 跨 Turn 的单所有权无锁工具会话态（禁止隐式 `Clone`，需要分支时显式调用 [`Self::fork_snapshot`]）。
#[derive(Debug)]
pub struct ToolSessionState {
    /// 当前活跃的不可变工具注册表快照；热更新仅在 Turn 边界替换此 `Arc`。
    pub active_registry: Arc<ToolRegistry>,
    /// 首轮锁存的内联工具名集合（用于 Anthropic 原生延迟模式防晚到达工具破坏前缀）。
    pub held_inline_tools: Option<AHashSet<Arc<str>>>,
    /// 已通过 Tool Search 发现的延迟工具名集合（保序去重）。
    pub discovered_tools: IndexSet<Arc<str>>,
    /// 已通过 `<system-reminder>` Delta 宣告过的延迟命名空间指纹表。
    pub announced_fingerprints: AHashMap<Arc<str>, NamespaceFingerprint>,
    /// 离场已引用延迟工具的历史 Schema 有界缓存（上限 `MAX_DEPARTED_SCHEMAS`）。
    pub departed_schemas: IndexMap<Arc<str>, DepartedToolSchema>,
    /// 单 Turn 200K 聚合预算三桶替换状态（保证跨 Turn 逐字节重放不伤 KV Cache）。
    pub content_replacements: ContentReplacementState,
    /// 投影槽位缓存键（命中时 `plan_turn` 0 次堆分配直接借用 `cached_slots`）。
    pub cached_plan_key: Option<PlanCacheKey>,
    pub cached_slots: Vec<ProjectedToolSlot>,
    /// 与 `cached_slots` 严格同步的预计算可见工具总字节数（静态 + 已激活动态工具；重建槽位时一次性累加，运行期 O(1) 读取）。
    pub cached_projected_wire_bytes: u64,
    /// 已通过 Tool Search 激活的动态延迟工具累计字节数（`mark_discovered` / `swap_registry` 增量维护，运行期 O(1) 读取）。
    pub discovered_dynamic_wire_bytes: u64,
    /// 绑定 `registry.revision` 的只读检索引擎缓存（类型擦除避免 crate 循环依赖，单所有权零锁）。
    pub search_index_cache: Option<(u64, Arc<dyn Any + Send + Sync>)>,
}

impl ToolSessionState {
    #[must_use]
    pub fn new(registry: Arc<ToolRegistry>) -> Self {
        Self {
            active_registry: registry,
            held_inline_tools: None,
            discovered_tools: IndexSet::new(),
            announced_fingerprints: AHashMap::new(),
            departed_schemas: IndexMap::new(),
            content_replacements: ContentReplacementState::default(),
            cached_plan_key: None,
            cached_slots: Vec::new(),
            cached_projected_wire_bytes: 0,
            discovered_dynamic_wire_bytes: 0,
            search_index_cache: None,
        }
    }

    /// 零锁替换工具注册表快照（仅影响后续新 Turn，不干扰正在运行的 Turn），并同步刷新已激活延迟工具字节账本。
    pub fn swap_registry(&mut self, next: Arc<ToolRegistry>) {
        self.active_registry = next;
        self.cached_plan_key = None;
        self.cached_projected_wire_bytes = 0;
        self.recompute_discovered_dynamic_wire_bytes();
    }

    /// 记录通过 Tool Search 发现的延迟工具、增量更新动态工具字节账本并置投影缓存失效。
    pub fn mark_discovered(&mut self, tool_name: Arc<str>) -> bool {
        let inserted = self.discovered_tools.insert(Arc::clone(&tool_name));
        if inserted {
            if let Some(idx) = self.active_registry.find_index_by_str(tool_name.as_ref())
                && let Some(tool) = self.active_registry.entries.get(idx)
                && tool.descriptor().exposure.is_deferred()
                && let Some(bytes) = self.active_registry.tool_wire_bytes_at(idx)
            {
                self.discovered_dynamic_wire_bytes = self
                    .discovered_dynamic_wire_bytes
                    .saturating_add(u64::from(bytes));
            } else if let Some(departed) = self.departed_schemas.get(tool_name.as_ref()) {
                self.discovered_dynamic_wire_bytes = self
                    .discovered_dynamic_wire_bytes
                    .saturating_add(departed.wire_bytes);
            }
            self.cached_plan_key = None;
        }
        inserted
    }

    fn recompute_discovered_dynamic_wire_bytes(&mut self) {
        let mut total: u64 = 0;
        for name in &self.discovered_tools {
            if let Some(idx) = self.active_registry.find_index_by_str(name.as_ref()) {
                if let Some(tool) = self.active_registry.entries.get(idx)
                    && tool.descriptor().exposure.is_deferred()
                    && let Some(bytes) = self.active_registry.tool_wire_bytes_at(idx)
                {
                    total = total.saturating_add(u64::from(bytes));
                }
            } else if let Some(departed) = self.departed_schemas.get(name.as_ref()) {
                total = total.saturating_add(departed.wire_bytes);
            }
        }
        self.discovered_dynamic_wire_bytes = total;
    }

    /// O(1) 返回当前模型实际下发工具集（静态工具 + 仅已激活动态工具）的预计算字节规模（零遍历、零重算）。
    #[inline]
    #[must_use]
    pub fn active_tools_wire_bytes(&self, capability: NativeDeferredCapability) -> u64 {
        if let Some(key) = self.cached_plan_key
            && key.registry_revision == self.active_registry.revision
            && key.deferred_capability == capability
        {
            return self.cached_projected_wire_bytes;
        }
        match capability {
            NativeDeferredCapability::None | NativeDeferredCapability::ResponsesToolSearch => {
                self.active_registry.static_wire_bytes
            }
            NativeDeferredCapability::AnthropicDeferLoading => self
                .active_registry
                .static_wire_bytes
                .saturating_add(self.discovered_dynamic_wire_bytes),
        }
    }

    /// O(1) 计算当前模型实际下发工具集（静态 + 仅已激活动态工具）的预估 token 占用。
    #[inline]
    #[must_use]
    pub fn active_tools_estimated_tokens(
        &self,
        capability: NativeDeferredCapability,
        bytes_per_token: u64,
    ) -> u64 {
        let bpt = if bytes_per_token == 0 {
            BYTES_PER_TOKEN
        } else {
            bytes_per_token
        };
        self.active_tools_wire_bytes(capability) / bpt
    }

    /// 写入离场延迟工具 Schema 缓存，超限时淘汰最旧条目。
    pub fn record_departed_schema(&mut self, name: Arc<str>, schema: DepartedToolSchema) {
        if self.departed_schemas.len() >= MAX_DEPARTED_SCHEMAS
            && !self.departed_schemas.contains_key(name.as_ref())
        {
            let _evicted = self.departed_schemas.shift_remove_index(0);
        }
        let _prev = self.departed_schemas.insert(name, schema);
    }

    /// 显式派生独立会话态快照（供 Fork / 分支会话使用，不复制临时暂存缓冲）。
    #[must_use]
    pub fn fork_snapshot(&self) -> Self {
        Self {
            active_registry: Arc::clone(&self.active_registry),
            held_inline_tools: self.held_inline_tools.clone(),
            discovered_tools: self.discovered_tools.clone(),
            announced_fingerprints: self.announced_fingerprints.clone(),
            departed_schemas: self.departed_schemas.clone(),
            content_replacements: self.content_replacements.clone(),
            cached_plan_key: None,
            cached_slots: Vec::new(),
            cached_projected_wire_bytes: 0,
            discovered_dynamic_wire_bytes: self.discovered_dynamic_wire_bytes,
            search_index_cache: self
                .search_index_cache
                .as_ref()
                .map(|(rev, idx)| (*rev, Arc::clone(idx))),
        }
    }

    /// 计算 `discovered_tools` 的确定性顺序哈希（用于 `PlanCacheKey` 命中校验）。
    #[must_use]
    pub fn discovered_hash(&self) -> u64 {
        let mut h = 0xcbf2_9ce4_8422_2325_u64;
        for name in &self.discovered_tools {
            h ^= fnv1a_hash_str(name.as_ref());
            h = h.wrapping_mul(0x0000_0100_0000_01B3);
        }
        h
    }
}

/// 离场延迟工具的历史 Schema 留存条目（构造期一次性冻结 `wire_bytes`）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DepartedToolSchema {
    pub name: ToolName,
    pub description: Arc<str>,
    pub raw_schema_json: Arc<str>,
    /// 冻结的线缆字节规模（`name + description + raw_schema_json`），O(1) 读取。
    #[serde(default)]
    pub wire_bytes: u64,
}

impl DepartedToolSchema {
    #[must_use]
    pub fn new(name: ToolName, description: Arc<str>, raw_schema_json: Arc<str>) -> Self {
        let wire_bytes = (name.as_str().len() as u64)
            .saturating_add(description.len() as u64)
            .saturating_add(raw_schema_json.len() as u64);
        Self {
            name,
            description,
            raw_schema_json,
            wire_bytes,
        }
    }
}

/// 投影槽位缓存键（涵盖全部影响投影输出的维度，避免误命中）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct PlanCacheKey {
    pub registry_revision: u64,
    pub discovered_hash: u64,
    pub protocol: ApiProtocol,
    pub deferred_capability: NativeDeferredCapability,
    pub supports_strict_schema: bool,
    pub enable_use_tool: bool,
    pub cache_last_tool_ephemeral: bool,
}

/// 单 Turn 聚合预算三桶替换状态（`mustReapply` / `frozen` / `fresh`）。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ContentReplacementState {
    /// 已经历过预算结算的 `tool_call_id` 集合（已见过且未替换者永久冻结）。
    pub seen_ids: AHashSet<Arc<str>>,
    /// 已落盘/截断替换的 `tool_call_id -> 替换后完整预览文本`（后续 Turn 精确重放）。
    pub replacements: AHashMap<Arc<str>, Arc<str>>,
}

impl ContentReplacementState {
    /// 压缩后仅保留仍存在于压缩后上下文中的替换记录，避免状态无限增长。
    pub fn retain_present(&mut self, present_ids: &AHashSet<Arc<str>>) {
        self.seen_ids.retain(|id| present_ids.contains(id.as_ref()));
        self.replacements
            .retain(|id, _| present_ids.contains(id.as_ref()));
    }
}

/// 可插拔的超大工具输出落盘存储契约（直接借用 `&[u8]`，零中间拷贝）。
pub trait OutputSpillStore: Send + Sync + Debug {
    fn spill<'a>(
        &'a self,
        session_id: SessionId,
        tool_call_id: &'a ToolCallId,
        extension: &'static str,
        payload: &'a [u8],
    ) -> BoxFuture<'a, Result<Arc<str>, SpillError>>;
}

/// 面向 `aelita-agent-loop` 的顶层工具运行时 Trait（GAT 静态分发，零锁 `Send + Sync`）。
pub trait ToolRuntime: Send + Sync {
    type Defs<'a>: ToolDefSource + 'a
    where
        Self: 'a;

    type Executor<'a>: TurnToolExecutor + 'a
    where
        Self: 'a;

    /// 1. 转为 LLM 请求数据：按模型能力与会话态零拷贝借用投影视图与 Delta 注入。
    fn plan_turn<'a>(
        &'a self,
        model: &ToolModelProfile,
        context: &Context,
        state: &'a mut ToolSessionState,
    ) -> TurnToolPlan<'a, Self::Defs<'a>>;

    /// 2. 创建单 Turn 独占的流式工具执行器（栈上返回，零 Box 堆装箱）。
    fn begin_turn<'a>(
        &'a self,
        turn_ctx: TurnExecContext,
        state: &'a mut ToolSessionState,
    ) -> Self::Executor<'a>;

    /// 3. 上下文压缩完成回调：保留已激活动态工具并生成压缩后需重注的系统提醒。
    fn on_compacted(
        &self,
        context: &Context,
        state: &mut ToolSessionState,
    ) -> SmallVec<[UserItem; 2]>;
}

/// 面向 `aelita-agent-loop` 的单 Turn 流式执行 Trait（`Pin<&mut Self>` 拉式状态机，零每帧 `BoxFuture`）。
pub trait TurnToolExecutor: Send {
    /// 流式解析完一个完整 `ToolUse` 立即提交；符合条件时内部立刻并发预跑。
    fn push_call(&mut self, call: ToolUse);

    /// 模型响应流正常闭合，放行独占屏障与流中挂起的人工审批。
    fn finish_stream(&mut self);

    /// 拉式驱动内部状态机产出下一条结算结果；全部排空返回 `Poll::Ready(None)`。
    fn poll_next_outcome(
        self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
    ) -> Poll<Option<ToolBatchOutcome>>;

    /// 模型响应流异常断开（`StreamBroken`）：取消并排空所有流式预跑任务，不误杀外层 `turn_token`。
    fn poll_discard_stream(self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<()>;

    /// 全部 `ToolResultItem` 写入 Context 后取回伴生消息。
    fn take_batch_tail(&mut self) -> TurnBatchTail;
}

/// 栈上组合的 `next_outcome` Future（零堆分配）。
pub struct NextOutcomeFuture<'a, E: TurnToolExecutor + ?Sized> {
    executor: Pin<&'a mut E>,
}

impl<E: TurnToolExecutor + ?Sized> Future for NextOutcomeFuture<'_, E> {
    type Output = Option<ToolBatchOutcome>;

    #[inline]
    fn poll(mut self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<Self::Output> {
        self.executor.as_mut().poll_next_outcome(cx)
    }
}

/// 栈上组合的 `discard_stream` Future（零堆分配）。
pub struct DiscardStreamFuture<'a, E: TurnToolExecutor + ?Sized> {
    executor: Pin<&'a mut E>,
}

impl<E: TurnToolExecutor + ?Sized> Future for DiscardStreamFuture<'_, E> {
    type Output = ();

    #[inline]
    fn poll(mut self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<Self::Output> {
        self.executor.as_mut().poll_discard_stream(cx)
    }
}

/// `TurnToolExecutor` 的零分配异步扩展方法。
pub trait TurnToolExecutorExt: TurnToolExecutor {
    #[inline]
    fn next_outcome(self: Pin<&mut Self>) -> NextOutcomeFuture<'_, Self> {
        NextOutcomeFuture { executor: self }
    }

    #[inline]
    fn discard_stream(self: Pin<&mut Self>) -> DiscardStreamFuture<'_, Self> {
        DiscardStreamFuture { executor: self }
    }
}

impl<E: TurnToolExecutor + ?Sized> TurnToolExecutorExt for E {}
