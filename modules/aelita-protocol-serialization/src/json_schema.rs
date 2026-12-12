//! 跨协议只读零拷贝 JSON Schema 严格校验器（`Value`、`BTreeMap`、`InputSchema` 与 `RawJson` 均零 DOM 分配直验）。

use std::collections::{BTreeMap, HashSet};

use aelita_protocol::anthropic::types::tools::InputSchema;
use serde::ser::Error as SerializeError;
use serde_json::{Map, Value};

use crate::fast_json::{
    MAX_JSON_DEPTH, detect_avx2, parse_hex4, parse_json_string, skip_json_value, skip_ws,
};

const MAX_SCHEMA_DEPTH: usize = 64;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum SchemaDialect {
    OpenAiStrict,
    AnthropicStrict,
}

trait SchemaObjectView {
    fn field_count(&self) -> usize;
    fn get_field(&self, key: &str) -> Option<&Value>;
    fn contains_field(&self, key: &str) -> bool;
    fn for_each_entry<E>(&self, f: impl FnMut(&str, &Value) -> Result<(), E>) -> Result<(), E>;
}

impl SchemaObjectView for Map<String, Value> {
    fn field_count(&self) -> usize {
        self.len()
    }
    fn get_field(&self, key: &str) -> Option<&Value> {
        self.get(key)
    }
    fn contains_field(&self, key: &str) -> bool {
        self.contains_key(key)
    }
    fn for_each_entry<E>(&self, mut f: impl FnMut(&str, &Value) -> Result<(), E>) -> Result<(), E> {
        for (k, v) in self {
            f(k.as_str(), v)?;
        }
        Ok(())
    }
}

impl SchemaObjectView for BTreeMap<String, Value> {
    fn field_count(&self) -> usize {
        self.len()
    }
    fn get_field(&self, key: &str) -> Option<&Value> {
        self.get(key)
    }
    fn contains_field(&self, key: &str) -> bool {
        self.contains_key(key)
    }
    fn for_each_entry<E>(&self, mut f: impl FnMut(&str, &Value) -> Result<(), E>) -> Result<(), E> {
        for (k, v) in self {
            f(k.as_str(), v)?;
        }
        Ok(())
    }
}

fn validate_object_root_type<E: SerializeError, M: SchemaObjectView>(map: &M) -> Result<(), E> {
    if map.get_field("type").and_then(Value::as_str) != Some("object") {
        return Err(E::custom(
            "structured output json_schema root must declare \"type\": \"object\"",
        ));
    }
    Ok(())
}

pub(crate) fn validate_root_object_schema<E: SerializeError>(value: &Value) -> Result<(), E> {
    let Some(map) = value.as_object() else {
        return Err(E::custom(
            "structured output json_schema root must be a JSON object",
        ));
    };
    validate_object_root_type(map)
}

pub(crate) fn validate_value_strict_schema<E: SerializeError>(
    value: &Value,
    dialect: SchemaDialect,
) -> Result<(), E> {
    let Some(map) = value.as_object() else {
        return Err(E::custom(
            "structured output json_schema root must be a JSON object",
        ));
    };
    validate_object_root_type(map)?;
    validate_object_view(map, 0, dialect)
}

pub(crate) fn validate_map_strict_schema<E: SerializeError>(
    map: &BTreeMap<String, Value>,
    dialect: SchemaDialect,
) -> Result<(), E> {
    validate_object_root_type(map)?;
    validate_object_view(map, 0, dialect)
}

pub(crate) fn validate_anthropic_input_schema<E: SerializeError>(
    schema: &InputSchema,
) -> Result<(), E> {
    if schema
        .extra
        .get("additionalProperties")
        .and_then(Value::as_bool)
        != Some(false)
    {
        return Err(ap_error(SchemaDialect::AnthropicStrict));
    }
    validate_object_anthropic_rules(&schema.extra)?;
    match schema.properties.as_ref() {
        Some(props) => {
            for sub in props.values() {
                validate_value_node(sub, 1, SchemaDialect::AnthropicStrict)?;
            }
        }
        None => {
            // `properties` 为空时无需递归子属性。
        }
    }
    validate_object_children(&schema.extra, 1, SchemaDialect::AnthropicStrict)
}

pub(crate) fn validate_raw_strict_schema<E: SerializeError>(
    raw: &str,
    dialect: SchemaDialect,
) -> Result<(), E> {
    RawSchemaValidator {
        bytes: raw.as_bytes(),
        avx2: detect_avx2(),
        dialect,
    }
    .validate_root()
}

