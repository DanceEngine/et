//! 工具定义、Schema 构筑、注册、校验与执行错误类型。

use aelita_types::id::ToolName;
use std::sync::Arc;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum SchemaBuildError {
    #[error("failed to serialize generated JSON schema: {0}")]
    Serialize(#[from] serde_json::Error),
    #[error("invalid JSON schema for tool '{tool}': {detail}")]
    InvalidSchema { tool: Arc<str>, detail: String },
}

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
    pub fn invalid_json(m: impl Into<String>) -> Self {
        Self::InvalidJson { message: m.into() }
    }
    #[must_use]
    pub fn schema(m: impl Into<String>) -> Self {
        Self::SchemaMismatch { message: m.into() }
    }
    #[must_use]
    pub fn semantic(m: impl Into<String>) -> Self {
        Self::Semantic { message: m.into() }
    }
}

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
    pub fn failed(m: impl Into<String>) -> Self {
        Self::Failed { message: m.into() }
    }
}

#[derive(Debug, Error)]
pub enum SpillError {
    #[error("output exceeds maximum spill size limit ({size} > {limit} bytes)")]
    SizeLimitExceeded { size: usize, limit: usize },
    #[error("spill target rejected for security reasons: {reason}")]
    UnsafeTarget { reason: String },
    #[error("spill storage I/O failed: {message}")]
    Io { message: String },
}
