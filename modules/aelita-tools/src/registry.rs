//! 零锁不可变工具注册表、分段稳定排序、连续 `schema_arena` 与零拷贝 `ToolDefSource` 投影。

use crate::descriptor::{ToolDescriptor, ToolSource};
use crate::error::ToolRegistryError;
use crate::runtime::DepartedToolSchema;
use crate::schema::SchemaPrepareConfig;
use crate::tool::{DynTool, TypedTool, TypedToolAdapter};
use aelita_protocol_serialization::{CacheControl, ToolDefSource, ToolDefinition};
use aelita_token_estimation::BYTES_PER_TOKEN;
use aelita_types::id::{ToolAlias, ToolName};
use ahash::{AHashMap, AHashSet};
use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use smallvec::SmallVec;
use std::sync::{Arc, LazyLock};

static EPHEMERAL_CACHE: LazyLock<CacheControl> = LazyLock::new(CacheControl::ephemeral);
const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
const FNV_PRIME: u64 = 0x0000_0100_0000_01B3;

#[inline]
fn fnv1a_update(mut hash: u64, bytes: &[u8]) -> u64 {
    for &b in bytes {
        hash = (hash ^ u64::from(b)).wrapping_mul(FNV_PRIME);
    }
    hash
}
#[must_use]
pub fn fnv1a_hash_bytes(bytes: &[u8]) -> u64 {
    fnv1a_update(FNV_OFFSET, bytes)
}
#[must_use]
pub fn fnv1a_hash_str(s: &str) -> u64 {
    fnv1a_hash_bytes(s.as_bytes())
}
#[inline]
pub(crate) const fn effective_bpt(bpt: u64) -> u64 {
    if bpt == 0 { BYTES_PER_TOKEN } else { bpt }
}
fn to_u32<T: TryInto<u32>>(val: T) -> Result<u32, ToolRegistryError> {
    let Ok(v) = val.try_into() else {
        return Err(ToolRegistryError::ArenaOverflow);
    };
    Ok(v)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct NamespaceFingerprint {
    pub tool_count: u32,
    pub desc_hash: u64,
    pub names_hash: u64,
}

#[derive(Debug, Default)]
pub struct ToolFilterPolicy {
    pub allowlist: Option<AHashSet<Arc<str>>>,
    pub denylist: AHashSet<Arc<str>>,
    pub keep_meta_tools: bool,
}
impl ToolFilterPolicy {
    #[must_use]
    pub fn allows(&self, name: &str, is_meta: bool) -> bool {
        self.allows_with_aliases(name, &[], is_meta)
    }
    fn allows_with_aliases(&self, name: &str, aliases: &[ToolAlias], is_meta: bool) -> bool {
        if self.denylist.contains(name)
            || aliases.iter().any(|a| self.denylist.contains(a.as_str()))
        {
            return false;
        }
        (is_meta && self.keep_meta_tools)
            || self
                .allowlist
                .as_ref()
                .is_none_or(|a| a.contains(name) || aliases.iter().any(|x| a.contains(x.as_str())))
    }
}

#[derive(Debug, Clone, Copy)]
struct ArenaSpan {
    offset: u32,
    len: u32,
}

#[derive(Debug)]
pub struct ToolRegistry {
    pub revision: u64,
    pub entries: Box<[Arc<dyn DynTool>]>,
    schema_arena: Box<str>,
    schema_spans: Box<[ArenaSpan]>,
    tool_wire_bytes: Box<[u32]>,
    pub static_tool_indices: Box<[u32]>,
    pub static_wire_bytes: u64,
    pub static_estimated_tokens: u64,
    pub dynamic_wire_bytes: u64,
    pub dynamic_estimated_tokens: u64,
    pub has_deferred: bool,
    lookup_index: AHashMap<Arc<str>, u32>,
    pub namespace_groups: IndexMap<Arc<str>, SmallVec<[u32; 8]>>,
    pub namespace_descriptions: AHashMap<Arc<str>, Arc<str>>,
    pub namespace_fingerprints: AHashMap<Arc<str>, NamespaceFingerprint>,
}
impl ToolRegistry {
    #[inline]
    #[must_use]
    pub fn find_index_by_str(&self, name: &str) -> Option<usize> {
        self.lookup_index.get(name).map(|&idx| idx as usize)
    }
    #[inline]
    #[must_use]
    pub fn find_by_str(&self, name: &str) -> Option<&Arc<dyn DynTool>> {
        self.entries.get(self.find_index_by_str(name)?)
    }
    #[inline]
    #[must_use]
    pub fn find(&self, name: &ToolName) -> Option<&Arc<dyn DynTool>> {
        self.find_by_str(name.as_str())
    }
    #[inline]
    #[must_use]
    pub fn raw_schema_at(&self, index: usize) -> Option<&str> {
        let span = self.schema_spans.get(index)?;
        self.schema_arena
            .get(span.offset as usize..(span.offset as usize).saturating_add(span.len as usize))
    }
    #[inline]
    #[must_use]
    pub fn tool_wire_bytes_at(&self, index: usize) -> Option<u32> {
        self.tool_wire_bytes.get(index).copied()
    }
    #[inline]
    #[must_use]
    pub fn tool_estimated_tokens_at(&self, index: usize, bpt: u64) -> Option<u64> {
        self.tool_wire_bytes_at(index)
            .map(|b| u64::from(b) / effective_bpt(bpt))
    }
    #[inline]
    #[must_use]
    pub const fn static_estimated_tokens_for(&self, bpt: u64) -> u64 {
        self.static_wire_bytes / effective_bpt(bpt)
    }
    #[inline]
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }
    #[inline]
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
    #[inline]
    #[must_use]
    pub const fn has_deferred_tools(&self) -> bool {
        self.has_deferred
    }
}

