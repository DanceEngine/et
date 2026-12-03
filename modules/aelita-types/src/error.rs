//! `aelita-types` 统一强类型错误定义。

use thiserror::Error;

/// 解析 [`crate::protocol::ReasoningEffort`] 失败时的错误。
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error(
    "invalid reasoning effort: {raw:?} (expected one of: none, minimal, low, medium, high, xhigh, max)"
)]
pub struct ParseReasoningEffortError {
    pub raw: String,
}
