//! 单请求异步执行管道：凭据刷新、大小校验、Zstd 压缩、响应体前重试、SSE/Unary 读取、三协议语义解码、Doom-Loop 与延迟统计。

use std::pin::{Pin, pin};
use std::time::{Duration, Instant};

use aelita_types::id::Timestamp;
use bytes::Bytes;
use futures::{Stream, StreamExt};
use reqwest::header::{
    ACCEPT, AUTHORIZATION, CONTENT_ENCODING, CONTENT_TYPE, HeaderMap, HeaderName, HeaderValue,
};
use reqwest::{Client, Response};
use tokio::sync::mpsc;
use tokio::time::{Instant as TokioInstant, sleep, sleep_until, timeout};
use tokio_util::sync::CancellationToken;

use crate::compression;
use crate::doom_loop::{DoomLoopDetector, DoomLoopSignal};
use crate::endpoint::{AuthScheme, Endpoint, error_detail};
use crate::error::{
    ApiErrorCode, CredentialError, RetryReason, SentCredentialState, TransportError,
};
use crate::event::{CompletedResponse, SamplerEvent, Usage};
use crate::metrics::{
    InferenceLatencyStats, LatencyTracker, StreamSpanTiming, TtftOutcome, duration_ms_between,
};
use crate::request::{
    FrameClassifier, FrameMetricClass, ProtocolDecodeContext, RequestCompression, ResponseDecode,
    ResponseMode, SamplerRequest,
};
use crate::retry::{
    RetryDecision, RetryPolicy, classify_header_timeout_retry, classify_http_status_retry,
    classify_transport_retry, parse_retry_after_secs, parse_should_retry_header,
};
use crate::ring_buffer::QueuedRequest;
use crate::sse::{SseError, SseEvent, SseStream};
use crate::stream::metadata::{extract_model_metadata, now_timestamp, parse_error_code};
use crate::stream::{ProtocolStreamDecoder, StreamStep, StreamTerminal};
use crate::transport::ResolvedClients;
use crate::types::{
    AttemptNumber, DurationMs, HttpStatusCode, RequestId, SecretToken, is_http_rate_limited,
    is_http_success,
};

/// 单请求后台任务结束时回传给 `SamplerActor` 的完成凭证。
#[derive(Debug, Clone, Copy)]
pub(crate) struct CompletedRequest {
    pub(crate) request_id: RequestId,
}

/// 驱动单个已出队请求的完整参数集合。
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
        timing: StreamSpanTiming,
    },
    Failed(TransportError),
    Cancelled(CancellationCause),
}

enum RawFrameAction {
    Delivered,
    Swallowed,
    Aborted {
        error: TransportError,
        new_signals: Vec<DoomLoopSignal>,
    },
    Cancelled(CancellationCause),
}

enum ProtocolFrameAction {
    Progress(ProtocolStreamDecoder),
    Idle(ProtocolStreamDecoder),
    Terminal(StreamTerminal),
    DoomAborted {
        error: TransportError,
        new_signals: Vec<DoomLoopSignal>,
        received_usage: Option<Usage>,
    },
    Cancelled {
        cause: CancellationCause,
        received_usage: Option<Usage>,
    },
}

enum AttemptFailure {
    Retry {
        backoff: Duration,
        reason: RetryReason,
        switch_http1: bool,
    },
    Stop(TransportError),
}

enum UnaryReadOutcome {
    Body(Bytes),
    StreamErr(reqwest::Error),
    Timeout,
    Cancelled(CancellationCause),
}

enum SsePollOutcome {
    Event(Option<Result<SseEvent, SseError>>),
    IdleTimeout,
    Cancelled(CancellationCause),
}

async fn next_sse_event<S>(
    stream: Pin<&mut Option<SseStream<S>>>,
) -> Option<Result<SseEvent, SseError>>
where
    S: Stream<Item = reqwest::Result<Bytes>>,
{
    match stream.as_pin_mut() {
        Some(mut active) => active.next().await,
        None => None,
    }
}

fn sse_error_to_transport(err: SseError, frames_delivered: u64) -> TransportError {
    match err {
        SseError::Transport(req_err) => TransportError::StreamBroken {
            frames_delivered,
            detail: error_detail(&req_err),
        },
        SseError::BufferOverflow { limit } => TransportError::BufferOverflow { limit },
        SseError::Utf8(utf8_err) => TransportError::ProtocolDecode {
            detail: format!("invalid UTF-8 in SSE stream: {utf8_err}"),
        },
    }
}

/// 执行单条采样请求并在结束时返回完成凭证。
pub(crate) async fn run_request_task(ctx: TaskContext) -> CompletedRequest {
    let request_id = ctx.queued.request.request_id;
    execute_request(ctx).await;
    CompletedRequest { request_id }
}

