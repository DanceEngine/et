//! 协议语义层模型错误分类与统一模型错误。

use aelita_types::id::{DurationMs, HttpStatusCode};
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::event::Event;

/// 协议语义层模型错误分类（15 种标准错误类别）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelErrorKind {
    /// 上下文窗口或请求体超限（如 400/413 `context_length_exceeded`）。
    ContextOverflow,
    /// 服务端显式拒绝图片载荷（如 400 `invalid_image`）。
    ImageRejected,
    /// 响应流中途断开、缺少终态帧或返回无正文且无工具调用的空响应。
    StreamIncomplete,
    /// 401 认证失败、令牌失效或凭据获取失败。
    Authentication,
    /// 403 无权访问目标模型、组织或工作区。
    PermissionDenied,
    /// 402/429 余额不足、配额耗尽或支出上限（非瞬态限流）。
    BillingOrQuota,
    /// 429 瞬态限流且传输层重试耗尽。
    RateLimited,
    /// 529/503 服务端过载且传输层重试耗尽。
    Overloaded,
    /// 其余 5xx 服务端错误且传输层重试耗尽。
    ServerError,
    /// 建连失败或建连超时且传输层重试耗尽。
    Network,
    /// 流空闲超时或压缩墙钟超时。
    Timeout,
    /// 404 目标模型不存在或已下线。
    ModelNotFound,
    /// 请求级合规/安全策略拒绝（区别于正常响应终态 `Refusal` / `ContentFilter`）。
    ContentPolicy,
    /// 其余 400 参数、Schema、历史配对或签名错误。
    BadRequest,
    /// 响应 JSON 或 SSE 帧无法按目标协议解析。
    ProtocolDecode,
}

impl ModelErrorKind {
    /// 返回该错误类别是否属于瞬态可恢复故障。
    #[must_use]
    pub const fn is_transient(self) -> bool {
        matches!(
            self,
            Self::RateLimited
                | Self::Overloaded
                | Self::ServerError
                | Self::Network
                | Self::Timeout
                | Self::StreamIncomplete
        )
    }
}

/// 协议语义层统一模型错误（供 `AgentLoop`、`Hook`、`CompactionStrategy` 与观测事件共用）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Error)]
#[error("model error ({kind:?}): {message}")]
pub struct ModelError {
    /// 错误语义分类。
    pub kind: ModelErrorKind,
    /// 关联的 HTTP 响应状态码（非 HTTP 阶段故障为 `None`）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub http_status: Option<HttpStatusCode>,
    /// 厂商返回的原始错误码字符串（未返回时为 `None`）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_code: Option<String>,
    /// 服务端建议的重试等待毫秒数（未返回时为 `None`）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_after_ms: Option<DurationMs>,
    /// 面向诊断的错误说明文本。
    pub message: String,
}

/// 观测事件投递失败（接收端已关闭，保留未送达事件）。
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error("observation receiver closed")]
pub struct ObservationSendError(pub Box<Event>);
