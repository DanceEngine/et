//! 传输层与协议响应解码统一错误、结构化错误码、动态凭据错误与重试原因定义（内部 `thiserror::Error`）。

use std::result::Result as StdResult;

use bytes::Bytes;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use thiserror::Error;

use crate::doom_loop::DoomLoopSignal;
use crate::types::{CredentialSuffix, DurationMs, HttpStatusCode, QueueCapacity};

/// 服务端显式拒绝图片载荷的标准错误码字符串。
pub const INVALID_IMAGE_ERROR_CODE: &str = "invalid_image";

/// HTTP 响应头携带的模型元数据（解析自 `x-grok-context-window`、`x-grok-max-completion-tokens`、`x-models-etag`）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResponseModelMetadata {
    /// 服务端上报的上下文窗口大小（token）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_window: Option<u64>,
    /// 服务端上报的最大输出 token 数。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_completion_tokens: Option<u32>,
    /// 服务端返回的模型目录 `x-models-etag`。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub models_etag: Option<String>,
}

impl ResponseModelMetadata {
    /// 当三个元数据字段全部缺失时返回 `true`。
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.context_window.is_none()
            && self.max_completion_tokens.is_none()
            && self.models_etag.is_none()
    }
}

fn is_size_overflow_error_code(code: &str) -> bool {
    code.eq_ignore_ascii_case("context_length_exceeded")
        || code.eq_ignore_ascii_case("string_above_max_length")
        || code.eq_ignore_ascii_case("request_too_large")
        || code.eq_ignore_ascii_case("payload_too_large")
        || code.eq_ignore_ascii_case("max_prompt_tokens")
        || code == "413"
}

fn is_byte_size_overflow_error_code(code: &str) -> bool {
    code == "413"
        || code.eq_ignore_ascii_case("payload_too_large")
        || code.eq_ignore_ascii_case("request_too_large")
}

/// 边界解析后的结构化服务端 API 错误码。
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum ApiErrorCode {
    /// 服务端明确拒绝处理图片（`"invalid_image"`）。
    InvalidImage,
    /// 字节级或 token 级上下文/载荷超限，保留原始 wire 错误码字符串。
    ContextOverflow(String),
    /// 其他透传 wire 错误码。
    Other(String),
}

impl ApiErrorCode {
    /// 解析 wire 错误码字符串。
    #[must_use]
    pub fn parse(code: &str) -> Self {
        match code {
            INVALID_IMAGE_ERROR_CODE => Self::InvalidImage,
            c if is_size_overflow_error_code(c) => Self::ContextOverflow(c.to_owned()),
            _ => Self::Other(code.to_owned()),
        }
    }

    /// 返回与线格式一致的原始错误码字符串。
    #[must_use]
    pub fn as_str(&self) -> &str {
        match self {
            Self::InvalidImage => INVALID_IMAGE_ERROR_CODE,
            Self::ContextOverflow(code) | Self::Other(code) => code,
        }
    }

    /// 是否为上下文或载荷大小溢出错误码。
    #[must_use]
    pub fn is_size_overflow(&self) -> bool {
        matches!(self, Self::ContextOverflow(_))
    }

    /// 是否为字节级载荷超限子集（适合剥离内联图片后重试）。
    #[must_use]
    pub fn is_byte_size_overflow(&self) -> bool {
        matches!(self, Self::ContextOverflow(code) if is_byte_size_overflow_error_code(code))
    }
}