async fn execute_request(ctx: TaskContext) {
    let TaskContext {
        queued,
        clients,
        default_retry_policy,
        actor_cancel,
    } = ctx;

    let queue_wait_ms = duration_ms_between(queued.enqueued_at, Instant::now());
    let SamplerRequest {
        request_id,
        endpoint,
        payload,
        response_tx,
        options,
    } = queued.request;

    let req_cancel = options.cancel_token.clone();

    if let Some(cause) = check_cancelled(&actor_cancel, req_cancel.as_ref(), &response_tx) {
        if matches!(cause, CancellationCause::Explicit) {
            emit_cancelled_nonblocking(&response_tx, request_id, None, None, Vec::new());
        }
        return;
    }

    if let Some(limit) = options.max_request_bytes {
        let actual_bytes = payload.body.len() as u64;
        if actual_bytes > limit.into_inner() {
            emit_failed(
                &response_tx,
                request_id,
                TransportError::RequestTooLarge {
                    actual_bytes,
                    max_bytes: limit.into_inner(),
                },
                None,
                None,
                Vec::new(),
                &actor_cancel,
                req_cancel.as_ref(),
            )
            .await;
            return;
        }
    }

    let url = match endpoint.resolve_url(&payload.path) {
        Ok(url) => url,
        Err(err) => {
            emit_failed(
                &response_tx,
                request_id,
                err,
                None,
                None,
                Vec::new(),
                &actor_cancel,
                req_cancel.as_ref(),
            )
            .await;
            return;
        }
    };

    let detector = options.doom_loop.map(DoomLoopDetector::new);
    let base_headers = match build_base_headers(
        &endpoint,
        &payload.headers,
        options.response_mode,
        detector.as_ref(),
    ) {
        Ok(headers) => headers,
        Err(err) => {
            emit_failed(
                &response_tx,
                request_id,
                err,
                None,
                None,
                Vec::new(),
                &actor_cancel,
                req_cancel.as_ref(),
            )
            .await;
            return;
        }
    };

    let retry_policy = options.retry_policy.unwrap_or(default_retry_policy);
    let mut latency = LatencyTracker::new(queue_wait_ms);

    let opened = open_with_retries(
        OpenParams {
            request_id,
            url: &url,
            path: &payload.path,
            body: &payload.body,
            base_headers: &base_headers,
            endpoint: &endpoint,
            clients: &clients,
            retry_policy,
            compression: options.compression,
            idle_timeout: options.timeouts.idle_timeout,
            connect_timeout: options.timeouts.connect_timeout,
            response_tx: &response_tx,
            actor_cancel: &actor_cancel,
            req_cancel: req_cancel.as_ref(),
        },
        &mut latency,
    )
    .await;

    let (response, status, resp_headers, response_headers_ms, attempt, mut timing) = match opened {
        OpenOutcome::Opened {
            response,
            status,
            headers,
            response_headers_ms,
            attempt,
            timing,
        } => (
            response,
            status,
            headers,
            response_headers_ms,
            attempt,
            timing,
        ),
        OpenOutcome::Failed(err) => {
            let stats = latency.finish(Instant::now());
            let signals = detector
                .map(DoomLoopDetector::into_signals)
                .unwrap_or_default();
            emit_failed(
                &response_tx,
                request_id,
                err,
                None,
                Some(stats),
                signals,
                &actor_cancel,
                req_cancel.as_ref(),
            )
            .await;
            return;
        }
        OpenOutcome::Cancelled(cause) => {
            if matches!(cause, CancellationCause::Explicit) {
                let stats = latency.finish(Instant::now());
                let signals = detector
                    .map(DoomLoopDetector::into_signals)
                    .unwrap_or_default();
                emit_cancelled_nonblocking(&response_tx, request_id, None, Some(stats), signals);
            }
            return;
        }
    };

    let started_at = now_timestamp();
    let model_metadata = extract_model_metadata(&resp_headers);
    let started_event = SamplerEvent::StreamStarted {
        request_id,
        status,
        headers: resp_headers,
        queue_wait_ms,
        response_headers_ms,
        attempt,
        timestamp_ms: started_at,
    };
    if let Some(cause) = send_with_cancel(
        &response_tx,
        started_event,
        &actor_cancel,
        req_cancel.as_ref(),
    )
    .await
    {
        drop(response);
        timing.finish_without_content(TtftOutcome::Dropped);
        if matches!(cause, CancellationCause::Explicit) {
            let stats = latency.finish(Instant::now());
            let signals = detector
                .map(DoomLoopDetector::into_signals)
                .unwrap_or_default();
            emit_cancelled_nonblocking(&response_tx, request_id, None, Some(stats), signals);
        }
        return;
    }

    if let Some(metadata) = model_metadata
        && let Some(cause) = send_with_cancel(
            &response_tx,
            SamplerEvent::ModelMetadata {
                request_id,
                metadata,
            },
            &actor_cancel,
            req_cancel.as_ref(),
        )
        .await
    {
        drop(response);
        timing.finish_without_content(TtftOutcome::Dropped);
        if matches!(cause, CancellationCause::Explicit) {
            let stats = latency.finish(Instant::now());
            let signals = detector
                .map(DoomLoopDetector::into_signals)
                .unwrap_or_default();
            emit_cancelled_nonblocking(&response_tx, request_id, None, Some(stats), signals);
        }
        return;
    }

    timing.begin_ttft();

    match (options.response_mode, options.decode) {
        (ResponseMode::UnaryBytes, ResponseDecode::Raw) => {
            drive_unary_raw(
                request_id,
                response,
                options.timeouts.idle_timeout,
                &response_tx,
                &actor_cancel,
                req_cancel.as_ref(),
                &mut latency,
                &mut timing,
                detector,
            )
            .await;
        }
        (ResponseMode::UnaryBytes, ResponseDecode::Protocol(decode_ctx)) => {
            drive_unary_protocol(
                request_id,
                response,
                options.timeouts.idle_timeout,
                decode_ctx,
                started_at,
                &response_tx,
                &actor_cancel,
                req_cancel.as_ref(),
                &mut latency,
                &mut timing,
                detector,
            )
            .await;
        }
        (ResponseMode::SseStream, ResponseDecode::Raw) => {
            drive_sse_raw(
                request_id,
                response,
                options.timeouts.idle_timeout,
                options.raw_frame_classifier,
                &response_tx,
                &actor_cancel,
                req_cancel.as_ref(),
                &mut latency,
                &mut timing,
                detector,
            )
            .await;
        }
        (ResponseMode::SseStream, ResponseDecode::Protocol(decode_ctx)) => {
            drive_sse_protocol(
                request_id,
                response,
                options.timeouts.idle_timeout,
                decode_ctx,
                started_at,
                &response_tx,
                &actor_cancel,
                req_cancel.as_ref(),
                &mut latency,
                &mut timing,
                detector,
            )
            .await;
        }
    }
}

struct OpenParams<'a> {
    request_id: RequestId,
    url: &'a str,
    path: &'a str,
    body: &'a Bytes,
    base_headers: &'a HeaderMap,
    endpoint: &'a Endpoint,
    clients: &'a ResolvedClients,
    retry_policy: RetryPolicy,
    compression: RequestCompression,
    idle_timeout: Duration,
    connect_timeout: Duration,
    response_tx: &'a mpsc::Sender<SamplerEvent>,
    actor_cancel: &'a CancellationToken,
    req_cancel: Option<&'a CancellationToken>,
}

