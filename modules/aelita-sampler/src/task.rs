//! 单请求异步执行管道（`TaskRunner`）：凭据刷新、单次 Zstd 压缩、重试与 HTTP/1.1 回退、有界 Unary / 复用定时器 SSE、Doom-Loop 检测与三协议实时解码。

use std::collections::VecDeque;
use std::future::pending;
use std::pin::{Pin, pin};
use std::sync::Arc;
use std::time::{Duration, Instant};

use aelita_types::id::Timestamp;
use aelita_types::protocol::{ApiProtocol, Usage};
use bytes::Bytes;
use futures::{Stream, StreamExt, stream};
use reqwest::Response;
use reqwest::header::{
    AUTHORIZATION, CONTENT_ENCODING, CONTENT_LENGTH, CONTENT_TYPE, HeaderMap, HeaderValue,
};
use tokio::sync::mpsc;
use tokio::time::{Instant as TokioInstant, sleep, sleep_until, timeout};
use tokio_util::sync::CancellationToken;

use crate::anthropic::{AnthropicStreamDecoder, FrameStepOutcome, UnaryDecodeError};
use crate::client::{
    Auth, DEFAULT_ANTHROPIC_VERSION, DecodeContext, HeaderAuth, MAX_ERROR_BODY_BYTES,
    MAX_UNARY_BODY_BYTES, StreamOptions, apply_auth_headers, read_response_body,
};
use crate::compression;
use crate::decode_unary;
use crate::doom_loop::{DoomLoopDetector, DoomLoopSignal};
use crate::endpoint::{AuthScheme, Endpoint, error_detail};
use crate::error::{
    ApiErrorCode, CredentialError, SentCredentialState, TransportError, collect_header_pairs,
    parse_error_code,
};
use crate::event::{
    CompletedMessage, DeltaEvent, DoomLoopSignalsEvent, ModelMetadata, RawBodyEvent, RawSseEvent,
    RequestFailure, RetryEvent, SamplerEnvelope, StreamEnded, StreamEvent, StreamStarted,
};
use crate::metadata::{extract_model_metadata, now_timestamp};
use crate::metrics::{InferenceLatencyStats, LatencyTracker, TtftOutcome, duration_ms_between};
use crate::openai_chat::OpenAiChatStreamDecoder;
use crate::openai_responses::OpenAiResponsesStreamDecoder;
use crate::outbound::{Operation, PreparedBody, insert_header, json_headers, prepare_body};
use crate::request::{
    FrameClassifier, FrameMetricClass, ProtocolDecodeContext, ResponseDecode, ResponseMode,
    SamplerRequest,
};
use crate::retry::{
    RetryDecision, RetryPolicy, classify_header_timeout_retry, classify_http_status_retry,
    classify_transport_retry, parse_retry_after_secs, parse_should_retry_header,
};
use crate::ring_buffer::QueuedRequest;
use crate::sse::{SseError, SseEvent, SseStream};
use crate::transport::ResolvedClients;
use crate::types::{
    AttemptNumber, DurationMs, HttpStatusCode, MaxRequestBytes, RequestId, SecretToken,
    is_http_rate_limited, is_http_success,
};

pub(crate) struct TaskContext {
    pub(crate) queued: QueuedRequest,
    pub(crate) clients: ResolvedClients,
    pub(crate) default_retry_policy: RetryPolicy,
    pub(crate) actor_cancel: CancellationToken,
}

enum CancellationCause {
    Explicit,
    ReceiverClosed,
}

enum OpenOutcome {
    Opened {
        response: Response,
        status: HttpStatusCode,
        headers: Vec<(String, String)>,
        response_headers_ms: DurationMs,
        attempt: AttemptNumber,
    },
    Failed(TransportError),
    Cancelled(CancellationCause),
}

enum BodyOutcome {
    Body(Bytes),
    Failed(TransportError),
    Cancelled(CancellationCause),
}

enum SsePoll {
    Event(Option<Result<SseEvent, SseError>>),
    IdleTimeout,
    Cancelled(CancellationCause),
}

enum ProtocolDecoder {
    Anthropic(AnthropicStreamDecoder),
    OpenAiChat(OpenAiChatStreamDecoder),
    OpenAiResponses(OpenAiResponsesStreamDecoder),
}

impl ProtocolDecoder {
    fn new(
        ctx: ProtocolDecodeContext,
        operation: Operation,
        base_url: &str,
        stream_options: StreamOptions,
        received_at: Timestamp,
    ) -> Self {
        let decode = DecodeContext {
            model_id: ctx.model_id,
            reasoning_effort: ctx.reasoning_effort,
        };
        match ctx.protocol {
            ApiProtocol::AnthropicMessages => Self::Anthropic(AnthropicStreamDecoder::new(
                decode,
                operation,
                stream_options.emit_deltas,
                received_at,
            )),
            ApiProtocol::OpenAiChatCompletions => Self::OpenAiChat(OpenAiChatStreamDecoder::new(
                decode,
                stream_options.emit_deltas,
                ctx.reasoning_deltas_cumulative,
                received_at,
            )),
            ApiProtocol::OpenAiResponses => {
                Self::OpenAiResponses(OpenAiResponsesStreamDecoder::new(
                    decode,
                    base_url,
                    stream_options.emit_deltas,
                    received_at,
                ))
            }
        }
    }

    fn received_usage(&self) -> Option<Usage> {
        match self {
            Self::Anthropic(dec) => dec.received_usage(),
            Self::OpenAiChat(dec) => dec.received_usage(),
            Self::OpenAiResponses(dec) => dec.received_usage(),
        }
    }

    fn push_sse_frame(
        &mut self,
        event: Option<&str>,
        data: &[u8],
        received_at: Instant,
        latency: &mut LatencyTracker,
        pending: &mut VecDeque<StreamEvent>,
    ) -> Result<FrameStepOutcome, TransportError> {
        match self {
            Self::Anthropic(dec) => dec.push_sse_frame(event, data, received_at, latency, pending),
            Self::OpenAiChat(dec) => dec.push_sse_frame(data, received_at, latency, pending),
            Self::OpenAiResponses(dec) => {
                dec.push_sse_frame(event, data, received_at, latency, pending)
            }
        }
    }