pub(crate) fn validate_raw_root_object_schema<E: SerializeError>(raw: &str) -> Result<(), E> {
    RawSchemaValidator {
        bytes: raw.as_bytes(),
        avx2: detect_avx2(),
        dialect: SchemaDialect::AnthropicStrict,
    }
    .validate_root_object_only()
}

pub(crate) fn validate_raw_json_object<E: SerializeError>(raw: &str) -> Result<(), E> {
    let validator = RawSchemaValidator {
        bytes: raw.as_bytes(),
        avx2: detect_avx2(),
        dialect: SchemaDialect::OpenAiStrict,
    };
    let start = skip_ws(validator.bytes, 0);
    let end = validator.skip(start, 0)?;
    if skip_ws(validator.bytes, end) != validator.bytes.len() {
        return Err(bad_raw_json());
    }
    if validator.bytes.get(start) != Some(&b'{') {
        return Err(E::custom("tool parameters schema must be a JSON object"));
    }
    Ok(())
}

fn ap_error<E: SerializeError>(dialect: SchemaDialect) -> E {
    E::custom(match dialect {
        SchemaDialect::OpenAiStrict => {
            "OpenAI strict json_schema requires \"additionalProperties\": false on every object"
        }
        SchemaDialect::AnthropicStrict => {
            "Anthropic json_schema requires \"additionalProperties\": false on every object"
        }
    })
}

const ANTHROPIC_FORBIDDEN_KEYWORDS: &[&[u8]] = &[
    b"minimum",
    b"maximum",
    b"exclusiveMinimum",
    b"exclusiveMaximum",
    b"multipleOf",
    b"minLength",
    b"maxLength",
    b"maxItems",
    b"uniqueItems",
    b"minProperties",
    b"maxProperties",
    b"patternProperties",
    b"unevaluatedProperties",
    b"propertyNames",
    b"oneOf",
    b"not",
];

const ANTHROPIC_SUPPORTED_FORMATS: &[&[u8]] = &[
    b"date-time",
    b"time",
    b"date",
    b"duration",
    b"email",
    b"hostname",
    b"uri",
    b"ipv4",
    b"ipv6",
    b"uuid",
];

fn is_anthropic_forbidden_keyword(key: &[u8]) -> bool {
    ANTHROPIC_FORBIDDEN_KEYWORDS.contains(&key)
}

fn is_anthropic_supported_format(fmt: &[u8]) -> bool {
    ANTHROPIC_SUPPORTED_FORMATS.contains(&fmt)
}

// ── serde_json::Value / BTreeMap 只读校验路径 ──────────────────────────────

fn validate_value_node<E: SerializeError>(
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
    validate_object_view(map, depth, dialect)
}

fn validate_object_view<E: SerializeError, M: SchemaObjectView>(
    map: &M,
    depth: usize,
    dialect: SchemaDialect,
) -> Result<(), E> {
    if depth >= MAX_SCHEMA_DEPTH {
        return Err(E::custom("json_schema exceeds maximum nesting depth of 64"));
    }
    let is_obj = match map.get_field("type") {
        Some(Value::String(s)) => s == "object",
        Some(Value::Array(arr)) => arr.iter().any(|v| v.as_str() == Some("object")),
        Some(Value::Null | Value::Bool(_) | Value::Number(_) | Value::Object(_)) => false,
        None => map.contains_field("properties"),
    };
    if is_obj
        && map
            .get_field("additionalProperties")
            .and_then(Value::as_bool)
            != Some(false)
    {
        return Err(ap_error(dialect));
    }
    match dialect {
        SchemaDialect::OpenAiStrict => validate_object_openai_rules(map, is_obj, depth)?,
        SchemaDialect::AnthropicStrict => validate_object_anthropic_rules(map)?,
    }
    validate_object_children(map, depth + 1, dialect)
}

