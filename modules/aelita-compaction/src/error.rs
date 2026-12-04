//! 上下文压缩统一错误模型。

use aelita_events::ModelError;
use aelita_types::protocol::ApiProtocol;
use thiserror::Error;

use crate::util::guard::SuppressionState;

/// 上下文压缩执行与校验错误。
#[derive(Debug, Error)]
pub enum CompactionError {
    /// 摘要或服务端压缩调用失败。
    #[error(transparent)]
    Model(#[from] ModelError),

    /// 当前处于自动压缩抑制态。
    #[error("auto-compaction suppressed ({state:?})")]
    Suppressed { state: SuppressionState },

    /// 连续在极少回合内重新填满窗口，触发快速回填抖动熔断。
    #[error(
        "rapid-refill thrashing breaker tripped: streak={streak}, turns_since_last={turns_since_last}"
    )]
    RapidRefillThrashing { streak: u8, turns_since_last: u32 },

    /// 当前上下文结构无法继续压缩（如分组不足或固定前缀已超窗）。
    #[error("context is not compactable: {reason}")]
    NotCompactable { reason: &'static str },

    /// 溢出被动压缩未达到最低净缩减比例。
    #[error(
        "overflow compaction did not converge on pass {pass}: before={before_tokens}, after={after_tokens}"
    )]
    OverflowConvergenceFailed {
        pass: u8,
        before_tokens: u64,
        after_tokens: u64,
    },

    /// 上下文包含无便携文本摘要的异构协议原生压缩状态。
    #[error(
        "incompatible native compaction state without portable summary: expected={expected_protocol:?}, actual={actual_protocol:?}"
    )]
    IncompatibleNativeState {
        expected_protocol: ApiProtocol,
        actual_protocol: ApiProtocol,
    },

    /// 压缩被外部取消令牌中止。
    #[error("compaction cancelled")]
    Cancelled,

    /// 模型产出的摘要为空或短于退化阈值。
    #[error("invalid compaction summary: {reason}")]
    InvalidSummary { reason: &'static str },

    /// 策略配置参数非法。
    #[error("invalid compaction config: {detail}")]
    InvalidConfig { detail: String },
}
