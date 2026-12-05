//! 核心 Hook 错误三级分类与内部错误类型（C2 / C5）。

use std::sync::Arc;

use aelita_events::HookFailureKind;
use serde::{Deserialize, Serialize};
use thiserror::Error;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HookErrorSeverity {
    Fatal,
    Recoverable,
    Ignorable,
}

#[derive(Debug, Error)]
pub enum HookError {
    #[error("invalid hook configuration: {detail}")]
    InvalidConfiguration { detail: Arc<str> },
    #[error("hook rewrite validation failed: {detail}")]
    RewriteValidationFailed { detail: Arc<str> },
    #[error("hook execution timed out after {timeout_ms}ms")]
    TimedOut { timeout_ms: u64 },
    #[error("hook panicked: {detail}")]
    Panicked { detail: Arc<str> },
    #[error("invalid hook output: {detail}")]
    InvalidOutput { detail: Arc<str> },
    #[error("hook execution failed: {detail}")]
    ExecutionFailed { detail: Arc<str> },
    #[error("hook execution cancelled")]
    Cancelled,
}

impl HookError {
    #[must_use]
    pub const fn severity(&self) -> HookErrorSeverity {
        match self {
            Self::InvalidConfiguration { .. } | Self::RewriteValidationFailed { .. } => {
                HookErrorSeverity::Fatal
            }
            _ => HookErrorSeverity::Recoverable,
        }
    }

    #[must_use]
    pub const fn failure_kind(&self) -> HookFailureKind {
        match self {
            Self::TimedOut { .. } => HookFailureKind::Timeout,
            Self::Panicked { .. } => HookFailureKind::Panic,
            _ => HookFailureKind::Error,
        }
    }
}
