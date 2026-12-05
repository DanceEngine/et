//! 零锁不可变工具注册表、分段稳定排序、连续 `schema_arena` 与零拷贝 `ToolDefSource` 投影。

use std::sync::{Arc, LazyLock};

use aelita_protocol_serialization::{CacheControl, ToolDefSource, ToolDefinition};
use aelita_token_estimation::BYTES_PER_TOKEN;
use aelita_types::id::ToolName;
use ahash::{AHashMap, AHashSet};
use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use smallvec::SmallVec;

use crate::descriptor::ToolSource;
use crate::error::ToolRegistryError;
use crate::runtime::DepartedToolSchema;
use crate::schema::SchemaPrepareConfig;
use crate::tool::{DynTool, TypedTool, TypedToolAdapter};

static EPHEMERAL_CACHE: LazyLock<CacheControl> = LazyLock::new(CacheControl::ephemeral);
static EMPTY_DEPARTED: LazyLock<IndexMap<Arc<str>, DepartedToolSchema>> = LazyLock::new(IndexMap::new);

/// 确定性跨平台 64 位 FNV-1a 哈希（用于命名空间 Delta 指纹与槽位缓存键）。
#[must_use]
pub fn fnv1a_hash_bytes(bytes: &[u8]) -> u64 {
    const OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;
    const PRIME: u64 = 0x0000_0100_0000_01B3;
    let mut hash = OFFSET_BASIS;
    for &byte in bytes {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(PRIME);
    }
    hash
}

#[must_use]
pub fn fnv1a_hash_str(s: &str) -> u64 {
    fnv1a_hash_bytes(s.as_bytes())
}

/// 延迟工具命名空间变更指纹（可持久化用于跨 Resume 增量去重）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct NamespaceFingerprint {
    pub tool_count: u32,
    pub desc_hash: u64,
    pub names_hash: u64,
}

/// 整工具过滤策略（构建期前置裁剪：`denylist` 恒优先于 `allowlist`）。
#[derive(Debug, Default)]
pub struct ToolFilterPolicy {
    pub allowlist: Option<AHashSet<Arc<str>>>,
    pub denylist: AHashSet<Arc<str>>,
    /// `allowlist` 模式下保留 `ToolKind::MetaSearch` / `ToolKind::MetaInvoke`。
    pub keep_meta_tools: bool,
}

impl ToolFilterPolicy {
    #[must_use]
    pub fn allows(&self, name: &str, is_meta: bool) -> bool {
        if self.denylist.contains(name) {
            return false;
        }
        if is_meta && self.keep_meta_tools {
            return true;
        }
        match self.allowlist.as_ref() {
            Some(allowed) => allowed.contains(name),
            None => true,
        }
    }
}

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
    /// 按四段确定性顺序存储的全部工具（`Core -> BuiltinDeferred -> Mcp -> Plugin/Dynamic`）。
    pub entries: Box<[Arc<dyn DynTool>]>,
    /// 所有工具预编码后的紧凑合法 UTF-8 JSON Schema 拼接在同一块连续只读内存中。
    schema_arena: Box<str>,
    schema_spans: Box<[ArenaSpan]>,
    /// 每个工具在冻结期一次性计算的线缆文本字节数（`name + description + raw_schema_json`），O(1) 查表。
    tool_wire_bytes: Box<[u32]>,
    /// 冻结的静态直发（`ToolExposure::Direct`）工具下标表，构建期一次性生成。
    pub static_tool_indices: Box<[u32]>,
    /// 全部静态直发（`Direct`）工具冻结总字节数（构建期一次性预计算，运行期 O(1) 读取）。
    pub static_wire_bytes: u64,
    /// 全部静态直发（`Direct`）工具按默认 `BYTES_PER_TOKEN` 预计算的 token 占用（O(1) 读取）。
    pub static_estimated_tokens: u64,
    /// 全部动态延迟（`Deferred`）工具冻结总字节数（构建期一次性预计算，与静态工具严格隔离）。
    pub dynamic_wire_bytes: u64,
    /// 全部动态延迟（`Deferred`）工具按默认 `BYTES_PER_TOKEN` 预计算的 token 占用。
    pub dynamic_estimated_tokens: u64,
    /// 是否存在至少一个动态延迟（`Deferred`）工具（构建期冻结，O(1) 读取）。
    pub has_deferred: bool,
    /// 快速哈希索引（`Arc<str>: Borrow<str>` 支持按 `&str` 零分配 O(1) 查表）。
    name_index: AHashMap<Arc<str>, u32>,
    alias_index: AHashMap<Arc<str>, u32>,
    /// 延迟命名空间 -> 工具下标列表。
    pub namespace_groups: IndexMap<Arc<str>, SmallVec<[u32; 8]>>,
    /// 命名空间描述表（与 `namespace_groups` 键对应）。
    pub namespace_descriptions: AHashMap<Arc<str>, Arc<str>>,
    /// 预计算的延迟命名空间确定性 FNV-1a 指纹表。
    pub namespace_fingerprints: AHashMap<Arc<str>, NamespaceFingerprint>,
}

