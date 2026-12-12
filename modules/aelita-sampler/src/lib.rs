//! 高性能 LLM 采样层：同时提供无状态三协议单函数 / 统一拉取流入口，以及完整的 `SamplerActor` 调度、Doom-Loop 检测、四阶段延迟观测与 HTTP/2-HTTP/1.1 重试传输管道。

#![deny(clippy::indexing_slicing)]

pub mod actor;
pub mod anthropic;
pub mod client;
pub mod compression;
pub mod doom_loop;
pub mod endpoint;
pub mod error;
pub mod event;
mod metadata;
pub mod metrics;
pub mod openai_chat;
pub mod openai_responses;
mod outbound;
pub mod request;
pub mod retry;
pub mod ring_buffer;
pub mod sse;
mod task;
pub mod transport;
pub mod types;

use std::pin::Pin;
use std::time::Instant;

use aelita_types::id::Timestamp;
use futures::Stream;
use serde::Serialize;

pub use actor::{SamplerActor, SamplerActorConfig, SamplerCommand, SamplerMailAddr, SamplerStatus};
pub use anthropic::AnthropicConfig;
use anthropic::UnaryDecodeError;
pub use client::{
    ANTHROPIC_VERSION_2026_10_21, Auth, BearerAndHeaderAuth, ClientConfig,
    DEFAULT_ANTHROPIC_VERSION, DEFAULT_CLIENT_CONNECT_TIMEOUT, DEFAULT_EMIT_DELTAS,
    DEFAULT_FOLLOW_REDIRECTS, DEFAULT_HTTP1_ONLY, DEFAULT_POOL_IDLE_PER_HOST,
    DEFAULT_TCP_KEEPALIVE, DEFAULT_TIMEOUT, DEFAULT_USER_AGENT, DecodeContext, HeaderAuth,
    ProviderConfig, RequestConfig, StreamOptions, create_client, parse_proxy,
};
pub use compression::{MIN_COMPRESS_BYTES, maybe_compress_bytes, should_compress};
pub use doom_loop::{
    DOOM_LOOP_CHECK_EVENT_TYPE, DOOM_LOOP_CHECK_HEADER, DoomLoopConfig, DoomLoopDetector,
    DoomLoopInspection, DoomLoopPeek, DoomLoopSignal, DoomLoopSignalKind,
    EXACT_REPETITION_CHECK_HEADER, MAX_COLLECTED_DOOM_LOOP_SIGNALS, MAX_DOOM_LOOP_SIGNAL_BYTES,
    THINKING_CHANNEL, peek_doom_loop, peek_doom_loop_bytes,
};
pub use endpoint::{
    AuthScheme, CredentialFetch, CredentialSource, Endpoint, MAX_MTLS_IDENTITY_FILE_BYTES,
    MtlsIdentity,
};
pub use error::{
    ApiErrorCode, CanonicalErrorKind, CredentialError, INVALID_IMAGE_ERROR_CODE,
    InvalidProxyUrlError, InvalidToolArgumentsError, ProxyError, ResponseModelMetadata,
    RetryReason, SentCredentialState, TransportError, UnsupportedProxySchemeError,
    parse_error_code,
};
pub use event::{
    Annotation, ApiProtocol, AssistantItem, BlockCitationRange, CharCitationRange,
    CompletedMessage, ContentBlock, ContentBlockBoundary, ContentBlockType, DeltaEvent,
    DocumentCitation, DocumentCitationLocation, DoomLoopSignalsEvent, FileCitation,
    FilePathAnnotation, FirstToken, ModelMetadata, PageCitationRange, RawBodyEvent, RawSseEvent,
    RequestFailure, RetryEvent, SamplerEnvelope, SearchResultCitationLocation, StopReason,
    StreamContentBlock, StreamEnded, StreamEvent, StreamStarted, ToolInputJsonDelta, ToolUse,
    ToolUseIdentity, UnaryResponse, UrlCitation, Usage,
};
pub use metadata::extract_model_metadata;
use metadata::now_timestamp;
pub use metrics::{
    InferenceLatencyStats, LatencyPercentiles, LatencyTracker, TtftOutcome, compute_percentiles,
};
pub use openai_chat::OpenAiChatConfig;
pub use openai_responses::OpenAiResponsesConfig;
use outbound::Operation;
pub use request::{
    DEFAULT_CONNECT_TIMEOUT, DEFAULT_IDLE_TIMEOUT, FrameClassifier, FrameMetricClass,
    ProtocolDecodeContext, RequestCompression, RequestOptions, ResponseDecode, ResponseMode,
    SamplerRequest, TimeoutConfig,
};
pub use retry::{
    MAX_RETRY_AFTER_SECS, MAX_RETRY_BACKOFF, RetryDecision, RetryPolicy, TRANSPORT_REBUILD_BACKOFF,
    classify_header_timeout_retry, classify_http_status_retry, classify_transport_retry,
    jitter_backoff, parse_retry_after_secs, parse_should_retry_header, requires_http1,
    retry_backoff_with_jitter,
};
pub use ring_buffer::{OverflowPolicy, PushOutcome, QueuedRequest, RequestRingBuffer};
pub use sse::{MAX_BUFFER, MAX_EVENT_DATA, SseError, SseEvent, SseStream};
pub use transport::{
    DEFAULT_POOL_IDLE_TIMEOUT, DEFAULT_POOL_MAX_IDLE_PER_HOST, MAX_MTLS_CLIENTS,
    MAX_TRACKED_ORIGINS, PREWARM_DRAIN_CAP_BYTES, PREWARM_TIMEOUT, PrewarmOutcome, PrewarmReport,
    configure_http1_client, configure_http2_client,
};
pub use types::{
    AttemptNumber, BEARER_SUFFIX_LEN, ChannelCapacity, CredentialSuffix,
    DEFAULT_DOOM_LOOP_THRESHOLD, DEFAULT_DOOM_LOOP_WINDOW_TOKENS,
    DEFAULT_EXACT_REPETITION_MIN_TOKENS, DEFAULT_MAILBOX_CAPACITY, DEFAULT_MAX_ATTEMPTS,
    DEFAULT_MAX_CONCURRENCY, DEFAULT_RATE_LIMIT_MAX_ATTEMPTS, DEFAULT_RING_QUEUE_CAPACITY,
    DoomLoopThreshold, DoomLoopWindowTokens, DurationMs, EndpointUrl, ExactRepetitionMinTokens,
    HttpRequestSpec, HttpStatusCode, MaxAttempts, MaxConcurrency, MaxRequestBytes, QueueCapacity,
    RATE_LIMIT_RETRY_DISABLED, RateLimitMaxAttempts, RequestId, SecretToken,
};