async fn open_with_retries(params: OpenParams<'_>, latency: &mut LatencyTracker) -> OpenOutcome {
    let mut attempt = AttemptNumber::first();
    let mut using_http1 = params.clients.primary_is_http1;

    loop {
        if let Some(cause) =
            check_cancelled(params.actor_cancel, params.req_cancel, params.response_tx)
        {
            return OpenOutcome::Cancelled(cause);
        }

        latency.begin_attempt();
        let mut timing =
            StreamSpanTiming::start(params.request_id, params.path, attempt.into_inner());

        let token = match tokio::select! {
            biased;
            cause = wait_cancelled(params.actor_cancel, params.req_cancel, params.response_tx) => Err(EitherCancel::Cancelled(cause)),
            res = params.endpoint.credential.resolve() => res.map_err(EitherCancel::Credential),
        } {
            Ok(token) => token,
            Err(EitherCancel::Cancelled(cause)) => return OpenOutcome::Cancelled(cause),
            Err(EitherCancel::Credential(err)) => {
                timing.record_failure(&err.to_string());
                return OpenOutcome::Failed(TransportError::Credential(err));
            }
        };

        let mut headers = params.base_headers.clone();
        let sent_credential =
            match apply_auth_header(&mut headers, params.endpoint.auth_scheme, token.as_ref()) {
                Ok(state) => state,
                Err(err) => {
                    timing.record_failure(&err.to_string());
                    return OpenOutcome::Failed(err);
                }
            };

        let (payload_bytes, compressed) =
            compression::maybe_compress_bytes(params.compression, params.body.clone()).await;
        if compressed {
            headers.insert(CONTENT_ENCODING, HeaderValue::from_static("zstd"));
        }

        let client: &Client = if using_http1 {
            &params.clients.http1_fallback
        } else {
            &params.clients.primary
        };
        let req_builder = client.post(params.url).headers(headers).body(payload_bytes);

        latency.mark_request_built();
        timing.record_request_build();

        let send_res = tokio::select! {
            biased;
            cause = wait_cancelled(params.actor_cancel, params.req_cancel, params.response_tx) => {
                return OpenOutcome::Cancelled(cause);
            }
            res = timeout(params.idle_timeout, req_builder.send()) => res,
        };

        let failure = match send_res {
            Ok(Ok(resp)) => {
                let response_headers_ms = latency.mark_headers_received();
                let status = match HttpStatusCode::try_new(resp.status().as_u16()) {
                    Ok(code) => code,
                    Err(err) => {
                        let transport_err = TransportError::InvalidRequest {
                            detail: format!("invalid HTTP response status code: {err}"),
                        };
                        timing.record_failure(&transport_err.to_string());
                        return OpenOutcome::Failed(transport_err);
                    }
                };
                let is_success = is_http_success(status);
                timing.record_response_headers(status, is_success);

                if is_success {
                    let resp_headers = collect_response_headers(resp.headers());
                    return OpenOutcome::Opened {
                        response: resp,
                        status,
                        headers: resp_headers,
                        response_headers_ms,
                        attempt,
                        timing,
                    };
                }

                let should_retry = parse_should_retry_header(resp.headers());
                let retry_after_secs = parse_retry_after_secs(resp.headers());
                let decision = classify_http_status_retry(
                    status,
                    should_retry,
                    retry_after_secs,
                    attempt,
                    params.retry_policy,
                );

                match decision {
                    RetryDecision::Retry {
                        backoff,
                        reason,
                        switch_http1,
                    } => {
                        if is_http_rate_limited(status) {
                            let resp_headers = collect_response_headers(resp.headers());
                            let model_metadata =
                                extract_model_metadata(&resp_headers).map(Box::new);
                            let error_body = match read_error_body(
                                resp,
                                params.idle_timeout,
                                status,
                                params.actor_cancel,
                                params.req_cancel,
                                params.response_tx,
                            )
                            .await
                            {
                                ErrorBodyOutcome::Body(bytes) => bytes,
                                ErrorBodyOutcome::Cancelled(cause) => {
                                    return OpenOutcome::Cancelled(cause);
                                }
                            };
                            let error_code = parse_error_code(&error_body).map(Box::new);
                            if is_hard_quota_or_spend_limit(&error_body, error_code.as_deref()) {
                                let terminal = TransportError::HttpStatus {
                                    status,
                                    headers: resp_headers,
                                    body: error_body,
                                    sent_credential,
                                    should_retry,
                                    retry_after_secs,
                                    error_code,
                                    model_metadata,
                                };
                                timing.record_failure(&terminal.to_string());
                                return OpenOutcome::Failed(terminal);
                            }
                        } else {
                            drop(resp);
                        }
                        let summary = format!("HTTP {status}; retrying");
                        timing.record_failure(&summary);
                        AttemptFailure::Retry {
                            backoff,
                            reason,
                            switch_http1,
                        }
                    }
                    RetryDecision::Stop => {
                        let resp_headers = collect_response_headers(resp.headers());
                        let model_metadata = extract_model_metadata(&resp_headers).map(Box::new);
                        let error_body = match read_error_body(
                            resp,
                            params.idle_timeout,
                            status,
                            params.actor_cancel,
                            params.req_cancel,
                            params.response_tx,
                        )
                        .await
                        {
                            ErrorBodyOutcome::Body(bytes) => bytes,
                            ErrorBodyOutcome::Cancelled(cause) => {
                                return OpenOutcome::Cancelled(cause);
                            }
                        };
                        let error_code = parse_error_code(&error_body).map(Box::new);

                        let terminal = TransportError::HttpStatus {
                            status,
                            headers: resp_headers,
                            body: error_body,
                            sent_credential,
                            should_retry,
                            retry_after_secs,
                            error_code,
                            model_metadata,
                        };
                        timing.record_failure(&terminal.to_string());
                        AttemptFailure::Stop(terminal)
                    }
                }
            }
            Ok(Err(req_err)) => {
                let detail = error_detail(&req_err);
                timing.record_failure(&detail);
                match classify_transport_retry(&req_err, attempt, params.retry_policy, using_http1)
                {
                    RetryDecision::Retry {
                        backoff,
                        reason,
                        switch_http1,
                    } => AttemptFailure::Retry {
                        backoff,
                        reason,
                        switch_http1,
                    },
                    RetryDecision::Stop => {
                        let terminal = if req_err.is_timeout() {
                            TransportError::ConnectTimeout {
                                timeout_ms: duration_to_ms(params.connect_timeout),
                            }
                        } else {
                            TransportError::Connect { detail }
                        };
                        AttemptFailure::Stop(terminal)
                    }
                }
            }
            Err(_elapsed) => {
                let terminal = TransportError::IdleTimeout {
                    timeout_ms: duration_to_ms(params.idle_timeout),
                    frames_delivered: 0,
                };
                timing.record_failure(&terminal.to_string());
                match classify_header_timeout_retry(attempt, params.retry_policy, using_http1) {
                    RetryDecision::Retry {
                        backoff,
                        reason,
                        switch_http1,
                    } => AttemptFailure::Retry {
                        backoff,
                        reason,
                        switch_http1,
                    },
                    RetryDecision::Stop => AttemptFailure::Stop(terminal),
                }
            }
        };

        match failure {
            AttemptFailure::Retry {
                backoff,
                reason,
                switch_http1,
            } => {
                let retrying = SamplerEvent::Retrying {
                    request_id: params.request_id,
                    attempt,
                    max_attempts: params.retry_policy.max_attempts,
                    delay_ms: duration_to_ms(backoff),
                    reason,
                };
                if let Some(cause) = send_with_cancel(
                    params.response_tx,
                    retrying,
                    params.actor_cancel,
                    params.req_cancel,
                )
                .await
                {
                    return OpenOutcome::Cancelled(cause);
                }

                if let Some(cause) = sleep_with_cancel(
                    backoff,
                    params.actor_cancel,
                    params.req_cancel,
                    params.response_tx,
                )
                .await
                {
                    return OpenOutcome::Cancelled(cause);
                }

                if switch_http1 {
                    using_http1 = true;
                    tracing::info!(
                        request_id = %params.request_id,
                        attempt = attempt.into_inner(),
                        "switching request retry to unpooled HTTP/1.1 client"
                    );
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
            AttemptFailure::Stop(terminal) => return OpenOutcome::Failed(terminal),
        }
    }
}

async fn read_unary_bytes(
    response: Response,
    idle_timeout: Duration,
    response_tx: &mpsc::Sender<SamplerEvent>,
    actor_cancel: &CancellationToken,
    req_cancel: Option<&CancellationToken>,
) -> UnaryReadOutcome {
    tokio::select! {
        biased;
        cause = wait_cancelled(actor_cancel, req_cancel, response_tx) => {
            UnaryReadOutcome::Cancelled(cause)
        }
        res = timeout(idle_timeout, response.bytes()) => match res {
            Ok(Ok(bytes)) => UnaryReadOutcome::Body(bytes),
            Ok(Err(err)) => UnaryReadOutcome::StreamErr(err),
            Err(_elapsed) => UnaryReadOutcome::Timeout,
        },
    }
}

#[allow(clippy::too_many_arguments)]
async fn drive_unary_raw(
    request_id: RequestId,
    response: Response,
    idle_timeout: Duration,
    response_tx: &mpsc::Sender<SamplerEvent>,
    actor_cancel: &CancellationToken,
    req_cancel: Option<&CancellationToken>,
    latency: &mut LatencyTracker,
    timing: &mut StreamSpanTiming,
    detector: Option<DoomLoopDetector>,
) {
    let signals = detector
        .map(DoomLoopDetector::into_signals)
        .unwrap_or_default();
    let read_outcome = read_unary_bytes(
        response,
        idle_timeout,
        response_tx,
        actor_cancel,
        req_cancel,
    )
    .await;

    match read_outcome {
        UnaryReadOutcome::Cancelled(cause) => {
            timing.finish_without_content(TtftOutcome::Dropped);
            if matches!(cause, CancellationCause::Explicit) {
                emit_cancelled_nonblocking(
                    response_tx,
                    request_id,
                    None,
                    Some(latency.finish(Instant::now())),
                    signals,
                );
            }
        }
        UnaryReadOutcome::Body(bytes) => {
            let received_at = Instant::now();
            if latency.record_content_frame_at(received_at) {
                timing.record_ttft_content();
            }
            let metrics = latency.finish(received_at);
            if let Some(cause) = send_with_cancel(
                response_tx,
                SamplerEvent::RawBody {
                    request_id,
                    data: bytes,
                },
                actor_cancel,
                req_cancel,
            )
            .await
            {
                if matches!(cause, CancellationCause::Explicit) {
                    emit_cancelled_nonblocking(
                        response_tx,
                        request_id,
                        None,
                        Some(metrics),
                        signals,
                    );
                }
                return;
            }
            emit_raw_ended(
                response_tx,
                request_id,
                metrics,
                signals,
                actor_cancel,
                req_cancel,
            )
            .await;
        }
        UnaryReadOutcome::StreamErr(err) => {
            let detail = error_detail(&err);
            timing.record_failure(&detail);
            timing.finish_without_content(TtftOutcome::Error);
            emit_failed(
                response_tx,
                request_id,
                TransportError::StreamBroken {
                    frames_delivered: 0,
                    detail,
                },
                None,
                Some(latency.finish(Instant::now())),
                signals,
                actor_cancel,
                req_cancel,
            )
            .await;
        }
        UnaryReadOutcome::Timeout => {
            let err = TransportError::IdleTimeout {
                timeout_ms: duration_to_ms(idle_timeout),
                frames_delivered: 0,
            };
            timing.record_failure(&err.to_string());
            timing.finish_without_content(TtftOutcome::Error);
            emit_failed(
                response_tx,
                request_id,
                err,
                None,
                Some(latency.finish(Instant::now())),
                signals,
                actor_cancel,
                req_cancel,
            )
            .await;
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn drive_unary_protocol(
    request_id: RequestId,
    response: Response,
    idle_timeout: Duration,
    decode_ctx: ProtocolDecodeContext,
    started_at: Timestamp,
    response_tx: &mpsc::Sender<SamplerEvent>,
    actor_cancel: &CancellationToken,
    req_cancel: Option<&CancellationToken>,
    latency: &mut LatencyTracker,
    timing: &mut StreamSpanTiming,
    detector: Option<DoomLoopDetector>,
) {
    let signals = detector
        .map(DoomLoopDetector::into_signals)
        .unwrap_or_default();
    let read_outcome = read_unary_bytes(
        response,
        idle_timeout,
        response_tx,
        actor_cancel,
        req_cancel,
    )
    .await;

    match read_outcome {
        UnaryReadOutcome::Cancelled(cause) => {
            timing.finish_without_content(TtftOutcome::Dropped);
            if matches!(cause, CancellationCause::Explicit) {
                emit_cancelled_nonblocking(
                    response_tx,
                    request_id,
                    None,
                    Some(latency.finish(Instant::now())),
                    signals,
                );
            }
        }
        UnaryReadOutcome::Body(bytes) => {
            let received_at = Instant::now();
            if latency.record_content_frame_at(received_at) {
                timing.record_ttft_content();
            }
            let metrics = latency.finish(received_at);
            match ProtocolStreamDecoder::decode_unary(&decode_ctx, started_at, &bytes) {
                Ok(parts) => {
                    if let Some(usage) = parts.usage
                        && let Some(cause) = send_with_cancel(
                            response_tx,
                            SamplerEvent::UsageReported { request_id, usage },
                            actor_cancel,
                            req_cancel,
                        )
                        .await
                    {
                        if matches!(cause, CancellationCause::Explicit) {
                            emit_cancelled_nonblocking(
                                response_tx,
                                request_id,
                                Some(usage),
                                Some(metrics),
                                signals,
                            );
                        }
                        return;
                    }
                    let completed = parts.into_completed(metrics, signals);
                    emit_completed(response_tx, request_id, completed, actor_cancel, req_cancel)
                        .await;
                }
                Err(failure) => {
                    timing.record_failure(&failure.error.to_string());
                    emit_failed(
                        response_tx,
                        request_id,
                        failure.error,
                        failure.received_usage,
                        Some(metrics),
                        signals,
                        actor_cancel,
                        req_cancel,
                    )
                    .await;
                }
            }
        }
        UnaryReadOutcome::StreamErr(err) => {
            let detail = error_detail(&err);
            timing.record_failure(&detail);
            timing.finish_without_content(TtftOutcome::Error);
            emit_failed(
                response_tx,
                request_id,
                TransportError::StreamBroken {
                    frames_delivered: 0,
                    detail,
                },
                None,
                Some(latency.finish(Instant::now())),
                signals,
                actor_cancel,
                req_cancel,
            )
            .await;
        }
        UnaryReadOutcome::Timeout => {
            let err = TransportError::IdleTimeout {
                timeout_ms: duration_to_ms(idle_timeout),
                frames_delivered: 0,
            };
            timing.record_failure(&err.to_string());
            timing.finish_without_content(TtftOutcome::Error);
            emit_failed(
                response_tx,
                request_id,
                err,
                None,
                Some(latency.finish(Instant::now())),
                signals,
                actor_cancel,
                req_cancel,
            )
            .await;
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn drive_sse_raw(
    request_id: RequestId,
    response: Response,
    idle_timeout: Duration,
    frame_classifier: Option<FrameClassifier>,
    response_tx: &mpsc::Sender<SamplerEvent>,
    actor_cancel: &CancellationToken,
    req_cancel: Option<&CancellationToken>,
    latency: &mut LatencyTracker,
    timing: &mut StreamSpanTiming,
    mut detector: Option<DoomLoopDetector>,
) {
    let mut sse_stream = pin!(Some(SseStream::new(response.bytes_stream())));
    let mut frames_delivered: u64 = 0;
    let mut idle_deadline = TokioInstant::now() + idle_timeout;

    loop {
        let poll_outcome = tokio::select! {
            biased;
            cause = wait_cancelled(actor_cancel, req_cancel, response_tx) => {
                SsePollOutcome::Cancelled(cause)
            }
            () = sleep_until(idle_deadline) => SsePollOutcome::IdleTimeout,
            event = next_sse_event(sse_stream.as_mut()) => SsePollOutcome::Event(event),
        };

        match poll_outcome {
            SsePollOutcome::Cancelled(cause) => {
                sse_stream.set(None);
                timing.finish_without_content(TtftOutcome::Dropped);
                if matches!(cause, CancellationCause::Explicit) {
                    let signals = detector
                        .map(DoomLoopDetector::into_signals)
                        .unwrap_or_default();
                    emit_cancelled_nonblocking(
                        response_tx,
                        request_id,
                        None,
                        Some(latency.finish(Instant::now())),
                        signals,
                    );
                }
                return;
            }
            SsePollOutcome::IdleTimeout => {
                sse_stream.set(None);
                let err = TransportError::IdleTimeout {
                    timeout_ms: duration_to_ms(idle_timeout),
                    frames_delivered,
                };
                timing.record_failure(&err.to_string());
                timing.finish_without_content(TtftOutcome::Error);
                let signals = detector
                    .map(DoomLoopDetector::into_signals)
                    .unwrap_or_default();
                emit_failed(
                    response_tx,
                    request_id,
                    err,
                    None,
                    Some(latency.finish(Instant::now())),
                    signals,
                    actor_cancel,
                    req_cancel,
                )
                .await;
                return;
            }
            SsePollOutcome::Event(Some(Ok(frame))) => {
                let received_at = Instant::now();
                match process_raw_sse_frame(
                    request_id,
                    frame,
                    received_at,
                    frame_classifier,
                    &mut frames_delivered,
                    &mut detector,
                    latency,
                    timing,
                    response_tx,
                    actor_cancel,
                    req_cancel,
                )
                .await
                {
                    RawFrameAction::Delivered => {
                        idle_deadline = TokioInstant::now() + idle_timeout;
                    }
                    RawFrameAction::Swallowed => {}
                    RawFrameAction::Aborted { error, new_signals } => {
                        sse_stream.set(None);
                        let aborted_at = Instant::now();
                        timing.record_failure(&error.to_string());
                        timing.finish_without_content(TtftOutcome::Error);
                        let metrics = latency.finish(aborted_at);
                        let all_signals = detector
                            .map(DoomLoopDetector::into_signals)
                            .unwrap_or_default();
                        emit_doom_loop_aborted(
                            response_tx,
                            request_id,
                            error,
                            new_signals,
                            None,
                            metrics,
                            all_signals,
                            actor_cancel,
                            req_cancel,
                        )
                        .await;
                        return;
                    }
                    RawFrameAction::Cancelled(cause) => {
                        sse_stream.set(None);
                        timing.finish_without_content(TtftOutcome::Dropped);
                        if matches!(cause, CancellationCause::Explicit) {
                            let signals = detector
                                .map(DoomLoopDetector::into_signals)
                                .unwrap_or_default();
                            emit_cancelled_nonblocking(
                                response_tx,
                                request_id,
                                None,
                                Some(latency.finish(Instant::now())),
                                signals,
                            );
                        }
                        return;
                    }
                }
            }
            SsePollOutcome::Event(Some(Err(sse_err))) => {
                sse_stream.set(None);
                let err = sse_error_to_transport(sse_err, frames_delivered);
                timing.record_failure(&err.to_string());
                timing.finish_without_content(TtftOutcome::Error);
                let signals = detector
                    .map(DoomLoopDetector::into_signals)
                    .unwrap_or_default();
                emit_failed(
                    response_tx,
                    request_id,
                    err,
                    None,
                    Some(latency.finish(Instant::now())),
                    signals,
                    actor_cancel,
                    req_cancel,
                )
                .await;
                return;
            }
            SsePollOutcome::Event(None) => {
                sse_stream.set(None);
                let eof_at = Instant::now();
                timing.finish_without_content(TtftOutcome::EndOfStream);
                let metrics = latency.finish(eof_at);
                let signals = detector
                    .map(DoomLoopDetector::into_signals)
                    .unwrap_or_default();
                emit_raw_ended(
                    response_tx,
                    request_id,
                    metrics,
                    signals,
                    actor_cancel,
                    req_cancel,
                )
                .await;
                return;
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn drive_sse_protocol(
    request_id: RequestId,
    response: Response,
    idle_timeout: Duration,
    decode_ctx: ProtocolDecodeContext,
    started_at: Timestamp,
    response_tx: &mpsc::Sender<SamplerEvent>,
    actor_cancel: &CancellationToken,
    req_cancel: Option<&CancellationToken>,
    latency: &mut LatencyTracker,
    timing: &mut StreamSpanTiming,
    mut detector: Option<DoomLoopDetector>,
) {
    let mut sse_stream = pin!(Some(SseStream::new(response.bytes_stream())));
    let mut protocol_decoder = ProtocolStreamDecoder::new(request_id, decode_ctx, started_at);
    let mut frames_delivered: u64 = 0;
    let mut idle_deadline = TokioInstant::now() + idle_timeout;

    loop {
        let poll_outcome = tokio::select! {
            biased;
            cause = wait_cancelled(actor_cancel, req_cancel, response_tx) => {
                SsePollOutcome::Cancelled(cause)
            }
            () = sleep_until(idle_deadline) => SsePollOutcome::IdleTimeout,
            event = next_sse_event(sse_stream.as_mut()) => SsePollOutcome::Event(event),
        };

        match poll_outcome {
            SsePollOutcome::Cancelled(cause) => {
                sse_stream.set(None);
                timing.finish_without_content(TtftOutcome::Dropped);
                if matches!(cause, CancellationCause::Explicit) {
                    let signals = detector
                        .map(DoomLoopDetector::into_signals)
                        .unwrap_or_default();
                    emit_cancelled_nonblocking(
                        response_tx,
                        request_id,
                        protocol_decoder.received_usage(),
                        Some(latency.finish(Instant::now())),
                        signals,
                    );
                }
                return;
            }
            SsePollOutcome::IdleTimeout => {
                sse_stream.set(None);
                let err = TransportError::IdleTimeout {
                    timeout_ms: duration_to_ms(idle_timeout),
                    frames_delivered,
                };
                timing.record_failure(&err.to_string());
                timing.finish_without_content(TtftOutcome::Error);
                let signals = detector
                    .map(DoomLoopDetector::into_signals)
                    .unwrap_or_default();
                emit_failed(
                    response_tx,
                    request_id,
                    err,
                    protocol_decoder.received_usage(),
                    Some(latency.finish(Instant::now())),
                    signals,
                    actor_cancel,
                    req_cancel,
                )
                .await;
                return;
            }
            SsePollOutcome::Event(Some(Ok(frame))) => {
                let received_at = Instant::now();
                match process_protocol_sse_frame(
                    request_id,
                    frame,
                    received_at,
                    &mut frames_delivered,
                    &mut detector,
                    protocol_decoder,
                    latency,
                    timing,
                    response_tx,
                    actor_cancel,
                    req_cancel,
                )
                .await
                {
                    ProtocolFrameAction::Progress(next_decoder) => {
                        protocol_decoder = next_decoder;
                        idle_deadline = TokioInstant::now() + idle_timeout;
                    }
                    ProtocolFrameAction::Idle(next_decoder) => {
                        protocol_decoder = next_decoder;
                    }
                    ProtocolFrameAction::Terminal(terminal) => {
                        sse_stream.set(None);
                        let metrics = latency.finish(received_at);
                        let signals = detector
                            .map(DoomLoopDetector::into_signals)
                            .unwrap_or_default();
                        emit_protocol_terminal(
                            response_tx,
                            request_id,
                            terminal,
                            metrics,
                            signals,
                            timing,
                            actor_cancel,
                            req_cancel,
                        )
                        .await;
                        return;
                    }
                    ProtocolFrameAction::DoomAborted {
                        error,
                        new_signals,
                        received_usage,
                    } => {
                        sse_stream.set(None);
                        let aborted_at = Instant::now();
                        timing.record_failure(&error.to_string());
                        timing.finish_without_content(TtftOutcome::Error);
                        let metrics = latency.finish(aborted_at);
                        let all_signals = detector
                            .map(DoomLoopDetector::into_signals)
                            .unwrap_or_default();
                        emit_doom_loop_aborted(
                            response_tx,
                            request_id,
                            error,
                            new_signals,
                            received_usage,
                            metrics,
                            all_signals,
                            actor_cancel,
                            req_cancel,
                        )
                        .await;
                        return;
                    }
                    ProtocolFrameAction::Cancelled {
                        cause,
                        received_usage,
                    } => {
                        sse_stream.set(None);
                        timing.finish_without_content(TtftOutcome::Dropped);
                        if matches!(cause, CancellationCause::Explicit) {
                            let signals = detector
                                .map(DoomLoopDetector::into_signals)
                                .unwrap_or_default();
                            emit_cancelled_nonblocking(
                                response_tx,
                                request_id,
                                received_usage,
                                Some(latency.finish(Instant::now())),
                                signals,
                            );
                        }
                        return;
                    }
                }
            }
            SsePollOutcome::Event(Some(Err(sse_err))) => {
                sse_stream.set(None);
                let err = sse_error_to_transport(sse_err, frames_delivered);
                timing.record_failure(&err.to_string());
                timing.finish_without_content(TtftOutcome::Error);
                let signals = detector
                    .map(DoomLoopDetector::into_signals)
                    .unwrap_or_default();
                emit_failed(
                    response_tx,
                    request_id,
                    err,
                    protocol_decoder.received_usage(),
                    Some(latency.finish(Instant::now())),
                    signals,
                    actor_cancel,
                    req_cancel,
                )
                .await;
                return;
            }
            SsePollOutcome::Event(None) => {
                sse_stream.set(None);
                let eof_at = Instant::now();
                let terminal_step = protocol_decoder.finish_eof();
                let metrics = latency.finish(eof_at);
                let signals = detector
                    .map(DoomLoopDetector::into_signals)
                    .unwrap_or_default();
                for event in terminal_step.events {
                    if let Some(cause) =
                        send_with_cancel(response_tx, event, actor_cancel, req_cancel).await
                    {
                        timing.finish_without_content(TtftOutcome::Dropped);
                        if matches!(cause, CancellationCause::Explicit) {
                            emit_cancelled_nonblocking(
                                response_tx,
                                request_id,
                                terminal_step.received_usage,
                                Some(metrics),
                                signals,
                            );
                        }
                        return;
                    }
                }
                emit_protocol_terminal(
                    response_tx,
                    request_id,
                    terminal_step.terminal,
                    metrics,
                    signals,
                    timing,
                    actor_cancel,
                    req_cancel,
                )
                .await;
                return;
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn emit_protocol_terminal(
    response_tx: &mpsc::Sender<SamplerEvent>,
    request_id: RequestId,
    terminal: StreamTerminal,
    metrics: InferenceLatencyStats,
    signals: Vec<DoomLoopSignal>,
    timing: &mut StreamSpanTiming,
    actor_cancel: &CancellationToken,
    req_cancel: Option<&CancellationToken>,
) {
    match terminal {
        StreamTerminal::Completed(parts) => {
            timing.finish_without_content(TtftOutcome::EndOfStream);
            let completed = parts.into_completed(metrics, signals);
            emit_completed(response_tx, request_id, completed, actor_cancel, req_cancel).await;
        }
        StreamTerminal::Failed {
            error,
            received_usage,
        } => {
            timing.record_failure(&error.to_string());
            timing.finish_without_content(TtftOutcome::Error);
            emit_failed(
                response_tx,
                request_id,
                error,
                received_usage,
                Some(metrics),
                signals,
                actor_cancel,
                req_cancel,
            )
            .await;
        }
    }
}

fn is_hard_quota_or_spend_limit(body: &[u8], error_code: Option<&ApiErrorCode>) -> bool {
    if let Some(code) = error_code {
        let lower_code = code.as_str().to_ascii_lowercase();
        if lower_code == "insufficient_quota"
            || lower_code == "enforced_spend_limit_reached"
            || lower_code == "spend_limit_reached"
            || lower_code == "billing_hard_limit_reached"
        {
            return true;
        }
    }
    let lower_body = String::from_utf8_lossy(body).to_ascii_lowercase();
    lower_body.contains("insufficient_quota")
        || lower_body.contains("enforced_spend_limit_reached")
        || lower_body.contains("spend limit")
        || lower_body.contains("spend cap")
        || lower_body.contains("spending limit")
        || lower_body.contains("quota exceeded")
        || lower_body.contains("billing hard limit")
}

#[allow(clippy::too_many_arguments)]
async fn process_protocol_sse_frame(
    request_id: RequestId,
    frame: SseEvent,
    received_at: Instant,
    frames_delivered: &mut u64,
    detector: &mut Option<DoomLoopDetector>,
    protocol_decoder: ProtocolStreamDecoder,
    latency: &mut LatencyTracker,
    timing: &mut StreamSpanTiming,
    response_tx: &mpsc::Sender<SamplerEvent>,
    actor_cancel: &CancellationToken,
    req_cancel: Option<&CancellationToken>,
) -> ProtocolFrameAction {
    let mut deferred_doom_abort: Option<(Vec<DoomLoopSignal>, Vec<DoomLoopSignal>)> = None;
    if let Some(det) = detector.as_mut() {
        let inspection = det.inspect_bytes(frame.event_name(), &frame.data);
        if let Some(triggers) = inspection.abort_triggers {
            if inspection.swallow_frame {
                return ProtocolFrameAction::DoomAborted {
                    error: TransportError::DoomLoopAborted {
                        triggers,
                        aborted_at_frame: *frames_delivered,
                    },
                    new_signals: inspection.new_signals,
                    received_usage: protocol_decoder.received_usage(),
                };
            }
            // 非吞噬帧（如携带 `/response/doom_loop_check` 的终态 `response.completed`）先解码，
            // 若已闭合为 Completed 则保留完整响应与最终用量，绝不误杀丢账。
            deferred_doom_abort = Some((triggers, inspection.new_signals));
        } else {
            if !inspection.new_signals.is_empty()
                && let Some(cause) = send_with_cancel(
                    response_tx,
                    SamplerEvent::DoomLoopSignals {
                        request_id,
                        signals: inspection.new_signals,
                    },
                    actor_cancel,
                    req_cancel,
                )
                .await
            {
                return ProtocolFrameAction::Cancelled {
                    cause,
                    received_usage: protocol_decoder.received_usage(),
                };
            }
            if inspection.swallow_frame {
                return ProtocolFrameAction::Idle(protocol_decoder);
            }
        }
    }

    match protocol_decoder.push_sse_frame(frame.event.as_deref(), &frame.data) {
        StreamStep::Continue {
            decoder,
            events,
            meaningful_progress,
            content_frame,
        } => {
            if let Some((triggers, new_signals)) = deferred_doom_abort {
                return ProtocolFrameAction::DoomAborted {
                    error: TransportError::DoomLoopAborted {
                        triggers,
                        aborted_at_frame: *frames_delivered,
                    },
                    new_signals,
                    received_usage: decoder.received_usage(),
                };
            }
            if content_frame && latency.record_content_frame_at(received_at) {
                timing.record_ttft_content();
            }
            if meaningful_progress {
                *frames_delivered = frames_delivered.saturating_add(1);
            }

            for event in events {
                if let Some(cause) =
                    send_with_cancel(response_tx, event, actor_cancel, req_cancel).await
                {
                    return ProtocolFrameAction::Cancelled {
                        cause,
                        received_usage: decoder.received_usage(),
                    };
                }
            }

            if meaningful_progress {
                ProtocolFrameAction::Progress(decoder)
            } else {
                ProtocolFrameAction::Idle(decoder)
            }
        }
        StreamStep::Terminal(terminal_step) => {
            *frames_delivered = frames_delivered.saturating_add(1);
            if let Some((_triggers, new_signals)) = deferred_doom_abort
                && !new_signals.is_empty()
                && let Some(cause) = send_with_cancel(
                    response_tx,
                    SamplerEvent::DoomLoopSignals {
                        request_id,
                        signals: new_signals,
                    },
                    actor_cancel,
                    req_cancel,
                )
                .await
            {
                return ProtocolFrameAction::Cancelled {
                    cause,
                    received_usage: terminal_step.received_usage,
                };
            }
            for event in terminal_step.events {
                if let Some(cause) =
                    send_with_cancel(response_tx, event, actor_cancel, req_cancel).await
                {
                    return ProtocolFrameAction::Cancelled {
                        cause,
                        received_usage: terminal_step.received_usage,
                    };
                }
            }
            ProtocolFrameAction::Terminal(terminal_step.terminal)
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn process_raw_sse_frame(
    request_id: RequestId,
    frame: SseEvent,
    received_at: Instant,
    frame_classifier: Option<FrameClassifier>,
    frames_delivered: &mut u64,
    detector: &mut Option<DoomLoopDetector>,
    latency: &mut LatencyTracker,
    timing: &mut StreamSpanTiming,
    response_tx: &mpsc::Sender<SamplerEvent>,
    actor_cancel: &CancellationToken,
    req_cancel: Option<&CancellationToken>,
) -> RawFrameAction {
    if let Some(det) = detector.as_mut() {
        let inspection = det.inspect_bytes(frame.event_name(), &frame.data);
        if let Some(triggers) = inspection.abort_triggers {
            return RawFrameAction::Aborted {
                error: TransportError::DoomLoopAborted {
                    triggers,
                    aborted_at_frame: *frames_delivered,
                },
                new_signals: inspection.new_signals,
            };
        }
        if !inspection.new_signals.is_empty()
            && let Some(cause) = send_with_cancel(
                response_tx,
                SamplerEvent::DoomLoopSignals {
                    request_id,
                    signals: inspection.new_signals,
                },
                actor_cancel,
                req_cancel,
            )
            .await
        {
            return RawFrameAction::Cancelled(cause);
        }
        if inspection.swallow_frame {
            return RawFrameAction::Swallowed;
        }
    }

    let metric_class = match frame_classifier {
        Some(classify) => match frame.data_str() {
            Ok(text) => classify(frame.event.as_deref(), text),
            Err(_) => {
                let lossy = String::from_utf8_lossy(&frame.data);
                classify(frame.event.as_deref(), &lossy)
            }
        },
        None => default_frame_metric_class(&frame.data),
    };
    if metric_class == FrameMetricClass::Content && latency.record_content_frame_at(received_at) {
        timing.record_ttft_content();
    }

    *frames_delivered = frames_delivered.saturating_add(1);
    let event = SamplerEvent::RawSse {
        request_id,
        event: frame.event,
        data: frame.data,
        frame_index: *frames_delivered,
    };
    if let Some(cause) = send_with_cancel(response_tx, event, actor_cancel, req_cancel).await {
        return RawFrameAction::Cancelled(cause);
    }
    RawFrameAction::Delivered
}

fn default_frame_metric_class(data: &[u8]) -> FrameMetricClass {
    let trimmed = data.trim_ascii();
    if trimmed.is_empty() || trimmed == b"[DONE]" {
        FrameMetricClass::Terminal
    } else {
        FrameMetricClass::Content
    }
}

fn build_base_headers(
    endpoint: &Endpoint,
    request_headers: &[(String, String)],
    mode: ResponseMode,
    detector: Option<&DoomLoopDetector>,
) -> Result<HeaderMap, TransportError> {
    let mut headers = HeaderMap::new();
    headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    if mode == ResponseMode::SseStream {
        headers.insert(ACCEPT, HeaderValue::from_static("text/event-stream"));
    }

    for (name, value) in &endpoint.default_headers {
        insert_header_pair(&mut headers, name, value)?;
    }
    for (name, value) in request_headers {
        insert_header_pair(&mut headers, name, value)?;
    }
    if let Some(det) = detector {
        for (name, value) in det.request_headers() {
            insert_header_pair(&mut headers, name, &value)?;
        }
    }

    Ok(headers)
}

fn insert_header_pair(
    headers: &mut HeaderMap,
    name: &str,
    value: &str,
) -> Result<(), TransportError> {
    let header_name = HeaderName::try_from(name).map_err(|err| TransportError::InvalidRequest {
        detail: format!("invalid HTTP header name '{name}': {err}"),
    })?;
    let header_value =
        HeaderValue::from_str(value).map_err(|err| TransportError::InvalidRequest {
            detail: format!("invalid HTTP header value for '{name}': {err}"),
        })?;
    headers.insert(header_name, header_value);
    Ok(())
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
    let raw = token.expose();
    match scheme {
        AuthScheme::Bearer => {
            let value = HeaderValue::from_str(&format!("Bearer {raw}")).map_err(|err| {
                TransportError::InvalidRequest {
                    detail: format!("invalid bearer credential header value: {err}"),
                }
            })?;
            headers.insert(AUTHORIZATION, value);
        }
        AuthScheme::XApiKey => {
            let value =
                HeaderValue::from_str(raw).map_err(|err| TransportError::InvalidRequest {
                    detail: format!("invalid x-api-key credential header value: {err}"),
                })?;
            headers.insert(HeaderName::from_static("x-api-key"), value);
        }
    }
    Ok(SentCredentialState::from_present_suffix(token.suffix()))
}

fn collect_response_headers(headers: &HeaderMap) -> Vec<(String, String)> {
    let mut out = Vec::with_capacity(headers.len());
    for (name, value) in headers {
        let value_str = match value.to_str() {
            Ok(text) => text.to_owned(),
            Err(err) => {
                tracing::trace!(header = %name, %err, "lossy-decoding non-ASCII response header");
                String::from_utf8_lossy(value.as_bytes()).into_owned()
            }
        };
        out.push((name.as_str().to_owned(), value_str));
    }
    out
}

enum EitherCancel {
    Cancelled(CancellationCause),
    Credential(CredentialError),
}

enum ErrorBodyOutcome {
    Body(Bytes),
    Cancelled(CancellationCause),
}

async fn read_error_body(
    resp: Response,
    idle_timeout: Duration,
    status: HttpStatusCode,
    actor_cancel: &CancellationToken,
    req_cancel: Option<&CancellationToken>,
    response_tx: &mpsc::Sender<SamplerEvent>,
) -> ErrorBodyOutcome {
    let res = tokio::select! {
        biased;
        cause = wait_cancelled(actor_cancel, req_cancel, response_tx) => {
            return ErrorBodyOutcome::Cancelled(cause);
        }
        res = timeout(idle_timeout, resp.bytes()) => res,
    };
    match res {
        Ok(Ok(bytes)) => ErrorBodyOutcome::Body(bytes),
        Ok(Err(err)) => {
            tracing::debug!(
                status = status.into_inner(),
                %err,
                "failed to read error response body; preserving HTTP status"
            );
            ErrorBodyOutcome::Body(Bytes::new())
        }
        Err(_elapsed) => {
            tracing::debug!(
                status = status.into_inner(),
                "timed out reading error response body; preserving HTTP status"
            );
            ErrorBodyOutcome::Body(Bytes::new())
        }
    }
}

fn check_cancelled(
    actor_cancel: &CancellationToken,
    req_cancel: Option<&CancellationToken>,
    response_tx: &mpsc::Sender<SamplerEvent>,
) -> Option<CancellationCause> {
    if response_tx.is_closed() {
        return Some(CancellationCause::ReceiverClosed);
    }
    if actor_cancel.is_cancelled() || req_cancel.is_some_and(CancellationToken::is_cancelled) {
        return Some(CancellationCause::Explicit);
    }
    None
}

async fn wait_cancelled(
    actor_cancel: &CancellationToken,
    req_cancel: Option<&CancellationToken>,
    response_tx: &mpsc::Sender<SamplerEvent>,
) -> CancellationCause {
    match req_cancel {
        Some(req_token) => {
            tokio::select! {
                biased;
                () = response_tx.closed() => CancellationCause::ReceiverClosed,
                () = actor_cancel.cancelled() => CancellationCause::Explicit,
                () = req_token.cancelled() => CancellationCause::Explicit,
            }
        }
        None => {
            tokio::select! {
                biased;
                () = response_tx.closed() => CancellationCause::ReceiverClosed,
                () = actor_cancel.cancelled() => CancellationCause::Explicit,
            }
        }
    }
}

async fn reserve_with_cancel<'a>(
    response_tx: &'a mpsc::Sender<SamplerEvent>,
    actor_cancel: &CancellationToken,
    req_cancel: Option<&CancellationToken>,
) -> Result<mpsc::Permit<'a, SamplerEvent>, CancellationCause> {
    match req_cancel {
        Some(req_token) => {
            tokio::select! {
                biased;
                () = actor_cancel.cancelled() => Err(CancellationCause::Explicit),
                () = req_token.cancelled() => Err(CancellationCause::Explicit),
                res = response_tx.reserve() => {
                    res.map_err(|_err| CancellationCause::ReceiverClosed)
                }
            }
        }
        None => {
            tokio::select! {
                biased;
                () = actor_cancel.cancelled() => Err(CancellationCause::Explicit),
                res = response_tx.reserve() => {
                    res.map_err(|_err| CancellationCause::ReceiverClosed)
                }
            }
        }
    }
}

async fn send_with_cancel(
    response_tx: &mpsc::Sender<SamplerEvent>,
    event: SamplerEvent,
    actor_cancel: &CancellationToken,
    req_cancel: Option<&CancellationToken>,
) -> Option<CancellationCause> {
    match reserve_with_cancel(response_tx, actor_cancel, req_cancel).await {
        Ok(permit) => {
            permit.send(event);
            None
        }
        Err(cause) => Some(cause),
    }
}

async fn sleep_with_cancel(
    duration: Duration,
    actor_cancel: &CancellationToken,
    req_cancel: Option<&CancellationToken>,
    response_tx: &mpsc::Sender<SamplerEvent>,
) -> Option<CancellationCause> {
    if duration.is_zero() {
        return check_cancelled(actor_cancel, req_cancel, response_tx);
    }
    tokio::select! {
        biased;
        cause = wait_cancelled(actor_cancel, req_cancel, response_tx) => Some(cause),
        () = sleep(duration) => None,
    }
}

#[allow(clippy::too_many_arguments)]
async fn emit_doom_loop_aborted(
    response_tx: &mpsc::Sender<SamplerEvent>,
    request_id: RequestId,
    error: TransportError,
    new_signals: Vec<DoomLoopSignal>,
    received_usage: Option<Usage>,
    metrics: InferenceLatencyStats,
    all_signals: Vec<DoomLoopSignal>,
    actor_cancel: &CancellationToken,
    req_cancel: Option<&CancellationToken>,
) {
    if !new_signals.is_empty()
        && let Some(cause) = send_with_cancel(
            response_tx,
            SamplerEvent::DoomLoopSignals {
                request_id,
                signals: new_signals,
            },
            actor_cancel,
            req_cancel,
        )
        .await
    {
        if matches!(cause, CancellationCause::Explicit) {
            emit_cancelled_nonblocking(
                response_tx,
                request_id,
                received_usage,
                Some(metrics),
                all_signals,
            );
        }
        return;
    }
    emit_failed(
        response_tx,
        request_id,
        error,
        received_usage,
        Some(metrics),
        all_signals,
        actor_cancel,
        req_cancel,
    )
    .await;
}

async fn emit_completed(
    response_tx: &mpsc::Sender<SamplerEvent>,
    request_id: RequestId,
    completed: CompletedResponse,
    actor_cancel: &CancellationToken,
    req_cancel: Option<&CancellationToken>,
) {
    match reserve_with_cancel(response_tx, actor_cancel, req_cancel).await {
        Ok(permit) => permit.send(SamplerEvent::Completed {
            request_id,
            response: Box::new(completed),
        }),
        Err(CancellationCause::Explicit) => {
            emit_cancelled_nonblocking(
                response_tx,
                request_id,
                completed.usage,
                Some(completed.metrics),
                completed.doom_loop_signals,
            );
        }
        Err(CancellationCause::ReceiverClosed) => {
            tracing::debug!(%request_id, "response channel closed before Completed could be delivered");
        }
    }
}

async fn emit_raw_ended(
    response_tx: &mpsc::Sender<SamplerEvent>,
    request_id: RequestId,
    metrics: InferenceLatencyStats,
    doom_loop_signals: Vec<DoomLoopSignal>,
    actor_cancel: &CancellationToken,
    req_cancel: Option<&CancellationToken>,
) {
    match reserve_with_cancel(response_tx, actor_cancel, req_cancel).await {
        Ok(permit) => permit.send(SamplerEvent::RawEnded {
            request_id,
            metrics: Box::new(metrics),
            doom_loop_signals,
        }),
        Err(CancellationCause::Explicit) => {
            emit_cancelled_nonblocking(
                response_tx,
                request_id,
                None,
                Some(metrics),
                doom_loop_signals,
            );
        }
        Err(CancellationCause::ReceiverClosed) => {
            tracing::debug!(%request_id, "response channel closed before RawEnded could be delivered");
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn emit_failed(
    response_tx: &mpsc::Sender<SamplerEvent>,
    request_id: RequestId,
    error: TransportError,
    received_usage: Option<Usage>,
    metrics: Option<InferenceLatencyStats>,
    doom_loop_signals: Vec<DoomLoopSignal>,
    actor_cancel: &CancellationToken,
    req_cancel: Option<&CancellationToken>,
) {
    match reserve_with_cancel(response_tx, actor_cancel, req_cancel).await {
        Ok(permit) => permit.send(SamplerEvent::Failed {
            request_id,
            error: Box::new(error),
            received_usage,
            metrics: metrics.map(Box::new),
            doom_loop_signals,
        }),
        Err(CancellationCause::Explicit) => {
            emit_cancelled_nonblocking(
                response_tx,
                request_id,
                received_usage,
                metrics,
                doom_loop_signals,
            );
        }
        Err(CancellationCause::ReceiverClosed) => {
            tracing::debug!(%request_id, "response channel closed before Failed could be delivered");
        }
    }
}

fn emit_cancelled_nonblocking(
    response_tx: &mpsc::Sender<SamplerEvent>,
    request_id: RequestId,
    received_usage: Option<Usage>,
    metrics: Option<InferenceLatencyStats>,
    doom_loop_signals: Vec<DoomLoopSignal>,
) {
    if let Err(err) = response_tx.try_send(SamplerEvent::Failed {
        request_id,
        error: Box::new(TransportError::Cancelled),
        received_usage,
        metrics: metrics.map(Box::new),
        doom_loop_signals,
    }) {
        tracing::debug!(
            %request_id,
            %err,
            "response channel unavailable for non-blocking Cancelled terminal event"
        );
    }
}

fn duration_to_ms(duration: Duration) -> DurationMs {
    DurationMs::from(duration)
}