impl Serialize for ApiErrorCode {
    fn serialize<S: Serializer>(&self, serializer: S) -> StdResult<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for ApiErrorCode {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> StdResult<Self, D::Error> {
        Ok(Self::parse(&String::deserialize(deserializer)?))
    }
}

/// 判定流内协议错误是否具备基础可重试性。
pub(crate) fn is_recoverable_stream_error(error_type: &str, code: Option<&ApiErrorCode>) -> bool {
    if matches!(code, Some(ApiErrorCode::InvalidImage))
        || code.is_some_and(ApiErrorCode::is_byte_size_overflow)
    {
        return false;
    }
    let code_str = code.map(ApiErrorCode::as_str);
    matches!(
        error_type,
        "overloaded_error" | "api_error" | "server_error" | "rate_limit_error" | "timeout_error"
    ) || matches!(
        code_str,
        Some(
            "server_error"
                | "overloaded_error"
                | "internal_error"
                | "rate_limit_exceeded"
                | "slow_down"
                | "unavailable"
        )
    )
}

/// 非 2xx / 401 响应时的安全凭据归因状态（仅携带至多 12 字符尾串，绝不暴露完整密钥）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum SentCredentialState {
    /// 本次发包未附带任何认证头。
    Missing,
    /// 本次发包已附带认证头，仅记录尾部安全摘要（仅当原凭据严格长于 12 字符时返回）。
    Present(CredentialSuffix),
    /// 本次发包已附带认证头，但原凭据长度不超过 12 字符，已完全脱敏不回传原文。
    PresentRedacted,
}

impl SentCredentialState {
    /// 由可选尾串构造凭据携带状态（`None` 表示未发凭据）。
    #[must_use]
    pub fn from_suffix(suffix: Option<CredentialSuffix>) -> Self {
        match suffix {
            Some(s) => Self::Present(s),
            None => Self::Missing,
        }
    }

    /// 针对已附带凭据的请求构造安全归因状态：令牌严格长于 12 字符时返回 `Present`，否则返回 `PresentRedacted`。
    #[must_use]
    pub fn from_present_suffix(suffix: Option<CredentialSuffix>) -> Self {
        match suffix {
            Some(s) => Self::Present(s),
            None => Self::PresentRedacted,
        }
    }
}

/// 动态凭据源按次获取凭据时的失败原因。
#[derive(Debug, Error)]
pub enum CredentialError {
    /// 凭据提供方邮箱通道已关闭。
    #[error("credential provider channel closed")]
    ChannelClosed,
    /// 凭据提供方未返回回执。
    #[error("credential provider dropped reply channel")]
    ReplyDropped,
    /// 凭据提供方显式拒绝或刷新失败。
    #[error("credential fetch failed: {message}")]
    Rejected {
        /// 失败诊断文案。
        message: String,
    },
}

/// 触发响应体前传输重试的结构化原因。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RetryReason {
    /// HTTP 429 限流。
    RateLimited {
        /// 限幅后的 `Retry-After` 退避秒数（如有）。
        retry_after_secs: Option<u64>,
    },
    /// HTTP 5xx 服务端错误。
    ServerError {
        /// 服务端返回的状态码。
        status: HttpStatusCode,
    },
    /// TCP/TLS 建连失败。
    Connect,
    /// 建连超时。
    ConnectTimeout,
    /// 响应头等待空闲超时。
    IdleTimeout,
    /// 响应体开始前的底层流错误。
    PreBodyStreamError,
    /// 收到 HTTP/2 `HTTP_1_1_REQUIRED`，切换至无池 HTTP/1.1。
    Http1RebuildRequired,
}

