//! 网络采样 Actor 层（`SamplerActor`）。
//!
//! - 通过 [`SamplerMailAddr`] 与单线程 [`SamplerActor`] 通信，内部使用固定容量 [`RequestRingBuffer`] 排队。
//! - 出站接收序列化 `Bytes`（[`HttpRequestSpec`]），入站支持三协议解码输出 `aelita-types` 统一语义结果或 [`ResponseDecode::Raw`] 透传。

#![deny(clippy::indexing_slicing)]

pub mod actor;
pub mod compression;
pub mod doom_loop;
pub mod endpoint;
pub mod error;
pub mod event;
pub mod metrics;
pub mod request;
pub mod retry;
pub mod ring_buffer;
pub mod sse;
pub mod stream;
mod task;
pub mod transport;
pub mod types;

pub use actor::{SamplerActor, SamplerActorConfig, SamplerCommand, SamplerMailAddr, SamplerStatus};
pub use aelita_types::protocol::ApiProtocol;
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
    ApiErrorCode, CredentialError, INVALID_IMAGE_ERROR_CODE, ResponseModelMetadata, RetryReason,
    SentCredentialState, TransportError,
};
pub use event::{
    CompletedResponse, MalformedToolCall, ModelStreamDelta, SamplerEvent, SamplingChannel,
    StopReason, Usage,
};
pub use metrics::{
    InferenceLatencyStats, LatencyPercentiles, LatencyTracker, TtftOutcome, compute_percentiles,
};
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
pub use stream::{extract_model_metadata, parse_error_code};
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
