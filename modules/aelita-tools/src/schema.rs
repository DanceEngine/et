//! JSON Schema 生成、协议清洗、四阶段体积压缩与预编译校验器。

use std::collections::VecDeque;
use std::fmt::{self, Debug, Formatter};
use std::sync::Arc;

use ahash::AHashSet;
use jsonschema::Validator;
use schemars::JsonSchema;
use schemars::generate::SchemaSettings;
use serde_json::{Map, Value};

use crate::error::SchemaBuildError;

/// 通用工具默认 Schema 体积压缩阈值（5,000 字节，对齐 Codex）。
pub const DEFAULT_MAX_SCHEMA_BYTES: usize = 5_000;
/// 外部 MCP / 插件工具单条 Schema 体积压缩阈值（8,000 字节）。
pub const EXTERNAL_MAX_SCHEMA_BYTES: usize = 8_000;
/// 阶段 3 对象/数组折叠的最大嵌套深度。
pub const MAX_COMPACT_SCHEMA_DEPTH: usize = 3;
/// Schema 递归清洗与遍历硬上限，防恶意嵌套栈溢出。
const MAX_SCHEMA_TRAVERSAL_DEPTH: usize = 64;
/// 参数校验失败时允许在报错中内联原始 Schema 的最大字节数（10 KiB）。
pub const MAX_INLINE_SCHEMA_ERROR_BYTES: usize = 10_000;

/// Schema 构筑与压缩策略。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SchemaPrepareConfig {
    /// 超过该序列化字节上限时启动四阶段有损压缩；`None` 表示不压缩。
    pub max_bytes: Option<usize>,
    /// 是否强制补充根节点 `"type": "object"` 与空 `"properties": {}`。
    pub enforce_object_root: bool,
}

impl Default for SchemaPrepareConfig {
    fn default() -> Self {
        Self {
            max_bytes: Some(DEFAULT_MAX_SCHEMA_BYTES),
            enforce_object_root: true,
        }
    }
}

/// 预处理完毕的只读 Schema 工件（同时保留紧凑 JSON 字节供零拷贝直写）。
pub struct PreparedSchema {
    pub value: Value,
    pub raw_json: Arc<str>,
}

impl Debug for PreparedSchema {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_struct("PreparedSchema")
            .field("raw_json_len", &self.raw_json.len())
            .finish()
    }
}

/// 从强类型 `T: JsonSchema` 生成、清洗、按需压缩并预编码紧凑 JSON（不构建冗余 `Validator`）。
pub fn build_typed_schema<T: JsonSchema>(
    cfg: SchemaPrepareConfig,
) -> Result<PreparedSchema, SchemaBuildError> {
    let mut settings = SchemaSettings::draft07();
    settings.inline_subschemas = true;
    settings.meta_schema = None;
    let generator = settings.into_generator();
    let generated = generator.into_root_schema_for::<T>();
    let value = serde_json::to_value(&generated)?;
    prepare_raw_schema(value, cfg)
}

/// 对外部原始 JSON Schema 执行清洗、按需四阶段压缩与紧凑 JSON 预编码。
pub fn prepare_raw_schema(
    mut schema: Value,
    cfg: SchemaPrepareConfig,
) -> Result<PreparedSchema, SchemaBuildError> {
    sanitize_json_schema(&mut schema, cfg.enforce_object_root);

    let mut raw = serde_json::to_string(&schema)?;
    if let Some(limit) = cfg.max_bytes
        && raw.len() > limit
    {
        compact_schema_in_place(&mut schema, limit, &mut raw)?;
    }

    Ok(PreparedSchema {
        value: schema,
        raw_json: Arc::from(raw),
    })
}

/// 为原始 JSON Schema 编译预置校验器（专供 `JsonSchemaDynTool` / 外部工具使用）。
pub fn compile_schema_validator(
    tool_name: &Arc<str>,
    schema: &Value,
) -> Result<Validator, SchemaBuildError> {
    jsonschema::validator_for(schema).map_err(|err| SchemaBuildError::InvalidSchema {
        tool: Arc::clone(tool_name),
        detail: err.to_string(),
    })
}

/// 协议无关 JSON Schema 清洗：
/// - 移除 `$schema` 元键；
/// - 剔除不可达的 `$defs` / `definitions`；
/// - 将 `const` 转为单元素 `enum`；
/// - 推断缺失 `type` 并补齐缺失的 `properties` / `items`。
pub fn sanitize_json_schema(schema: &mut Value, enforce_object_root: bool) {
    if let Some(map) = schema.as_object_mut() {
        let _removed = map.remove("$schema");
        if enforce_object_root {
            if !map.contains_key("type") {
                let _prev = map.insert("type".to_owned(), Value::String("object".to_owned()));
            }
            if map.get("type").and_then(Value::as_str) == Some("object")
                && !map.contains_key("properties")
            {
                let _prev = map.insert("properties".to_owned(), Value::Object(Map::new()));
            }
        }
    }

    prune_unreachable_definitions(schema);
    normalize_schema_node(schema, 0);
}

