//! 工具与结构化输出的 Schema 约束。只读遍历已知子 Schema，保留扩展字段原文。

use std::collections::BTreeMap;

use aelita_protocol::anthropic::types::tools::InputSchema;
use serde::{Serialize, Serializer, ser::Error as SerializeError};
use serde_json::Value;
use smallvec::SmallVec;
use thiserror::Error;

use crate::fast_json::{Cursor, JsonError, JsonString, validate_json, validate_raw_json_object};
use crate::schema_input::{Elements, Fields, Node};
use crate::serialize::serialize_validated_raw;

/// 根 Schema 占一层；properties 等容器本身不计入 Schema 层数。
pub const MAX_SCHEMA_DEPTH: usize = 64;

const OPENAI_FORBIDDEN: &[&str] = &[
    "oneOf",
    "allOf",
    "not",
    "dependentRequired",
    "dependentSchemas",
    "if",
    "then",
    "else",
];

const ANTHROPIC_FORBIDDEN: &[&str] = &[
    "minimum",
    "maximum",
    "exclusiveMinimum",
    "exclusiveMaximum",
    "multipleOf",
    "minLength",
    "maxLength",
    "maxItems",
    "uniqueItems",
    "minProperties",
    "maxProperties",
    "patternProperties",
    "unevaluatedProperties",
    "propertyNames",
    "oneOf",
    "not",
];

const ANTHROPIC_FORMATS: &[&str] = &[
    "date-time",
    "time",
    "date",
    "duration",
    "email",
    "hostname",
    "uri",
    "ipv4",
    "ipv6",
    "uuid",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SchemaDialect {
    OpenAiStrict,
    AnthropicStrict,
}

#[derive(Debug, PartialEq, Eq, Error)]
#[error("Schema #{path} {kind}")]
pub struct SchemaError {
    /// 从根节点开始的 JSON Pointer，空串表示根节点。
    pub path: String,
    #[source]
    pub kind: SchemaErrorKind,
}

#[derive(Debug, PartialEq, Eq, Error)]
pub enum SchemaErrorKind {
    #[error(transparent)]
    Json(#[from] JsonError),
    #[error("根节点必须是 JSON 对象")]
    ExpectedObject,
    #[error("根节点必须声明 \"type\": \"object\"")]
    RootType,
    #[error("超出 Schema 深度上限 {MAX_SCHEMA_DEPTH}")]
    DepthLimit,
    #[error("{0:?} 要求对象声明 \"additionalProperties\": false")]
    AdditionalProperties(SchemaDialect),
    #[error("OpenAI 严格模式要求 properties 为对象")]
    Properties,
    #[error("OpenAI 严格模式要求 required 与属性名一一对应")]
    Required,
    #[error("OpenAI 严格模式下 $ref 不能与其他关键字并列")]
    RefSiblings,
    #[error("{0:?} 不支持此处的关键字")]
    UnsupportedKeyword(SchemaDialect),
    #[error("Anthropic 仅支持 minItems 为 0 或 1")]
    MinItems,
    #[error("Anthropic 不支持此字符串格式")]
    Format,
    #[error("关键字重复")]
    DuplicateKeyword,
}

impl From<JsonError> for SchemaError {
    fn from(error: JsonError) -> Self {
        Self::from(SchemaErrorKind::Json(error))
    }
}

impl From<SchemaErrorKind> for SchemaError {
    fn from(kind: SchemaErrorKind) -> Self {
        Self {
            path: String::new(),
            kind,
        }
    }
}

impl SchemaError {
    /// 仅在报错回溯时构造路径，属性名按 JSON Pointer 规则转义。
    fn under(mut self, key: JsonString<'_>) -> Self {
        let mut segment = String::from("/");
        for ch in key.chars() {
            match ch {
                Ok('~') => segment.push_str("~0"),
                Ok('/') => segment.push_str("~1"),
                Ok(ch) => segment.push(ch),
                Err(error) => return error.into(),
            }
        }
        self.path.insert_str(0, &segment);
        self
    }

    fn field(kind: SchemaErrorKind, key: &str) -> Self {
        Self {
            path: format!("/{key}"),
            kind,
        }
    }
}

/// 工具定义可以借用结构化值，也可以直接借用预编码的 Schema 原文。
#[derive(Debug, Clone, Copy)]
pub enum ToolSchemaRef<'a> {
    Value(&'a Value),
    RawJson(&'a str),
}

impl<'a> ToolSchemaRef<'a> {
    #[must_use]
    pub const fn as_value(self) -> Option<&'a Value> {
        match self {
            Self::Value(v) => Some(v),
            Self::RawJson(_) => None,
        }
    }

    #[must_use]
    pub const fn raw_len(self) -> Option<usize> {
        match self {
            Self::Value(_) => None,
            Self::RawJson(r) => Some(r.len()),
        }
    }

    /// 仅要求根节点是 JSON 对象，不要求声明对象类型。
    pub fn validate_object(self) -> Result<CheckedSchemaRef<'a>, SchemaError> {
        match self {
            Self::Value(value) => {
                value.as_object().ok_or(SchemaErrorKind::ExpectedObject)?;
            }
            Self::RawJson(raw) => validate_raw_json_object(raw)?,
        }
        Ok(CheckedSchemaRef(self))
    }

    /// 根节点必须明确声明对象类型，子节点不套用严格模式规则。
    pub fn validate_root_object(self) -> Result<CheckedSchemaRef<'a>, SchemaError> {
        match self {
            Self::Value(value) => validate_root_object_schema(value)?,
            Self::RawJson(raw) => validate_raw_root_object_schema(raw)?,
        }
        Ok(CheckedSchemaRef(self))
    }

    /// 只读检查整个 Schema，保留调用方提供的字段和原文。
    pub fn validate_strict(
        self,
        dialect: SchemaDialect,
    ) -> Result<CheckedSchemaRef<'a>, SchemaError> {
        match self {
            Self::Value(value) => validate_value_strict_schema(value, dialect)?,
            Self::RawJson(raw) => validate_raw_strict_schema(raw, dialect)?,
        }
        Ok(CheckedSchemaRef(self))
    }
}

