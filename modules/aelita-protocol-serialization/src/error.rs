//! 零拷贝协议序列化与配置构造错误类型。

use thiserror::Error;

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ConfigError {
    #[error("json_schema name must be 1..=64 ASCII alphanumeric, '_' or '-' characters")]
    InvalidSchemaName,
    #[error("stop sequences must be non-empty and contain no empty strings")]
    EmptyStopSequences,
    #[error("forced tool_choice requires at least one tool definition")]
    ForcedToolChoiceWithoutTools,
}

#[derive(Debug, Error)]
pub enum SerializationError {
    #[error(transparent)]
    Json(#[from] aelita_json::Error),
}
