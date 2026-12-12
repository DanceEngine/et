//! 定义错误定位到具体来源和字段。目录错误区分名称冲突和来源混入。

use std::string::FromUtf8Error;
use std::sync::Arc;

use aelita_types::id::ToolName;
use jsonschema::{ReferencingError, ValidationError};
use thiserror::Error;

use crate::ToolSource;

#[derive(Debug, Error)]
#[error("工具 {name}（{origin:?}）的参数定义在 #{path} 处无效，{error}")]
pub struct DefinitionError {
    pub name: ToolName,
    pub origin: ToolSource,
    /// JSON Pointer，空字符串表示根。
    pub path: String,
    #[source]
    pub error: SchemaError,
}

#[derive(Debug, Error)]
pub enum SchemaError {
    #[error("工具参数必须使用对象 Schema")]
    ObjectRequired,
    #[error("无法识别 Schema 方言，{0}")]
    Dialect(#[source] Box<ReferencingError>),
    #[error("Schema 结构错误，{0}")]
    Structure(#[source] Box<ValidationError<'static>>),
    #[error("引用片段无法解码为 UTF-8，{0}")]
    Fragment(#[source] FromUtf8Error),
    #[error("引用 {0} 没有指向当前文档内的 Schema")]
    UnresolvedReference(String),
}

#[derive(Debug, PartialEq, Eq)]
pub struct ToolIdentity {
    pub origin: ToolSource,
    pub name: ToolName,
}

#[derive(Debug, Error)]
#[error("名称或别名 {key} 冲突，已有 {first:?}，新声明 {second:?}")]
pub struct NameConflict {
    pub key: Arc<str>,
    pub first: ToolIdentity,
    pub second: ToolIdentity,
}

#[derive(Debug, Error)]
#[error("刷新 {expected:?} 时收到其他来源的定义 {received:?}")]
pub struct SourceMismatch {
    pub expected: ToolSource,
    pub received: ToolIdentity,
}

#[derive(Debug, Error)]
pub enum RegistryError {
    #[error(transparent)]
    Conflict(#[from] NameConflict),
    #[error(transparent)]
    WrongSource(#[from] SourceMismatch),
}
