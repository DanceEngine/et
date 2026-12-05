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

pub const DEFAULT_MAX_SEARCH_SCHEMA_BYTES: usize = 32_768;

#[derive(Debug, Clone, Copy)]
pub struct ToolProjectionConfig {
    pub deferred_mode_override: Option<NativeDeferredCapability>,
    pub enable_use_tool: bool,
    pub cache_last_tool_ephemeral: bool,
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
pub fn project_turn_tools<'a>(
    model: &ToolModelProfile,
    state: &'a mut ToolSessionState,
    cfg: &ToolProjectionConfig,
) -> (ProjectedToolDefs<'a>, SmallVec<[UserItem; 2]>) {
    let mode = cfg
        .deferred_mode_override
        .unwrap_or(model.deferred_capability);
    let cache_key = PlanCacheKey {
        registry_revision: state.active_registry.revision,
        discovered_hash: state.discovered_hash(),
        protocol: model.protocol,
        deferred_capability: mode,
        supports_strict_schema: model.supports_strict_schema,
        enable_use_tool: cfg.enable_use_tool,
        cache_last_tool_ephemeral: cfg.cache_last_tool_ephemeral,
    };
    let mut injections: SmallVec<[UserItem; 2]> = SmallVec::new();
    let has_deferred = state.active_registry.has_deferred_tools();
    if state.cached_plan_key != Some(cache_key) {
        rebuild_projected_slots(state, mode, model.supports_strict_schema, cfg, has_deferred);
        state.cached_plan_key = Some(cache_key);
    }
    if has_deferred || !state.announced_fingerprints.is_empty() {
        let (include_use, force_full) = (
            mode == NativeDeferredCapability::None && cfg.enable_use_tool,
            state.announced_fingerprints.is_empty(),
        );
        if let Some(delta) = build_deferred_catalog_delta(
            &state.active_registry,
            &mut state.announced_fingerprints,
            include_use,
            force_full,
        ) {
            injections.push(delta);
        }
    }
    (
        ProjectedToolDefs::new(
            &state.active_registry,
            Some(&state.departed_schemas),
            &state.cached_slots,
        ),
        injections,
    )
}

fn rebuild_projected_slots(
    state: &mut ToolSessionState,
    mode: NativeDeferredCapability,
    supports_strict: bool,
    cfg: &ToolProjectionConfig,
    has_deferred: bool,
) {
    let registry = Arc::clone(&state.active_registry);
    state.cached_slots.clear();
    let (mut wire_bytes, is_anthropic) = (
        0u64,
        mode == NativeDeferredCapability::AnthropicDeferLoading,
    );

    if is_anthropic {
        if state.held_inline_tools.is_none() {
            let held: AHashSet<Arc<str>> = registry
                .entries
                .iter()
                .map(|t| t.descriptor())
                .filter(|d| d.exposure.is_direct())
                .map(|d| Arc::clone(d.name.as_ref()))
                .collect();
            state.held_inline_tools = Some(held);
        }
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
                        Arc::from(raw),
                    ),
                ));
            }
        }
        for (name, departed) in to_record {
            state.record_departed_schema(name, departed);
        }
    }

    let mut push_slot =
        |slots: &mut Vec<ProjectedToolSlot>, slot: ProjectedToolSlot, bytes: u64| {
            slots.push(slot);
            wire_bytes = wire_bytes.saturating_add(bytes);
        };
    let mut deferred_slots: SmallVec<[(ProjectedToolSlot, u64); 8]> = SmallVec::new();

    for (raw_idx, tool) in registry.entries.iter().enumerate() {
        let Ok(entry_index) = u32::try_from(raw_idx) else {
            continue;
        };
        let desc = tool.descriptor();
        if desc.exposure.is_hidden() || (!has_deferred && desc.kind.is_meta()) {
            continue;
        }
        if desc.kind == ToolKind::MetaInvoke
            && (mode != NativeDeferredCapability::None || !cfg.enable_use_tool)
        {
            continue;
        }
        let (strict, bytes) = (
            desc.strict_schema && supports_strict,
            registry.tool_wire_bytes_at(raw_idx).map_or(0, u64::from),
        );
        if !is_anthropic {
            if desc.exposure.is_direct() {
                push_slot(
                    &mut state.cached_slots,
                    ProjectedToolSlot::from_registry(entry_index, strict, None),
                    bytes,
                );
            }
        } else if state
            .held_inline_tools
            .as_ref()
            .is_some_and(|h| h.contains(desc.name.as_str()))
        {
            push_slot(
                &mut state.cached_slots,
                ProjectedToolSlot::from_registry(entry_index, strict, None),
                bytes,
            );
        } else if desc.exposure.is_direct() || state.discovered_tools.contains(desc.name.as_str()) {
            deferred_slots.push((
                ProjectedToolSlot::from_registry(entry_index, strict, Some(true)),
                bytes,
            ));
        }
    }
    for (slot, bytes) in deferred_slots {
        push_slot(&mut state.cached_slots, slot, bytes);
    }
    if is_anthropic {
        for name in &state.discovered_tools {
            if registry.find_index_by_str(name.as_ref()).is_none()
                && let Some((dep_idx, _, departed)) = state.departed_schemas.get_full(name.as_ref())
                && let Ok(dep_u32) = u32::try_from(dep_idx)
            {
                push_slot(
                    &mut state.cached_slots,
                    ProjectedToolSlot::from_departed(dep_u32),
                    departed.wire_bytes,
                );
            }
        }
    }
    state.cached_projected_wire_bytes = wire_bytes;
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