fn normalize_schema_node(node: &mut Value, depth: usize) {
    if depth >= MAX_SCHEMA_TRAVERSAL_DEPTH {
        return;
    }
    let Some(map) = node.as_object_mut() else {
        return;
    };

    if let Some(const_val) = map.remove("const")
        && !map.contains_key("enum")
    {
        let _prev = map.insert("enum".to_owned(), Value::Array(vec![const_val]));
    }

    if !map.contains_key("type") {
        if map.contains_key("properties") {
            let _prev = map.insert("type".to_owned(), Value::String("object".to_owned()));
        } else if map.contains_key("items") {
            let _prev = map.insert("type".to_owned(), Value::String("array".to_owned()));
        }
    }

    if map.get("type").and_then(Value::as_str) == Some("object") && !map.contains_key("properties") {
        let _prev = map.insert("properties".to_owned(), Value::Object(Map::new()));
    }
    if map.get("type").and_then(Value::as_str) == Some("array") && !map.contains_key("items") {
        let _prev = map.insert("items".to_owned(), Value::Object(Map::new()));
    }

    for key in ["properties", "$defs", "definitions"] {
        if let Some(sub_map) = map.get_mut(key).and_then(Value::as_object_mut) {
            for val in sub_map.values_mut() {
                normalize_schema_node(val, depth + 1);
            }
        }
    }
    if let Some(items) = map.get_mut("items") {
        match items {
            Value::Object(_) => normalize_schema_node(items, depth + 1),
            Value::Array(arr) => {
                for sub in arr {
                    normalize_schema_node(sub, depth + 1);
                }
            }
            _ => {}
        }
    }
    for key in ["anyOf", "oneOf", "allOf", "prefixItems"] {
        if let Some(arr) = map.get_mut(key).and_then(Value::as_array_mut) {
            for sub in arr {
                normalize_schema_node(sub, depth + 1);
            }
        }
    }
}

fn prune_unreachable_definitions(schema: &mut Value) {
    let mut referenced: AHashSet<Arc<str>> = AHashSet::new();
    let mut worklist: VecDeque<Arc<str>> = VecDeque::new();
    collect_refs(schema, &mut referenced, &mut worklist, 0, true);

    // 传递闭包 BFS：若 $defs/A 引用 $defs/B，必须一并保留 B，防止悬空 $ref。
    while let Some(def_name) = worklist.pop_front() {
        for defs_key in ["$defs", "definitions"] {
            if let Some(def_node) = schema
                .as_object()
                .and_then(|m| m.get(defs_key))
                .and_then(Value::as_object)
                .and_then(|defs| defs.get(def_name.as_ref()))
            {
                collect_refs(def_node, &mut referenced, &mut worklist, 0, false);
            }
        }
    }

    let Some(map) = schema.as_object_mut() else {
        return;
    };
    for defs_key in ["$defs", "definitions"] {
        let is_empty = if let Some(defs) = map.get_mut(defs_key).and_then(Value::as_object_mut) {
            defs.retain(|name, _| referenced.contains(name.as_str()));
            defs.is_empty()
        } else {
            false
        };
        if is_empty {
            let _removed = map.remove(defs_key);
        }
    }
}

fn collect_refs(
    value: &Value,
    refs: &mut AHashSet<Arc<str>>,
    worklist: &mut VecDeque<Arc<str>>,
    depth: usize,
    skip_root_defs: bool,
) {
    if depth >= MAX_SCHEMA_TRAVERSAL_DEPTH {
        return;
    }
    match value {
        Value::Object(map) => {
            if let Some(raw_ref) = map.get("$ref").and_then(Value::as_str)
                && let Some(name) = raw_ref
                    .strip_prefix("#/$defs/")
                    .or_else(|| raw_ref.strip_prefix("#/definitions/"))
                && !refs.contains(name)
            {
                let shared = Arc::<str>::from(name);
                let _inserted = refs.insert(Arc::clone(&shared));
                worklist.push_back(shared);
            }
            for (k, v) in map {
                if skip_root_defs && depth == 0 && (k == "$defs" || k == "definitions") {
                    continue;
                }
                collect_refs(v, refs, worklist, depth + 1, skip_root_defs);
            }
        }
        Value::Array(arr) => {
            for item in arr {
                collect_refs(item, refs, worklist, depth + 1, skip_root_defs);
            }
        }
        _ => {}
    }
}

