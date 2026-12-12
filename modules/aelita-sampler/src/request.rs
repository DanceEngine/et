//! 提交给 `SamplerActor` 的请求结构、响应解码上下文与单请求选项。

use std::fmt::{self, Debug, Formatter};
use std::sync::Arc;
use std::time::Duration;

use aelita_types::id::ModelId;
use aelita_types::protocol::{ApiProtocol, ReasoningEffort};
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::client::StreamOptions;
use crate::doom_loop::DoomLoopConfig;
use crate::endpoint::Endpoint;
use crate::event::SamplerEnvelope;
use crate::retry::RetryPolicy;
use crate::types::{HttpRequestSpec, MaxRequestBytes, RequestId};

pub const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
pub const DEFAULT_IDLE_TIMEOUT: Duration = Duration::from_secs(300);

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RequestCompression {
    #[default]
    None,
    Zstd,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResponseMode {
    #[default]
    SseStream,
    UnaryBytes,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProtocolDecodeContext {
    pub protocol: ApiProtocol,
    pub model_id: ModelId,
    pub reasoning_effort: ReasoningEffort,
    #[serde(default)]
    pub reasoning_deltas_cumulative: bool,
}

impl ProtocolDecodeContext {
    #[must_use]
    pub const fn new(
        protocol: ApiProtocol,
        model_id: ModelId,
        reasoning_effort: ReasoningEffort,
    ) -> Self {
        Self {
            protocol,
            model_id,
            reasoning_effort,
            reasoning_deltas_cumulative: false,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum ResponseDecode {
    Protocol(ProtocolDecodeContext),
    #[default]
    Raw,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameMetricClass {
    Content,
    Metadata,
    Terminal,
}

pub type FrameClassifier = fn(Option<&str>, &str) -> FrameMetricClass;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct TimeoutConfig {
    pub connect_timeout: Duration,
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

#[derive(Clone, Default)]
pub struct RequestOptions {
    pub response_mode: ResponseMode,
    pub decode: ResponseDecode,
    pub stream_options: StreamOptions,
    pub compression: RequestCompression,
    pub max_request_bytes: Option<MaxRequestBytes>,
    pub retry_policy: Option<RetryPolicy>,
    pub timeouts: TimeoutConfig,
    pub doom_loop: Option<DoomLoopConfig>,
    pub cancel_token: Option<CancellationToken>,
    pub raw_frame_classifier: Option<FrameClassifier>,
    pub emit_raw_frames: bool,
}

impl RequestOptions {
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
            .field("stream_options", &self.stream_options)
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
            .field("emit_raw_frames", &self.emit_raw_frames)
            .finish()
    }
}

#[derive(Debug)]
pub struct SamplerRequest {
    pub request_id: RequestId,
    pub endpoint: Arc<Endpoint>,
    pub payload: HttpRequestSpec,
    pub response_tx: mpsc::Sender<SamplerEnvelope>,
    pub options: RequestOptions,
}

impl SamplerRequest {
    #[must_use]
    pub fn new(
        endpoint: Arc<Endpoint>,
        payload: HttpRequestSpec,
        response_tx: mpsc::Sender<SamplerEnvelope>,
    ) -> Self {
        Self::with_options(
            RequestId::now_v7(),
            endpoint,
            payload,
            response_tx,
            RequestOptions::default(),
        )
    }

    #[must_use]
    pub fn with_options(
        request_id: RequestId,
        endpoint: Arc<Endpoint>,
        payload: HttpRequestSpec,
        response_tx: mpsc::Sender<SamplerEnvelope>,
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
