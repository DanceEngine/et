//! 核心 Hook 错误三级分类与内部错误类型（C2 / C5）。

use std::sync::Arc;

use aelita_events::HookFailureKind;
use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Hook 错误三级分类（对齐 `CODING_GOLD_RULE.md` C2）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HookErrorSeverity {
    /// 严重错误：核心契约破坏或改写校验失败，立即向上传播阻断流程。
    Fatal,
    /// 可恢复错误：单条 Hook 执行失败、超时、panic 或输出非法，按 `HookFailurePolicy` 处置。
    Recoverable,
    /// 忽略/降级错误：非关键辅助元信息失败，显式留痕不阻断。
    Ignorable,
}

/// Hook 内部错误（强制 `thiserror::Error`，C5）。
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
            Self::TimedOut { .. }
            | Self::Panicked { .. }
            | Self::InvalidOutput { .. }
            | Self::ExecutionFailed { .. }
            | Self::Cancelled => HookErrorSeverity::Recoverable,
        }
    }

    #[must_use]
    pub const fn failure_kind(&self) -> HookFailureKind {
        match self {
            Self::TimedOut { .. } => HookFailureKind::Timeout,
            Self::Panicked { .. } => HookFailureKind::Panic,
            Self::InvalidConfiguration { .. }
            | Self::RewriteValidationFailed { .. }
            | Self::InvalidOutput { .. }
            | Self::ExecutionFailed { .. }
            | Self::Cancelled => HookFailureKind::Error,
        }
    }
}