    fn finish_terminal(
        self,
        ended_at: Instant,
        latency: &mut LatencyTracker,
        pending: &mut VecDeque<StreamEvent>,
    ) -> Result<(), TransportError> {
        match self {
            Self::Anthropic(dec) => dec.finish_terminal(ended_at, latency, pending, Vec::new()),
            Self::OpenAiChat(dec) => dec.finish_terminal(ended_at, latency, pending, Vec::new()),
            Self::OpenAiResponses(dec) => {
                dec.finish_terminal(ended_at, latency, pending, Vec::new())
            }
        }
    }

    fn finish_eof(
        self,
        frames_delivered: u64,
        ended_at: Instant,
        latency: &mut LatencyTracker,
        pending: &mut VecDeque<StreamEvent>,
    ) -> Result<(), TransportError> {
        match self {
            Self::Anthropic(dec) => {
                dec.finish_eof(frames_delivered, ended_at, latency, pending, Vec::new())
            }
            Self::OpenAiChat(dec) => {
                dec.finish_eof(frames_delivered, ended_at, latency, pending, Vec::new())
            }
            Self::OpenAiResponses(dec) => dec.finish_eof(frames_delivered),
        }
    }
}

pub(crate) fn is_event_stream(response: &Response) -> bool {
    response
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|value| value.as_bytes().split(|b| *b == b';').next())
        .is_some_and(|mime| mime.trim_ascii().eq_ignore_ascii_case(b"text/event-stream"))
}

// 部分网关即使收到 stream=false 也只返回 SSE。沿用协议终态规则，单次请求仅交付汇总结果。
pub(crate) async fn collect_unary_stream(
    ctx: ProtocolDecodeContext,
    operation: Operation,
    base_url: &str,
    started_at: Timestamp,
    chunks: impl Stream<Item = reqwest::Result<Bytes>>,
    buffered_at: Option<Instant>,
    latency: &mut LatencyTracker,
) -> Result<(Option<ModelMetadata>, CompletedMessage), Box<UnaryDecodeError>> {
    let mut decoder = ProtocolDecoder::new(
        ctx,
        operation,
        base_url,
        StreamOptions::disabled(),
        started_at,
    );
    let mut stream = pin!(SseStream::new(chunks));
    let mut pending = VecDeque::new();
    let mut metadata = None;
    let mut frames = 0;
    let (received, terminal) = loop {
        let frame = stream.next().await;
        // Actor 交付原始正文可能被消费者阻塞，按实际收完正文的时刻记账。
        let received = buffered_at.unwrap_or_else(Instant::now);
        let Some(frame) = frame else {
            break (received, false);
        };
        let frame = frame.map_err(|err| {
            Box::new(UnaryDecodeError {
                error: err.into_transport_error(frames),
                received_usage: decoder.received_usage(),
            })
        })?;
        frames += 1;
        let step = decoder
            .push_sse_frame(
                frame.event.as_deref(),
                &frame.data,
                received,
                latency,
                &mut pending,
            )
            .map_err(|error| {
                Box::new(UnaryDecodeError {
                    error,
                    received_usage: decoder.received_usage(),
                })
            })?;
        if step.finished {
            break (received, true);
        }
        for event in pending.drain(..) {
            let StreamEvent::ModelMetadata(meta) = event else {
                continue;
            };
            metadata = Some(meta);
        }
    };
    let usage = decoder.received_usage();
    let result = if terminal {
        decoder.finish_terminal(received, latency, &mut pending)
    } else {
        decoder.finish_eof(frames, received, latency, &mut pending)
    };
    result.map_err(|error| {
        Box::new(UnaryDecodeError {
            error,
            received_usage: usage,
        })
    })?;
    let mut message = None;
    for event in pending {
        match event {
            StreamEvent::ModelMetadata(meta) => metadata = Some(meta),
            StreamEvent::Message(completed) => message = Some(completed),
            // Unary 的生命周期和计时由调用入口统一交付，中间事件不重复发布。
            StreamEvent::StreamStarted(_)
            | StreamEvent::FirstToken(_)
            | StreamEvent::Delta(_)
            | StreamEvent::ContentBlock(_)
            | StreamEvent::Retrying(_)
            | StreamEvent::DoomLoopSignals(_)
            | StreamEvent::RawSse(_)
            | StreamEvent::RawBody(_)
            | StreamEvent::StreamEnded(_) => continue,
        }
    }
    let message = message.ok_or_else(|| {
        Box::new(UnaryDecodeError {
            error: TransportError::IncompleteStream {
                frames_delivered: frames,
                detail: "SSE response ended without a message".to_owned(),
            },
            received_usage: usage,
        })
    })?;
    Ok((metadata, message))
}

enum SseMode {
    Raw(Option<FrameClassifier>),
    Protocol(Box<ProtocolDecoder>),
}

impl SseMode {
    fn usage(&self) -> Option<Usage> {
        match self {
            Self::Raw(_) => None,
            Self::Protocol(dec) => dec.received_usage(),
        }
    }
}

async fn next_sse<S: Stream<Item = reqwest::Result<Bytes>>>(
    s: Pin<&mut Option<SseStream<S>>>,
) -> Option<Result<SseEvent, SseError>> {
    match s.as_pin_mut() {
        Some(mut active) => active.next().await,
        None => None,
    }
}

struct TaskRunner {
    request_id: RequestId,
    endpoint: Arc<Endpoint>,
    clients: ResolvedClients,
    response_tx: mpsc::Sender<SamplerEnvelope>,
    actor_cancel: CancellationToken,
    req_cancel: Option<CancellationToken>,
    idle_timeout: Duration,
    connect_timeout: Duration,
    retry_policy: RetryPolicy,
    latency: LatencyTracker,
    detector: Option<DoomLoopDetector>,
    stream_options: StreamOptions,
    emit_raw_frames: bool,
}

