//! `DefaultToolRuntime`：实现 `aelita_tools::ToolRuntime`（GAT 零装箱门面，串联注册表、ToolSearch 与零锁执行器）。

use std::any::Any;
use std::fmt::{self, Debug, Formatter};
use std::sync::Arc;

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

use crate::executor::{DefaultTurnToolExecutor, ToolExecutorConfig};
use crate::hooks::{NoopToolHooks, ToolHookChain};
use crate::permission::{AllowAllPermissionGate, ToolPermissionGate};

/// Aelita 默认高性能零锁工具运行时（可整体替换，对 `AgentLoop` 完全透明）。
pub struct DefaultToolRuntime<H = NoopToolHooks, P = AllowAllPermissionGate>
where
    H: ToolHookChain,
    P: ToolPermissionGate,
{
    pub executor_config: ToolExecutorConfig,
    pub projection_config: ToolProjectionConfig,
    pub tool_choice: Option<ToolChoice>,
    pub parallel_tool_calls: Option<bool>,
    pub hooks: H,
    pub permission: P,
    pub spill_store: Option<Arc<dyn OutputSpillStore>>,
}

impl Default for DefaultToolRuntime<NoopToolHooks, AllowAllPermissionGate> {
    fn default() -> Self {
        Self::new(NoopToolHooks, AllowAllPermissionGate)
    }
}

impl<H: ToolHookChain, P: ToolPermissionGate> Debug for DefaultToolRuntime<H, P> {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_struct("DefaultToolRuntime")
            .field("executor_config", &self.executor_config)
            .field("projection_config", &self.projection_config)
            .field("hooks", &self.hooks)
            .field("permission", &self.permission)
            .field("has_spill_store", &self.spill_store.is_some())
            .finish()
    }
}

impl<H: ToolHookChain, P: ToolPermissionGate> DefaultToolRuntime<H, P> {
    #[must_use]
    pub fn new(hooks: H, permission: P) -> Self {
        Self {
            executor_config: ToolExecutorConfig::default(),
            projection_config: ToolProjectionConfig::default(),
            tool_choice: None,
            parallel_tool_calls: None,
            hooks,
            permission,
            spill_store: None,
        }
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

    /// 零锁复用或按 `registry.revision` 重建 `Arc<ArenaBm25SearchIndex>`。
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

impl<H: ToolHookChain, P: ToolPermissionGate> ToolRuntime for DefaultToolRuntime<H, P> {
    type Defs<'a>
        = ProjectedToolDefs<'a>
    where
        Self: 'a;

    type Executor<'a>
        = DefaultTurnToolExecutor<'a, H, P>
    where
        Self: 'a;

    fn plan_turn<'a>(
        &'a self,
        model: &ToolModelProfile,
        _context: &Context,
        state: &'a mut ToolSessionState,
    ) -> TurnToolPlan<'a, Self::Defs<'a>> {
        let (defs, pre_turn_injections) =
            project_turn_tools(model, state, &self.projection_config);
        let custom_tools = (defs.tool_len() > 0).then_some(defs);

        TurnToolPlan {
            custom_tools,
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

        // 若存在延迟工具且调用方未预注入 `ToolSearchService`，保留原服务并浅克隆补齐。
        if registry.has_deferred_tools() && turn_ctx.services.find::<ToolSearchService>().is_none()
        {
            let index = Self::ensure_search_index(state);
            let mut search_svc = ToolSearchService::new(Arc::clone(&registry), index);
            search_svc.max_returned_schema_bytes = self.projection_config.max_returned_schema_bytes;
            turn_ctx.services = Arc::new(turn_ctx.services.with_added(Arc::new(search_svc)));
        }

        DefaultTurnToolExecutor::new(
            self.executor_config,
            turn_ctx,
            registry,
            &self.hooks,
            &self.permission,
            self.spill_store.as_deref(),
            state,
        )
    }

    fn on_compacted(
        &self,
        context: &Context,
        state: &mut ToolSessionState,
    ) -> SmallVec<[UserItem; 2]> {
        // 清理已不在压缩后窗口内的 ContentReplacementState 记录。
        let mut present = AHashSet::new();
        for item in context.conversations() {
            if let ConversationItem::ToolResult(tr) = item {
                let _ins = present.insert(Arc::<str>::from(tr.tool_call_id.as_str()));
            }
        }
        state.content_replacements.retain_present(&present);

        let registry = Arc::clone(&state.active_registry);
        let include_use = self.projection_config.deferred_mode_override
            != Some(NativeDeferredCapability::AnthropicDeferLoading)
            && self.projection_config.enable_use_tool;
        on_compacted_tools(&registry, state, include_use)
    }
}
