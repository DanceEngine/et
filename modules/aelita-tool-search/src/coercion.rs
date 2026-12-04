//! MCP / 动态工具入参按 JSON Schema 自动类型纠偏（递归深度 <= 32、节点 <= 10,000）。

use serde_json::{Number, Value};

pub const MAX_COERCE_DEPTH: usize = 32;
pub const MAX_COERCE_NODES: usize = 10_000;

/// 按目标工具 JSON Schema 递归纠偏误字符串化的布尔/数字/数组/对象参数。
/// 返回 `true` 表示参数被原地改写（调用方须在有 `PreToolUse` Hook 时重新执行安全门控）。
pub fn coerce_arguments_by_schema(args: &mut Value, schema: &Value) -> bool {
    let mut visited = 0usize;
    coerce_node(args, schema, 0, &mut visited)
}

fn coerce_node(value: &mut Value, schema: &Value, depth: usize, visited: &mut usize) -> bool {
    if depth >= MAX_COERCE_DEPTH || *visited >= MAX_COERCE_NODES {
        return false;
    }
    *visited += 1;

    let Some(schema_map) = schema.as_object() else {
        return false;
    };
    let expected = schema_map.get("type").and_then(Value::as_str);

    let mut changed = false;
    if let Value::String(raw) = value {
        let trimmed = raw.trim();
        match expected {
            Some("boolean") => {
                if trimmed.eq_ignore_ascii_case("true") {
                    *value = Value::Bool(true);
                    return true;
                }
                if trimmed.eq_ignore_ascii_case("false") {
                    *value = Value::Bool(false);
                    return true;
                }
            }
            Some("integer") => {
                if let Ok(n) = trimmed.parse::<i64>() {
                    *value = Value::from(n);
                    return true;
                }
            }
            Some("number") => {
                if let Ok(n) = trimmed.parse::<f64>()
                    && n.is_finite()
                    && let Some(num) = Number::from_f64(n)
                {
                    *value = Value::Number(num);
                    return true;
                }
            }
            Some("array") if trimmed.starts_with('[') && trimmed.ends_with(']') => {
                if let Ok(parsed @ Value::Array(_)) = serde_json::from_str::<Value>(trimmed) {
                    *value = parsed;
                    changed = true;
                }
            }
            Some("object") if trimmed.starts_with('{') && trimmed.ends_with('}') => {
                if let Ok(parsed @ Value::Object(_)) = serde_json::from_str::<Value>(trimmed) {
                    *value = parsed;
                    changed = true;
                }
            }
            _ => {}
        }
    }

    match value {
        Value::Object(obj) => {
            if let Some(props) = schema_map.get("properties").and_then(Value::as_object) {
                for (key, val) in obj.iter_mut() {
                    if let Some(prop_schema) = props.get(key)
                        && coerce_node(val, prop_schema, depth + 1, visited)
                    {
                        changed = true;
                    }
                }
            }
        }
        Value::Array(items) => {
            if let Some(item_schema) = schema_map.get("items") {
                for item in items.iter_mut() {
                    if coerce_node(item, item_schema, depth + 1, visited) {
                        changed = true;
                    }
                }
            }
        }
        _ => {}
    }

    changed
}