fn validate_object_children<E: SerializeError, M: SchemaObjectView>(
    map: &M,
    next: usize,
    dialect: SchemaDialect,
) -> Result<(), E> {
    for key in ["properties", "$defs", "definitions"] {
        match map.get_field(key).and_then(Value::as_object) {
            Some(obj) => {
                for sub in obj.values() {
                    validate_value_node(sub, next, dialect)?;
                }
            }
            None => {
                // 不含对应映射容器字段时跳过。
            }
        }
    }
    match map.get_field("items") {
        Some(items @ Value::Object(_)) => validate_value_node(items, next, dialect)?,
        Some(Value::Array(arr)) => {
            for sub in arr {
                validate_value_node(sub, next, dialect)?;
            }
        }
        Some(Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_)) | None => {
            // `items` 非对象/数组或未声明，无子 Schema 需要递归。
        }
    }
    for key in ["prefixItems", "anyOf", "allOf"] {
        match map.get_field(key).and_then(Value::as_array) {
            Some(arr) => {
                for sub in arr {
                    validate_value_node(sub, next, dialect)?;
                }
            }
            None => {
                // 不含对应数组容器字段时跳过。
            }
        }
    }
    Ok(())
}

// 两条输入路径使用同一套严格模式关键字约束。嵌套 anyOf 可用，根节点不可用。
fn validate_openai_keyword<E: SerializeError>(key: &[u8], depth: usize) -> Result<(), E> {
    match key {
        b"anyOf" if depth == 0 => Err(E::custom("OpenAI strict json_schema forbids root anyOf")),
        b"oneOf" | b"allOf" | b"not" | b"dependentRequired" | b"dependentSchemas" | b"if"
        | b"then" | b"else" => Err(E::custom(format!(
            "OpenAI strict json_schema does not support {}",
            String::from_utf8_lossy(key)
        ))),
        _ => Ok(()),
    }
}

fn validate_object_openai_rules<E: SerializeError, M: SchemaObjectView>(
    map: &M,
    is_obj: bool,
    depth: usize,
) -> Result<(), E> {
    if map.contains_field("$ref") && map.field_count() > 1 {
        return Err(E::custom(
            "OpenAI strict json_schema forbids sibling keywords alongside \"$ref\"",
        ));
    }
    map.for_each_entry(|key, _| validate_openai_keyword(key.as_bytes(), depth))?;
    if !is_obj {
        return Ok(());
    }
    let props = match map.get_field("properties") {
        Some(Value::Object(props)) => Some(props),
        Some(_) => return Err(E::custom("OpenAI strict properties must be an object")),
        None => None,
    };
    let required = match map.get_field("required") {
        Some(Value::Array(items)) => Some(items),
        Some(_) => return Err(missing_req_err()),
        None => None,
    };
    if props.map_or(0, Map::len) != required.map_or(0, Vec::len) {
        return Err(missing_req_err());
    }
    let Some(props) = props else {
        return Ok(());
    };
    let req_set = required.filter(|a| a.len() > 8).map(|a| {
        a.iter()
            .filter_map(Value::as_str)
            .collect::<HashSet<&str>>()
    });
    for k in props.keys() {
        let found = match &req_set {
            Some(set) => set.contains(k.as_str()),
            None => required.is_some_and(|a| a.iter().any(|v| v.as_str() == Some(k.as_str()))),
        };
        if !found {
            return Err(E::custom(format!(
                "OpenAI strict json_schema requires property \"{k}\" to be listed in \"required\""
            )));
        }
    }
    Ok(())
}

fn validate_object_anthropic_rules<E: SerializeError, M: SchemaObjectView>(
    map: &M,
) -> Result<(), E> {
    map.for_each_entry(|key, val| {
        if is_anthropic_forbidden_keyword(key.as_bytes()) {
            return Err(E::custom(format!(
                "Anthropic json_schema does not support keyword \"{key}\""
            )));
        }
        if key == "minItems" && val.as_u64().is_none_or(|n| n > 1) {
            return Err(E::custom(
                "Anthropic json_schema only supports \"minItems\" values 0 or 1",
            ));
        }
        if key == "format" {
            match val.as_str() {
                Some(fmt) if !is_anthropic_supported_format(fmt.as_bytes()) => {
                    return Err(E::custom(format!(
                        "Anthropic json_schema does not support string format \"{fmt}\""
                    )));
                }
                Some(_) | None => {
                    // 受支持的格式值或非字符串值交由上层 Schema 语义处理。
                }
            }
        }
        Ok(())
    })
}

// ── RawJson 零分配流式递归下降严格校验器 ───────────────────────────────────

#[derive(Clone, Copy)]
struct JsonStr {
    start: usize,
    end: usize,
    escaped: bool,
}

