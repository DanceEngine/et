//! 按声明的方言检查定义。只访问 Schema 子资源，示例和默认值中的同名字段属于业务数据。

use std::ptr;

use jsonschema::{Draft, meta};
use serde_json::Value;

use crate::SchemaError;

/// 元 Schema 检查关键字结构，局部引用检查覆盖未被根属性使用的定义。
pub(crate) fn check_schema(root: &Value) -> Result<(), (String, SchemaError)> {
    if !root.is_object() {
        return Err((String::new(), SchemaError::ObjectRequired));
    }
    meta::try_validate(root)
        .map_err(|error| ("/$schema".to_owned(), SchemaError::Dialect(Box::new(error))))?
        .map_err(|error| {
            (
                error.instance_path.to_string(),
                SchemaError::Structure(Box::new(error.to_owned())),
            )
        })?;
    // 引用或组合定义可以省略 type。显式声明时，工具的参数表必须容纳对象。
    if root.get("type").is_some_and(|kind| {
        kind != "object"
            && !kind
                .as_array()
                .is_some_and(|types| types.iter().any(|v| v == "object"))
    }) {
        return Err(("/type".to_owned(), SchemaError::ObjectRequired));
    }
    check_references(root, root, Draft::Draft202012).map_err(|(field, error)| {
        let mut path = String::new();
        locate(root, field, &mut path);
        (path, error)
    })
}

/// 只沿文档的结构向下遍历，引用只定位目标，递归类型不会导致循环展开。
fn check_references<'a>(
    node: &'a Value,
    resource: &'a Value,
    inherited: Draft,
) -> Result<(), (&'a Value, SchemaError)> {
    let draft = match node.get("$schema") {
        Some(field) => inherited
            .detect(node)
            .map_err(|error| (field, SchemaError::Dialect(Box::new(error))))?,
        None => inherited,
    };
    let resource = if draft.create_resource_ref(node).id().is_some() {
        node
    } else {
        resource
    };
    let reference_keys: &[&str] = if draft == Draft::Draft202012 {
        &["$ref", "$dynamicRef"]
    } else if draft == Draft::Draft201909 {
        &["$ref", "$recursiveRef"]
    } else {
        &["$ref"]
    };
    for key in reference_keys {
        let Some(field) = node.get(*key) else {
            continue;
        };
        let Some(reference) = field.as_str() else {
            return Err((field, SchemaError::UnresolvedReference(field.to_string())));
        };
        check_reference(resource, reference, draft).map_err(|error| (field, error))?;
    }
    for child in draft.subresources_of(node) {
        check_references(child, resource, draft)?;
    }
    Ok(())
}

/// 参数契约必须能够离线解析。先解码 URI 片段，再由 JSON Pointer 处理 ~0、~1 和数组下标。
fn check_reference(resource: &Value, reference: &str, draft: Draft) -> Result<(), SchemaError> {
    if reference.is_empty() {
        return Ok(());
    }
    let invalid = || SchemaError::UnresolvedReference(reference.to_owned());
    let fragment = reference.strip_prefix('#').ok_or_else(invalid)?;
    let pointer = urlencoding::decode(fragment).map_err(SchemaError::Fragment)?;
    if !pointer.is_empty() && !pointer.starts_with('/') {
        return has_anchor(resource, &pointer, draft)
            .then_some(())
            .ok_or_else(invalid);
    }
    let target = resource.pointer(&pointer).ok_or_else(invalid)?;
    if target.is_object() || (draft != Draft::Draft4 && target.is_boolean()) {
        return Ok(());
    }
    Err(invalid())
}

fn has_anchor(node: &Value, name: &str, draft: Draft) -> bool {
    // 旧方言使用带片段的 id，2019-09 起使用独立锚点关键字。
    let here = if draft < Draft::Draft201909 {
        let key = if draft == Draft::Draft4 { "id" } else { "$id" };
        node.get(key)
            .and_then(Value::as_str)
            .and_then(|id| id.strip_prefix('#'))
            == Some(name)
    } else {
        node.get("$anchor").is_some_and(|value| value == name)
            || (draft == Draft::Draft202012
                && node
                    .get("$dynamicAnchor")
                    .is_some_and(|value| value == name))
    };
    here || draft.subresources_of(node).any(|child| {
        draft.create_resource_ref(child).id().is_none() && has_anchor(child, name, draft)
    })
}

/// 只在出错时构造字段路径。按地址定位可区分文本相同、所属资源不同的引用。
fn locate(node: &Value, field: &Value, path: &mut String) -> bool {
    if ptr::eq(node, field) {
        return true;
    }
    let base = path.len();
    match node {
        Value::Object(fields) => fields.iter().any(|(key, child)| {
            path.truncate(base);
            path.push('/');
            path.push_str(&key.replace('~', "~0").replace('/', "~1"));
            locate(child, field, path)
        }),
        Value::Array(items) => items.iter().enumerate().any(|(index, child)| {
            path.truncate(base);
            path.push('/');
            path.push_str(&index.to_string());
            locate(child, field, path)
        }),
        Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_) => false,
    }
}
