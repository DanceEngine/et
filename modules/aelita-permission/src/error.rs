//! 权限内核强类型内部错误定义（统一派生 `thiserror::Error`，保留完整因果链）。

use std::sync::Arc;

use thiserror::Error;

/// 权限内核顶层错误。
#[derive(Debug, Error)]
pub enum ToolPermissionError {
    #[error("permission store query failed: {0}")]
    StoreQuery(#[source] StoreError),
    #[error("permission store write failed: {0}")]
    StoreWrite(#[source] StoreError),
    #[error("tool analyzer `{tool_name}` failed: {message}")]
    AnalyzerFailed {
        tool_name: Arc<str>,
        message: Arc<str>,
    },
    #[error("invalid grant offer index {index} (available: {available})")]
    InvalidGrantOffer { index: usize, available: usize },
    #[error("grant offer {index} is not persistable under current policy")]
    GrantNotPersistable { index: usize },
    #[error("permission policy locked: {reason}")]
    PolicyLocked { reason: Arc<str> },
    #[error("permission rule compilation failed: {0}")]
    RuleCompile(#[from] RuleCompileError),
}

/// 外部持久化存储层技术故障。
#[derive(Debug, Error)]
pub enum StoreError {
    #[error("store unavailable: {0}")]
    Unavailable(Arc<str>),
    #[error("store data corrupted: {0}")]
    Corrupted(Arc<str>),
    #[error("store io failed: {0}")]
    Io(Arc<str>),
    #[error("store operation cancelled")]
    Cancelled,
}

/// 权限规则编译期错误。
#[derive(Debug, Error)]
pub enum RuleCompileError {
    #[error("invalid glob pattern `{pattern}`: {detail}")]
    InvalidGlob { pattern: Arc<str>, detail: Arc<str> },
    #[error("empty matcher in rule")]
    EmptyMatcher,
}

/// 自动审查器技术故障（严格 Fail-Closed，与模型拒绝区分）。
#[derive(Debug, Error)]
pub enum AutoReviewError {
    #[error("auto review configuration invalid: {0}")]
    InvalidConfig(Arc<str>),
    #[error("auto review timed out")]
    TimedOut,
    #[error("auto review cancelled")]
    Cancelled,
    #[error("auto review transport failed: {0}")]
    Transport(Arc<str>),
    #[error("auto review output invalid: {0}")]
    InvalidOutput(Arc<str>),
}
