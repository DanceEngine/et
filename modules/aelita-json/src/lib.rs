//! JSON 快速序列化、紧凑格式化与只读校验。
//!
//! [`serialize_into`] 复用调用方的字节缓冲区，[`to_vec`] 返回新缓冲区。
//! [`to_writer`] 直接将同一份 JSON 写入外部流。
//! [`JsonText`] 将参数写入 JSON 字符串字段，[`ToolSchemaRef`] 将 Schema 写为原生 JSON 值。
//! 序列化 `serde_json::value::RawValue` 时先按 [`validate_json`] 检查，再逐字节保留原文。
//!
//! 语法错误提供字节偏移。Schema 校验检查工具及结构化输出的方言约束，
//! 以 JSON Pointer 定位错误，不解析外部引用，也不对实例执行 Schema 匹配。

mod fast_json;
mod format;
mod json_schema;
mod scan;
mod schema_input;
mod serialize;

// 沿用 Serde 的值类型与序列化错误，协议模型可以直接借用原有数据。
pub use serde_json::{Error, Value};

pub use fast_json::{
    JsonError, JsonErrorKind, MAX_JSON_DEPTH, is_json_whitespace, is_valid_json, validate_json,
    validate_raw_json_object,
};
pub use format::{JsonText, fmt_json_map, fmt_json_value};
pub use json_schema::{
    CheckedSchemaRef, MAX_SCHEMA_DEPTH, SchemaDialect, SchemaError, SchemaErrorKind, ToolSchemaRef,
    schema_matches_map, validate_anthropic_input_schema, validate_map_strict_schema,
    validate_raw_root_object_schema, validate_raw_strict_schema, validate_root_object_schema,
    validate_value_strict_schema,
};
pub use serialize::{FastJsonSerializer, serialize_into, to_vec, to_writer};
