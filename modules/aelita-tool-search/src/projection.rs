//! 三模式自适应延迟工具投影、首轮内联锁存、槽位缓存（热路径 0 堆分配）与压缩重注。

use std::sync::Arc;

use aelita_tools::{
    DepartedToolSchema, NativeDeferredCapability, PlanCacheKey, ProjectedToolDefs,
    ProjectedToolSlot, ToolKind, ToolModelProfile, ToolRegistry, ToolSessionState,
};
use aelita_types::context::UserItem;
use ahash::AHashSet;
use smallvec::SmallVec;

use crate::delta::build_deferred_catalog_delta;

/// 默认单次 `tool_search` 返回的 Schema 总字节预算（32 KiB）。
pub const DEFAULT_MAX_SEARCH_SCHEMA_BYTES: usize = 32_768;

/// 动态工具投影配置。
#[derive(Debug, Clone, Copy)]
pub struct ToolProjectionConfig {
    /// 强制覆写延迟投影模式（`None` 时按 `ToolModelProfile::deferred_capability` 自动选型）。
    pub deferred_mode_override: Option<NativeDeferredCapability>,
    /// `UniversalMetaTools` 模式下是否暴露 `use_tool` 代理元工具。
    pub enable_use_tool: bool,
    /// 是否在最后一个顶层工具上打 Anthropic ephemeral 缓存断点。
    pub cache_last_tool_ephemeral: bool,
    /// 单次 `tool_search` 允许返回的 Schema 总字节上限。
    pub max_returned_schema_bytes: usize,
}

impl Default for ToolProjectionConfig {
    fn default() -> Self {
        Self {
            deferred_mode_override: None,
            enable_use_tool: true,
            cache_last_tool_ephemeral: false,
            max_returned_schema_bytes: DEFAULT_MAX_SEARCH_SCHEMA_BYTES,
        }
    }
}

/// 零分配投影当前 Turn 可见工具定义与增量 `<system-reminder>` Delta。
///
/// 当 `(registry.revision, discovered_hash, protocol, deferred_mode)` 未变化且无新命名空间 Delta 时，
/// 直接借用 `state.cached_slots`，实现 **0 次堆分配**。
pub fn project_turn_tools<'a>(
    model: &ToolModelProfile,
    state: &'a mut ToolSessionState,
    cfg: &ToolProjectionConfig,
) -> (ProjectedToolDefs<'a>, SmallVec<[UserItem; 2]>) {
    let effective_mode = cfg
        .deferred_mode_override
        .unwrap_or(model.deferred_capability);
    let registry_rev = state.active_registry.revision;
    let discovered_hash = state.discovered_hash();
    let cache_key = PlanCacheKey {
        registry_revision: registry_rev,
        discovered_hash,
        protocol: model.protocol,
        deferred_capability: effective_mode,
        supports_strict_schema: model.supports_strict_schema,
        enable_use_tool: cfg.enable_use_tool,
        cache_last_tool_ephemeral: cfg.cache_last_tool_ephemeral,
    };

    let mut injections: SmallVec<[UserItem; 2]> = SmallVec::new();
    let has_deferred = state.active_registry.has_deferred_tools();

    // 1. 仅当注册表、发现态或影响投影的开关变化时重建槽位切片（缓存命中时完全跳过，0 分配）。
    if state.cached_plan_key != Some(cache_key) {
        rebuild_projected_slots(
            state,
            effective_mode,
            model.supports_strict_schema,
            cfg,
            has_deferred,
        );
        state.cached_plan_key = Some(cache_key);
    }

    // 2. 命名空间 Delta 检查（包含延迟工具全部下线时的移除通告；无变化时 0 分配）。
    if has_deferred || !state.announced_fingerprints.is_empty() {
        let include_use_hint =
            effective_mode == NativeDeferredCapability::None && cfg.enable_use_tool;
        let force_full = state.announced_fingerprints.is_empty();
        if let Some(delta_item) = build_deferred_catalog_delta(
            &state.active_registry,
            &mut state.announced_fingerprints,
            include_use_hint,
            force_full,
        ) {
            injections.push(delta_item);
        }
    }

    let defs = ProjectedToolDefs::new(
        &state.active_registry,
        Some(&state.departed_schemas),
        &state.cached_slots,
    );
    (defs, injections)
}