/// `SamplerActor` 传输与响应解码层统一错误枚举。
#[derive(Debug, Error)]
pub enum TransportError {
    /// 不可重试 HTTP 状态或重试用尽；携带响应头、响应体、安全凭据归因、结构化错误码与模型元数据。
    #[error("http status {status}")]
    HttpStatus {
        /// HTTP 响应状态码。
        status: HttpStatusCode,
        /// 原始响应头键值对。
        headers: Vec<(String, String)>,
        /// 原始响应体字节。
        body: Bytes,
        /// 发包时凭据携带与安全尾串归因状态。
        sent_credential: SentCredentialState,
        /// 解析自 `x-should-retry` 响应头的服务端重试意见。
        should_retry: Option<bool>,
        /// 解析自 `Retry-After` / `retry-after-ms` 响应头并限幅的退避秒数。
        retry_after_secs: Option<u64>,
        /// 从错误响应体提取的结构化错误码（如有）。
        error_code: Option<Box<ApiErrorCode>>,
        /// 从响应头提取的模型元数据（如有）。
        model_metadata: Option<Box<ResponseModelMetadata>>,
    },
    /// 发包前校验发现未压缩请求体超过配置字节上限。
    #[error("request body {actual_bytes} bytes exceeds limit {max_bytes} bytes")]
    RequestTooLarge {
        /// 压缩前实际字节数。
        actual_bytes: u64,
        /// 允许的最大字节数。
        max_bytes: u64,
    },
    /// 动态凭据获取失败。
    #[error(transparent)]
    Credential(#[from] CredentialError),
    /// 端点 URL、请求头或 mTLS 配置非法。
    #[error("invalid transport request: {detail}")]
    InvalidRequest {
        /// 非法配置说明。
        detail: String,
    },
    /// 建连失败且重试用尽。
    #[error("connect failed: {detail}")]
    Connect {
        /// 底层错误链说明。
        detail: String,
    },
    /// 建连超时且重试用尽。
    #[error("connect timed out after {timeout_ms}ms")]
    ConnectTimeout {
        /// 建连超时阈值（ms）。
        timeout_ms: DurationMs,
    },
    /// 响应头等待或流式读取空闲超时（注释行、被吞 check 帧、Ping 与无进展帧均不重置空闲计时）。
    #[error("stream idle timed out after {timeout_ms}ms (frames_delivered={frames_delivered})")]
    IdleTimeout {
        /// 空闲超时阈值（ms）。
        timeout_ms: DurationMs,
        /// 超时前已处理的有效帧数。
        frames_delivered: u64,
    },
    /// 响应体开始后连接中断（不再触发传输重试）。
    #[error("stream broken after {frames_delivered} frames: {detail}")]
    StreamBroken {
        /// 断连前已处理的有效帧数。
        frames_delivered: u64,
        /// 底层传输错误说明。
        detail: String,
    },
    /// SSE 行缓冲或单事件 `data:` 累积超过硬性内存上限。
    #[error("stream buffer exceeded {limit} byte limit")]
    BufferOverflow {
        /// 触发熔断的字节上限。
        limit: usize,
    },
    /// 协议层流到达 EOF 但缺少终态标记（如缺 `finish_reason`、`message_stop` 或 `response.completed`）。
    #[error("incomplete protocol stream after {frames_delivered} frames: {detail}")]
    IncompleteStream {
        /// 提前结束前已处理的帧数。
        frames_delivered: u64,
        /// 协议缺失说明。
        detail: String,
    },
    /// 服务端在响应流内上报的协议错误（如 `response.failed`、`response.error`、Anthropic `error` 或 HTTP 200 内嵌错误）。
    #[error("stream error ({error_type}): {message}")]
    StreamError {
        /// 流内错误事件或类型标识。
        error_type: String,
        /// 人类可读错误说明。
        message: String,
        /// 结构化错误码（如有）。
        code: Option<ApiErrorCode>,
        /// 是否具备基础可重试性。
        retryable: bool,
    },
    /// 响应 JSON 反序列化或协议契约校验失败（如重复 `call_id`、非法工具参数 JSON）。
    #[error("protocol decode error: {detail}")]
    ProtocolDecode {
        /// 解析或校验失败原因。
        detail: String,
    },
    /// Anthropic `max_tokens` 截断导致末尾 `tool_use` 入参为空对象。
    #[error("response truncated by max_tokens during tool call generation")]
    MaxTokensTruncation,
    /// 命中高置信服务端 Doom-Loop 触发条件并提前中止流。
    #[error("doom loop detected and aborted at frame {aborted_at_frame}")]
    DoomLoopAborted {
        /// 触发中止的高置信信号集合。
        triggers: Vec<DoomLoopSignal>,
        /// 中止时已观测的帧序号。
        aborted_at_frame: u64,
    },
    /// 环形缓冲队列已满（`RejectNewest` 策略）。
    #[error("sampler ring buffer full (capacity={capacity})")]
    QueueFull {
        /// 环形队列固定容量。
        capacity: QueueCapacity,
    },
    /// 环形缓冲队列溢出时被新请求覆盖淘汰（`EvictOldest` 策略）。
    #[error("request evicted from sampler ring buffer")]
    EvictedFromQueue,
    /// 请求被取消或调用方丢弃响应接收端。
    #[error("request cancelled")]
    Cancelled,
    /// `SamplerActor` 已关闭。
    #[error("sampler actor closed")]
    ActorClosed,
}
