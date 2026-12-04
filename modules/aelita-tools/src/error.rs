//! 工具定义、Schema 构筑、注册、校验与执行错误类型。

use std::sync::Arc;

use aelita_types::id::ToolName;
use thiserror::Error;

/// Schema 构筑与编译期校验错误。
#[derive(Debug, Error)]
pub enum SchemaBuildError {
    #[error("failed to serialize generated JSON schema: {0}")]
    Serialize(#[from] serde_json::Error),
    #[error("invalid JSON schema for tool '{tool}': {detail}")]
    InvalidSchema { tool: Arc<str>, detail: String },
}

/// 工具注册表构筑错误。
#[derive(Debug, Error)]
pub enum ToolRegistryError {
    #[error("duplicate core tool name: '{0}'")]
    DuplicateCoreTool(ToolName),
    #[error("external tool '{0}' conflicts with reserved or core tool name")]
    ReservedNameConflict(ToolName),
    #[error("external tool name collision: '{0}'")]
    ExternalCollision(ToolName),
    #[error("invalid tool name '{raw}': {detail}")]
    InvalidToolName { raw: String, detail: String },
    #[error("schema arena overflow (> u32::MAX bytes)")]
    ArenaOverflow,
    #[error(transparent)]
    Schema(#[from] SchemaBuildError),
}

/// 单次调用参数解析或语义校验错误。
#[derive(Debug, Error)]
pub enum ToolValidationError {
    #[error("invalid JSON arguments: {message}")]
    InvalidJson { message: String },
    #[error("schema validation failed: {message}")]
    SchemaMismatch { message: String },
    #[error("invalid tool input: {message}")]
    Semantic { message: String },
}

impl ToolValidationError {
    #[must_use]
    pub fn invalid_json(message: impl Into<String>) -> Self {
        Self::InvalidJson {
            message: message.into(),
        }
    }

    #[must_use]
    pub fn schema(message: impl Into<String>) -> Self {
        Self::SchemaMismatch {
            message: message.into(),
        }
    }

    #[must_use]
    pub fn semantic(message: impl Into<String>) -> Self {
        Self::Semantic {
            message: message.into(),
        }
    }
}

/// 工具执行期错误。
#[derive(Debug, Error)]
pub enum ToolExecError {
    #[error("tool execution failed: {message}")]
    Failed { message: String },
    #[error("tool execution timed out after {timeout_ms}ms")]
    TimedOut { timeout_ms: u64 },
    #[error("tool execution cancelled")]
    Cancelled,
    #[error("missing required runtime service: {service}")]
    MissingService { service: &'static str },
}

impl ToolExecError {
    #[must_use]
    pub fn failed(message: impl Into<String>) -> Self {
        Self::Failed {
            message: message.into(),
        }
    }
}

/// 超大输出落盘错误。
#[derive(Debug, Error)]
pub enum SpillError {
    #[error("output exceeds maximum spill size limit ({size} > {limit} bytes)")]
    SizeLimitExceeded { size: usize, limit: usize },
    #[error("spill target rejected for security reasons: {reason}")]
    UnsafeTarget { reason: String },
    #[error("spill storage I/O failed: {message}")]
    Io { message: String },
}
