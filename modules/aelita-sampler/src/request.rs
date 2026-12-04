//! 提交给 `SamplerActor` 的完整模型网络请求结构体、响应解码上下文与单请求选项。

use std::fmt::{self, Debug, Formatter};
use std::sync::Arc;
use std::time::Duration;

use aelita_types::id::ModelId;
use aelita_types::protocol::{ApiProtocol, ReasoningEffort};
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::doom_loop::DoomLoopConfig;
use crate::endpoint::Endpoint;
use crate::event::SamplerEvent;
use crate::retry::RetryPolicy;
use crate::types::{HttpRequestSpec, MaxRequestBytes, RequestId};

/// 默认建连超时（10s）。
pub const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// 默认响应头等待与流式空闲超时（300s）。
pub const DEFAULT_IDLE_TIMEOUT: Duration = Duration::from_secs(300);

/// 请求体压缩策略。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RequestCompression {
    /// 不压缩。
    #[default]
    None,
    /// 原始请求体达到 64 KiB 阈值时采用 Zstd level 3 压缩并附加 `Content-Encoding: zstd`。
    Zstd,
}

/// 响应体读取模式。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResponseMode {
    /// SSE 增量流式分帧模式（默认）。
    #[default]
    SseStream,
    /// 非流式整包字节模式（`Protocol` 下解码为 `Completed`；`Raw` 下发出 `RawBody` + `RawEnded`）。
    UnaryBytes,
}

/// 协议响应解码所需的最小请求上下文（用于选择三协议状态机与组装统一 `AssistantItem`）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProtocolDecodeContext {
    /// 目标响应线协议（`AnthropicMessages` / `OpenAiResponses` / `OpenAiChatCompletions`）。
    pub protocol: ApiProtocol,
    /// 请求目标模型标识（服务端未回报模型名时的回退值）。
    pub model_id: ModelId,
    /// 请求时设定的推理等级（写入 `AssistantItem::reasoning_effort` 与缺省 `reply_reasoning_effort`）。
    pub reasoning_effort: ReasoningEffort,
}

/// 响应解码策略。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum ResponseDecode {
    /// 按 `aelita-protocol` 完整协议结构解码并驱动三协议状态机，向 `response_tx` 发送统一 `aelita-types` 事件与终态。
    Protocol(ProtocolDecodeContext),
    /// 原始字节透传模式（仅发 `RawSse` / `RawBody` / `RawEnded`，不做协议反序列化）。
    #[default]
    Raw,
}

/// 原始透传模式（`ResponseDecode::Raw`）下的单条 SSE 帧延迟指标分类结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameMetricClass {
    /// 计入 TTFT 与 ITL 的有效内容帧。
    Content,
    /// 元数据或控制帧（正常回传调用方，不触发 TTFT/ITL 计时）。
    Metadata,
    /// 终态标记帧（不计入 ITL）。
    Terminal,
}

/// 供 `ResponseDecode::Raw` 模式注入的零开销帧指标分类函数指针。
pub type FrameClassifier = fn(Option<&str>, &str) -> FrameMetricClass;

/// 单请求超时配置。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct TimeoutConfig {
    /// 建立 TCP/TLS 连接的超时阈值（默认 10s）。
    pub connect_timeout: Duration,
    /// 响应头等待及连续实质进展事件之间的最大静默阈值（默认 300s；注释行、被吞 check 帧、Ping 与无进展帧均不重置计时）。
    pub idle_timeout: Duration,
}

impl Default for TimeoutConfig {
    fn default() -> Self {
        Self {
            connect_timeout: DEFAULT_CONNECT_TIMEOUT,
            idle_timeout: DEFAULT_IDLE_TIMEOUT,
        }
    }
}

/// 单请求传输与响应解码控制选项。
#[derive(Clone, Default)]
pub struct RequestOptions {
    /// 响应读取模式（默认 `SseStream`）。
    pub response_mode: ResponseMode,
    /// 响应解码策略（协议语义解码或原始字节透传）。
    pub decode: ResponseDecode,
    /// 请求体压缩策略（默认不压缩）。
    pub compression: RequestCompression,
    /// 压缩前原始请求体最大字节数限制。
    pub max_request_bytes: Option<MaxRequestBytes>,
    /// 单请求重试策略覆写（`None` 时沿用 `SamplerActorConfig::default_retry_policy`）。
    pub retry_policy: Option<RetryPolicy>,
    /// 连接超时与空闲超时配置。
    pub timeouts: TimeoutConfig,
    /// 服务端 Doom-Loop 检测与高置信提前中止策略（`None` 表示关闭检测）。
    pub doom_loop: Option<DoomLoopConfig>,
    /// 可选外部取消令牌（与 `SamplerCommand::Cancel`、丢弃 `response_rx` 等价）。
    pub cancel_token: Option<CancellationToken>,
    /// 仅在 `ResponseDecode::Raw` 下生效的可选帧指标分类函数指针；`Protocol` 模式下由三协议状态机自动判定。
    pub raw_frame_classifier: Option<FrameClassifier>,
}

impl RequestOptions {
    /// 构造启用指定协议语义解码的默认选项（`ResponseMode::SseStream`）。
    #[must_use]
    pub fn for_protocol(context: ProtocolDecodeContext) -> Self {
        Self {
            decode: ResponseDecode::Protocol(context),
            ..Self::default()
        }
    }
}

impl Debug for RequestOptions {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_struct("RequestOptions")
            .field("response_mode", &self.response_mode)
            .field("decode", &self.decode)
            .field("compression", &self.compression)
            .field("max_request_bytes", &self.max_request_bytes)
            .field("retry_policy", &self.retry_policy)
            .field("timeouts", &self.timeouts)
            .field("doom_loop", &self.doom_loop)
            .field("has_cancel_token", &self.cancel_token.is_some())
            .field(
                "has_raw_frame_classifier",
                &self.raw_frame_classifier.is_some(),
            )
            .finish()
    }
}

/// 提交给 `SamplerActor` 的完整模型网络请求结构体（入站仅接收序列化后 `Bytes`）。
#[derive(Debug)]
pub struct SamplerRequest {
    /// 请求唯一标识（UUID v7）。
    pub request_id: RequestId,
    /// 目标模型端点（含 URL、凭据源、鉴权方案与可选 mTLS）。
    pub endpoint: Arc<Endpoint>,
    /// 已序列化的出站请求描述（路径、非认证请求头、原始 `Bytes` 请求体）。
    pub payload: HttpRequestSpec,
    /// 流式响应事件通道发送端：响应流与终态事件均经此发送端回传调用方。
    pub response_tx: mpsc::Sender<SamplerEvent>,
    /// 单请求传输与响应解码控制选项。
    pub options: RequestOptions,
}

impl SamplerRequest {
    /// 使用自动生成的 UUID v7 `RequestId` 与默认选项构造请求。
    #[must_use]
    pub fn new(
        endpoint: Arc<Endpoint>,
        payload: HttpRequestSpec,
        response_tx: mpsc::Sender<SamplerEvent>,
    ) -> Self {
        Self {
            request_id: RequestId::now_v7(),
            endpoint,
            payload,
            response_tx,
            options: RequestOptions::default(),
        }
    }

    /// 显式指定 `RequestId` 与 `RequestOptions` 构造请求。
    #[must_use]
    pub fn with_options(
        request_id: RequestId,
        endpoint: Arc<Endpoint>,
        payload: HttpRequestSpec,
        response_tx: mpsc::Sender<SamplerEvent>,
        options: RequestOptions,
    ) -> Self {
        Self {
            request_id,
            endpoint,
            payload,
            response_tx,
            options,
        }
    }
}