fn rebuild_projected_slots(
    state: &mut ToolSessionState,
    mode: NativeDeferredCapability,
    supports_strict_schema: bool,
    cfg: &ToolProjectionConfig,
    has_deferred: bool,
) {
    let registry = Arc::clone(&state.active_registry);
    state.cached_slots.clear();
    let mut projected_wire_bytes: u64 = 0;

    // Anthropic 原生延迟模式：首轮锁存初始内联集合，晚到达工具强制走延迟路径保 KV Cache。
    if mode == NativeDeferredCapability::AnthropicDeferLoading
        && state.held_inline_tools.is_none()
    {
        let mut held = AHashSet::new();
        for tool in &registry.entries {
            let desc = tool.descriptor();
            if desc.exposure.is_direct() {
                let _ins = held.insert(Arc::clone(desc.name.as_ref()));
            }
        }
        state.held_inline_tools = Some(held);
    }

    // 记录仍在线且已被发现的延迟工具 Schema 到离场缓存，供其将来断连后原地回填。
    if mode == NativeDeferredCapability::AnthropicDeferLoading {
        let mut to_record: SmallVec<[(Arc<str>, DepartedToolSchema); 4]> = SmallVec::new();
        for name in &state.discovered_tools {
            if !state.departed_schemas.contains_key(name.as_ref())
                && let Some(idx) = registry.find_index_by_str(name.as_ref())
                && let Some(tool) = registry.entries.get(idx)
            {
                let desc = tool.descriptor();
                let raw = registry
                    .raw_schema_at(idx)
                    .unwrap_or_else(|| tool.raw_schema_json());
                to_record.push((
                    Arc::clone(name),
                    DepartedToolSchema::new(
                        desc.name.clone(),
                        Arc::clone(&desc.description),
                        Arc::<str>::from(raw),
                    ),
                ));
            }
        }
        for (name, departed) in to_record {
            state.record_departed_schema(name, departed);
        }
    }

    for (raw_idx, tool) in registry.entries.iter().enumerate() {
        let Ok(entry_index) = u32::try_from(raw_idx) else {
            continue;
        };
        let desc = tool.descriptor();
        if desc.exposure.is_hidden() {
            continue;
        }

        // 若当前没有任何延迟工具，省略元检索/元调用工具减少噪声。
        if !has_deferred && desc.kind.is_meta() {
            continue;
        }
        if desc.kind == ToolKind::MetaInvoke
            && (mode != NativeDeferredCapability::None || !cfg.enable_use_tool)
        {
            continue;
        }

        let strict = desc.strict_schema && supports_strict_schema;

        let entry_bytes = match registry.tool_wire_bytes_at(raw_idx) {
            Some(bytes) => u64::from(bytes),
            None => 0,
        };

        match mode {
            NativeDeferredCapability::None | NativeDeferredCapability::ResponsesToolSearch => {
                // 延迟工具永不进入顶层 tools[]，前缀 100% 字节级稳定。
                if desc.exposure.is_direct() {
                    state
                        .cached_slots
                        .push(ProjectedToolSlot::from_registry(entry_index, strict, None));
                    projected_wire_bytes = projected_wire_bytes.saturating_add(entry_bytes);
                }
            }
            NativeDeferredCapability::AnthropicDeferLoading => {
                let is_held_inline = state
                    .held_inline_tools
                    .as_ref()
                    .is_some_and(|held| held.contains(desc.name.as_str()));
                if is_held_inline {
                    state
                        .cached_slots
                        .push(ProjectedToolSlot::from_registry(entry_index, strict, None));
                    projected_wire_bytes = projected_wire_bytes.saturating_add(entry_bytes);
                } else if state.discovered_tools.contains(desc.name.as_str()) {
                    // 已发现的延迟工具（含晚到达工具）以 `defer_loading: true` 附带发送。
                    state.cached_slots.push(ProjectedToolSlot::from_registry(
                        entry_index,
                        strict,
                        Some(true),
                    ));
                    projected_wire_bytes = projected_wire_bytes.saturating_add(entry_bytes);
                }
            }
        }
    }

    // Anthropic 原生延迟模式：历史已发现但已从在线注册表离场的工具，通过离场缓存零分配补齐 `defer_loading: true` 定义，防 `tool_reference` 报错。
    if mode == NativeDeferredCapability::AnthropicDeferLoading {
        for name in &state.discovered_tools {
            if registry.find_index_by_str(name.as_ref()).is_none()
                && let Some((dep_idx, _, departed)) = state.departed_schemas.get_full(name.as_ref())
                && let Ok(dep_u32) = u32::try_from(dep_idx)
            {
                state
                    .cached_slots
                    .push(ProjectedToolSlot::from_departed(dep_u32));
                projected_wire_bytes =
                    projected_wire_bytes.saturating_add(departed.wire_bytes);
            }
        }
    }

    state.cached_projected_wire_bytes = projected_wire_bytes;

    if cfg.cache_last_tool_ephemeral
        && let Some(last) = state.cached_slots.last_mut()
    {
        last.cache_control_ephemeral = true;
    }
}

/// 压缩完成后重注延迟工具目录，同时保留 `discovered_tools` 集合。
pub fn on_compacted_tools(
    registry: &ToolRegistry,
    state: &mut ToolSessionState,
    include_use_tool_hint: bool,
) -> SmallVec<[UserItem; 2]> {
    let mut out = SmallVec::new();
    state.announced_fingerprints.clear();
    if registry.has_deferred_tools()
        && let Some(item) = build_deferred_catalog_delta(
            registry,
            &mut state.announced_fingerprints,
            include_use_tool_hint,
            true,
        )
    {
        out.push(item);
    }
    out
}