pub struct ToolRegistryBuilder {
    revision: u64,
    core_tools: Vec<Arc<dyn DynTool>>,
    external_tools: Vec<Arc<dyn DynTool>>,
    policy: ToolFilterPolicy,
    schema_config: SchemaPrepareConfig,
    reserved_names: AHashSet<Arc<str>>,
    error_on_external_collision: bool,
}
impl Default for ToolRegistryBuilder {
    fn default() -> Self {
        Self::new()
    }
}

impl ToolRegistryBuilder {
    #[must_use]
    pub fn new() -> Self {
        let mut reserved_names = AHashSet::new();
        let (_r1, _r2) = (
            reserved_names.insert(Arc::from("tool_search")),
            reserved_names.insert(Arc::from("use_tool")),
        );
        Self {
            revision: 1,
            core_tools: Vec::new(),
            external_tools: Vec::new(),
            policy: ToolFilterPolicy {
                keep_meta_tools: true,
                ..ToolFilterPolicy::default()
            },
            schema_config: SchemaPrepareConfig::default(),
            reserved_names,
            error_on_external_collision: true,
        }
    }
    #[must_use]
    pub const fn with_revision(mut self, revision: u64) -> Self {
        self.revision = revision;
        self
    }
    #[must_use]
    pub fn with_policy(mut self, policy: ToolFilterPolicy) -> Self {
        self.policy = policy;
        self
    }
    #[must_use]
    pub const fn with_schema_config(mut self, cfg: SchemaPrepareConfig) -> Self {
        self.schema_config = cfg;
        self
    }
    #[must_use]
    pub const fn with_error_on_external_collision(mut self, strict: bool) -> Self {
        self.error_on_external_collision = strict;
        self
    }
    pub fn reserve_name(&mut self, name: impl Into<Arc<str>>) {
        let _ins = self.reserved_names.insert(name.into());
    }
    pub fn register_core<T: TypedTool>(&mut self, tool: T) -> Result<&mut Self, ToolRegistryError> {
        self.core_tools.push(Arc::new(TypedToolAdapter::try_new(
            tool,
            self.schema_config,
        )?));
        Ok(self)
    }
    pub fn register_core_dyn(&mut self, tool: Arc<dyn DynTool>) -> &mut Self {
        self.core_tools.push(tool);
        self
    }
    pub fn register_external_typed<T: TypedTool>(
        &mut self,
        tool: T,
    ) -> Result<&mut Self, ToolRegistryError> {
        self.external_tools.push(Arc::new(TypedToolAdapter::try_new(
            tool,
            self.schema_config,
        )?));
        Ok(self)
    }
    pub fn register_external(&mut self, tool: Arc<dyn DynTool>) -> &mut Self {
        self.external_tools.push(tool);
        self
    }

