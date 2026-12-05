//! 面向 `aelita-agent-loop` 的极简零装箱 Trait 边界与单所有权无锁会话态。

use crate::context::ServiceMap;
use crate::error::SpillError;
use crate::registry::{
    NamespaceFingerprint, ProjectedToolSlot, ToolRegistry, effective_bpt, fnv1a_hash_str,
};
use aelita_events::Observation;
use aelita_protocol_serialization::{
    ApiProtocol, ConfigError, HostedTool, ToolChoice, ToolDefSource, ToolsConfig,
};
use aelita_types::basic_types::ToolUse;
use aelita_types::context::{Context, ToolResultItem, UserItem};
use aelita_types::id::{ModelId, SessionId, ToolCallId, ToolName, TurnIndex};
use ahash::{AHashMap, AHashSet};
use futures::future::BoxFuture;
use indexmap::{IndexMap, IndexSet};
use serde::{Deserialize, Serialize};
use smallvec::SmallVec;
use std::any::Any;
use std::fmt::{self, Debug, Formatter};
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context as TaskContext, Poll};
use tokio_util::sync::CancellationToken;

pub const MAX_DEPARTED_SCHEMAS: usize = 5_000;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NativeDeferredCapability {
    #[default]
    None,
    AnthropicDeferLoading,
    ResponsesToolSearch,
}

#[derive(Debug, PartialEq, Eq)]
pub struct ToolModelProfile {
    pub protocol: ApiProtocol,
    pub model_id: ModelId,
    pub context_window: u64,
    pub supports_vision: bool,
    pub supports_strict_schema: bool,
    pub deferred_capability: NativeDeferredCapability,
}

#[derive(Debug)]
pub struct TurnToolPlan<'a, D: ToolDefSource + 'a> {
    pub custom_tools: Option<D>,
    pub hosted_tools: &'a [HostedTool<'a>],
    pub choice: Option<ToolChoice>,
    pub parallel_tool_calls: Option<bool>,
    pub pre_turn_injections: SmallVec<[UserItem; 2]>,
}
impl<'a, D: ToolDefSource + 'a> TurnToolPlan<'a, D> {
    pub fn as_tools_config(&self) -> Result<Option<ToolsConfig<'_>>, ConfigError> {
        let custom = self.custom_tools.as_ref().map(|d| d as &dyn ToolDefSource);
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

#[derive(Debug)]
pub struct DeferredToolOutcome {
    pub ordinal: u32,
    pub tool_call: ToolUse,
    pub placeholder: ToolResultItem,
}

#[derive(Debug)]
pub enum ToolBatchOutcome {
    Result {
        ordinal: u32,
        status: ToolResultStatus,
        item: ToolResultItem,
    },
    Deferred(Box<DeferredToolOutcome>),
}

#[derive(Debug, Default)]
pub struct TurnBatchTail {
    pub followup_items: SmallVec<[UserItem; 2]>,
    pub stop_turn: bool,
}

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

#[derive(Debug)]
pub struct ToolSessionState {
    pub active_registry: Arc<ToolRegistry>,
    pub held_inline_tools: Option<AHashSet<Arc<str>>>,
    pub discovered_tools: IndexSet<Arc<str>>,
    pub announced_fingerprints: AHashMap<Arc<str>, NamespaceFingerprint>,
    pub departed_schemas: IndexMap<Arc<str>, DepartedToolSchema>,
    pub content_replacements: ContentReplacementState,
    pub cached_plan_key: Option<PlanCacheKey>,
    pub cached_slots: Vec<ProjectedToolSlot>,
    pub cached_projected_wire_bytes: u64,
    pub discovered_dynamic_wire_bytes: u64,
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

    pub fn swap_registry(&mut self, next: Arc<ToolRegistry>) {
        self.active_registry = next;
        self.cached_plan_key = None;
        self.cached_projected_wire_bytes = 0;
        self.search_index_cache = None;
        self.discovered_dynamic_wire_bytes = self.discovered_tools.iter().fold(0u64, |acc, n| {
            acc.saturating_add(self.deferred_wire_bytes(n.as_ref()))
        });
    }