impl JsonStr {
    #[inline]
    fn parse(bytes: &[u8], pos: usize, avx2: bool) -> Option<(Self, usize)> {
        let (next, escaped) = parse_json_string(bytes, pos, avx2)?;
        Some((
            Self {
                start: pos + 1,
                end: next - 1,
                escaped,
            },
            next,
        ))
    }

    #[inline]
    fn raw(self, bytes: &[u8]) -> Option<&[u8]> {
        bytes.get(self.start..self.end)
    }

    #[inline]
    fn chars(self, bytes: &[u8]) -> JsonChars<'_> {
        JsonChars {
            bytes,
            pos: self.start,
            end: self.end,
        }
    }

    #[inline]
    fn eq_json(self, other: Self, bytes: &[u8]) -> bool {
        if !self.escaped && !other.escaped {
            self.raw(bytes) == other.raw(bytes)
        } else {
            self.chars(bytes).eq(other.chars(bytes))
        }
    }

    #[inline]
    fn hash(self, bytes: &[u8]) -> u64 {
        let mut h = 0xcbf2_9ce4_8422_2325u64;
        let mut mix = |b: u8| {
            h ^= u64::from(b);
            h = h.wrapping_mul(0x0000_0100_0000_01b3);
        };
        if !self.escaped {
            match self.raw(bytes) {
                Some(raw) => {
                    for &b in raw {
                        mix(b);
                    }
                }
                None => {
                    // 越界片段无法匹配任何已解析键，保持初始 FNV 偏移。
                }
            }
        } else {
            let mut tmp = [0u8; 4];
            for ch in self.chars(bytes) {
                for &b in ch.encode_utf8(&mut tmp).as_bytes() {
                    mix(b);
                }
            }
        }
        h
    }

    fn decode_short<'b>(self, bytes: &[u8], buf: &'b mut [u8]) -> Option<&'b [u8]> {
        let (mut len, mut tmp) = (0usize, [0u8; 4]);
        for ch in self.chars(bytes) {
            let enc = ch.encode_utf8(&mut tmp).as_bytes();
            buf.get_mut(len..len + enc.len())?.copy_from_slice(enc);
            len += enc.len();
        }
        buf.get(..len)
    }
}

struct JsonChars<'a> {
    bytes: &'a [u8],
    pos: usize,
    end: usize,
}

impl Iterator for JsonChars<'_> {
    type Item = char;

    fn next(&mut self) -> Option<char> {
        if self.pos >= self.end {
            return None;
        }
        let b = *self.bytes.get(self.pos)?;
        if b == b'\\' {
            let esc = *self.bytes.get(self.pos + 1)?;
            self.pos += 2;
            match esc {
                b'"' => Some('"'),
                b'\\' => Some('\\'),
                b'/' => Some('/'),
                b'b' => Some('\u{0008}'),
                b'f' => Some('\u{000C}'),
                b'n' => Some('\n'),
                b'r' => Some('\r'),
                b't' => Some('\t'),
                b'u' => {
                    let hi = parse_hex4(self.bytes, self.pos)?;
                    self.pos += 4;
                    if (0xD800..=0xDBFF).contains(&hi) {
                        let lo = parse_hex4(self.bytes, self.pos + 2)?;
                        self.pos += 6;
                        char::from_u32(
                            0x10000 + ((u32::from(hi - 0xD800) << 10) | u32::from(lo - 0xDC00)),
                        )
                    } else {
                        char::from_u32(u32::from(hi))
                    }
                }
                _ => None,
            }
        } else if b < 0x80 {
            self.pos += 1;
            Some(char::from(b))
        } else {
            let (mask, n) = if b < 0xE0 {
                (0x1F, 2)
            } else if b < 0xF0 {
                (0x0F, 3)
            } else {
                (0x07, 4)
            };
            let mut cp = u32::from(b & mask);
            for k in 1..n {
                cp = (cp << 6) | u32::from(*self.bytes.get(self.pos + k)? & 0x3F);
            }
            self.pos += n;
            char::from_u32(cp)
        }
    }
}

enum Delim {
    Next(usize),
    End(usize),
}

