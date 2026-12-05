//! `DefaultToolRuntime`：实现 `aelita_tools::ToolRuntime`（GAT 零装箱门面）。

use crate::executor::{DefaultTurnToolExecutor, ToolExecutorConfig};
use aelita_protocol_serialization::{HostedTool, ToolChoice, ToolDefSource};
use aelita_tool_search::{
    ArenaBm25SearchIndex, ToolProjectionConfig, ToolSearchService, on_compacted_tools,
    project_turn_tools,
};
use aelita_tools::{
    NativeDeferredCapability, OutputSpillStore, ProjectedToolDefs, ToolModelProfile, ToolRuntime,
    ToolSessionState, TurnExecContext, TurnToolPlan,
};
use aelita_types::context::{Context, ConversationItem, UserItem};
use ahash::AHashSet;
use smallvec::SmallVec;
use std::any::Any;
use std::fmt::{self, Debug, Formatter};
use std::sync::Arc;

#[derive(Default)]
pub struct DefaultToolRuntime {
    pub executor_config: ToolExecutorConfig,
    pub projection_config: ToolProjectionConfig,
    pub tool_choice: Option<ToolChoice>,
    pub parallel_tool_calls: Option<bool>,
    pub spill_store: Option<Arc<dyn OutputSpillStore>>,
}
impl Debug for DefaultToolRuntime {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_struct("DefaultToolRuntime")
            .field("executor_config", &self.executor_config)
            .field("projection_config", &self.projection_config)
            .field("has_spill_store", &self.spill_store.is_some())
            .finish()
    }
}
impl DefaultToolRuntime {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
    #[must_use]
    pub const fn with_executor_config(mut self, cfg: ToolExecutorConfig) -> Self {
        self.executor_config = cfg;
        self
    }
    #[must_use]
    pub const fn with_projection_config(mut self, cfg: ToolProjectionConfig) -> Self {
        self.projection_config = cfg;
        self
    }
    #[must_use]
    pub fn with_spill_store(mut self, store: Arc<dyn OutputSpillStore>) -> Self {
        self.spill_store = Some(store);
        self
    }

    fn ensure_search_index(state: &mut ToolSessionState) -> Arc<ArenaBm25SearchIndex> {
        let rev = state.active_registry.revision;
        if let Some((cached_rev, ref cached_any)) = state.search_index_cache
            && cached_rev == rev
            && let Ok(index) = Arc::clone(cached_any).downcast::<ArenaBm25SearchIndex>()
        {
            return index;
        }
        let index = Arc::new(ArenaBm25SearchIndex::build(&state.active_registry));
        state.search_index_cache = Some((rev, Arc::clone(&index) as Arc<dyn Any + Send + Sync>));
        index
    }
}

impl ToolRuntime for DefaultToolRuntime {
    type Defs<'a>
        = ProjectedToolDefs<'a>
    where
        Self: 'a;
    type Executor<'a>
        = DefaultTurnToolExecutor<'a>
    where
        Self: 'a;

    fn plan_turn<'a>(
        &'a self,
        model: &ToolModelProfile,
        _context: &Context,
        state: &'a mut ToolSessionState,
    ) -> TurnToolPlan<'a, Self::Defs<'a>> {
        let (defs, pre_turn_injections) = project_turn_tools(model, state, &self.projection_config);
        TurnToolPlan {
            custom_tools: (defs.tool_len() > 0).then_some(defs),
            hosted_tools: &[] as &[HostedTool<'a>],
            choice: self.tool_choice.clone(),
            parallel_tool_calls: self.parallel_tool_calls,
            pre_turn_injections,
        }
    }

    fn begin_turn<'a>(
        &'a self,
        mut turn_ctx: TurnExecContext,
        state: &'a mut ToolSessionState,
    ) -> Self::Executor<'a> {
        let registry = Arc::clone(&state.active_registry);
        if registry.has_deferred_tools() && turn_ctx.services.find::<ToolSearchService>().is_none()
        {
            let mut svc =
                ToolSearchService::new(Arc::clone(&registry), Self::ensure_search_index(state));
            svc.max_returned_schema_bytes = self.projection_config.max_returned_schema_bytes;
            turn_ctx.services = Arc::new(turn_ctx.services.with_added(Arc::new(svc)));
        }
        DefaultTurnToolExecutor::new(
            self.executor_config,
            turn_ctx,
            registry,
            self.spill_store.as_ref().map(Arc::clone),
            state,
        )
    }

    fn on_compacted(
        &self,
        context: &Context,
        state: &mut ToolSessionState,
    ) -> SmallVec<[UserItem; 2]> {
        if !state.content_replacements.seen_ids.is_empty()
            || !state.content_replacements.replacements.is_empty()
        {
            let present: AHashSet<Arc<str>> = context
                .conversations()
                .iter()
                .filter_map(|item| match item {
                    ConversationItem::ToolResult(tr) => Some(Arc::clone(tr.tool_call_id.as_ref())),
                    _ => None,
                })
                .collect();
            state.content_replacements.retain_present(&present);
        }
        let registry = Arc::clone(&state.active_registry);
        let mode = self
            .projection_config
            .deferred_mode_override
            .or_else(|| state.cached_plan_key.map(|k| k.deferred_capability))
            .unwrap_or(NativeDeferredCapability::None);
        on_compacted_tools(
            &registry,
            state,
            mode == NativeDeferredCapability::None && self.projection_config.enable_use_tool,
        )
    }
}