    pub fn build(self) -> Result<ToolRegistry, ToolRegistryError> {
        let (mut seen_core, mut protected_aliases) = (
            AHashSet::with_capacity(self.core_tools.len()),
            AHashSet::new(),
        );
        let mut accepted = Vec::with_capacity(self.core_tools.len() + self.external_tools.len());

        for tool in self.core_tools {
            let desc = tool.descriptor();
            if !seen_core.insert(Arc::clone(desc.name.as_ref())) {
                return Err(ToolRegistryError::DuplicateCoreTool(desc.name.clone()));
            }
            for alias in &desc.aliases {
                let _ins = protected_aliases.insert(Arc::clone(alias.as_ref()));
            }
            if self.policy.allows_with_aliases(
                desc.name.as_str(),
                &desc.aliases,
                desc.kind.is_meta(),
            ) {
                accepted.push(tool);
            }
        }
        let is_protected = |n: &str| {
            seen_core.contains(n)
                || protected_aliases.contains(n)
                || self.reserved_names.contains(n)
        };
        let mut seen_ext: AHashSet<Arc<str>> = AHashSet::with_capacity(self.external_tools.len());
        for tool in self.external_tools {
            let desc = tool.descriptor();
            if !desc.source.is_external()
                || desc.kind.is_meta()
                || is_protected(desc.name.as_str())
                || desc.aliases.iter().any(|a| is_protected(a.as_str()))
            {
                return Err(ToolRegistryError::ReservedNameConflict(desc.name.clone()));
            }
            if !seen_ext.insert(Arc::clone(desc.name.as_ref())) {
                if self.error_on_external_collision {
                    return Err(ToolRegistryError::ExternalCollision(desc.name.clone()));
                }
                continue;
            }
            if self.policy.allows_with_aliases(
                desc.name.as_str(),
                &desc.aliases,
                desc.kind.is_meta(),
            ) {
                accepted.push(tool);
            }
        }
        accepted.sort_by(|a, b| {
            let (da, db) = (a.descriptor(), b.descriptor());
            da.source
                .segment_rank()
                .cmp(&db.source.segment_rank())
                .then_with(|| da.name.as_str().cmp(db.name.as_str()))
        });

        let total_schema_bytes: usize = accepted.iter().map(|t| t.raw_schema_json().len()).sum();
        let _check = to_u32(total_schema_bytes)?;
        let (mut arena_buf, mut spans) = (
            String::with_capacity(total_schema_bytes),
            Vec::with_capacity(accepted.len()),
        );
        let (mut tool_wire_bytes, mut static_tool_indices) =
            (Vec::with_capacity(accepted.len()), Vec::new());
        let (mut static_wire_bytes, mut dynamic_wire_bytes, mut has_deferred) = (0u64, 0u64, false);
        let mut lookup_index = AHashMap::with_capacity(accepted.len());
        let mut namespace_groups: IndexMap<Arc<str>, SmallVec<[u32; 8]>> = IndexMap::new();
        let mut namespace_descriptions: AHashMap<Arc<str>, Arc<str>> = AHashMap::new();

        for (raw_idx, tool) in accepted.iter().enumerate() {
            let (idx, offset, raw_json) = (
                to_u32(raw_idx)?,
                to_u32(arena_buf.len())?,
                tool.raw_schema_json(),
            );
            spans.push(ArenaSpan {
                offset,
                len: to_u32(raw_json.len())?,
            });
            arena_buf.push_str(raw_json);
            let desc = tool.descriptor();
            let bytes = (desc.name.as_str().len() as u64)
                .saturating_add(desc.description.len() as u64)
                .saturating_add(raw_json.len() as u64);
            tool_wire_bytes.push(to_u32(bytes)?);
            if desc.exposure.is_direct() {
                static_tool_indices.push(idx);
                static_wire_bytes = static_wire_bytes.saturating_add(bytes);
            } else if desc.exposure.is_deferred() {
                has_deferred = true;
                dynamic_wire_bytes = dynamic_wire_bytes.saturating_add(bytes);
                let ns = resolve_namespace(desc);
                if let Some(ns_desc) = desc.namespace_description.as_ref() {
                    let _e = namespace_descriptions
                        .entry(Arc::clone(&ns))
                        .or_insert_with(|| Arc::clone(ns_desc));
                }
                namespace_groups.entry(ns).or_default().push(idx);
            }
            let _prev = lookup_index.insert(Arc::clone(desc.name.as_ref()), idx);
        }
        // 所有规范名写完后再注册别名，确保任意别名绝不遮蔽规范名。
        for (raw_idx, tool) in accepted.iter().enumerate() {
            let idx = to_u32(raw_idx)?;
            for alias in &tool.descriptor().aliases {
                let _e = lookup_index
                    .entry(Arc::clone(alias.as_ref()))
                    .or_insert(idx);
            }
        }
        let namespace_fingerprints = namespace_groups
            .iter()
            .map(|(ns, indices)| {
                let desc_hash = namespace_descriptions
                    .get(ns)
                    .map_or(0, |d| fnv1a_hash_str(d.as_ref()));
                let names_hash = indices.iter().fold(FNV_OFFSET, |h, &idx| {
                    accepted.get(idx as usize).map_or(h, |t| {
                        fnv1a_update(
                            fnv1a_update(h, t.descriptor().name.as_str().as_bytes()),
                            &[0],
                        )
                    })
                });
                (
                    Arc::clone(ns),
                    NamespaceFingerprint {
                        tool_count: u32::try_from(indices.len()).unwrap_or(u32::MAX),
                        desc_hash,
                        names_hash,
                    },
                )
            })
            .collect();

        Ok(ToolRegistry {
            revision: self.revision,
            entries: accepted.into_boxed_slice(),
            schema_arena: arena_buf.into_boxed_str(),
            schema_spans: spans.into_boxed_slice(),
            tool_wire_bytes: tool_wire_bytes.into_boxed_slice(),
            static_tool_indices: static_tool_indices.into_boxed_slice(),
            static_wire_bytes,
            static_estimated_tokens: static_wire_bytes / BYTES_PER_TOKEN,
            dynamic_wire_bytes,
            dynamic_estimated_tokens: dynamic_wire_bytes / BYTES_PER_TOKEN,
            has_deferred,
            lookup_index,
            namespace_groups,
            namespace_descriptions,
            namespace_fingerprints,
        })
    }
}