/// 只允许通过校验得到此视图。序列化时不再选择方言或重建对象。
pub struct CheckedSchemaRef<'a>(ToolSchemaRef<'a>);

impl Serialize for CheckedSchemaRef<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self.0 {
            ToolSchemaRef::Value(value) => value.serialize(serializer),
            ToolSchemaRef::RawJson(raw) => serialize_validated_raw(raw, serializer),
        }
    }
}

impl Serialize for ToolSchemaRef<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        // 直接序列化时没有协议指定的方言，仍需阻止无效原文进入外部序列化器。
        match self {
            Self::Value(value) => value.serialize(serializer),
            Self::RawJson(raw) => {
                validate_json(raw).map_err(S::Error::custom)?;
                serialize_validated_raw(raw, serializer)
            }
        }
    }
}

/// 比较两种 Schema 表示，不分配临时对象，也不依赖字段的迭代顺序。
#[must_use]
pub fn schema_matches_map(schema: &Value, fields: &BTreeMap<String, Value>) -> bool {
    schema.as_object().is_some_and(|object| {
        object.len() == fields.len()
            && fields
                .iter()
                .all(|(key, value)| object.get(key) == Some(value))
    })
}

/// 仅验证根节点及其显式 object 类型，允许非严格工具定义。
pub fn validate_root_object_schema(value: &Value) -> Result<(), SchemaError> {
    let map = value.as_object().ok_or(SchemaErrorKind::ExpectedObject)?;
    if map.get("type").and_then(Value::as_str) != Some("object") {
        return Err(SchemaError::field(SchemaErrorKind::RootType, "type"));
    }
    Ok(())
}