impl ToolRegistry {
    /// 按名称或别名零分配 `O(1)` 查找工具下标。
    #[inline]
    #[must_use]
    pub fn find_index_by_str(&self, name: &str) -> Option<usize> {
        self.name_index
            .get(name)
            .or_else(|| self.alias_index.get(name))
            .map(|&idx| idx as usize)
    }

    /// 按名称或别名零分配 `O(1)` 借用工具引用。
    #[inline]
    #[must_use]
    pub fn find_by_str(&self, name: &str) -> Option<&Arc<dyn DynTool>> {
        let idx = self.find_index_by_str(name)?;
        self.entries.get(idx)
    }

    /// 按强类型 [`ToolName`] 查找工具。
    #[inline]
    #[must_use]
    pub fn find(&self, name: &ToolName) -> Option<&Arc<dyn DynTool>> {
        self.find_by_str(name.as_str())
    }

    /// 从连续只读 `schema_arena` 零拷贝借用预编码的紧凑 JSON Schema 切片。
    #[inline]
    #[must_use]
    pub fn raw_schema_at(&self, index: usize) -> Option<&str> {
        let span = self.schema_spans.get(index)?;
        let start = span.offset as usize;
        let end = start.saturating_add(span.len as usize);
        self.schema_arena.get(start..end)
    }

    /// O(1) 读取指定下标工具在冻结期预计算的字节规模（`name + description + raw_schema_json`）。
    #[inline]
    #[must_use]
    pub fn tool_wire_bytes_at(&self, index: usize) -> Option<u32> {
        self.tool_wire_bytes.get(index).copied()
    }

    /// O(1) 计算指定下标工具在给定 `bytes_per_token` 下的预估 token 占用。
    #[inline]
    #[must_use]
    pub fn tool_estimated_tokens_at(&self, index: usize, bytes_per_token: u64) -> Option<u64> {
        let bpt = if bytes_per_token == 0 {
            BYTES_PER_TOKEN
        } else {
            bytes_per_token
        };
        self.tool_wire_bytes_at(index).map(|b| u64::from(b) / bpt)
    }