fn resolve_namespace(desc: &ToolDescriptor) -> Arc<str> {
    if let Some(explicit) = desc.namespace.as_ref() {
        return Arc::clone(explicit);
    }
    match &desc.source {
        ToolSource::Mcp { server } => Arc::clone(server),
        ToolSource::Plugin { plugin_id } => Arc::clone(plugin_id),
        ToolSource::BuiltinDeferred => Arc::from("builtin"),
        ToolSource::Dynamic => Arc::from("dynamic"),
        ToolSource::Core => Arc::from("core"),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProjectedSlotSource {
    Registry(u32),
    Departed(u32),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProjectedToolSlot {
    pub source: ProjectedSlotSource,
    pub strict: bool,
    pub defer_loading: Option<bool>,
    pub cache_control_ephemeral: bool,
}
impl ProjectedToolSlot {
    #[must_use]
    pub const fn from_registry(
        entry_index: u32,
        strict: bool,
        defer_loading: Option<bool>,
    ) -> Self {
        Self {
            source: ProjectedSlotSource::Registry(entry_index),
            strict,
            defer_loading,
            cache_control_ephemeral: false,
        }
    }
    #[must_use]
    pub const fn from_departed(departed_index: u32) -> Self {
        Self {
            source: ProjectedSlotSource::Departed(departed_index),
            strict: false,
            defer_loading: Some(true),
            cache_control_ephemeral: false,
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct ProjectedToolDefs<'a> {
    registry: &'a ToolRegistry,
    departed: Option<&'a IndexMap<Arc<str>, DepartedToolSchema>>,
    slots: &'a [ProjectedToolSlot],
}
impl<'a> ProjectedToolDefs<'a> {
    #[inline]
    #[must_use]
    pub const fn new(
        registry: &'a ToolRegistry,
        departed: Option<&'a IndexMap<Arc<str>, DepartedToolSchema>>,
        slots: &'a [ProjectedToolSlot],
    ) -> Self {
        Self {
            registry,
            departed,
            slots,
        }
    }
}
impl ToolDefSource for ProjectedToolDefs<'_> {
    #[inline]
    fn tool_len(&self) -> usize {
        self.slots.len()
    }
    #[inline]
    fn tool_at(&self, index: usize) -> ToolDefinition<'_> {
        let slot = self.slots[index];
        let mut def = match slot.source {
            ProjectedSlotSource::Registry(entry_index) => {
                let idx = entry_index as usize;
                let desc = self.registry.entries[idx].descriptor();
                let raw = self
                    .registry
                    .raw_schema_at(idx)
                    .unwrap_or_else(|| self.registry.entries[idx].raw_schema_json());
                ToolDefinition::from_raw_schema(&desc.name, Some(desc.description.as_ref()), raw)
            }
            ProjectedSlotSource::Departed(departed_index) => {
                let dep = &self.departed.as_slice()[0][departed_index as usize];
                ToolDefinition::from_raw_schema(
                    &dep.name,
                    Some(dep.description.as_ref()),
                    dep.raw_schema_json.as_ref(),
                )
            }
        };
        if slot.strict {
            def = def.with_strict(true);
        }
        if slot.defer_loading == Some(true) {
            def = def.with_defer_loading(true);
        }
        if slot.cache_control_ephemeral {
            def = def.with_cache_control(&EPHEMERAL_CACHE);
        }
        def
    }
}