/// 检查完整 JSON 语法和根节点的 object 声明，跳过子 Schema 的方言规则。
pub fn validate_raw_root_object_schema(raw: &str) -> Result<(), SchemaError> {
    let mut cursor = Cursor::new(raw);
    let mut fields = root_fields(Node::Raw(&mut cursor))?;
    let mut object = None;
    while let Some((key, node)) = fields.next()? {
        if key == JsonString::plain("type") {
            if object.is_some() {
                return Err(SchemaError::field(
                    SchemaErrorKind::DuplicateKeyword,
                    "type",
                ));
            }
            object = Some(node.string()? == Some(JsonString::plain("object")));
        } else {
            node.skip()?;
        }
    }
    cursor.finish()?;
    if object != Some(true) {
        return Err(SchemaError::field(SchemaErrorKind::RootType, "type"));
    }
    Ok(())
}

fn root_fields<'a, 'c>(node: Node<'a, 'c>) -> Result<Fields<'a, 'c>, SchemaError> {
    match node.fields() {
        Ok(fields) => Ok(fields),
        Err(Node::Parsed(_)) => Err(SchemaErrorKind::ExpectedObject.into()),
        Err(Node::Raw(cursor)) => {
            cursor.skip_value()?;
            cursor.finish()?;
            Err(SchemaErrorKind::ExpectedObject.into())
        }
    }
}

/// 在原文上检查严格模式规则，按解码后的字段名匹配 properties 和 required。
pub fn validate_raw_strict_schema(raw: &str, dialect: SchemaDialect) -> Result<(), SchemaError> {
    let mut cursor = Cursor::new(raw);
    let fields = root_fields(Node::Raw(&mut cursor))?;
    validate_object(fields, dialect, 0, None, &mut Names::new())?;
    cursor.finish()?;
    Ok(())
}

/// 校验已解析的 Schema，子节点直接借用原有的值。
pub fn validate_value_strict_schema(
    value: &Value,
    dialect: SchemaDialect,
) -> Result<(), SchemaError> {
    let fields = root_fields(Node::Parsed(value))?;
    validate_object(fields, dialect, 0, None, &mut Names::new())
}

/// 直接校验协议模型中的有序字段表。
pub fn validate_map_strict_schema(
    map: &BTreeMap<String, Value>,
    dialect: SchemaDialect,
) -> Result<(), SchemaError> {
    validate_object(
        Fields::Tree(map.iter()),
        dialect,
        0,
        None,
        &mut Names::new(),
    )
}

/// InputSchema 将固定的 object 类型、属性表与其余关键字分开存放。
pub fn validate_anthropic_input_schema(schema: &InputSchema) -> Result<(), SchemaError> {
    let dialect = SchemaDialect::AnthropicStrict;
    let mut names = Names::new();
    validate_object(
        Fields::Tree(schema.extra.iter()),
        dialect,
        0,
        Some(Type::Object),
        &mut names,
    )?;
    for (key, value) in schema.properties.iter().flatten() {
        validate_child(Node::Parsed(value), dialect, 1, &mut names).map_err(|e| {
            e.under(JsonString::plain(key))
                .under(JsonString::plain("properties"))
        })?;
    }
    Ok(())
}

// 同一次遍历共用一块名称缓冲。每层只操作自己追加的部分，子层完成后立即归还。
// 常用的 256 个属性及其必填名可直接借用在栈上，更宽的对象按需扩展。
type Names<'a> = SmallVec<[JsonString<'a>; 512]>;

#[derive(PartialEq, Eq)]
enum Type {
    Object,
    UnionWithObject,
    Other,
}

fn read_type(node: Node<'_, '_>) -> Result<Type, JsonError> {
    let object = Some(JsonString::plain("object"));
    match node.elements() {
        Ok(mut elements) => {
            let mut ty = Type::Other;
            while let Some(element) = elements.next()? {
                if element.string()? == object {
                    ty = Type::UnionWithObject;
                }
            }
            Ok(ty)
        }
        Err(single) => Ok(if single.string()? == object {
            Type::Object
        } else {
            Type::Other
        }),
    }
}

