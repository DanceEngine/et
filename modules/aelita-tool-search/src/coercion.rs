//! MCP / 动态工具入参按 JSON Schema 自动类型纠偏（递归深度 <= 32、节点 <= 10,000）。

use serde_json::{Map, Number, Value};

pub const MAX_COERCE_DEPTH: usize = 32;
pub const MAX_COERCE_NODES: usize = 10_000;
const MAX_COERCE_JSON_BYTES: usize = 256 * 1024;

pub fn coerce_arguments_by_schema(args: &mut Value, schema: &Value) -> bool {
    let mut visited = 0usize;
    coerce_node(args, schema, 0, &mut visited)
}
fn unwrap_nullable(schema: &Value) -> Option<&Map<String, Value>> {
    let map = schema.as_object()?;
    for key in ["anyOf", "oneOf"] {
        if let Some(branches) = map.get(key).and_then(Value::as_array) {
            let mut it = branches
                .iter()
                .filter(|b| b.get("type").and_then(Value::as_str) != Some("null"));
            if let (Some(only), None) = (it.next(), it.next()) {
                return only.as_object();
            }
        }
    }
    Some(map)
}
fn expected_type(schema: &Map<String, Value>) -> Option<&str> {
    match schema.get("type")? {
        Value::String(s) => Some(s.as_str()),
        Value::Array(arr) => {
            let mut it = arr
                .iter()
                .filter_map(Value::as_str)
                .filter(|&t| t != "null");
            match (it.next(), it.next()) {
                (Some(t), None) => Some(t),
                _ => None,
            }
        }
        _ => None,
    }
}
fn coerce_str(raw: &str, ty: &str) -> Option<Value> {
    let t = raw.trim();
    match ty {
        "boolean" if t.eq_ignore_ascii_case("true") => Some(Value::Bool(true)),
        "boolean" if t.eq_ignore_ascii_case("false") => Some(Value::Bool(false)),
        "integer" => {
            if let Ok(n) = t.parse::<i64>() {
                Some(Value::from(n))
            } else if let Ok(n) = t.parse::<u64>() {
                Some(Value::from(n))
            } else {
                None
            }
        }
        "number" => {
            if let Ok(n) = t.parse::<f64>()
                && n.is_finite()
            {
                Number::from_f64(n).map(Value::Number)
            } else {
                None
            }
        }
        "array" | "object" if t.len() <= MAX_COERCE_JSON_BYTES => {
            let is_arr = ty == "array";
            let ok = if is_arr {
                t.starts_with('[') && t.ends_with(']')
            } else {
                t.starts_with('{') && t.ends_with('}')
            };
            if ok
                && let Ok(v) = serde_json::from_str::<Value>(t)
                && (is_arr == v.is_array())
                && (!is_arr == v.is_object())
            {
                Some(v)
            } else {
                None
            }
        }
        _ => None,
    }
}
fn coerce_node(value: &mut Value, schema: &Value, depth: usize, visited: &mut usize) -> bool {
    if depth >= MAX_COERCE_DEPTH || *visited >= MAX_COERCE_NODES {
        return false;
    }
    *visited += 1;
    let Some(map) = unwrap_nullable(schema) else {
        return false;
    };
    let mut changed = false;
    if let Value::String(raw) = value
        && let Some(ty) = expected_type(map)
        && let Some(parsed) = coerce_str(raw, ty)
    {
        *value = parsed;
        changed = true;
        if !matches!(value, Value::Object(_) | Value::Array(_)) {
            return true;
        }
    }
    match value {
        Value::Object(obj) => {
            if let Some(props) = map.get("properties").and_then(Value::as_object) {
                for (k, v) in obj.iter_mut() {
                    if let Some(ps) = props.get(k)
                        && coerce_node(v, ps, depth + 1, visited)
                    {
                        changed = true;
                    }
                }
            }
        }
        Value::Array(items) => {
            if let Some(is) = map.get("items") {
                for item in items.iter_mut() {
                    if coerce_node(item, is, depth + 1, visited) {
                        changed = true;
                    }
                }
            }
        }
        _ => {}
    }
    changed
}