#[inline]
fn next_delim(bytes: &[u8], pos: usize, close: u8) -> Option<Delim> {
    let a = skip_ws(bytes, pos);
    match bytes.get(a) {
        Some(&b',') => Some(Delim::Next(skip_ws(bytes, a + 1))),
        Some(&c) if c == close => Some(Delim::End(a + 1)),
        Some(_) | None => None,
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RawTypeState {
    Missing,
    ObjectString,
    ObjectInArray,
    Other,
}

fn bad_raw_json<E: SerializeError>() -> E {
    E::custom("invalid raw tool schema JSON")
}

struct RawSchemaValidator<'a> {
    bytes: &'a [u8],
    avx2: bool,
    dialect: SchemaDialect,
}

impl<'a> RawSchemaValidator<'a> {
    #[inline]
    fn skip<E: SerializeError>(&self, pos: usize, depth: usize) -> Result<usize, E> {
        skip_json_value(self.bytes, pos, depth, self.avx2).ok_or_else(bad_raw_json)
    }

    #[inline]
    fn decode<'b>(&self, s: JsonStr, buf: &'b mut [u8]) -> Option<&'b [u8]>
    where
        'a: 'b,
    {
        if !s.escaped {
            s.raw(self.bytes)
        } else {
            s.decode_short(self.bytes, buf)
        }
    }

    fn validate_root<E: SerializeError>(&self) -> Result<(), E> {
        let start = skip_ws(self.bytes, 0);
        if self.bytes.get(start) != Some(&b'{') {
            let end = self.skip(start, 0)?;
            if skip_ws(self.bytes, end) != self.bytes.len() {
                return Err(bad_raw_json());
            }
            return Err(E::custom(
                "structured output json_schema root must be a JSON object",
            ));
        }
        let (end, root_is_obj) = self.validate_object(start, 0, 0)?;
        if skip_ws(self.bytes, end) != self.bytes.len() {
            return Err(bad_raw_json());
        }
        if !root_is_obj {
            return Err(E::custom(
                "structured output json_schema root must declare \"type\": \"object\"",
            ));
        }
        Ok(())
    }

    fn validate_root_object_only<E: SerializeError>(&self) -> Result<(), E> {
        let start = skip_ws(self.bytes, 0);
        if self.bytes.get(start) != Some(&b'{') {
            let end = self.skip(start, 0)?;
            if skip_ws(self.bytes, end) != self.bytes.len() {
                return Err(bad_raw_json());
            }
            return Err(E::custom(
                "structured output json_schema root must be a JSON object",
            ));
        }
        let mut i = skip_ws(self.bytes, start + 1);
        let mut tstate = RawTypeState::Missing;
        if self.bytes.get(i) == Some(&b'}') {
            i += 1;
        } else {
            loop {
                let (key, ak) =
                    JsonStr::parse(self.bytes, i, self.avx2).ok_or_else(bad_raw_json)?;
                let colon = skip_ws(self.bytes, ak);
                if self.bytes.get(colon) != Some(&b':') {
                    return Err(bad_raw_json());
                }
                let vs = skip_ws(self.bytes, colon + 1);
                let mut key_buf = [0u8; 8];
                let ve = if self.decode(key, &mut key_buf) == Some(b"type") {
                    self.parse_type_field(vs, 1, &mut tstate)?
                } else {
                    self.skip(vs, 1)?
                };
                match next_delim(self.bytes, ve, b'}').ok_or_else(bad_raw_json)? {
                    Delim::Next(n) => i = n,
                    Delim::End(e) => {
                        i = e;
                        break;
                    }
                }
            }
        }
        if skip_ws(self.bytes, i) != self.bytes.len() {
            return Err(bad_raw_json());
        }
        if tstate != RawTypeState::ObjectString {
            return Err(E::custom(
                "structured output json_schema root must declare \"type\": \"object\"",
            ));
        }
        Ok(())
    }

    fn validate_node<E: SerializeError>(
        &self,
        pos: usize,
        sdepth: usize,
        jdepth: usize,
    ) -> Result<usize, E> {
        if sdepth >= MAX_SCHEMA_DEPTH {
            return Err(E::custom("json_schema exceeds maximum nesting depth of 64"));
        }
        let pos = skip_ws(self.bytes, pos);
        if self.bytes.get(pos) == Some(&b'{') {
            Ok(self.validate_object(pos, sdepth, jdepth)?.0)
        } else {
            self.skip(pos, jdepth)
        }
    }

    fn validate_object<E: SerializeError>(
        &self,
        open: usize,
        sdepth: usize,
        jdepth: usize,
    ) -> Result<(usize, bool), E> {
        if jdepth >= MAX_JSON_DEPTH {
            return Err(bad_raw_json());
        }
        let mut i = skip_ws(self.bytes, open + 1);
        let (mut fields, mut has_ref, mut ap_false, mut has_props) = (0usize, false, false, false);
        let (mut tstate, mut props_open, mut req_open) = (RawTypeState::Missing, None, None);
        let (cj, cs) = (jdepth + 1, sdepth + 1);
        if self.bytes.get(i) == Some(&b'}') {
            i += 1;
        } else {
            loop {
                let (key, ak) =
                    JsonStr::parse(self.bytes, i, self.avx2).ok_or_else(bad_raw_json)?;
                let colon = skip_ws(self.bytes, ak);
                if self.bytes.get(colon) != Some(&b':') {
                    return Err(bad_raw_json());
                }
                let vs = skip_ws(self.bytes, colon + 1);
                fields += 1;
                let mut key_buf = [0u8; 24];
                let decoded_key = self.decode(key, &mut key_buf);
                let ve = match decoded_key {
                    Some(kb) => {
                        if self.dialect == SchemaDialect::OpenAiStrict {
                            validate_openai_keyword(kb, sdepth)?;
                        }
                        if self.dialect == SchemaDialect::AnthropicStrict
                            && is_anthropic_forbidden_keyword(kb)
                        {
                            return Err(E::custom(
                                "Anthropic json_schema contains an unsupported keyword",
                            ));
                        }
                        match kb {
                            b"type" => self.parse_type_field(vs, cj, &mut tstate)?,
                            b"additionalProperties" => {
                                let e = self.skip(vs, cj)?;
                                ap_false = self.bytes.get(vs..e) == Some(b"false");
                                e
                            }
                            b"properties" => {
                                has_props = true;
                                if self.bytes.get(vs) == Some(&b'{') {
                                    props_open = Some(vs);
                                    self.validate_schema_container(vs, cs, cj, true)?
                                } else {
                                    if self.dialect == SchemaDialect::OpenAiStrict {
                                        return Err(E::custom(
                                            "OpenAI strict properties must be an object",
                                        ));
                                    }
                                    props_open = None;
                                    self.skip(vs, cj)?
                                }
                            }
                            b"$defs" | b"definitions" if self.bytes.get(vs) == Some(&b'{') => {
                                self.validate_schema_container(vs, cs, cj, true)?
                            }
                            b"required" => {
                                let e = self.skip(vs, cj)?;
                                req_open = (self.bytes.get(vs) == Some(&b'[')).then_some(vs);
                                if self.dialect == SchemaDialect::OpenAiStrict && req_open.is_none()
                                {
                                    return Err(missing_req_err());
                                }
                                e
                            }
                            b"items" => match self.bytes.get(vs) {
                                Some(&b'{') => self.validate_node(vs, cs, cj)?,
                                Some(&b'[') => self.validate_schema_container(vs, cs, cj, false)?,
                                Some(_) | None => self.skip(vs, cj)?,
                            },
                            b"prefixItems" | b"anyOf" | b"allOf" if self.bytes.get(vs) == Some(&b'[') => {
                                self.validate_schema_container(vs, cs, cj, false)?
                            }
                            b"$ref" => {
                                has_ref = true;
                                self.skip(vs, cj)?
                            }
                            b"minItems" if self.dialect == SchemaDialect::AnthropicStrict => {
                                let e = self.skip(vs, cj)?;
                                let raw_num = self.bytes.get(vs..e);
                                if raw_num != Some(b"0") && raw_num != Some(b"1") {
                                    return Err(E::custom(
                                        "Anthropic json_schema only supports \"minItems\" values 0 or 1",
                                    ));
                                }
                                e
                            }
                            b"format"
                                if self.dialect == SchemaDialect::AnthropicStrict
                                    && self.bytes.get(vs) == Some(&b'"') =>
                            {
                                let (fs, e) = JsonStr::parse(self.bytes, vs, self.avx2)
                                    .ok_or_else(bad_raw_json)?;
                                let mut fbuf = [0u8; 16];
                                let supported = match self.decode(fs, &mut fbuf) {
                                    Some(fmt) => is_anthropic_supported_format(fmt),
                                    None => false,
                                };
                                if !supported {
                                    return Err(E::custom(
                                        "Anthropic json_schema contains an unsupported string format",
                                    ));
                                }
                                e
                            }
                            _ => self.skip(vs, cj)?,
                        }
                    }
                    None => self.skip(vs, cj)?,
                };
                match next_delim(self.bytes, ve, b'}').ok_or_else(bad_raw_json)? {
                    Delim::Next(n) => i = n,
                    Delim::End(e) => {
                        i = e;
                        break;
                    }
                }
            }
        }
        let is_obj = match tstate {
            RawTypeState::ObjectString | RawTypeState::ObjectInArray => true,
            RawTypeState::Missing => has_props,
            RawTypeState::Other => false,
        };
        if is_obj && !ap_false {
            return Err(ap_error(self.dialect));
        }
        if self.dialect == SchemaDialect::OpenAiStrict {
            if has_ref && fields > 1 {
                return Err(E::custom(
                    "OpenAI strict json_schema forbids sibling keywords alongside \"$ref\"",
                ));
            }
            if is_obj {
                check_raw_props_required::<E>(self.bytes, props_open, req_open, self.avx2)?;
            }
        }
        Ok((i, tstate == RawTypeState::ObjectString))
    }

    fn parse_type_field<E: SerializeError>(
        &self,
        vs: usize,
        jdepth: usize,
        state: &mut RawTypeState,
    ) -> Result<usize, E> {
        match self.bytes.get(vs) {
            Some(&b'"') => {
                let (s, e) = JsonStr::parse(self.bytes, vs, self.avx2).ok_or_else(bad_raw_json)?;
                let mut buf = [0u8; 8];
                *state = if self.decode(s, &mut buf) == Some(b"object") {
                    RawTypeState::ObjectString
                } else {
                    RawTypeState::Other
                };
                Ok(e)
            }
            Some(&b'[') => {
                if jdepth >= MAX_JSON_DEPTH {
                    return Err(bad_raw_json());
                }
                let (mut i, mut has_obj) = (skip_ws(self.bytes, vs + 1), false);
                if self.bytes.get(i) == Some(&b']') {
                    i += 1;
                } else {
                    loop {
                        let e = if self.bytes.get(i) == Some(&b'"') {
                            let (s, end) = JsonStr::parse(self.bytes, i, self.avx2)
                                .ok_or_else(bad_raw_json)?;
                            let mut buf = [0u8; 8];
                            if self.decode(s, &mut buf) == Some(b"object") {
                                has_obj = true;
                            }
                            end
                        } else {
                            self.skip(i, jdepth + 1)?
                        };
                        match next_delim(self.bytes, e, b']').ok_or_else(bad_raw_json)? {
                            Delim::Next(n) => i = n,
                            Delim::End(end) => {
                                i = end;
                                break;
                            }
                        }
                    }
                }
                *state = if has_obj {
                    RawTypeState::ObjectInArray
                } else {
                    RawTypeState::Other
                };
                Ok(i)
            }
            Some(_) | None => {
                *state = RawTypeState::Other;
                self.skip(vs, jdepth)
            }
        }
    }

    fn validate_schema_container<E: SerializeError>(
        &self,
        open: usize,
        cs: usize,
        jdepth: usize,
        is_map: bool,
    ) -> Result<usize, E> {
        if jdepth >= MAX_JSON_DEPTH {
            return Err(bad_raw_json());
        }
        let (close, mut i) = (
            if is_map { b'}' } else { b']' },
            skip_ws(self.bytes, open + 1),
        );
        if self.bytes.get(i) == Some(&close) {
            return Ok(i + 1);
        }
        loop {
            let val_pos = if is_map {
                let colon = skip_ws(
                    self.bytes,
                    JsonStr::parse(self.bytes, i, self.avx2)
                        .ok_or_else(bad_raw_json)?
                        .1,
                );
                if self.bytes.get(colon) != Some(&b':') {
                    return Err(bad_raw_json());
                }
                colon + 1
            } else {
                i
            };
            let ve = self.validate_node(val_pos, cs, jdepth + 1)?;
            match next_delim(self.bytes, ve, close).ok_or_else(bad_raw_json)? {
                Delim::Next(n) => i = n,
                Delim::End(e) => return Ok(e),
            }
        }
    }
}

