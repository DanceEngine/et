//! JSON Schema 生成、协议清洗、四阶段体积压缩与预编译校验器。

use crate::error::SchemaBuildError;
use ahash::AHashSet;
use jsonschema::Validator;
use schemars::JsonSchema;
use schemars::generate::SchemaSettings;
use serde_json::{Map, Value};
use std::collections::VecDeque;
use std::fmt::{self, Debug, Formatter};
use std::io::{self, Write};
use std::sync::Arc;

pub const DEFAULT_MAX_SCHEMA_BYTES: usize = 5_000;
pub const EXTERNAL_MAX_SCHEMA_BYTES: usize = 8_000;
pub const MAX_COMPACT_SCHEMA_DEPTH: usize = 3;
const MAX_SCHEMA_TRAVERSAL_DEPTH: usize = 64;
pub const MAX_INLINE_SCHEMA_ERROR_BYTES: usize = 10_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SchemaPrepareConfig {
    pub max_bytes: Option<usize>,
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

struct ByteCountWriter(usize);
impl Write for ByteCountWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0 = self.0.saturating_add(buf.len());
        Ok(buf.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn serialized_json_len(value: &Value) -> Result<usize, SchemaBuildError> {
    let mut counter = ByteCountWriter(0);
    serde_json::to_writer(&mut counter, value)?;
    Ok(counter.0)
}

pub fn build_typed_schema<T: JsonSchema>(
    cfg: SchemaPrepareConfig,
) -> Result<PreparedSchema, SchemaBuildError> {
    let mut settings = SchemaSettings::draft07();
    settings.inline_subschemas = true;
    settings.meta_schema = None;
    let generated = settings.into_generator().into_root_schema_for::<T>();
    prepare_raw_schema(serde_json::to_value(&generated)?, cfg)
}

pub fn prepare_raw_schema(
    mut schema: Value,
    cfg: SchemaPrepareConfig,
) -> Result<PreparedSchema, SchemaBuildError> {
    sanitize_json_schema(&mut schema, cfg.enforce_object_root);
    if let Some(limit) = cfg.max_bytes
        && serialized_json_len(&schema)? > limit
    {
        compact_schema_in_place(&mut schema, limit, cfg.enforce_object_root)?;
    }
    let raw = serde_json::to_string(&schema)?;
    Ok(PreparedSchema {
        value: schema,
        raw_json: Arc::from(raw),
    })
}

pub fn compile_schema_validator(
    tool_name: &Arc<str>,
    schema: &Value,
) -> Result<Validator, SchemaBuildError> {
    jsonschema::validator_for(schema).map_err(|err| SchemaBuildError::InvalidSchema {
        tool: Arc::clone(tool_name),
        detail: err.to_string(),
    })
}

fn ensure_type(map: &mut Map<String, Value>, ty: &str) {
    if !map.contains_key("type") {
        let _t = map.insert("type".to_owned(), Value::String(ty.to_owned()));
    }
}
fn ensure_obj(map: &mut Map<String, Value>, key: &str) {
    if !map.contains_key(key) {
        let _v = map.insert(key.to_owned(), Value::Object(Map::new()));
    }
}
fn set_container(map: &mut Map<String, Value>, ty: &str, field: &str) {
    map.clear();
    let _t = map.insert("type".to_owned(), Value::String(ty.to_owned()));
    let _f = map.insert(field.to_owned(), Value::Object(Map::new()));
}

fn walk_schema_mut(
    node: &mut Value,
    depth: usize,
    max_depth: usize,
    visit: &mut impl FnMut(&mut Map<String, Value>, usize) -> bool,
) {
    if depth >= max_depth {
        return;
    }
    let Some(map) = node.as_object_mut() else {
        return;
    };
    if !visit(map, depth) {
        return;
    }
    for key in ["properties", "patternProperties", "$defs", "definitions"] {
        if let Some(sub) = map.get_mut(key).and_then(Value::as_object_mut) {
            for val in sub.values_mut() {
                walk_schema_mut(val, depth + 1, max_depth, visit);
            }
        }
    }
    for key in [
        "items",
        "additionalProperties",
        "not",
        "anyOf",
        "oneOf",
        "allOf",
        "prefixItems",
    ] {
        match map.get_mut(key) {
            Some(v @ Value::Object(_)) => walk_schema_mut(v, depth + 1, max_depth, visit),
            Some(Value::Array(arr)) => {
                for sub in arr {
                    walk_schema_mut(sub, depth + 1, max_depth, visit);
                }
            }
            _ => {}
        }
    }
}

pub fn sanitize_json_schema(schema: &mut Value, enforce_object_root: bool) {
    if let Some(map) = schema.as_object_mut() {
        let _r = map.remove("$schema");
        if enforce_object_root {
            ensure_type(map, "object");
        }
    }
    prune_unreachable_definitions(schema);
    walk_schema_mut(schema, 0, MAX_SCHEMA_TRAVERSAL_DEPTH, &mut |map, _| {
        if let Some(c) = map.remove("const")
            && !map.contains_key("enum")
        {
            let _e = map.insert("enum".to_owned(), Value::Array(vec![c]));
        }
        if map.contains_key("properties") {
            ensure_type(map, "object");
        } else if map.contains_key("items") {
            ensure_type(map, "array");
        }
        match map.get("type").and_then(Value::as_str) {
            Some("object") => ensure_obj(map, "properties"),
            Some("array") => ensure_obj(map, "items"),
            _ => {}
        }
        true
    });
}

fn prune_unreachable_definitions(schema: &mut Value) {
    let (mut refs, mut queue) = (AHashSet::new(), VecDeque::new());
    collect_refs(schema, &mut refs, &mut queue, 0, true);
    while let Some(def_name) = queue.pop_front() {
        for key in ["$defs", "definitions"] {
            if let Some(node) = schema
                .as_object()
                .and_then(|m| m.get(key))
                .and_then(Value::as_object)
                .and_then(|d| d.get(def_name.as_ref()))
            {
                collect_refs(node, &mut refs, &mut queue, 0, false);
            }
        }
    }
    let Some(map) = schema.as_object_mut() else {
        return;
    };
    for key in ["$defs", "definitions"] {
        if map
            .get_mut(key)
            .and_then(Value::as_object_mut)
            .is_some_and(|defs| {
                defs.retain(|n, _| refs.contains(n.as_str()));
                defs.is_empty()
            })
        {
            let _r = map.remove(key);
        }
    }
}

fn collect_refs(
    value: &Value,
    refs: &mut AHashSet<Arc<str>>,
    queue: &mut VecDeque<Arc<str>>,
    depth: usize,
    skip_root_defs: bool,
) {
    if depth >= MAX_SCHEMA_TRAVERSAL_DEPTH {
        return;
    }
    match value {
        Value::Object(map) => {
            if let Some(raw) = map.get("$ref").and_then(Value::as_str)
                && let Some(name) = raw
                    .strip_prefix("#/$defs/")
                    .or_else(|| raw.strip_prefix("#/definitions/"))
                && !refs.contains(name)
            {
                let shared = Arc::<str>::from(name);
                let _ins = refs.insert(Arc::clone(&shared));
                queue.push_back(shared);
            }
            for (k, v) in map {
                if !(skip_root_defs && depth == 0 && (k == "$defs" || k == "definitions")) {
                    collect_refs(v, refs, queue, depth + 1, skip_root_defs);
                }
            }
        }
        Value::Array(arr) => {
            for item in arr {
                collect_refs(item, refs, queue, depth + 1, skip_root_defs);
            }
        }
        _ => {}
    }
}

fn compact_schema_in_place(
    schema: &mut Value,
    max_bytes: usize,
    enforce_root: bool,
) -> Result<(), SchemaBuildError> {
    for stage in 0..4u8 {
        match stage {
            0 => walk_schema_mut(schema, 0, MAX_SCHEMA_TRAVERSAL_DEPTH, &mut |map, depth| {
                if depth > 0 {
                    let (_d, _t) = (map.remove("description"), map.remove("title"));
                }
                true
            }),
            1 => {
                if let Some(map) = schema.as_object_mut() {
                    let (_a, _b) = (map.remove("$defs"), map.remove("definitions"));
                }
                walk_schema_mut(schema, 0, MAX_SCHEMA_TRAVERSAL_DEPTH, &mut |map, depth| {
                    if !map.contains_key("$ref") {
                        return true;
                    }
                    if depth == 0 && enforce_root {
                        set_container(map, "object", "properties");
                    } else {
                        map.clear();
                    }
                    false
                });
            }
            2 => walk_schema_mut(
                schema,
                0,
                MAX_COMPACT_SCHEMA_DEPTH + 1,
                &mut |map, depth| {
                    if depth < MAX_COMPACT_SCHEMA_DEPTH {
                        return true;
                    }
                    let ty = map.get("type").and_then(Value::as_str);
                    if ty == Some("array") || map.contains_key("items") {
                        set_container(map, "array", "items");
                    } else if ty == Some("object") || map.contains_key("properties") {
                        set_container(map, "object", "properties");
                    } else if map.contains_key("anyOf")
                        || map.contains_key("oneOf")
                        || map.contains_key("allOf")
                    {
                        map.clear();
                    }
                    false
                },
            ),
            _ => walk_schema_mut(schema, 0, MAX_SCHEMA_TRAVERSAL_DEPTH, &mut |map, _| {
                for key in ["anyOf", "oneOf", "allOf"] {
                    let _r = map.remove(key);
                }
                true
            }),
        }
        if serialized_json_len(schema)? <= max_bytes {
            break;
        }
    }
    Ok(())
}