struct ObjectRules {
    ty: Option<Type>,
    closed: Option<bool>,
    properties: Option<usize>,
    required: Option<usize>,
    has_ref: bool,
    fields: usize,
}

fn validate_object<'a>(
    mut fields: Fields<'a, '_>,
    dialect: SchemaDialect,
    depth: usize,
    ty: Option<Type>,
    names: &mut Names<'a>,
) -> Result<(), SchemaError> {
    if depth >= MAX_SCHEMA_DEPTH {
        return Err(SchemaErrorKind::DepthLimit.into());
    }
    let base = names.len();
    let mut rules = ObjectRules {
        ty,
        closed: None,
        properties: None,
        required: None,
        has_ref: false,
        fields: 0,
    };
    while let Some((key, node)) = fields.next()? {
        rules.fields += 1;
        // 按最长的已知关键字容纳解码结果，普通字段仍直接借用原文。
        let mut buf = [0; "unevaluatedProperties".len()];
        match key.keyword(&mut buf)? {
            Some(keyword) => validate_field(keyword, node, dialect, depth, &mut rules, names)
                .map_err(|error| error.under(key))?,
            None => node.skip()?,
        }
    }

    if depth == 0 && rules.ty != Some(Type::Object) {
        return Err(SchemaError::field(SchemaErrorKind::RootType, "type"));
    }
    let object = match rules.ty {
        Some(Type::Object | Type::UnionWithObject) => true,
        Some(Type::Other) => false,
        None => rules.properties.is_some(),
    };
    if object && rules.closed != Some(true) {
        return Err(SchemaError::field(
            SchemaErrorKind::AdditionalProperties(dialect),
            "additionalProperties",
        ));
    }
    if dialect == SchemaDialect::OpenAiStrict {
        if rules.has_ref && rules.fields > 1 {
            return Err(SchemaError::field(SchemaErrorKind::RefSiblings, "$ref"));
        }
        if object {
            check_required(&rules, &mut names[base..])?;
        }
    }
    names.truncate(base);
    Ok(())
}

/// properties 和 required 的出现顺序任意。两段等长后分别排序，逐项核对并拒绝重复。
fn check_required(rules: &ObjectRules, names: &mut [JsonString<'_>]) -> Result<(), SchemaError> {
    let count = match (rules.properties, rules.required) {
        (None | Some(0), None | Some(0)) => return Ok(()),
        (Some(properties), Some(required)) if properties == required => properties,
        (Some(_), Some(_) | None) | (None, Some(_)) => {
            return Err(SchemaError::field(SchemaErrorKind::Required, "required"));
        }
    };
    let (left, right) = names.split_at_mut(count);
    left.sort_unstable_by(JsonString::compare);
    right.sort_unstable_by(JsonString::compare);
    if left != right || left.windows(2).any(|pair| pair[0] == pair[1]) {
        return Err(SchemaError::field(SchemaErrorKind::Required, "required"));
    }
    Ok(())
}

fn validate_field<'a>(
    key: &str,
    node: Node<'a, '_>,
    dialect: SchemaDialect,
    depth: usize,
    rules: &mut ObjectRules,
    names: &mut Names<'a>,
) -> Result<(), SchemaError> {
    let openai = dialect == SchemaDialect::OpenAiStrict;
    let forbidden = match dialect {
        SchemaDialect::OpenAiStrict => {
            (depth == 0 && key == "anyOf") || OPENAI_FORBIDDEN.contains(&key)
        }
        SchemaDialect::AnthropicStrict => ANTHROPIC_FORBIDDEN.contains(&key),
    };
    if forbidden {
        return Err(SchemaErrorKind::UnsupportedKeyword(dialect).into());
    }

    match key {
        "type" => {
            if rules.ty.is_some() {
                return Err(SchemaErrorKind::DuplicateKeyword.into());
            }
            rules.ty = Some(read_type(node)?);
        }
        "additionalProperties" => {
            if rules.closed.is_some() {
                return Err(SchemaErrorKind::DuplicateKeyword.into());
            }
            rules.closed = Some(node.read_false()?);
        }
        "$ref" => {
            rules.has_ref = true;
            node.skip()?;
        }
        "properties" | "$defs" | "definitions" => {
            let properties = key == "properties";
            if properties && rules.properties.is_some() {
                return Err(SchemaErrorKind::DuplicateKeyword.into());
            }
            let count =
                validate_named_children(node, properties && openai, dialect, depth + 1, names)?;
            if properties {
                rules.properties = Some(count);
            }
        }
        "required" if openai => {
            if rules.required.is_some() {
                return Err(SchemaErrorKind::DuplicateKeyword.into());
            }
            rules.required = Some(read_required(node, names)?);
        }
        "items" | "prefixItems" | "anyOf" | "allOf" => match node.elements() {
            Ok(items) => validate_elements(items, dialect, depth + 1, names)?,
            Err(single) if key == "items" => match single.fields() {
                Ok(fields) => validate_object(fields, dialect, depth + 1, None, names)?,
                Err(scalar) => scalar.skip()?,
            },
            Err(other) => other.skip()?,
        },
        "minItems" if !openai => {
            if !node.valid_min_items()? {
                return Err(SchemaErrorKind::MinItems.into());
            }
        }
        "format" if !openai => {
            let Some(format) = node.string()? else {
                return Ok(());
            };
            let mut buf = [0; "date-time".len()];
            if !format
                .keyword(&mut buf)?
                .is_some_and(|name| ANTHROPIC_FORMATS.contains(&name))
            {
                return Err(SchemaErrorKind::Format.into());
            }
        }
        _ => node.skip()?,
    }
    Ok(())
}