fn for_each_obj_key<E: SerializeError>(
    bytes: &[u8],
    open: usize,
    avx2: bool,
    mut f: impl FnMut(JsonStr) -> Result<(), E>,
) -> Result<usize, E> {
    let mut i = skip_ws(bytes, open + 1);
    let mut count = 0;
    if bytes.get(i) == Some(&b'}') {
        return Ok(count);
    }
    loop {
        let (key, ak) = JsonStr::parse(bytes, i, avx2).ok_or_else(bad_raw_json)?;
        f(key)?;
        count += 1;
        let start = skip_ws(bytes, skip_ws(bytes, ak) + 1);
        let end = skip_json_value(bytes, start, 0, avx2).ok_or_else(bad_raw_json)?;
        match next_delim(bytes, end, b'}').ok_or_else(bad_raw_json)? {
            Delim::Next(n) => i = n,
            Delim::End(_) => return Ok(count),
        }
    }
}

// required 的成员必须全是字符串，非字符串不能从计数中悄悄消失。
fn for_each_arr_str<E: SerializeError>(
    bytes: &[u8],
    open: usize,
    avx2: bool,
    mut f: impl FnMut(JsonStr),
) -> Result<(), E> {
    let mut i = skip_ws(bytes, open + 1);
    if bytes.get(i) == Some(&b']') {
        return Ok(());
    }
    loop {
        let (key, end) = JsonStr::parse(bytes, i, avx2).ok_or_else(missing_req_err)?;
        f(key);
        match next_delim(bytes, end, b']').ok_or_else(bad_raw_json)? {
            Delim::Next(next) => i = next,
            Delim::End(_) => return Ok(()),
        }
    }
}