pub(crate) async fn run_request_task(ctx: TaskContext) {
    let queue_wait_ms = duration_ms_between(ctx.queued.enqueued_at, Instant::now());
    let SamplerRequest {
        request_id,
        endpoint,
        payload,
        response_tx,
        options,
    } = ctx.queued.request;
    let mut runner = TaskRunner {
        request_id,
        endpoint,
        clients: ctx.clients,
        response_tx,
        actor_cancel: ctx.actor_cancel,
        req_cancel: options.cancel_token,
        idle_timeout: options.timeouts.idle_timeout,
        connect_timeout: options.timeouts.connect_timeout,
        retry_policy: options.retry_policy.unwrap_or(ctx.default_retry_policy),
        latency: LatencyTracker::new(queue_wait_ms),
        detector: options.doom_loop.map(DoomLoopDetector::new),
        stream_options: options.stream_options,
        emit_raw_frames: options.emit_raw_frames,
    };
    if let Some(cause) = runner.check_cancelled() {
        runner.emit_cancelled(cause, None, None);
        return;
    }
    let url = match runner.endpoint.resolve_url(&payload.path) {
        Ok(u) => u,
        Err(err) => {
            runner.emit_failed(err, None, None).await;
            return;
        }
    };
    let mut base_headers = match build_base_headers(
        &runner.endpoint,
        &payload.headers,
        options.response_mode,
        runner.detector.as_ref(),
    ) {
        Ok(h) => h,
        Err(err) => {
            runner.emit_failed(err, None, None).await;
            return;
        }
    };
    // Actor 的路径由调用方提供。只识别 Responses 明确指定的独立压缩路径。
    let operation = match &options.decode {
        ResponseDecode::Protocol(ctx)
            if ctx.protocol == ApiProtocol::OpenAiResponses
                && url.split('?').next().is_some_and(|path| {
                    path.trim_end_matches('/').ends_with("/responses/compact")
                }) =>
        {
            Operation::ResponsesCompact
        }
        ResponseDecode::Protocol(_) | ResponseDecode::Raw => Operation::Generate,
    };
    let PreparedBody {
        bytes: body,
        operation,
    } = match prepare_actor_body(
        payload.body,
        &options.decode,
        operation,
        options.response_mode,
        &mut base_headers,
        options.max_request_bytes,
    ) {
        Ok(body) => body,
        Err(err) => {
            runner.emit_failed(err, None, None).await;
            return;
        }
    };
    let (prepared_body, compressed) =
        compression::maybe_compress_bytes(options.compression, body).await;
    if compressed {
        base_headers.remove(CONTENT_LENGTH);
        base_headers.insert(CONTENT_ENCODING, HeaderValue::from_static("zstd"));
    }

    let (response, status, resp_headers, response_headers_ms, attempt) = match runner
        .open_with_retries(&url, &payload.path, &prepared_body, &base_headers)
        .await
    {
        OpenOutcome::Opened {
            response,
            status,
            headers,
            response_headers_ms,
            attempt,
        } => (response, status, headers, response_headers_ms, attempt),
        OpenOutcome::Failed(err) => {
            let stats = runner.latency.finish(Instant::now());
            runner.emit_failed(err, None, Some(stats)).await;
            return;
        }
        OpenOutcome::Cancelled(cause) => {
            let stats = runner.latency.finish(Instant::now());
            runner.emit_cancelled(cause, None, Some(stats));
            return;
        }
    };

    let started_at = now_timestamp();
    let header_metadata =
        extract_model_metadata(&resp_headers).map(ModelMetadata::from_response_headers);
    let mut init_events = vec![StreamEvent::StreamStarted(StreamStarted {
        status,
        headers: resp_headers,
        started_at,
        queue_wait_ms,
        response_headers_ms,
        attempt,
    })];
    if let Some(metadata) = header_metadata {
        init_events.push(StreamEvent::ModelMetadata(metadata))
    }
    if !runner.send_events(init_events, None).await {
        drop(response);
        return;
    }

    runner.latency.begin_ttft();
    match options.response_mode {
        ResponseMode::UnaryBytes => {
            runner
                .drive_unary(response, options.decode, operation, started_at)
                .await
        }
        ResponseMode::SseStream => {
            runner
                .drive_sse(
                    response,
                    options.decode,
                    operation,
                    options.raw_frame_classifier,
                    started_at,
                )
                .await
        }
    }
}

impl TaskRunner {
    fn envelope_ok(&self, event: StreamEvent) -> SamplerEnvelope {
        SamplerEnvelope {
            request_id: self.request_id,
            outcome: Ok(event),
        }
    }

    fn take_signals(&mut self) -> Vec<DoomLoopSignal> {
        self.detector
            .take()
            .map(DoomLoopDetector::into_signals)
            .unwrap_or_default()
    }

    fn check_cancelled(&self) -> Option<CancellationCause> {
        if self.response_tx.is_closed() {
            return Some(CancellationCause::ReceiverClosed);
        }
        (self.actor_cancel.is_cancelled()
            || self
                .req_cancel
                .as_ref()
                .is_some_and(CancellationToken::is_cancelled))
        .then_some(CancellationCause::Explicit)
    }

    async fn wait_req_cancel(&self) {
        match self.req_cancel.as_ref() {
            Some(t) => t.cancelled().await,
            None => pending().await,
        }
    }

    async fn wait_cancelled(&self) -> CancellationCause {
        tokio::select! {
            biased;
            () = self.response_tx.closed() => CancellationCause::ReceiverClosed,
            () = self.actor_cancel.cancelled() => CancellationCause::Explicit,
            () = self.wait_req_cancel() => CancellationCause::Explicit,
        }
    }