/// 协议无关的统一异步流类型别名（仅在统一入口处做类型擦除与装箱）。
pub type UnifiedStream =
    Pin<Box<dyn Stream<Item = Result<StreamEvent, TransportError>> + Send + Sync>>;

/// 三协议统一调用目标配置。
pub enum LlmTarget<'a> {
    Anthropic(AnthropicConfig<'a>),
    OpenAiChat(OpenAiChatConfig<'a>),
    OpenAiResponses(OpenAiResponsesConfig<'a>),
}

impl<'a> LlmTarget<'a> {
    /// 从协议枚举与公共请求配置构造面向用户的默认协议目标（默认值仅在外部边界收敛）。
    #[must_use]
    pub const fn for_protocol(protocol: ApiProtocol, request: RequestConfig<'a>) -> Self {
        match protocol {
            ApiProtocol::AnthropicMessages => Self::Anthropic(AnthropicConfig {
                request,
                api_version: DEFAULT_ANTHROPIC_VERSION,
                beta_features: None,
                user_agent: DEFAULT_USER_AGENT,
            }),
            ApiProtocol::OpenAiChatCompletions => Self::OpenAiChat(OpenAiChatConfig {
                request,
                reasoning_deltas_cumulative: false,
                user_agent: DEFAULT_USER_AGENT,
            }),
            ApiProtocol::OpenAiResponses => Self::OpenAiResponses(OpenAiResponsesConfig {
                request,
                user_agent: DEFAULT_USER_AGENT,
            }),
        }
    }
}

/// 协议无关的统一流式采样入口：实时输出 `StreamEvent`（可选打字机增量 + 实时完整内容块 + 终态消息 + 生命周期/性能事件）。
pub async fn query_stream(
    target: LlmTarget<'_>,
    body: &(impl Serialize + Sync),
) -> Result<UnifiedStream, TransportError> {
    match target {
        LlmTarget::Anthropic(config) => {
            let stream = anthropic::stream(config, body).await?;
            Ok(Box::pin(stream))
        }
        LlmTarget::OpenAiChat(config) => {
            let stream = openai_chat::stream(config, body).await?;
            Ok(Box::pin(stream))
        }
        LlmTarget::OpenAiResponses(config) => {
            let stream = openai_responses::stream(config, body).await?;
            Ok(Box::pin(stream))
        }
    }
}

/// 协议无关的统一非流式采样入口：返回包含耗时、模型元数据与终态消息的 `UnaryResponse`。
pub async fn query_unary(
    target: LlmTarget<'_>,
    body: &(impl Serialize + Sync),
) -> Result<UnaryResponse, TransportError> {
    query_unary_post(target, Operation::Generate, body).await
}

async fn query_unary_post(
    target: LlmTarget<'_>,
    operation: Operation,
    body: &(impl Serialize + Sync),
) -> Result<UnaryResponse, TransportError> {
    let mut opened = target
        .send(operation, ResponseMode::UnaryBytes, body)
        .await?;
    let (result, received) = if opened.operation != Operation::ResponsesCompact
        && task::is_event_stream(&opened.response)
    {
        let ctx = ProtocolDecodeContext {
            protocol: opened.protocol,
            model_id: opened.decode.model_id,
            reasoning_effort: opened.decode.reasoning_effort,
            reasoning_deltas_cumulative: opened.reasoning_deltas_cumulative,
        };
        let decoded = task::collect_unary_stream(
            ctx,
            opened.operation,
            opened.base_url,
            opened.started.started_at,
            opened.response.bytes_stream(),
            None,
            &mut opened.latency,
        )
        .await;
        (decoded, Instant::now())
    } else {
        let bytes =
            client::read_response_body(opened.response, client::MAX_UNARY_BODY_BYTES, false, None)
                .await?;
        let received = Instant::now();
        opened.latency.record_content_frame_at(received);
        let decoded = decode_unary(
            opened.operation,
            opened.protocol,
            &opened.decode,
            opened.base_url,
            opened.started.started_at,
            &bytes,
        );
        (decoded, received)
    };
    let (wire, message) = result.map_err(|failure| failure.error)?;
    let metadata = match (opened.header_metadata, wire) {
        (Some(mut header), Some(wire)) => {
            header.model_id = wire.model_id;
            header.model_fingerprint = wire.model_fingerprint;
            Some(header)
        }
        (header, wire) => header.or(wire),
    };
    Ok(UnaryResponse {
        started: opened.started,
        metadata,
        message,
        ended: StreamEnded {
            ended_at: now_timestamp(),
            metrics: Box::new(opened.latency.finish(received)),
            doom_loop_signals: Vec::new(),
        },
    })
}

fn decode_unary(
    operation: Operation,
    protocol: ApiProtocol,
    decode: &DecodeContext,
    base_url: &str,
    received_at: Timestamp,
    bytes: &[u8],
) -> Result<(Option<ModelMetadata>, CompletedMessage), Box<UnaryDecodeError>> {
    if operation == Operation::ResponsesCompact {
        return openai_responses::decode_compact_bytes(bytes, decode, base_url, received_at);
    }
    match protocol {
        ApiProtocol::AnthropicMessages => {
            anthropic::decode_unary_bytes(bytes, decode, operation, received_at)
        }
        ApiProtocol::OpenAiChatCompletions => {
            openai_chat::decode_unary_bytes(bytes, decode, received_at)
        }
        ApiProtocol::OpenAiResponses => {
            openai_responses::decode_unary_bytes(bytes, decode, base_url, received_at)
        }
    }
}