fn missing_req_err<E: SerializeError>() -> E {
    E::custom("OpenAI strict json_schema requires exactly the declared properties in \"required\"")
}

fn check_raw_props_required<E: SerializeError>(
    bytes: &[u8],
    props_open: Option<usize>,
    req_open: Option<usize>,
    avx2: bool,
) -> Result<(), E> {
    let Some(props_open) = props_open.filter(|&p| bytes.get(skip_ws(bytes, p + 1)) != Some(&b'}'))
    else {
        return if req_open.is_some_and(|r| bytes.get(skip_ws(bytes, r + 1)) != Some(&b']')) {
            Err(missing_req_err())
        } else {
            Ok(())
        };
    };
    let Some(rs) = req_open else {
        return Err(missing_req_err());
    };
    const SMALL: usize = 16;
    let (mut small, mut count) = (
        [JsonStr {
            start: 0,
            end: 0,
            escaped: false,
        }; SMALL],
        0usize,
    );
    for_each_arr_str(bytes, rs, avx2, |s| {
        if count < SMALL {
            small[count] = s;
        }
        count += 1;
    })?;
    let property_count = if count <= SMALL {
        let slice = &small[..count];
        for_each_obj_key(bytes, props_open, avx2, |p| {
            if slice.iter().any(|r| r.eq_json(p, bytes)) {
                Ok(())
            } else {
                Err(missing_req_err())
            }
        })
    } else if count <= 256 && bytes.len() <= (u32::MAX as usize >> 1) {
        check_props_stack_hash(bytes, props_open, rs, avx2)
    } else {
        for_each_obj_key(bytes, props_open, avx2, |p| {
            let mut found = false;
            for_each_arr_str(bytes, rs, avx2, |r| {
                if !found && r.eq_json(p, bytes) {
                    found = true;
                }
            })?;
            if found {
                Ok(())
            } else {
                Err(missing_req_err())
            }
        })
    }?;
    if property_count != count {
        return Err(missing_req_err());
    }
    Ok(())
}

