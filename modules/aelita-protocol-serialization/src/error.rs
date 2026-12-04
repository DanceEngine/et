//! 零拷贝协议序列化与配置构造错误类型。

use thiserror::Error;

/// 强类型配置边界校验错误。
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ConfigError {
    /// `json_schema` 名称不符合 `^[a-zA-Z0-9_-]{1,64}$`。
    #[error("json_schema name must be 1..=64 ASCII alphanumeric, '_' or '-' characters")]
    InvalidSchemaName,
    /// 停止序列为空或包含空字符串。
    #[error("stop sequences must be non-empty and contain no empty strings")]
    EmptyStopSequences,
    /// 强制 `tool_choice`（`Required` / `Function`）未附带任何工具定义。
    #[error("forced tool_choice requires at least one tool definition")]
    ForcedToolChoiceWithoutTools,
}

/// 协议请求序列化错误。
#[derive(Debug, Error)]
pub enum SerializationError {
    /// JSON 编码或协议视图前置校验失败。
    #[error(transparent)]
    Json(#[from] serde_json::Error),
}