    pub fn mark_discovered(&mut self, tool_name: Arc<str>) -> bool {
        let canonical = self
            .active_registry
            .find_by_str(tool_name.as_ref())
            .map_or(tool_name, |t| Arc::clone(t.descriptor().name.as_ref()));
        let bytes = self.deferred_wire_bytes(canonical.as_ref());
        if !self.discovered_tools.insert(canonical) {
            return false;
        }
        self.discovered_dynamic_wire_bytes =
            self.discovered_dynamic_wire_bytes.saturating_add(bytes);
        self.cached_plan_key = None;
        true
    }

    fn deferred_wire_bytes(&self, name: &str) -> u64 {
        if let Some(idx) = self.active_registry.find_index_by_str(name) {
            return self
                .active_registry
                .entries
                .get(idx)
                .filter(|t| t.descriptor().exposure.is_deferred())
                .and_then(|_| self.active_registry.tool_wire_bytes_at(idx))
                .map_or(0, u64::from);
        }
        self.departed_schemas.get(name).map_or(0, |d| d.wire_bytes)
    }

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

    #[inline]
    #[must_use]
    pub fn active_tools_estimated_tokens(
        &self,
        capability: NativeDeferredCapability,
        bpt: u64,
    ) -> u64 {
        self.active_tools_wire_bytes(capability) / effective_bpt(bpt)
    }

    pub fn record_departed_schema(&mut self, name: Arc<str>, schema: DepartedToolSchema) {
        if self.departed_schemas.len() >= MAX_DEPARTED_SCHEMAS
            && !self.departed_schemas.contains_key(name.as_ref())
        {
            let _evicted = self.departed_schemas.shift_remove_index(0);
        }
        let _prev = self.departed_schemas.insert(name, schema);
        self.cached_plan_key = None;
    }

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
                .map(|(r, i)| (*r, Arc::clone(i))),
        }
    }

    #[must_use]
    pub fn discovered_hash(&self) -> u64 {
        self.discovered_tools
            .iter()
            .fold(0xcbf2_9ce4_8422_2325_u64, |h, name| {
                (h ^ fnv1a_hash_str(name.as_ref())).wrapping_mul(0x0000_0100_0000_01B3)
            })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DepartedToolSchema {
    pub name: ToolName,
    pub description: Arc<str>,
    pub raw_schema_json: Arc<str>,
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

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ContentReplacementState {
    pub seen_ids: AHashSet<Arc<str>>,
    pub replacements: AHashMap<Arc<str>, Arc<str>>,
}
impl ContentReplacementState {
    pub fn retain_present(&mut self, present_ids: &AHashSet<Arc<str>>) {
        self.seen_ids.retain(|id| present_ids.contains(id.as_ref()));
        self.replacements
            .retain(|id, _| present_ids.contains(id.as_ref()));
    }
}

pub trait OutputSpillStore: Send + Sync + Debug {
    fn spill<'a>(
        &'a self,
        session_id: SessionId,
        tool_call_id: &'a ToolCallId,
        extension: &'static str,
        payload: &'a [u8],
    ) -> BoxFuture<'a, Result<Arc<str>, SpillError>>;
}

pub trait ToolRuntime: Send + Sync {
    type Defs<'a>: ToolDefSource + 'a
    where
        Self: 'a;
    type Executor<'a>: TurnToolExecutor + 'a
    where
        Self: 'a;
    fn plan_turn<'a>(
        &'a self,
        model: &ToolModelProfile,
        context: &Context,
        state: &'a mut ToolSessionState,
    ) -> TurnToolPlan<'a, Self::Defs<'a>>;
    fn begin_turn<'a>(
        &'a self,
        turn_ctx: TurnExecContext,
        state: &'a mut ToolSessionState,
    ) -> Self::Executor<'a>;
    fn on_compacted(
        &self,
        context: &Context,
        state: &mut ToolSessionState,
    ) -> SmallVec<[UserItem; 2]>;
}

pub trait TurnToolExecutor: Send {
    fn push_call(&mut self, call: ToolUse);
    fn finish_stream(&mut self);
    fn poll_next_outcome(
        self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
    ) -> Poll<Option<ToolBatchOutcome>>;
    fn poll_discard_stream(self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<()>;
    fn take_batch_tail(&mut self) -> TurnBatchTail;
}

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