#[inline(never)]
fn check_props_stack_hash<E: SerializeError>(
    bytes: &[u8],
    props_open: usize,
    req_open: usize,
    avx2: bool,
) -> Result<usize, E> {
    const CAP: usize = 512;
    const MASK: usize = CAP - 1;
    let mut table = [(u32::MAX, 0u32); CAP];
    let dec = |s: (u32, u32)| JsonStr {
        start: s.0 as usize,
        end: (s.1 >> 1) as usize,
        escaped: (s.1 & 1) != 0,
    };
    for_each_arr_str(bytes, req_open, avx2, |s| {
        let mut idx = (s.hash(bytes) as usize) & MASK;
        while table[idx].0 != u32::MAX {
            if dec(table[idx]).eq_json(s, bytes) {
                return;
            }
            idx = (idx + 1) & MASK;
        }
        table[idx] = (s.start as u32, ((s.end as u32) << 1) | u32::from(s.escaped));
    })?;
    for_each_obj_key(bytes, props_open, avx2, |prop| {
        let mut idx = (prop.hash(bytes) as usize) & MASK;
        while table[idx].0 != u32::MAX {
            if dec(table[idx]).eq_json(prop, bytes) {
                return Ok(());
            }
            idx = (idx + 1) & MASK;
        }
        Err(missing_req_err())
    })
}