/// 四阶段 best-effort 有损压缩（每步重测序列化字节数，达标即停）。
fn compact_schema_in_place(
    schema: &mut Value,
    max_bytes: usize,
    raw_out: &mut String,
) -> Result<(), SchemaBuildError> {
    // Stage 1: 剥除子字段 description
    strip_schema_descriptions(schema, 0);
    *raw_out = serde_json::to_string(schema)?;
    if raw_out.len() <= max_bytes {
        return Ok(());
    }

    // Stage 2: 移除 $defs / definitions 并将指向它们的 $ref 退化为通用对象
    drop_schema_definitions(schema);
    *raw_out = serde_json::to_string(schema)?;
    if raw_out.len() <= max_bytes {
        return Ok(());
    }

    // Stage 3: 折叠深层嵌套对象与数组（深度 > MAX_COMPACT_SCHEMA_DEPTH）
    collapse_deep_objects(schema, 0);
    *raw_out = serde_json::to_string(schema)?;
    if raw_out.len() <= max_bytes {
        return Ok(());
    }

    // Stage 4: 裁剪复杂组合分支 anyOf / oneOf / allOf
    prune_compositions(schema, 0);
    *raw_out = serde_json::to_string(schema)?;
    Ok(())
}

fn strip_schema_descriptions(node: &mut Value, depth: usize) {
    if depth >= MAX_SCHEMA_TRAVERSAL_DEPTH {
        return;
    }
    match node {
        Value::Object(map) => {
            if depth > 0 {
                let _removed = map.remove("description");
                let _removed_title = map.remove("title");
            }
            for val in map.values_mut() {
                strip_schema_descriptions(val, depth + 1);
            }
        }
        Value::Array(arr) => {
            for item in arr {
                strip_schema_descriptions(item, depth + 1);
            }
        }
        _ => {}
    }
}

fn drop_schema_definitions(schema: &mut Value) {
    if let Some(map) = schema.as_object_mut() {
        let _r1 = map.remove("$defs");
        let _r2 = map.remove("definitions");
    }
    replace_refs_with_object(schema, 0);
}

fn replace_refs_with_object(node: &mut Value, depth: usize) {
    if depth >= MAX_SCHEMA_TRAVERSAL_DEPTH {
        return;
    }
    match node {
        Value::Object(map) => {
            if map.contains_key("$ref") {
                map.clear();
                let _p = map.insert("type".to_owned(), Value::String("object".to_owned()));
                let _p2 = map.insert("properties".to_owned(), Value::Object(Map::new()));
                return;
            }
            for val in map.values_mut() {
                replace_refs_with_object(val, depth + 1);
            }
        }
        Value::Array(arr) => {
            for item in arr {
                replace_refs_with_object(item, depth + 1);
            }
        }
        _ => {}
    }
}

fn collapse_deep_objects(node: &mut Value, depth: usize) {
    let Some(map) = node.as_object_mut() else {
        return;
    };
    if depth >= MAX_COMPACT_SCHEMA_DEPTH {
        let is_container = matches!(
            map.get("type").and_then(Value::as_str),
            Some("object" | "array")
        ) || map.contains_key("properties")
            || map.contains_key("items")
            || map.contains_key("anyOf")
            || map.contains_key("oneOf")
            || map.contains_key("allOf");
        if !is_container {
            return;
        }
        let is_array =
            map.get("type").and_then(Value::as_str) == Some("array") || map.contains_key("items");
        map.clear();
        if is_array {
            let _p = map.insert("type".to_owned(), Value::String("array".to_owned()));
            let _p2 = map.insert("items".to_owned(), Value::Object(Map::new()));
        } else {
            let _p = map.insert("type".to_owned(), Value::String("object".to_owned()));
            let _p2 = map.insert("properties".to_owned(), Value::Object(Map::new()));
        }
        return;
    }
    if let Some(props) = map.get_mut("properties").and_then(Value::as_object_mut) {
        for val in props.values_mut() {
            collapse_deep_objects(val, depth + 1);
        }
    }
    if let Some(items) = map.get_mut("items") {
        collapse_deep_objects(items, depth + 1);
    }
    for key in ["anyOf", "oneOf", "allOf"] {
        if let Some(arr) = map.get_mut(key).and_then(Value::as_array_mut) {
            for sub in arr {
                collapse_deep_objects(sub, depth + 1);
            }
        }
    }
}

fn prune_compositions(node: &mut Value, depth: usize) {
    if depth >= MAX_SCHEMA_TRAVERSAL_DEPTH {
        return;
    }
    let Some(map) = node.as_object_mut() else {
        return;
    };
    for key in ["anyOf", "oneOf", "allOf"] {
        if map.remove(key).is_some() && !map.contains_key("type") {
            let _p = map.insert("type".to_owned(), Value::String("object".to_owned()));
        }
    }
    if let Some(props) = map.get_mut("properties").and_then(Value::as_object_mut) {
        for val in props.values_mut() {
            prune_compositions(val, depth + 1);
        }
    }
    if let Some(items) = map.get_mut("items") {
        prune_compositions(items, depth + 1);
    }
}
