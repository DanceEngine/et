//! 上下文压缩统一错误模型。

use aelita_events::ModelError;
use aelita_types::protocol::ApiProtocol;
use thiserror::Error;

use crate::util::guard::SuppressionState;

#[derive(Debug, Error)]
pub enum CompactionError {
    #[error(transparent)]
    Model(#[from] ModelError),
    #[error("auto-compaction suppressed ({state:?})")]
    Suppressed { state: SuppressionState },
    #[error(
        "rapid-refill thrashing breaker tripped: streak={streak}, turns_since_last={turns_since_last}"
    )]
    RapidRefillThrashing { streak: u8, turns_since_last: u32 },
    #[error("context is not compactable: {reason}")]
    NotCompactable { reason: &'static str },
    #[error(
        "overflow compaction did not converge on pass {pass}: before={before_tokens}, after={after_tokens}"
    )]
    OverflowConvergenceFailed {
        pass: u8,
        before_tokens: u64,
        after_tokens: u64,
    },
    #[error(
        "incompatible native compaction state without portable summary: expected={expected_protocol:?}, actual={actual_protocol:?}"
    )]
    IncompatibleNativeState {
        expected_protocol: ApiProtocol,
        actual_protocol: ApiProtocol,
    },
    #[error("compaction cancelled")]
    Cancelled,
    #[error("invalid compaction summary: {reason}")]
    InvalidSummary { reason: &'static str },
    #[error("invalid compaction config: {detail}")]
    InvalidConfig { detail: String },
}
