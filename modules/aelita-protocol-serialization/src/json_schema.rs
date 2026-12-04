//! 跨协议只读零拷贝 JSON Schema 严格校验器（原样借用 `&serde_json::Value`，不篡改输入）。

use serde::ser::Error as SerializeError;
use serde_json::{Map, Value};

const MAX_SCHEMA_DEPTH: usize = 64;

#[derive(Clone, Copy)]
enum SchemaDialect {
    OpenAiStrict,
    AnthropicStrict,
}

/// 校验结构化输出根 schema 必须为 JSON 对象且类型为 `"object"`。
pub(crate) fn validate_root_object_schema<E: SerializeError>(value: &Value) -> Result<(), E> {
    let Some(map) = value.as_object() else {
        return Err(E::custom(
            "structured output json_schema root must be a JSON object",
        ));
    };
    if map.get("type").and_then(Value::as_str) != Some("object") {
        return Err(E::custom(
            "structured output json_schema root must declare \"type\": \"object\"",
        ));
    }
    Ok(())
}

/// 校验 `OpenAI` `strict: true` 约束（只读递归遍历，零分配）。
pub(crate) fn validate_openai_strict_schema<E: SerializeError>(value: &Value) -> Result<(), E> {
    validate_root_object_schema(value)?;
    validate_node(value, 0, SchemaDialect::OpenAiStrict)
}

/// 校验 Anthropic `output_config.format` 与严格工具约束（只读递归遍历，零分配）。
pub(crate) fn validate_anthropic_strict_schema<E: SerializeError>(value: &Value) -> Result<(), E> {
    validate_root_object_schema(value)?;
    validate_node(value, 0, SchemaDialect::AnthropicStrict)
}

fn validate_node<E: SerializeError>(
    value: &Value,
    depth: usize,
    dialect: SchemaDialect,
) -> Result<(), E> {
    if depth >= MAX_SCHEMA_DEPTH {
        return Err(E::custom("json_schema exceeds maximum nesting depth of 64"));
    }
    let Some(map) = value.as_object() else {
        return Ok(());
    };

    if is_object_node(map)
        && map.get("additionalProperties").and_then(Value::as_bool) != Some(false)
    {
        return Err(E::custom(match dialect {
            SchemaDialect::OpenAiStrict => {
                "OpenAI strict json_schema requires \"additionalProperties\": false on every object"
            }
            SchemaDialect::AnthropicStrict => {
                "Anthropic json_schema requires \"additionalProperties\": false on every object"
            }
        }));
    }

    match dialect {
        SchemaDialect::OpenAiStrict => validate_openai_rules(map)?,
        SchemaDialect::AnthropicStrict => validate_anthropic_rules(map)?,
    }

    validate_children(map, depth + 1, dialect)
}

fn validate_openai_rules<E: SerializeError>(map: &Map<String, Value>) -> Result<(), E> {
    if map.contains_key("$ref") && map.len() > 1 {
        return Err(E::custom(
            "OpenAI strict json_schema forbids sibling keywords alongside \"$ref\"",
        ));
    }
    if map.contains_key("oneOf") {
        return Err(E::custom(
            "OpenAI strict json_schema does not support \"oneOf\"; use \"anyOf\"",
        ));
    }
    if is_object_node(map)
        && let Some(props) = map.get("properties").and_then(Value::as_object)
    {
        let required = map.get("required").and_then(Value::as_array);
        for prop_key in props.keys() {
            let listed = required.is_some_and(|arr| {
                arr.iter()
                    .any(|item| item.as_str() == Some(prop_key.as_str()))
            });
            if !listed {
                return Err(E::custom(format!(
                    "OpenAI strict json_schema requires property \"{prop_key}\" to be listed in \"required\""
                )));
            }
        }
    }
    Ok(())
}

fn validate_anthropic_rules<E: SerializeError>(map: &Map<String, Value>) -> Result<(), E> {
    for (key, val) in map {
        match key.as_str() {
            "minimum"
            | "maximum"
            | "exclusiveMinimum"
            | "exclusiveMaximum"
            | "multipleOf"
            | "minLength"
            | "maxLength"
            | "maxItems"
            | "uniqueItems"
            | "minProperties"
            | "maxProperties"
            | "patternProperties"
            | "unevaluatedProperties"
            | "propertyNames"
            | "oneOf"
            | "not" => {
                return Err(E::custom(format!(
                    "Anthropic json_schema does not support keyword \"{key}\""
                )));
            }
            "minItems" if val.as_u64().is_none_or(|n| n > 1) => {
                return Err(E::custom(
                    "Anthropic json_schema only supports \"minItems\" values 0 or 1",
                ));
            }
            "format"
                if val
                    .as_str()
                    .is_some_and(|fmt| !is_anthropic_supported_format(fmt)) =>
            {
                return Err(E::custom(format!(
                    "Anthropic json_schema does not support string format \"{}\"",
                    val.as_str().unwrap_or("")
                )));
            }
            _ => {}
        }
    }
    Ok(())
}

fn validate_children<E: SerializeError>(
    map: &Map<String, Value>,
    next_depth: usize,
    dialect: SchemaDialect,
) -> Result<(), E> {
    for obj_key in ["properties", "$defs", "definitions"] {
        if let Some(obj) = map.get(obj_key).and_then(Value::as_object) {
            for sub in obj.values() {
                validate_node(sub, next_depth, dialect)?;
            }
        }
    }
    match map.get("items") {
        Some(items @ Value::Object(_)) => validate_node(items, next_depth, dialect)?,
        Some(Value::Array(arr)) => {
            for sub in arr {
                validate_node(sub, next_depth, dialect)?;
            }
        }
        _ => {}
    }
    for arr_key in ["prefixItems", "anyOf", "allOf"] {
        if let Some(arr) = map.get(arr_key).and_then(Value::as_array) {
            for sub in arr {
                validate_node(sub, next_depth, dialect)?;
            }
        }
    }
    Ok(())
}

fn is_object_node(map: &Map<String, Value>) -> bool {
    match map.get("type") {
        Some(Value::String(s)) => s == "object",
        Some(Value::Array(arr)) => arr.iter().any(|v| v.as_str() == Some("object")),
        Some(_) => false,
        None => map.contains_key("properties"),
    }
}

fn is_anthropic_supported_format(fmt: &str) -> bool {
    matches!(
        fmt,
        "date-time"
            | "time"
            | "date"
            | "duration"
            | "email"
            | "hostname"
            | "uri"
            | "ipv4"
            | "ipv6"
            | "uuid"
    )
}