    async fn reserve_with_cancel(
        &self,
    ) -> Result<mpsc::Permit<'_, SamplerEnvelope>, CancellationCause> {
        tokio::select! {
            biased;
            () = self.actor_cancel.cancelled() => Err(CancellationCause::Explicit),
            () = self.wait_req_cancel() => Err(CancellationCause::Explicit),
            res = self.response_tx.reserve() => res.map_err(|err| {
                tracing::trace!(%err, "response channel closed during reserve");
                CancellationCause::ReceiverClosed
            }),
        }
    }

    async fn send_event(&self, event: StreamEvent) -> Option<CancellationCause> {
        match self.reserve_with_cancel().await {
            Ok(p) => {
                p.send(self.envelope_ok(event));
                None
            }
            Err(c) => Some(c),
        }
    }

    async fn send_events(
        &mut self,
        events: impl IntoIterator<Item = StreamEvent>,
        usage: Option<Usage>,
    ) -> bool {
        for ev in events {
            if let Some(cause) = self.send_event(ev).await {
                self.cancel_stream(cause, usage);
                return false;
            }
        }
        true
    }

    async fn sleep_with_cancel(&self, duration: Duration) -> Option<CancellationCause> {
        if duration.is_zero() {
            return self.check_cancelled();
        }
        tokio::select! {
            biased;
            cause = self.wait_cancelled() => Some(cause),
            () = sleep(duration) => None,
        }
    }

    fn try_send_cancelled(
        &self,
        usage: Option<Usage>,
        metrics: Option<InferenceLatencyStats>,
        signals: Vec<DoomLoopSignal>,
    ) {
        let envelope = SamplerEnvelope {
            request_id: self.request_id,
            outcome: Err(Box::new(RequestFailure {
                error: TransportError::Cancelled,
                received_usage: usage,
                metrics: metrics.map(Box::new),
                doom_loop_signals: signals,
            })),
        };
        match self.response_tx.try_send(envelope) {
            Ok(()) => {}
            Err(err) => {
                tracing::debug!(request_id = %self.request_id, %err, "response channel unavailable for Cancelled");
            }
        }
    }

    fn emit_cancelled(
        &mut self,
        cause: CancellationCause,
        usage: Option<Usage>,
        metrics: Option<InferenceLatencyStats>,
    ) {
        if matches!(cause, CancellationCause::Explicit) {
            let signals = self.take_signals();
            self.try_send_cancelled(usage, metrics, signals);
        }
    }

    fn cancel_stream(&mut self, cause: CancellationCause, usage: Option<Usage>) {
        self.latency
            .finish_span_without_content(TtftOutcome::Dropped);
        let stats = self.latency.finish(Instant::now());
        self.emit_cancelled(cause, usage, Some(stats));
    }

    async fn emit_terminal_envelope(&self, envelope: SamplerEnvelope, usage_hint: Option<Usage>) {
        match self.reserve_with_cancel().await {
            Ok(permit) => permit.send(envelope),
            Err(CancellationCause::Explicit) => match envelope.outcome {
                Ok(StreamEvent::StreamEnded(ended)) => {
                    self.try_send_cancelled(
                        usage_hint,
                        Some(*ended.metrics),
                        ended.doom_loop_signals,
                    );
                }
                Err(fail) => {
                    self.try_send_cancelled(
                        fail.received_usage,
                        fail.metrics.map(|b| *b),
                        fail.doom_loop_signals,
                    );
                }
                Ok(_) => {}
            },
            Err(CancellationCause::ReceiverClosed) => {
                tracing::debug!(request_id = %self.request_id, "channel closed before terminal event");
            }
        }
    }

    async fn emit_pending_with_terminal(
        &mut self,
        mut pending: VecDeque<StreamEvent>,
        usage_hint: Option<Usage>,
    ) {
        let signals = self.take_signals();
        let terminal = match pending.pop_back() {
            Some(StreamEvent::StreamEnded(mut ended)) => {
                ended.doom_loop_signals = signals;
                Some(StreamEvent::StreamEnded(ended))
            }
            Some(other) => {
                pending.push_back(other);
                None
            }
            None => None,
        };
        let mut final_usage = usage_hint;
        for event in pending {
            if let StreamEvent::Message(msg) = &event
                && msg.usage.is_some()
            {
                final_usage = msg.usage;
            }
            if let Some(cause) = self.send_event(event).await {
                match terminal {
                    Some(StreamEvent::StreamEnded(ended)) => {
                        if matches!(cause, CancellationCause::Explicit) {
                            self.try_send_cancelled(
                                final_usage,
                                Some(*ended.metrics),
                                ended.doom_loop_signals,
                            );
                        }
                    }
                    _ => self.cancel_stream(cause, final_usage),
                }
                return;
            }
        }
        if let Some(ended_event) = terminal {
            self.emit_terminal_envelope(self.envelope_ok(ended_event), final_usage)
                .await;
        }
    }

    async fn emit_failed(
        &mut self,
        error: TransportError,
        usage: Option<Usage>,
        metrics: Option<InferenceLatencyStats>,
    ) {
        let signals = self.take_signals();
        let envelope = SamplerEnvelope {
            request_id: self.request_id,
            outcome: Err(Box::new(RequestFailure {
                error,
                received_usage: usage,
                metrics: metrics.map(Box::new),
                doom_loop_signals: signals,
            })),
        };
        self.emit_terminal_envelope(envelope, usage).await;
    }

    async fn fail_stream(&mut self, error: TransportError, usage: Option<Usage>) {
        self.latency.record_span_failure(&error.to_string());
        self.latency.finish_span_without_content(TtftOutcome::Error);
        let metrics = self.latency.finish(Instant::now());
        self.emit_failed(error, usage, Some(metrics)).await;
    }

    async fn abort_doom_loop(
        &mut self,
        triggers: Vec<DoomLoopSignal>,
        new_signals: Vec<DoomLoopSignal>,
        aborted_at_frame: u64,
        usage: Option<Usage>,
    ) {
        let err = TransportError::DoomLoopAborted {
            triggers,
            aborted_at_frame,
        };
        self.latency.record_span_failure(&err.to_string());
        self.latency.finish_span_without_content(TtftOutcome::Error);
        let metrics = self.latency.finish(Instant::now());
        if !new_signals.is_empty()
            && let Some(cause) = self
                .send_event(StreamEvent::DoomLoopSignals(DoomLoopSignalsEvent {
                    signals: new_signals,
                }))
                .await
        {
            self.emit_cancelled(cause, usage, Some(metrics));
            return;
        }
        self.emit_failed(err, usage, Some(metrics)).await;
    }

    async fn read_bounded_body(
        &self,
        response: Response,
        max_bytes: usize,
        truncate: bool,
    ) -> BodyOutcome {
        tokio::select! {
            biased;
            cause = self.wait_cancelled() => BodyOutcome::Cancelled(cause),
            result = read_response_body(response, max_bytes, truncate, Some(self.idle_timeout)) => match result {
                Ok(bytes) => BodyOutcome::Body(bytes),
                Err(err) => BodyOutcome::Failed(err),
            },
        }
    }

    async fn build_http_status_error(
        &self,
        resp: Response,
        status: HttpStatusCode,
        sent_credential: SentCredentialState,
        should_retry: Option<bool>,
        retry_after_secs: Option<u64>,
    ) -> Result<TransportError, CancellationCause> {
        let headers = collect_header_pairs(resp.headers());
        let model_metadata = extract_model_metadata(&headers).map(Box::new);
        let body = match self
            .read_bounded_body(resp, MAX_ERROR_BODY_BYTES, true)
            .await
        {
            BodyOutcome::Body(b) => b,
            BodyOutcome::Cancelled(cause) => return Err(cause),
            BodyOutcome::Failed(err) => {
                tracing::debug!(status = status.into_inner(), %err, "failed reading error body");
                Bytes::new()
            }
        };
        let error_code = parse_error_code(&body).map(Box::new);
        Ok(TransportError::HttpStatus {
            status,
            headers,
            body,
            sent_credential,
            should_retry,
            retry_after_secs,
            error_code,
            model_metadata,
        })
    }

    async fn open_with_retries(
        &mut self,
        url: &str,
        path: &str,
        body: &Bytes,
        base_headers: &HeaderMap,
    ) -> OpenOutcome {
        let mut attempt = AttemptNumber::first();
        let mut using_http1 = self.clients.primary_is_http1;
        loop {
            if let Some(cause) = self.check_cancelled() {
                return OpenOutcome::Cancelled(cause);
            }
            self.latency
                .begin_attempt_span(self.request_id, path, attempt.into_inner());

            enum Cred {
                Done(Result<Option<SecretToken>, CredentialError>),
                Cancel(CancellationCause),
            }
            let token = match tokio::select! {
                biased;
                cause = self.wait_cancelled() => Cred::Cancel(cause),
                res = self.endpoint.credential.resolve() => Cred::Done(res),
            } {
                Cred::Done(Ok(t)) => t,
                Cred::Cancel(cause) => return OpenOutcome::Cancelled(cause),
                Cred::Done(Err(err)) => {
                    self.latency.record_span_failure(&err.to_string());
                    return OpenOutcome::Failed(TransportError::Credential(err));
                }
            };

            let mut headers = base_headers.clone();
            let sent_credential =
                match apply_auth_header(&mut headers, self.endpoint.auth_scheme, token.as_ref()) {
                    Ok(s) => s,
                    Err(err) => {
                        self.latency.record_span_failure(&err.to_string());
                        return OpenOutcome::Failed(err);
                    }
                };
            let client = match self.clients.client_for(using_http1) {
                Ok(c) => c,
                Err(err) => {
                    self.latency.record_span_failure(&err.to_string());
                    return OpenOutcome::Failed(err);
                }
            };
            let req = client.post(url).headers(headers).body(body.clone());
            self.latency.mark_request_built();

            let send_res = tokio::select! {
                biased;
                cause = self.wait_cancelled() => return OpenOutcome::Cancelled(cause),
                res = timeout(self.idle_timeout, req.send()) => res,
            };

            let decision = match send_res {
                Ok(Ok(resp)) => {
                    let status = match HttpStatusCode::try_new(resp.status().as_u16()) {
                        Ok(c) => c,
                        Err(e) => {
                            let err = TransportError::InvalidRequest {
                                detail: format!("invalid HTTP status: {e}"),
                            };
                            self.latency.record_span_failure(&err.to_string());
                            return OpenOutcome::Failed(err);
                        }
                    };
                    let ok = is_http_success(status);
                    let response_headers_ms = self.latency.mark_headers_received_span(status, ok);
                    if ok {
                        let headers = collect_header_pairs(resp.headers());
                        return OpenOutcome::Opened {
                            response: resp,
                            status,
                            headers,
                            response_headers_ms,
                            attempt,
                        };
                    }
                    let should_retry = parse_should_retry_header(resp.headers());
                    let retry_after = parse_retry_after_secs(resp.headers());
                    let dec = classify_http_status_retry(
                        status,
                        should_retry,
                        retry_after,
                        attempt,
                        self.retry_policy,
                    );
                    if matches!(dec, RetryDecision::Retry { .. }) {
                        if is_http_rate_limited(status) {
                            let err = match self
                                .build_http_status_error(
                                    resp,
                                    status,
                                    sent_credential,
                                    should_retry,
                                    retry_after,
                                )
                                .await
                            {
                                Ok(e) => e,
                                Err(c) => return OpenOutcome::Cancelled(c),
                            };
                            match err {
                                TransportError::HttpStatus {
                                    ref body,
                                    ref error_code,
                                    ..
                                } if is_hard_quota_or_spend_limit(body, error_code.as_deref()) => {
                                    self.latency.record_span_failure(&err.to_string());
                                    return OpenOutcome::Failed(err);
                                }
                                _ => {}
                            }
                        } else {
                            drop(resp);
                        }
                        self.latency
                            .record_span_failure(&format!("HTTP {status}; retrying"));
                        Ok(dec)
                    } else {
                        let err = match self
                            .build_http_status_error(
                                resp,
                                status,
                                sent_credential,
                                should_retry,
                                retry_after,
                            )
                            .await
                        {
                            Ok(e) => e,
                            Err(c) => return OpenOutcome::Cancelled(c),
                        };
                        self.latency.record_span_failure(&err.to_string());
                        Err(err)
                    }
                }
                Ok(Err(req_err)) => {
                    let detail = error_detail(&req_err);
                    self.latency.record_span_failure(&detail);
                    match classify_transport_retry(
                        &req_err,
                        attempt,
                        self.retry_policy,
                        using_http1,
                    ) {
                        RetryDecision::Stop => Err(if req_err.is_timeout() {
                            TransportError::ConnectTimeout {
                                timeout_ms: DurationMs::from(self.connect_timeout),
                            }
                        } else {
                            TransportError::Connect { detail }
                        }),
                        retry => Ok(retry),
                    }
                }
                Err(_elapsed) => {
                    let err = TransportError::IdleTimeout {
                        timeout_ms: DurationMs::from(self.idle_timeout),
                        frames_delivered: 0,
                    };
                    self.latency.record_span_failure(&err.to_string());
                    match classify_header_timeout_retry(attempt, self.retry_policy, using_http1) {
                        RetryDecision::Stop => Err(err),
                        retry => Ok(retry),
                    }
                }
            };

            match decision {
                Ok(RetryDecision::Retry {
                    backoff,
                    reason,
                    switch_http1,
                }) => {
                    let ev = StreamEvent::Retrying(RetryEvent {
                        attempt,
                        max_attempts: self.retry_policy.max_attempts,
                        delay_ms: DurationMs::from(backoff),
                        reason,
                    });
                    if let Some(c) = self.send_event(ev).await {
                        return OpenOutcome::Cancelled(c);
                    }
                    if let Some(c) = self.sleep_with_cancel(backoff).await {
                        return OpenOutcome::Cancelled(c);
                    }
                    if switch_http1 {
                        using_http1 = true;
                        tracing::info!(request_id = %self.request_id, attempt = attempt.into_inner(), "switching retry to HTTP/1.1");
                    }
                    match attempt.checked_next() {
                        Some(next) => attempt = next,
                        None => {
                            return OpenOutcome::Failed(TransportError::Connect {
                                detail: "retry attempt counter overflow".to_owned(),
                            });
                        }
                    }
                }
                Ok(RetryDecision::Stop) => {
                    return OpenOutcome::Failed(TransportError::Connect {
                        detail: "retry stopped".to_owned(),
                    });
                }
                Err(err) => return OpenOutcome::Failed(err),
            }
        }
    }

    async fn drive_unary(
        &mut self,
        response: Response,
        decode: ResponseDecode,
        operation: Operation,
        started_at: Timestamp,
    ) {
        let event_stream = operation != Operation::ResponsesCompact && is_event_stream(&response);
        let bytes = match self
            .read_bounded_body(response, MAX_UNARY_BODY_BYTES, false)
            .await
        {
            BodyOutcome::Body(b) => b,
            BodyOutcome::Cancelled(c) => {
                self.cancel_stream(c, None);
                return;
            }
            BodyOutcome::Failed(error) => {
                self.fail_stream(error, None).await;
                return;
            }
        };
        let received_at = Instant::now();
        match decode {
            ResponseDecode::Raw => {
                self.latency.record_content_frame_at(received_at);
                let metrics = self.latency.finish(received_at);
                if let Some(c) = self
                    .send_event(StreamEvent::RawBody(RawBodyEvent { data: bytes }))
                    .await
                {
                    self.emit_cancelled(c, None, Some(metrics));
                    return;
                }
                let signals = self.take_signals();
                let ended = StreamEvent::StreamEnded(StreamEnded {
                    ended_at: now_timestamp(),
                    metrics: Box::new(metrics),
                    doom_loop_signals: signals,
                });
                self.emit_terminal_envelope(self.envelope_ok(ended), None)
                    .await;
            }
            ResponseDecode::Protocol(ctx) => {
                if !event_stream {
                    self.latency.record_content_frame_at(received_at);
                }
                if self.emit_raw_frames
                    && let Some(c) = self
                        .send_event(StreamEvent::RawBody(RawBodyEvent {
                            data: bytes.clone(),
                        }))
                        .await
                {
                    self.emit_cancelled(c, None, Some(self.latency.finish(received_at)));
                    return;
                }
                let base_url = self.endpoint.base_url.as_str();
                let decoded = if event_stream {
                    // Actor 先完成有界读取，保留取消、空闲超时和原始正文事件的既有契约。
                    collect_unary_stream(
                        ctx,
                        operation,
                        base_url,
                        started_at,
                        stream::iter([Ok(bytes)]),
                        Some(received_at),
                        &mut self.latency,
                    )
                    .await
                } else {
                    let decode = DecodeContext {
                        model_id: ctx.model_id,
                        reasoning_effort: ctx.reasoning_effort,
                    };
                    decode_unary(
                        operation,
                        ctx.protocol,
                        &decode,
                        base_url,
                        started_at,
                        &bytes,
                    )
                };
                let metrics = self.latency.finish(received_at);
                match decoded {
                    Ok((wire_meta, message)) => {
                        let usage = message.usage;
                        let mut pending = VecDeque::with_capacity(4);
                        if let Some(meta) = wire_meta {
                            pending.push_back(StreamEvent::ModelMetadata(meta))
                        }
                        if self.stream_options.emit_deltas
                            && let Some(u) = usage
                        {
                            pending.push_back(StreamEvent::Delta(DeltaEvent::Usage(u)))
                        }
                        pending.push_back(StreamEvent::Message(message));
                        pending.push_back(StreamEvent::StreamEnded(StreamEnded {
                            ended_at: now_timestamp(),
                            metrics: Box::new(metrics),
                            doom_loop_signals: Vec::new(),
                        }));
                        self.emit_pending_with_terminal(pending, usage).await;
                    }
                    Err(fail) => {
                        self.latency.record_span_failure(&fail.error.to_string());
                        let usage = fail.error.received_usage().or(fail.received_usage);
                        self.emit_failed(fail.error, usage, Some(metrics)).await;
                    }
                }
            }
        }
    }

    async fn drive_sse(
        &mut self,
        response: Response,
        decode: ResponseDecode,
        operation: Operation,
        classifier: Option<FrameClassifier>,
        started_at: Timestamp,
    ) {
        let mut sse = pin!(Some(SseStream::new(response.bytes_stream())));
        let mut idle = pin!(sleep_until(TokioInstant::now() + self.idle_timeout));
        let mut frames: u64 = 0;
        let mut raw_frame_index: u64 = 0;
        let mut pending: VecDeque<StreamEvent> = VecDeque::with_capacity(8);
        let mut mode = match decode {
            ResponseDecode::Raw => SseMode::Raw(classifier),
            ResponseDecode::Protocol(ctx) => SseMode::Protocol(Box::new(ProtocolDecoder::new(
                ctx,
                operation,
                self.endpoint.base_url.as_str(),
                self.stream_options,
                started_at,
            ))),
        };

        loop {
            let poll = tokio::select! {
                biased;
                cause = self.wait_cancelled() => SsePoll::Cancelled(cause),
                () = idle.as_mut() => SsePoll::IdleTimeout,
                ev = next_sse(sse.as_mut()) => SsePoll::Event(ev),
            };
            match poll {
                SsePoll::Cancelled(c) => {
                    sse.set(None);
                    self.cancel_stream(c, mode.usage());
                    return;
                }
                SsePoll::IdleTimeout => {
                    sse.set(None);
                    self.fail_stream(
                        TransportError::IdleTimeout {
                            timeout_ms: DurationMs::from(self.idle_timeout),
                            frames_delivered: frames,
                        },
                        mode.usage(),
                    )
                    .await;
                    return;
                }
                SsePoll::Event(Some(Err(err))) => {
                    sse.set(None);
                    self.fail_stream(err.into_transport_error(frames), mode.usage())
                        .await;
                    return;
                }
                SsePoll::Event(None) => {
                    sse.set(None);
                    let eof_at = Instant::now();
                    match mode {
                        SseMode::Raw(_) => {
                            self.latency
                                .finish_span_without_content(TtftOutcome::EndOfStream);
                            let metrics = self.latency.finish(eof_at);
                            let signals = self.take_signals();
                            let ended = StreamEvent::StreamEnded(StreamEnded {
                                ended_at: now_timestamp(),
                                metrics: Box::new(metrics),
                                doom_loop_signals: signals,
                            });
                            self.emit_terminal_envelope(self.envelope_ok(ended), None)
                                .await;
                        }
                        SseMode::Protocol(dec) => {
                            let usage = dec.received_usage();
                            match dec.finish_eof(frames, eof_at, &mut self.latency, &mut pending) {
                                Ok(()) => {
                                    self.emit_pending_with_terminal(pending, usage).await;
                                }
                                Err(err) => {
                                    let final_usage = err.received_usage().or(usage);
                                    self.fail_stream(err, final_usage).await;
                                }
                            }
                        }
                    }
                    return;
                }
                SsePoll::Event(Some(Ok(frame))) => {
                    let received_at = Instant::now();
                    let mut deferred_abort: Option<(Vec<DoomLoopSignal>, Vec<DoomLoopSignal>)> =
                        None;
                    if let Some(det) = self.detector.as_mut() {
                        let insp = det.inspect_bytes(frame.event_name(), &frame.data);
                        match insp.abort_triggers {
                            Some(triggers) => {
                                if matches!(mode, SseMode::Raw(_)) || insp.swallow_frame {
                                    sse.set(None);
                                    self.abort_doom_loop(
                                        triggers,
                                        insp.new_signals,
                                        frames,
                                        mode.usage(),
                                    )
                                    .await;
                                    return;
                                }
                                deferred_abort = Some((triggers, insp.new_signals));
                            }
                            None => {
                                if !insp.new_signals.is_empty()
                                    && !self
                                        .send_events(
                                            [StreamEvent::DoomLoopSignals(DoomLoopSignalsEvent {
                                                signals: insp.new_signals,
                                            })],
                                            mode.usage(),
                                        )
                                        .await
                                {
                                    sse.set(None);
                                    return;
                                }
                                if insp.swallow_frame {
                                    continue;
                                }
                            }
                        }
                    }
                    match mode {
                        SseMode::Raw(cls) => {
                            mode = SseMode::Raw(cls);
                            let class = match cls {
                                Some(f) => match frame.data_str() {
                                    Ok(t) => f(frame.event.as_deref(), t),
                                    Err(_) => f(
                                        frame.event.as_deref(),
                                        &String::from_utf8_lossy(&frame.data),
                                    ),
                                },
                                None => default_frame_metric_class(&frame.data),
                            };
                            if class == FrameMetricClass::Content {
                                self.latency.record_content_frame_at(received_at);
                            }
                            frames = frames.saturating_add(1);
                            let ev = StreamEvent::RawSse(RawSseEvent {
                                event: frame.event,
                                data: frame.data,
                                frame_index: frames,
                            });
                            if !self.send_events([ev], None).await {
                                sse.set(None);
                                return;
                            }
                            idle.as_mut().reset(TokioInstant::now() + self.idle_timeout);
                        }
                        SseMode::Protocol(mut dec) => {
                            let step_res = dec.push_sse_frame(
                                frame.event.as_deref(),
                                &frame.data,
                                received_at,
                                &mut self.latency,
                                &mut pending,
                            );
                            match step_res {
                                Ok(step) if !step.finished => {
                                    if let Some((triggers, new_signals)) = deferred_abort {
                                        sse.set(None);
                                        self.abort_doom_loop(
                                            triggers,
                                            new_signals,
                                            frames,
                                            dec.received_usage(),
                                        )
                                        .await;
                                        return;
                                    }
                                    if step.meaningful_progress {
                                        frames = frames.saturating_add(1);
                                        idle.as_mut()
                                            .reset(TokioInstant::now() + self.idle_timeout);
                                    }
                                    let usage = dec.received_usage();
                                    mode = SseMode::Protocol(dec);
                                    if self.emit_raw_frames {
                                        raw_frame_index = raw_frame_index.saturating_add(1);
                                        if !self
                                            .send_events(
                                                [StreamEvent::RawSse(RawSseEvent {
                                                    event: frame.event,
                                                    data: frame.data,
                                                    frame_index: raw_frame_index,
                                                })],
                                                usage,
                                            )
                                            .await
                                        {
                                            sse.set(None);
                                            return;
                                        }
                                    }
                                    if !self.send_events(pending.drain(..), usage).await {
                                        sse.set(None);
                                        return;
                                    }
                                }
                                Ok(_finished_step) => {
                                    sse.set(None);
                                    let usage = dec.received_usage();
                                    if self.emit_raw_frames {
                                        raw_frame_index = raw_frame_index.saturating_add(1);
                                        if !self
                                            .send_events(
                                                [StreamEvent::RawSse(RawSseEvent {
                                                    event: frame.event,
                                                    data: frame.data,
                                                    frame_index: raw_frame_index,
                                                })],
                                                usage,
                                            )
                                            .await
                                        {
                                            return;
                                        }
                                    }
                                    match deferred_abort {
                                        Some((_, sigs)) if !sigs.is_empty() => {
                                            if !self
                                                .send_events(
                                                    [StreamEvent::DoomLoopSignals(
                                                        DoomLoopSignalsEvent { signals: sigs },
                                                    )],
                                                    usage,
                                                )
                                                .await
                                            {
                                                return;
                                            }
                                        }
                                        Some(_) | None => {}
                                    }
                                    match dec.finish_terminal(
                                        received_at,
                                        &mut self.latency,
                                        &mut pending,
                                    ) {
                                        Ok(()) => {
                                            self.emit_pending_with_terminal(pending, usage).await;
                                        }
                                        Err(err) => {
                                            let final_usage = err.received_usage().or(usage);
                                            self.fail_stream(err, final_usage).await;
                                        }
                                    }
                                    return;
                                }
                                Err(err) => {
                                    sse.set(None);
                                    let usage =
                                        err.received_usage().or_else(|| dec.received_usage());
                                    if self.emit_raw_frames {
                                        raw_frame_index = raw_frame_index.saturating_add(1);
                                        if !self
                                            .send_events(
                                                [StreamEvent::RawSse(RawSseEvent {
                                                    event: frame.event,
                                                    data: frame.data,
                                                    frame_index: raw_frame_index,
                                                })],
                                                usage,
                                            )
                                            .await
                                        {
                                            return;
                                        }
                                    }
                                    match deferred_abort {
                                        Some((_, sigs)) if !sigs.is_empty() => {
                                            if !self
                                                .send_events(
                                                    [StreamEvent::DoomLoopSignals(
                                                        DoomLoopSignalsEvent { signals: sigs },
                                                    )],
                                                    usage,
                                                )
                                                .await
                                            {
                                                return;
                                            }
                                        }
                                        Some(_) | None => {}
                                    }
                                    self.fail_stream(err, usage).await;
                                    return;
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}

fn is_hard_quota_or_spend_limit(body: &[u8], error_code: Option<&ApiErrorCode>) -> bool {
    match error_code {
        Some(code)
            if matches!(
                code.as_str().to_ascii_lowercase().as_str(),
                "insufficient_quota"
                    | "enforced_spend_limit_reached"
                    | "spend_limit_reached"
                    | "billing_hard_limit_reached"
            ) =>
        {
            return true;
        }
        Some(_) | None => {}
    }
    let lower = String::from_utf8_lossy(body).to_ascii_lowercase();
    [
        "insufficient_quota",
        "enforced_spend_limit_reached",
        "spend limit",
        "spend cap",
        "spending limit",
        "quota exceeded",
        "billing hard limit",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

fn default_frame_metric_class(data: &[u8]) -> FrameMetricClass {
    let t = data.trim_ascii();
    if t.is_empty() || t == b"[DONE]" {
        FrameMetricClass::Terminal
    } else {
        FrameMetricClass::Content
    }
}

// 先限制输入开销，再校验补齐传输字段后的实际大小。Raw 正文保持原样。
fn prepare_actor_body(
    body: Bytes,
    decode: &ResponseDecode,
    operation: Operation,
    mode: ResponseMode,
    headers: &mut HeaderMap,
    max_bytes: Option<MaxRequestBytes>,
) -> Result<PreparedBody, TransportError> {
    let check_size = |actual_bytes: u64| match max_bytes {
        Some(limit) if actual_bytes > limit.into_inner() => Err(TransportError::RequestTooLarge {
            actual_bytes,
            max_bytes: limit.into_inner(),
        }),
        Some(_) | None => Ok(()),
    };
    check_size(body.len() as u64)?;
    let ResponseDecode::Protocol(context) = decode else {
        return Ok(PreparedBody {
            bytes: body,
            operation,
        });
    };
    if context.protocol == ApiProtocol::AnthropicMessages {
        headers
            .entry("anthropic-version")
            .or_insert(HeaderValue::from_static(DEFAULT_ANTHROPIC_VERSION));
    }
    let prepared = prepare_body(context.protocol, operation, mode, headers, body)?;
    check_size(prepared.bytes.len() as u64)?;
    Ok(prepared)
}

fn build_base_headers(
    endpoint: &Endpoint,
    req_headers: &[(String, String)],
    mode: ResponseMode,
    det: Option<&DoomLoopDetector>,
) -> Result<HeaderMap, TransportError> {
    let mut headers = json_headers(mode);
    for (k, v) in endpoint.default_headers.iter().chain(req_headers) {
        insert_header(&mut headers, k, v)?;
    }
    if let Some(d) = det {
        for (k, v) in d.request_headers() {
            insert_header(&mut headers, k, &v)?;
        }
    }
    Ok(headers)
}

fn apply_auth_header(
    headers: &mut HeaderMap,
    scheme: AuthScheme,
    token: Option<&SecretToken>,
) -> Result<SentCredentialState, TransportError> {
    headers.remove(AUTHORIZATION);
    headers.remove("x-api-key");
    let Some(token) = token else {
        return Ok(SentCredentialState::Missing);
    };
    let auth = match scheme {
        AuthScheme::Bearer => Auth::Bearer(token.expose()),
        AuthScheme::XApiKey => Auth::Header(HeaderAuth {
            name: "x-api-key",
            value: token.expose(),
        }),
    };
    apply_auth_headers(headers, auth)
}