/// 仅 OpenAI 的 properties 参与必填匹配，定义表的键只用于定位子 Schema。
fn validate_named_children<'a>(
    node: Node<'a, '_>,
    collect_properties: bool,
    dialect: SchemaDialect,
    depth: usize,
    names: &mut Names<'a>,
) -> Result<usize, SchemaError> {
    let mut fields = match node.fields() {
        Ok(fields) => fields,
        Err(other) => {
            other.skip()?;
            if collect_properties {
                return Err(SchemaErrorKind::Properties.into());
            }
            return Ok(0);
        }
    };
    let mut count = 0;
    while let Some((name, child)) = fields.next()? {
        if collect_properties {
            names.push(name);
        }
        validate_child(child, dialect, depth, names).map_err(|error| error.under(name))?;
        count += 1;
    }
    Ok(count)
}

fn read_required<'a>(node: Node<'a, '_>, names: &mut Names<'a>) -> Result<usize, SchemaError> {
    let mut items = match node.elements() {
        Ok(items) => items,
        Err(other) => {
            other.skip()?;
            return Err(SchemaErrorKind::Required.into());
        }
    };
    let start = names.len();
    while let Some(item) = items.next()? {
        let name = item.string()?.ok_or_else(|| SchemaError {
            path: format!("/{}", names.len() - start),
            kind: SchemaErrorKind::Required,
        })?;
        names.push(name);
    }
    Ok(names.len() - start)
}

fn validate_elements<'a>(
    mut items: Elements<'a, '_>,
    dialect: SchemaDialect,
    depth: usize,
    names: &mut Names<'a>,
) -> Result<(), SchemaError> {
    let mut index = 0;
    while let Some(child) = items.next()? {
        validate_child(child, dialect, depth, names).map_err(|mut error| {
            error.path.insert_str(0, &format!("/{index}"));
            error
        })?;
        index += 1;
    }
    Ok(())
}

fn validate_child<'a>(
    node: Node<'a, '_>,
    dialect: SchemaDialect,
    depth: usize,
    names: &mut Names<'a>,
) -> Result<(), SchemaError> {
    match node.fields() {
        Ok(fields) => validate_object(fields, dialect, depth, None, names),
        Err(_) if depth >= MAX_SCHEMA_DEPTH => Err(SchemaErrorKind::DepthLimit.into()),
        Err(other) => Ok(other.skip()?),
    }
}
