//! 压缩失败保留原始采样和序列化错误，策略只描述自身的失败条件。

use aelita_protocol_serialization::SerializationError;
use aelita_sampler::{CanonicalErrorKind, TransportError};
use aelita_types::protocol::{ApiProtocol, StopReason};
use thiserror::Error;

use crate::util::guard::SuppressionState;

#[derive(Debug, Error)]
#[error("短时间连续压缩 {streak} 次，距上次压缩 {turns_since_last} 回合")]
pub struct RapidRefill {
    pub streak: u8,
    pub turns_since_last: u32,
}

#[derive(Debug, Error)]
#[error("第 {pass} 次溢出压缩未收敛，压缩前 {before_tokens}，压缩后 {after_tokens}")]
pub struct OverflowConvergence {
    pub pass: u8,
    pub before_tokens: u64,
    pub after_tokens: u64,
}

#[derive(Debug, Error)]
#[error(
    "原生压缩状态无法迁移到当前端点，目标协议 {expected_protocol:?}，原协议 {actual_protocol:?}"
)]
pub struct IncompatibleNativeState {
    pub expected_protocol: ApiProtocol,
    pub actual_protocol: ApiProtocol,
}

#[derive(Debug, Error)]
pub enum CompactionError {
    #[error(transparent)]
    Sampler(Box<TransportError>),
    #[error(transparent)]
    Serialization(#[from] SerializationError),
    #[error("前缀指纹序列化失败")]
    Fingerprint(#[from] serde_json::Error),
    #[error("自动压缩已暂停 {0:?}")]
    Suppressed(SuppressionState),
    #[error(transparent)]
    RapidRefillThrashing(#[from] RapidRefill),
    #[error("无法压缩当前上下文，{0}")]
    NotCompactable(&'static str),
    #[error(transparent)]
    OverflowConvergenceFailed(#[from] OverflowConvergence),
    #[error(transparent)]
    IncompatibleNativeState(#[from] IncompatibleNativeState),
    #[error("压缩已取消")]
    Cancelled,
    #[error("压缩请求超时")]
    Timeout,
    #[error("未收到完整的采样终态")]
    IncompleteResponse,
    #[error("摘要生成意外停止 {0:?}")]
    UnexpectedStop(StopReason),
    #[error("摘要超过输出预算")]
    OutputLimit,
    #[error("摘要无效，{0}")]
    InvalidSummary(&'static str),
    #[error("压缩配置无效，{0}")]
    InvalidConfig(String),
}

impl From<TransportError> for CompactionError {
    fn from(error: TransportError) -> Self {
        if error.canonical_kind() == CanonicalErrorKind::Cancelled {
            Self::Cancelled
        } else {
            Self::Sampler(Box::new(error))
        }
    }
}