    /// O(1) 计算全部静态直发（`Direct`）工具在给定 `bytes_per_token` 下的预估 token 占用。
    #[inline]
    #[must_use]
    pub const fn static_estimated_tokens_for(&self, bytes_per_token: u64) -> u64 {
        let bpt = if bytes_per_token == 0 {
            BYTES_PER_TOKEN
        } else {
            bytes_per_token
        };
        self.static_wire_bytes / bpt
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

    /// 是否存在至少一个延迟加载（`Deferred`）工具（构建期预计算，O(1) 读取）。
    #[inline]
    #[must_use]
    pub const fn has_deferred_tools(&self) -> bool {
        self.has_deferred
    }
}

/// 不可变 [`ToolRegistry`] 构建器（区分 Core 与外部通道，防名空间抢占）。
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
        let _r1 = reserved_names.insert(Arc::<str>::from("tool_search"));
        let _r2 = reserved_names.insert(Arc::<str>::from("use_tool"));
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
        let _inserted = self.reserved_names.insert(name.into());
    }

    /// 注册受信任的强类型核心工具（构建期生成并预编译 Schema）。
    pub fn register_core<T: TypedTool>(&mut self, tool: T) -> Result<&mut Self, ToolRegistryError> {
        let adapter = TypedToolAdapter::try_new(tool, self.schema_config)?;
        self.core_tools.push(Arc::new(adapter));
        Ok(self)
    }

    /// 注册受信任的对象安全核心/元工具。
    pub fn register_core_dyn(&mut self, tool: Arc<dyn DynTool>) -> &mut Self {
        self.core_tools.push(tool);
        self
    }

    /// 注册外部强类型工具（MCP / 插件 / 动态工具，禁止占用 Core 或保留名，忠实遵循当前 `schema_config`）。
    pub fn register_external_typed<T: TypedTool>(
        &mut self,
        tool: T,
    ) -> Result<&mut Self, ToolRegistryError> {
        let adapter = TypedToolAdapter::try_new(tool, self.schema_config)?;
        self.external_tools.push(Arc::new(adapter));
        Ok(self)
    }

    /// 注册外部对象安全工具（禁止覆盖 Core 或系统保留元工具名）。
    pub fn register_external(&mut self, tool: Arc<dyn DynTool>) -> &mut Self {
        self.external_tools.push(tool);
        self
    }

    /// 冻结为不可变 [`ToolRegistry`] 快照：校验冲突、应用策略、四段排序并打包连续 `schema_arena`。
    pub fn build(self) -> Result<ToolRegistry, ToolRegistryError> {
        let mut seen_core: AHashSet<Arc<str>> = AHashSet::with_capacity(self.core_tools.len());
        let mut accepted: Vec<Arc<dyn DynTool>> =
            Vec::with_capacity(self.core_tools.len() + self.external_tools.len());

        for tool in self.core_tools {
            let desc = tool.descriptor();
            let name_arc = Arc::clone(desc.name.as_ref());
            if !seen_core.insert(name_arc) {
                return Err(ToolRegistryError::DuplicateCoreTool(desc.name.clone()));
            }
            if self.policy.allows(desc.name.as_str(), desc.kind.is_meta()) {
                accepted.push(tool);
            }
        }

        let mut seen_external: AHashSet<Arc<str>> =
            AHashSet::with_capacity(self.external_tools.len());
        for tool in self.external_tools {
            let desc = tool.descriptor();
            let name_str = desc.name.as_str();
            if seen_core.contains(name_str) || self.reserved_names.contains(name_str) {
                return Err(ToolRegistryError::ReservedNameConflict(desc.name.clone()));
            }
            if !seen_external.insert(Arc::clone(desc.name.as_ref())) {
                if self.error_on_external_collision {
                    return Err(ToolRegistryError::ExternalCollision(desc.name.clone()));
                }
                continue;
            }
            if self.policy.allows(name_str, desc.kind.is_meta()) {
                accepted.push(tool);
            }
        }

        // 四段确定性排序：Core(0) -> BuiltinDeferred(1) -> Mcp(2) -> Plugin/Dynamic(3)，段内按名称字典序。
        accepted.sort_by(|a, b| {
            let da = a.descriptor();
            let db = b.descriptor();
            da.source
                .segment_rank()
                .cmp(&db.source.segment_rank())
                .then_with(|| da.name.as_str().cmp(db.name.as_str()))
        });

        let total_schema_bytes: usize = accepted
            .iter()
            .map(|tool| tool.raw_schema_json().len())
            .sum();
        if total_schema_bytes > u32::MAX as usize {
            return Err(ToolRegistryError::ArenaOverflow);
        }

        let mut arena_buf = String::with_capacity(total_schema_bytes);
        let mut spans = Vec::with_capacity(accepted.len());
        let mut tool_wire_bytes = Vec::with_capacity(accepted.len());
        let mut static_tool_indices = Vec::new();
        let mut static_wire_bytes: u64 = 0;
        let mut dynamic_wire_bytes: u64 = 0;
        let mut has_deferred = false;
        let mut name_index = AHashMap::with_capacity(accepted.len());
        let mut alias_index = AHashMap::new();
        let mut namespace_groups: IndexMap<Arc<str>, SmallVec<[u32; 8]>> = IndexMap::new();
        let mut namespace_descriptions: AHashMap<Arc<str>, Arc<str>> = AHashMap::new();

        for (raw_idx, tool) in accepted.iter().enumerate() {
            let Ok(idx) = u32::try_from(raw_idx) else {
                return Err(ToolRegistryError::ArenaOverflow);
            };
            let Ok(offset) = u32::try_from(arena_buf.len()) else {
                return Err(ToolRegistryError::ArenaOverflow);
            };
            let raw_json = tool.raw_schema_json();
            let Ok(len) = u32::try_from(raw_json.len()) else {
                return Err(ToolRegistryError::ArenaOverflow);
            };
            arena_buf.push_str(raw_json);
            spans.push(ArenaSpan { offset, len });

            let desc = tool.descriptor();
            let entry_bytes_u64 = (desc.name.as_str().len() as u64)
                .saturating_add(desc.description.len() as u64)
                .saturating_add(raw_json.len() as u64);
            let Ok(entry_bytes) = u32::try_from(entry_bytes_u64) else {
                return Err(ToolRegistryError::ArenaOverflow);
            };
            tool_wire_bytes.push(entry_bytes);
            if desc.exposure.is_direct() {
                static_tool_indices.push(idx);
                static_wire_bytes = static_wire_bytes.saturating_add(entry_bytes_u64);
            } else if desc.exposure.is_deferred() {
                has_deferred = true;
                dynamic_wire_bytes = dynamic_wire_bytes.saturating_add(entry_bytes_u64);
            }

            let name_key = Arc::clone(desc.name.as_ref());
            let _prev = name_index.insert(name_key, idx);

            for alias in &desc.aliases {
                let alias_key = Arc::clone(alias.as_ref());
                if !name_index.contains_key(alias_key.as_ref()) {
                    let _prev = alias_index.entry(alias_key).or_insert(idx);
                }
            }

            if desc.exposure.is_deferred() {
                let ns = match desc.namespace.as_ref() {
                    Some(explicit) => Arc::clone(explicit),
                    None => match &desc.source {
                        ToolSource::Mcp { server } => Arc::clone(server),
                        ToolSource::Plugin { plugin_id } => Arc::clone(plugin_id),
                        ToolSource::BuiltinDeferred => Arc::<str>::from("builtin"),
                        ToolSource::Dynamic => Arc::<str>::from("dynamic"),
                        ToolSource::Core => Arc::<str>::from("core"),
                    },
                };
                if let Some(ns_desc) = desc.namespace_description.as_ref() {
                    let _entry = namespace_descriptions
                        .entry(Arc::clone(&ns))
                        .or_insert_with(|| Arc::clone(ns_desc));
                }
                namespace_groups.entry(ns).or_default().push(idx);
            }
        }

        let mut namespace_fingerprints = AHashMap::with_capacity(namespace_groups.len());
        for (ns, indices) in &namespace_groups {
            let desc_hash = match namespace_descriptions.get(ns) {
                Some(d) => fnv1a_hash_str(d.as_ref()),
                None => 0,
            };
            let mut names_buf = Vec::new();
            for &idx in indices {
                if let Some(tool) = accepted.get(idx as usize) {
                    names_buf.extend_from_slice(tool.descriptor().name.as_str().as_bytes());
                    names_buf.push(0);
                }
            }
            let tool_count = u32::try_from(indices.len()).unwrap_or(u32::MAX);
            let _prev = namespace_fingerprints.insert(
                Arc::clone(ns),
                NamespaceFingerprint {
                    tool_count,
                    desc_hash,
                    names_hash: fnv1a_hash_bytes(&names_buf),
                },
            );
        }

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
            name_index,
            alias_index,
            namespace_groups,
            namespace_descriptions,
            namespace_fingerprints,
        })
    }
}

/// 投影槽位的数据来源（在线注册表条目或离场延迟工具留存 Schema）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProjectedSlotSource {
    Registry(u32),
    Departed(u32),
}

/// 零拷贝投影槽位（小值 `Copy`，按 Turn 缓存复用）。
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

/// 面向 `aelita-protocol-serialization::ToolDefSource` 的零拷贝只读借用视图。
#[derive(Debug, Clone, Copy)]
pub struct ProjectedToolDefs<'a> {
    registry: &'a ToolRegistry,
    departed: &'a IndexMap<Arc<str>, DepartedToolSchema>,
    slots: &'a [ProjectedToolSlot],
}

impl<'a> ProjectedToolDefs<'a> {
    #[inline]
    #[must_use]
    pub fn new(
        registry: &'a ToolRegistry,
        departed: Option<&'a IndexMap<Arc<str>, DepartedToolSchema>>,
        slots: &'a [ProjectedToolSlot],
    ) -> Self {
        Self {
            registry,
            departed: departed.unwrap_or(&*EMPTY_DEPARTED),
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
                let raw_schema = self
                    .registry
                    .raw_schema_at(idx)
                    .unwrap_or_else(|| self.registry.entries[idx].raw_schema_json());
                ToolDefinition::from_raw_schema(
                    &desc.name,
                    Some(desc.description.as_ref()),
                    raw_schema,
                )
            }
            ProjectedSlotSource::Departed(departed_index) => {
                let departed = &self.departed[departed_index as usize];
                ToolDefinition::from_raw_schema(
                    &departed.name,
                    Some(departed.description.as_ref()),
                    departed.raw_schema_json.as_ref(),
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
