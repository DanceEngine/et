//! Anthropic Messages API 纯函数式流式与非流式采样实现及可复用帧解码器。

use std::collections::{BTreeMap, VecDeque};
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Instant;

use aelita_protocol::anthropic::types::content::{
    Citation as ProtoCitation, CodeExecutionToolResultContent, ContentBlock as ProtoContentBlock,
    McpToolUseBlock, RawMessage, ServerToolUseBlock, ToolUseBlock as ProtoToolUseBlock,
    WebFetchToolResultContent, WebSearchToolResultContent,
};
use aelita_protocol::anthropic::types::error::{ErrorObject, ErrorResponse};
use aelita_protocol::anthropic::types::event::{
    ContentBlockDelta as ProtoContentBlockDelta, ContentBlockDeltaEvent, ContentBlockStartEvent,
    MessageDeltaUsage, StopReason as ProtoStopReason, StreamErrorEvent,
    StreamEvent as ProtoStreamEvent,
};
use aelita_protocol::anthropic::types::usage::{Usage as ProtoUsage, UsageIteration};
use aelita_types::basic_types::{ContentBlock, Text, Thinking, ToolCallResult, ToolUse};
use aelita_types::context::AssistantItem;
use aelita_types::id::{ModelId, ProviderMessageId, ResponseId, Timestamp};
use aelita_types::protocol::{StopReason, Usage};
use bytes::Bytes;
use futures::Stream;
use pin_project_lite::pin_project;
use serde::{Deserialize, Serialize};

use crate::client::{DecodeContext, RequestConfig};
use crate::doom_loop::DoomLoopSignal;
use crate::error::{
    ApiErrorCode, TransportError, incomplete_stream, is_recoverable_stream_error, probe_wire_error,
    protocol_error,
};
use crate::event::{
    Annotation, BlockCitationRange, CharCitationRange, CompletedMessage, ContentBlockBoundary,
    ContentBlockType, DeltaEvent, DocumentCitation, DocumentCitationLocation, FirstToken,
    ModelMetadata, PageCitationRange, SearchResultCitationLocation, StreamContentBlock,
    StreamEnded, StreamEvent, StreamStarted, ToolInputJsonDelta, ToolUseIdentity, UnaryResponse,
    UrlCitation,
};
use crate::metadata::{
    map_to_tool_input, now_timestamp, parse_model_id_opt, parse_model_id_or,
    parse_provider_message_id, parse_tool_arguments_map, parse_tool_call_id, parse_tool_name,
};
use crate::metrics::{LatencyTracker, TtftOutcome};
use crate::outbound::Operation;
use crate::sse::SseStream;
use crate::{LlmTarget, ResponseMode, query_unary};

const PROVIDER: &str = "anthropic";

/// Anthropic Messages 单函数请求配置。
pub struct AnthropicConfig<'a> {
    pub request: RequestConfig<'a>,
    pub api_version: &'a str,
    pub beta_features: Option<&'a [&'a str]>,
    pub user_agent: &'a str,
}

#[derive(Deserialize)]
#[serde(tag = "type")]
enum ServerBlockStartProbe {
    #[serde(rename = "server_content_block_start")]
    Start(Box<ContentBlockStartEvent>),
}

/// 单帧解码步进结果（供直接拉取流与 Actor 任务共享）。
#[derive(Debug, Clone, Copy)]
pub(crate) struct FrameStepOutcome {
    pub(crate) meaningful_progress: bool,
    pub(crate) finished: bool,
}

/// 非流式解码失败时同时回传已解析的部分用量。
pub(crate) struct UnaryDecodeError {
    pub(crate) error: TransportError,
    pub(crate) received_usage: Option<Usage>,
}

/// 发起 Anthropic Messages 流式请求并实时返回统一的协议无关流。
pub async fn stream(
    config: AnthropicConfig<'_>,
    body: &(impl Serialize + Sync),
) -> Result<
    impl Stream<Item = Result<StreamEvent, TransportError>> + Send + Sync + 'static,
    TransportError,
> {
    let opened = LlmTarget::Anthropic(config)
        .send(Operation::Generate, ResponseMode::SseStream, body)
        .await?;
    Ok(AnthropicUnifiedStream::new(
        SseStream::new(opened.response.bytes_stream()),
        opened.decode,
        opened.operation,
        opened.stream_options.emit_deltas,
        opened.latency,
        opened.started,
        opened.header_metadata,
    ))
}

/// 发起 Anthropic Messages 非流式请求并返回统一的终态响应。
pub async fn complete(
    config: AnthropicConfig<'_>,
    body: &(impl Serialize + Sync),
) -> Result<UnaryResponse, TransportError> {
    query_unary(LlmTarget::Anthropic(config), body).await
}

pub(crate) fn decode_unary_bytes(
    raw_bytes: &[u8],
    decode: &DecodeContext,
    operation: Operation,
    received_at: Timestamp,
) -> Result<(Option<ModelMetadata>, CompletedMessage), Box<UnaryDecodeError>> {
    let raw: RawMessage = match serde_json::from_slice(raw_bytes) {
        Ok(message) => message,
        Err(err) => match serde_json::from_slice::<ErrorResponse>(raw_bytes) {
            Ok(env) => {
                return Err(Box::new(UnaryDecodeError {
                    error: anthropic_remote_error(env.error),
                    received_usage: None,
                }));
            }
            Err(probe_err) => {
                tracing::trace!(%probe_err, "non-error Anthropic unary decode failure");
                let error = match probe_wire_error(raw_bytes) {
                    Some(remote) => remote,
                    None => TransportError::from(err),
                };
                return Err(Box::new(UnaryDecodeError {
                    error,
                    received_usage: None,
                }));
            }
        },
    };
    let wire_meta = parse_model_id_opt(&raw.model).map(|model_id| ModelMetadata {
        model_id: Some(model_id),
        model_fingerprint: None,
        context_window: None,
        max_completion_tokens: None,
        models_etag: None,
    });
    let usage = Some(convert_anthropic_usage(&raw.usage));
    let message =
        raw_message_to_completed(raw, decode, operation, received_at, usage).map_err(|error| {
            Box::new(UnaryDecodeError {
                error,
                received_usage: usage,
            })
        })?;
    Ok((wire_meta, message))
}

/// 可被直接拉取流与 Actor 任务复用的 Anthropic SSE 帧解码状态机。
pub(crate) struct AnthropicStreamDecoder {
    decode: DecodeContext,
    operation: Operation,
    emit_deltas: bool,
    received_at: Timestamp,
    complete: bool,
    saw_message_start: bool,
    saw_empty_tool_use: bool,
    response_id: Option<ProviderMessageId>,
    wire_model_id: Option<ModelId>,
    active_blocks: BTreeMap<u32, ProtoContentBlock>,
    unified_content: Vec<ContentBlock>,
    native_content: Vec<ProtoContentBlock>,
    usage: Option<ProtoUsage>,
    stop_reason: Option<ProtoStopReason>,
    stop_sequence: Option<String>,
}

impl AnthropicStreamDecoder {
    pub(crate) fn new(
        decode: DecodeContext,
        operation: Operation,
        emit_deltas: bool,
        received_at: Timestamp,
    ) -> Self {
        Self {
            decode,
            operation,
            emit_deltas,
            received_at,
            complete: false,
            saw_message_start: false,
            saw_empty_tool_use: false,
            response_id: None,
            wire_model_id: None,
            active_blocks: BTreeMap::new(),
            unified_content: Vec::new(),
            native_content: Vec::new(),
            usage: None,
            stop_reason: None,
            stop_sequence: None,
        }
    }

    #[must_use]
    pub(crate) fn received_usage(&self) -> Option<Usage> {
        self.usage.as_ref().map(convert_anthropic_usage)
    }

    pub(crate) fn push_sse_frame(
        &mut self,
        event: Option<&str>,
        data: &[u8],
        received_at: Instant,
        latency: &mut LatencyTracker,
        pending: &mut VecDeque<StreamEvent>,
    ) -> Result<FrameStepOutcome, TransportError> {
        let trimmed = data.trim_ascii();
        if event == Some("error") {
            return Err(parse_sse_error_frame(trimmed));
        }
        if trimmed.is_empty() || trimmed == b"[DONE]" {
            return Ok(FrameStepOutcome {
                meaningful_progress: false,
                finished: false,
            });
        }
        let wire_event = match serde_json::from_slice::<ProtoStreamEvent>(trimmed) {
            Ok(ProtoStreamEvent::Unknown) => {
                match serde_json::from_slice::<ServerBlockStartProbe>(trimmed) {
                    Ok(ServerBlockStartProbe::Start(start)) => {
                        ProtoStreamEvent::ContentBlockStart(start)
                    }
                    Err(err) => {
                        tracing::trace!(%err, "ignoring unknown Anthropic SSE event");
                        return Ok(FrameStepOutcome {
                            meaningful_progress: false,
                            finished: false,
                        });
                    }
                }
            }
            Ok(ev) => ev,
            Err(err) => match probe_wire_error(trimmed) {
                Some(remote) => return Err(remote),
                None => return Err(TransportError::from(err)),
            },
        };
        process_wire_event(wire_event, self, received_at, latency, pending)
    }

    pub(crate) fn finish_terminal(
        self,
        ended_at: Instant,
        latency: &mut LatencyTracker,
        pending: &mut VecDeque<StreamEvent>,
        doom_loop_signals: Vec<DoomLoopSignal>,
    ) -> Result<(), TransportError> {
        push_terminal_events(self, ended_at, latency, pending, doom_loop_signals)
    }

    pub(crate) fn finish_eof(
        self,
        frames_delivered: u64,
        ended_at: Instant,
        latency: &mut LatencyTracker,
        pending: &mut VecDeque<StreamEvent>,
        doom_loop_signals: Vec<DoomLoopSignal>,
    ) -> Result<(), TransportError> {
        if self.saw_message_start && self.stop_reason.is_some() {
            tracing::warn!(provider = PROVIDER, "stream ended before message_stop");
            return push_terminal_events(self, ended_at, latency, pending, doom_loop_signals);
        }
        Err(incomplete_stream(
            PROVIDER,
            frames_delivered,
            "unexpected EOF before message_stop",
        ))
    }
}

pin_project! {
    struct AnthropicUnifiedStream<S> {
        #[pin]
        inner: Option<SseStream<S>>,
        decoder: Option<AnthropicStreamDecoder>,
        latency: LatencyTracker,
        frames_delivered: u64,
        pending: VecDeque<StreamEvent>,
    }
}

impl<S> AnthropicUnifiedStream<S> {
    fn new(
        sse: SseStream<S>,
        decode: DecodeContext,
        operation: Operation,
        emit_deltas: bool,
        latency: LatencyTracker,
        started: StreamStarted,
        header_metadata: Option<ModelMetadata>,
    ) -> Self {
        let mut pending = VecDeque::with_capacity(4);
        let received_at = started.started_at;
        pending.push_back(StreamEvent::StreamStarted(started));
        if let Some(meta) = header_metadata {
            pending.push_back(StreamEvent::ModelMetadata(meta))
        }
        Self {
            inner: Some(sse),
            decoder: Some(AnthropicStreamDecoder::new(
                decode,
                operation,
                emit_deltas,
                received_at,
            )),
            latency,
            frames_delivered: 0,
            pending,
        }
    }
}

impl<S> Stream for AnthropicUnifiedStream<S>
where
    S: Stream<Item = reqwest::Result<Bytes>>,
{
    type Item = Result<StreamEvent, TransportError>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let mut this = self.project();

        if let Some(event) = this.pending.pop_front() {
            return Poll::Ready(Some(Ok(event)));
        }

        if this.decoder.is_none() {
            return Poll::Ready(None);
        }

        loop {
            let decoder = match this.decoder.as_mut() {
                Some(decoder) => decoder,
                None => return Poll::Ready(None),
            };
            let inner = match this.inner.as_mut().as_pin_mut() {
                Some(inner) => inner,
                None => return Poll::Ready(None),
            };
            match inner.poll_next(cx) {
                Poll::Pending => return Poll::Pending,
                Poll::Ready(None) => {
                    this.inner.set(None);
                    let dec = match this.decoder.take() {
                        Some(dec) => dec,
                        None => return Poll::Ready(None),
                    };
                    match dec.finish_eof(
                        *this.frames_delivered,
                        Instant::now(),
                        this.latency,
                        this.pending,
                        Vec::new(),
                    ) {
                        Ok(()) => {
                            return match this.pending.pop_front() {
                                Some(event) => Poll::Ready(Some(Ok(event))),
                                None => Poll::Ready(None),
                            };
                        }
                        Err(err) => {
                            this.pending.clear();
                            return Poll::Ready(Some(Err(err)));
                        }
                    }
                }
                Poll::Ready(Some(Err(err))) => {
                    this.inner.set(None);
                    let _dropped = this.decoder.take();
                    this.pending.clear();
                    return Poll::Ready(Some(
                        Err(err.into_transport_error(*this.frames_delivered)),
                    ));
                }
                Poll::Ready(Some(Ok(sse_frame))) => {
                    let now = Instant::now();
                    match decoder.push_sse_frame(
                        sse_frame.event.as_deref(),
                        &sse_frame.data,
                        now,
                        this.latency,
                        this.pending,
                    ) {
                        Ok(step) => {
                            if step.meaningful_progress {
                                *this.frames_delivered = this.frames_delivered.saturating_add(1);
                            }
                            if step.finished {
                                this.inner.set(None);
                                let dec = match this.decoder.take() {
                                    Some(dec) => dec,
                                    None => return Poll::Ready(None),
                                };
                                match dec.finish_terminal(
                                    now,
                                    this.latency,
                                    this.pending,
                                    Vec::new(),
                                ) {
                                    Ok(()) => {
                                        return match this.pending.pop_front() {
                                            Some(event) => Poll::Ready(Some(Ok(event))),
                                            None => Poll::Ready(None),
                                        };
                                    }
                                    Err(err) => {
                                        this.pending.clear();
                                        return Poll::Ready(Some(Err(err)));
                                    }
                                }
                            }
                            match this.pending.pop_front() {
                                Some(event) => return Poll::Ready(Some(Ok(event))),
                                None => continue,
                            }
                        }
                        Err(err) => {
                            this.inner.set(None);
                            let _dropped = this.decoder.take();
                            this.pending.clear();
                            return Poll::Ready(Some(Err(err)));
                        }
                    }
                }
            }
        }
    }
}

fn parse_sse_error_frame(trimmed: &[u8]) -> TransportError {
    match serde_json::from_slice::<StreamErrorEvent>(trimmed) {
        Ok(ev) => return anthropic_remote_error(ev.error),
        Err(err) => {
            tracing::trace!(%err, "SSE error payload did not match StreamErrorEvent");
        }
    }
    match serde_json::from_slice::<ErrorResponse>(trimmed) {
        Ok(resp) => return anthropic_remote_error(resp.error),
        Err(err) => {
            tracing::trace!(%err, "SSE error payload did not match ErrorResponse");
        }
    }
    match serde_json::from_slice::<ErrorObject>(trimmed) {
        Ok(obj) => return anthropic_remote_error(obj),
        Err(err) => {
            tracing::trace!(%err, "SSE error payload did not match ErrorObject");
        }
    }
    match probe_wire_error(trimmed) {
        Some(err) => err,
        None => TransportError::StreamError {
            error_type: "error".to_owned(),
            message: String::from_utf8_lossy(trimmed).into_owned(),
            code: None,
            retryable: false,
            retry_after: None,
        },
    }
}

fn anthropic_remote_error(error: ErrorObject) -> TransportError {
    let error_type = if error.error_type.as_str().is_empty() {
        "api_error".to_owned()
    } else {
        error.error_type.as_str().to_owned()
    };
    let code = error
        .details
        .and_then(|d| d.error_code)
        .filter(|s| !s.is_empty())
        .map(|raw| ApiErrorCode::parse(&raw));
    let retryable = is_recoverable_stream_error(&error_type, code.as_ref());
    TransportError::StreamError {
        error_type,
        message: error.message,
        code,
        retryable,
        retry_after: None,
    }
}

fn ensure_started(state: &AnthropicStreamDecoder, event_name: &str) -> Result<(), TransportError> {
    if state.saw_message_start {
        Ok(())
    } else {
        Err(protocol_error(
            PROVIDER,
            format!("received `{event_name}` before `message_start`"),
        ))
    }
}

fn record_first_token(
    received_at: Instant,
    latency: &mut LatencyTracker,
    pending: &mut VecDeque<StreamEvent>,
) {
    if let Some(ttft_ms) = latency.record_content_frame_with_ttft(received_at) {
        pending.push_back(StreamEvent::FirstToken(FirstToken {
            timestamp: now_timestamp(),
            ttft_ms,
        }))
    }
}

fn process_wire_event(
    event: ProtoStreamEvent,
    state: &mut AnthropicStreamDecoder,
    received_at: Instant,
    latency: &mut LatencyTracker,
    pending: &mut VecDeque<StreamEvent>,
) -> Result<FrameStepOutcome, TransportError> {
    let emit_deltas = state.emit_deltas;
    match event {
        ProtoStreamEvent::MessageStart(start) => {
            state.saw_message_start = true;
            state.response_id = parse_provider_message_id(&start.message.id);
            if let Some(model_id) = parse_model_id_opt(&start.message.model) {
                pending.push_back(StreamEvent::ModelMetadata(ModelMetadata {
                    model_id: Some(model_id.clone()),
                    model_fingerprint: None,
                    context_window: None,
                    max_completion_tokens: None,
                    models_etag: None,
                }));
                state.wire_model_id = Some(model_id);
            }
            let unified_usage = convert_anthropic_usage(&start.message.usage);
            state.usage = Some(start.message.usage);
            if emit_deltas {
                pending.push_back(StreamEvent::Delta(DeltaEvent::Usage(unified_usage)));
            }
            Ok(FrameStepOutcome {
                meaningful_progress: true,
                finished: false,
            })
        }
        ProtoStreamEvent::ContentBlockStart(start) => {
            ensure_started(state, "content_block_start")?;
            if state.operation == Operation::MessagesCompact {
                // 摘要请求不会执行工具。网关忽略 compaction 时，禁止把普通回复发给工具消费者。
                let ProtoContentBlock::Compaction(_) = &start.content_block else {
                    return Err(protocol_error(
                        PROVIDER,
                        "expected a compaction block for Messages summarization",
                    ));
                };
            }
            if state.active_blocks.contains_key(&start.index) {
                return Err(protocol_error(
                    PROVIDER,
                    format!("duplicate content_block_start at index {}", start.index),
                ));
            }
            if emit_deltas {
                let content_type = block_to_content_type(&start.content_block);
                pending.push_back(StreamEvent::Delta(DeltaEvent::ContentBlockStart(
                    ContentBlockBoundary {
                        index: start.index as usize,
                        content_type,
                    },
                )));
            }
            match &start.content_block {
                ProtoContentBlock::Text(tb) if !tb.text.is_empty() => {
                    record_first_token(received_at, latency, pending);
                    if emit_deltas {
                        pending
                            .push_back(StreamEvent::Delta(DeltaEvent::TextDelta(tb.text.clone())));
                    }
                }
                ProtoContentBlock::Thinking(tb) if !tb.thinking.is_empty() => {
                    record_first_token(received_at, latency, pending);
                    if emit_deltas {
                        pending.push_back(StreamEvent::Delta(DeltaEvent::ThinkingDelta(
                            tb.thinking.clone(),
                        )));
                    }
                }
                ProtoContentBlock::Text(_)
                | ProtoContentBlock::Thinking(_)
                | ProtoContentBlock::Image(_)
                | ProtoContentBlock::RedactedThinking(_)
                | ProtoContentBlock::ToolUse(_)
                | ProtoContentBlock::ServerToolUse(_)
                | ProtoContentBlock::WebSearchToolResult(_)
                | ProtoContentBlock::WebFetchToolResult(_)
                | ProtoContentBlock::CodeExecutionToolResult(_)
                | ProtoContentBlock::BashCodeExecutionToolResult(_)
                | ProtoContentBlock::TextEditorCodeExecutionToolResult(_)
                | ProtoContentBlock::ToolSearchToolResult(_)
                | ProtoContentBlock::ContainerUpload(_)
                | ProtoContentBlock::AdvisorToolResult(_)
                | ProtoContentBlock::McpToolUse(_)
                | ProtoContentBlock::McpToolResult(_)
                | ProtoContentBlock::McpToolListing(_)
                | ProtoContentBlock::Compaction(_)
                | ProtoContentBlock::Fallback(_)
                | ProtoContentBlock::Unknown => {}
            }
            state.active_blocks.insert(start.index, start.content_block);
            Ok(FrameStepOutcome {
                meaningful_progress: true,
                finished: false,
            })
        }
        ProtoStreamEvent::ContentBlockDelta(delta) => {
            ensure_started(state, "content_block_delta")?;
            let block = match state.active_blocks.get_mut(&delta.index) {
                Some(block) => block,
                None => {
                    return Err(protocol_error(
                        PROVIDER,
                        format!(
                            "content_block_delta for unknown block index {}",
                            delta.index
                        ),
                    ));
                }
            };
            apply_delta(block, delta, received_at, latency, pending, emit_deltas)?;
            Ok(FrameStepOutcome {
                meaningful_progress: true,
                finished: false,
            })
        }
        ProtoStreamEvent::ContentBlockStop(stop) => {
            ensure_started(state, "content_block_stop")?;
            let mut block = match state.active_blocks.remove(&stop.index) {
                Some(block) => block,
                None => {
                    return Err(protocol_error(
                        PROVIDER,
                        format!("content_block_stop for unknown block index {}", stop.index),
                    ));
                }
            };
            match &block {
                ProtoContentBlock::ToolUse(tu)
                    if tu.input.is_empty() && tu.partial_json.trim().is_empty() =>
                {
                    state.saw_empty_tool_use = true;
                }
                ProtoContentBlock::ToolUse(_)
                | ProtoContentBlock::Text(_)
                | ProtoContentBlock::Image(_)
                | ProtoContentBlock::Thinking(_)
                | ProtoContentBlock::RedactedThinking(_)
                | ProtoContentBlock::ServerToolUse(_)
                | ProtoContentBlock::WebSearchToolResult(_)
                | ProtoContentBlock::WebFetchToolResult(_)
                | ProtoContentBlock::CodeExecutionToolResult(_)
                | ProtoContentBlock::BashCodeExecutionToolResult(_)
                | ProtoContentBlock::TextEditorCodeExecutionToolResult(_)
                | ProtoContentBlock::ToolSearchToolResult(_)
                | ProtoContentBlock::ContainerUpload(_)
                | ProtoContentBlock::AdvisorToolResult(_)
                | ProtoContentBlock::McpToolUse(_)
                | ProtoContentBlock::McpToolResult(_)
                | ProtoContentBlock::McpToolListing(_)
                | ProtoContentBlock::Compaction(_)
                | ProtoContentBlock::Fallback(_)
                | ProtoContentBlock::Unknown => {}
            }
            let current_usage = state.usage.as_ref().map(convert_anthropic_usage);
            normalize_block(&mut block, current_usage)?;
            let end_type = if emit_deltas {
                Some(block_to_content_type(&block))
            } else {
                None
            };
            if let Some(unified) = convert_anthropic_block(&block)? {
                pending.push_back(StreamEvent::ContentBlock(StreamContentBlock {
                    index: stop.index as usize,
                    block: unified.clone(),
                }));
                state.unified_content.push(unified);
            }
            if !matches!(block, ProtoContentBlock::Unknown) {
                state.native_content.push(block);
            }
            if let Some(content_type) = end_type {
                pending.push_back(StreamEvent::Delta(DeltaEvent::ContentBlockEnd(
                    ContentBlockBoundary {
                        index: stop.index as usize,
                        content_type,
                    },
                )));
            }
            Ok(FrameStepOutcome {
                meaningful_progress: true,
                finished: false,
            })
        }
        ProtoStreamEvent::MessageDelta(delta) => {
            ensure_started(state, "message_delta")?;
            let delta = *delta;
            let usage_ref = state.usage.get_or_insert_with(ProtoUsage::default);
            merge_delta_usage(usage_ref, delta.usage);
            let unified_usage = convert_anthropic_usage(usage_ref);
            if emit_deltas {
                pending.push_back(StreamEvent::Delta(DeltaEvent::Usage(unified_usage)));
            }
            match delta.delta.stop_reason {
                Some(reason) => {
                    if emit_deltas {
                        pending.push_back(StreamEvent::Delta(DeltaEvent::Stop(
                            convert_anthropic_stop_reason(&reason),
                        )));
                    }
                    state.stop_reason = Some(reason);
                }
                None => { /* 中途用量更新不覆盖已收到的停止原因。 */ }
            }
            match delta.delta.stop_sequence {
                Some(seq) if !seq.is_empty() => state.stop_sequence = Some(seq),
                Some(_) | None => {}
            }
            Ok(FrameStepOutcome {
                meaningful_progress: true,
                finished: false,
            })
        }
        ProtoStreamEvent::MessageStop => {
            ensure_started(state, "message_stop")?;
            state.complete = true;
            Ok(FrameStepOutcome {
                meaningful_progress: true,
                finished: true,
            })
        }
        ProtoStreamEvent::Ping | ProtoStreamEvent::Unknown => {
            // 心跳帧不推进业务进度，避免空闲流被 ping 无限续命。
            Ok(FrameStepOutcome {
                meaningful_progress: false,
                finished: false,
            })
        }
        ProtoStreamEvent::Error(err) => Err(anthropic_remote_error(err.error)),
    }
}

fn apply_delta(
    block: &mut ProtoContentBlock,
    event: ContentBlockDeltaEvent,
    received_at: Instant,
    latency: &mut LatencyTracker,
    pending: &mut VecDeque<StreamEvent>,
    emit_deltas: bool,
) -> Result<(), TransportError> {
    let index = event.index as usize;
    match event.delta {
        ProtoContentBlockDelta::TextDelta(delta) => match block {
            ProtoContentBlock::Text(text) => {
                if !delta.text.is_empty() {
                    record_first_token(received_at, latency, pending);
                    text.text.push_str(&delta.text);
                    if emit_deltas {
                        pending.push_back(StreamEvent::Delta(DeltaEvent::TextDelta(delta.text)));
                    }
                }
                Ok(())
            }
            ProtoContentBlock::Unknown => {
                tracing::trace!(
                    index,
                    "ignoring text_delta for unknown future content block"
                );
                Ok(())
            }
            ProtoContentBlock::Image(_)
            | ProtoContentBlock::Thinking(_)
            | ProtoContentBlock::RedactedThinking(_)
            | ProtoContentBlock::ToolUse(_)
            | ProtoContentBlock::ServerToolUse(_)
            | ProtoContentBlock::WebSearchToolResult(_)
            | ProtoContentBlock::WebFetchToolResult(_)
            | ProtoContentBlock::CodeExecutionToolResult(_)
            | ProtoContentBlock::BashCodeExecutionToolResult(_)
            | ProtoContentBlock::TextEditorCodeExecutionToolResult(_)
            | ProtoContentBlock::ToolSearchToolResult(_)
            | ProtoContentBlock::ContainerUpload(_)
            | ProtoContentBlock::AdvisorToolResult(_)
            | ProtoContentBlock::McpToolUse(_)
            | ProtoContentBlock::McpToolResult(_)
            | ProtoContentBlock::McpToolListing(_)
            | ProtoContentBlock::Compaction(_)
            | ProtoContentBlock::Fallback(_) => Err(protocol_error(
                PROVIDER,
                "received text_delta for non-text block",
            )),
        },
        ProtoContentBlockDelta::ThinkingDelta(delta) => match block {
            ProtoContentBlock::Thinking(thinking) => {
                if !delta.thinking.is_empty() {
                    record_first_token(received_at, latency, pending);
                    thinking.thinking.push_str(&delta.thinking);
                    if emit_deltas {
                        pending.push_back(StreamEvent::Delta(DeltaEvent::ThinkingDelta(
                            delta.thinking,
                        )));
                    }
                }
                Ok(())
            }
            ProtoContentBlock::Unknown => {
                tracing::trace!(
                    index,
                    "ignoring thinking_delta for unknown future content block"
                );
                Ok(())
            }
            ProtoContentBlock::Text(_)
            | ProtoContentBlock::Image(_)
            | ProtoContentBlock::RedactedThinking(_)
            | ProtoContentBlock::ToolUse(_)
            | ProtoContentBlock::ServerToolUse(_)
            | ProtoContentBlock::WebSearchToolResult(_)
            | ProtoContentBlock::WebFetchToolResult(_)
            | ProtoContentBlock::CodeExecutionToolResult(_)
            | ProtoContentBlock::BashCodeExecutionToolResult(_)
            | ProtoContentBlock::TextEditorCodeExecutionToolResult(_)
            | ProtoContentBlock::ToolSearchToolResult(_)
            | ProtoContentBlock::ContainerUpload(_)
            | ProtoContentBlock::AdvisorToolResult(_)
            | ProtoContentBlock::McpToolUse(_)
            | ProtoContentBlock::McpToolResult(_)
            | ProtoContentBlock::McpToolListing(_)
            | ProtoContentBlock::Compaction(_)
            | ProtoContentBlock::Fallback(_) => Err(protocol_error(
                PROVIDER,
                "received thinking_delta for non-thinking block",
            )),
        },
        ProtoContentBlockDelta::SignatureDelta(delta) => match block {
            ProtoContentBlock::Thinking(thinking) => {
                thinking
                    .signature
                    .get_or_insert_with(String::new)
                    .push_str(&delta.signature);
                Ok(())
            }
            ProtoContentBlock::Unknown => {
                tracing::trace!(
                    index,
                    "ignoring signature_delta for unknown future content block"
                );
                Ok(())
            }
            ProtoContentBlock::Text(_)
            | ProtoContentBlock::Image(_)
            | ProtoContentBlock::RedactedThinking(_)
            | ProtoContentBlock::ToolUse(_)
            | ProtoContentBlock::ServerToolUse(_)
            | ProtoContentBlock::WebSearchToolResult(_)
            | ProtoContentBlock::WebFetchToolResult(_)
            | ProtoContentBlock::CodeExecutionToolResult(_)
            | ProtoContentBlock::BashCodeExecutionToolResult(_)
            | ProtoContentBlock::TextEditorCodeExecutionToolResult(_)
            | ProtoContentBlock::ToolSearchToolResult(_)
            | ProtoContentBlock::ContainerUpload(_)
            | ProtoContentBlock::AdvisorToolResult(_)
            | ProtoContentBlock::McpToolUse(_)
            | ProtoContentBlock::McpToolResult(_)
            | ProtoContentBlock::McpToolListing(_)
            | ProtoContentBlock::Compaction(_)
            | ProtoContentBlock::Fallback(_) => Err(protocol_error(
                PROVIDER,
                "received signature_delta for non-thinking block",
            )),
        },
        ProtoContentBlockDelta::InputJsonDelta(delta) => match block {
            ProtoContentBlock::ToolUse(tu) => {
                if !delta.partial_json.is_empty() {
                    record_first_token(received_at, latency, pending);
                    tu.partial_json.push_str(&delta.partial_json);
                    if emit_deltas {
                        pending.push_back(StreamEvent::Delta(DeltaEvent::ToolInputJsonDelta(
                            ToolInputJsonDelta {
                                index,
                                call_id: non_empty_owned(&tu.id),
                                name: non_empty_owned(&tu.name),
                                delta: delta.partial_json,
                            },
                        )));
                    }
                }
                Ok(())
            }
            ProtoContentBlock::ServerToolUse(tu) => {
                if !delta.partial_json.is_empty() {
                    record_first_token(received_at, latency, pending);
                    tu.partial_json.push_str(&delta.partial_json);
                    if emit_deltas {
                        pending.push_back(StreamEvent::Delta(DeltaEvent::ToolInputJsonDelta(
                            ToolInputJsonDelta {
                                index,
                                call_id: non_empty_owned(&tu.id),
                                name: non_empty_owned(tu.name.as_str()),
                                delta: delta.partial_json,
                            },
                        )));
                    }
                }
                Ok(())
            }
            ProtoContentBlock::McpToolUse(tu) => {
                if !delta.partial_json.is_empty() {
                    record_first_token(received_at, latency, pending);
                    tu.partial_json.push_str(&delta.partial_json);
                    if emit_deltas {
                        pending.push_back(StreamEvent::Delta(DeltaEvent::ToolInputJsonDelta(
                            ToolInputJsonDelta {
                                index,
                                call_id: non_empty_owned(&tu.id),
                                name: non_empty_owned(&tu.name),
                                delta: delta.partial_json,
                            },
                        )));
                    }
                }
                Ok(())
            }
            ProtoContentBlock::Unknown => {
                tracing::trace!(
                    index,
                    "ignoring input_json_delta for unknown future content block"
                );
                Ok(())
            }
            ProtoContentBlock::Text(_)
            | ProtoContentBlock::Image(_)
            | ProtoContentBlock::Thinking(_)
            | ProtoContentBlock::RedactedThinking(_)
            | ProtoContentBlock::WebSearchToolResult(_)
            | ProtoContentBlock::WebFetchToolResult(_)
            | ProtoContentBlock::CodeExecutionToolResult(_)
            | ProtoContentBlock::BashCodeExecutionToolResult(_)
            | ProtoContentBlock::TextEditorCodeExecutionToolResult(_)
            | ProtoContentBlock::ToolSearchToolResult(_)
            | ProtoContentBlock::ContainerUpload(_)
            | ProtoContentBlock::AdvisorToolResult(_)
            | ProtoContentBlock::McpToolResult(_)
            | ProtoContentBlock::McpToolListing(_)
            | ProtoContentBlock::Compaction(_)
            | ProtoContentBlock::Fallback(_) => Err(protocol_error(
                PROVIDER,
                "received input_json_delta for non-tool block",
            )),
        },
        ProtoContentBlockDelta::CitationsDelta(delta) => match block {
            ProtoContentBlock::Text(text) => {
                if emit_deltas && let Some(annotation) = convert_anthropic_citation(&delta.citation)
                {
                    pending.push_back(StreamEvent::Delta(DeltaEvent::AnnotationDelta(annotation)))
                }
                text.citations
                    .get_or_insert_with(Vec::new)
                    .push(delta.citation);
                Ok(())
            }
            ProtoContentBlock::Unknown => {
                tracing::trace!(
                    index,
                    "ignoring citations_delta for unknown future content block"
                );
                Ok(())
            }
            ProtoContentBlock::Image(_)
            | ProtoContentBlock::Thinking(_)
            | ProtoContentBlock::RedactedThinking(_)
            | ProtoContentBlock::ToolUse(_)
            | ProtoContentBlock::ServerToolUse(_)
            | ProtoContentBlock::WebSearchToolResult(_)
            | ProtoContentBlock::WebFetchToolResult(_)
            | ProtoContentBlock::CodeExecutionToolResult(_)
            | ProtoContentBlock::BashCodeExecutionToolResult(_)
            | ProtoContentBlock::TextEditorCodeExecutionToolResult(_)
            | ProtoContentBlock::ToolSearchToolResult(_)
            | ProtoContentBlock::ContainerUpload(_)
            | ProtoContentBlock::AdvisorToolResult(_)
            | ProtoContentBlock::McpToolUse(_)
            | ProtoContentBlock::McpToolResult(_)
            | ProtoContentBlock::McpToolListing(_)
            | ProtoContentBlock::Compaction(_)
            | ProtoContentBlock::Fallback(_) => Err(protocol_error(
                PROVIDER,
                "received citations_delta for non-text block",
            )),
        },
        ProtoContentBlockDelta::CompactionDelta(delta) => match block {
            ProtoContentBlock::Compaction(comp) => {
                if let Some(text) = delta.content {
                    comp.content.get_or_insert_with(String::new).push_str(&text)
                }
                if let Some(enc) = delta.encrypted_content {
                    comp.encrypted_content
                        .get_or_insert_with(String::new)
                        .push_str(&enc)
                }
                Ok(())
            }
            ProtoContentBlock::Unknown => {
                tracing::trace!(
                    index,
                    "ignoring compaction_delta for unknown future content block"
                );
                Ok(())
            }
            ProtoContentBlock::Text(_)
            | ProtoContentBlock::Image(_)
            | ProtoContentBlock::Thinking(_)
            | ProtoContentBlock::RedactedThinking(_)
            | ProtoContentBlock::ToolUse(_)
            | ProtoContentBlock::ServerToolUse(_)
            | ProtoContentBlock::WebSearchToolResult(_)
            | ProtoContentBlock::WebFetchToolResult(_)
            | ProtoContentBlock::CodeExecutionToolResult(_)
            | ProtoContentBlock::BashCodeExecutionToolResult(_)
            | ProtoContentBlock::TextEditorCodeExecutionToolResult(_)
            | ProtoContentBlock::ToolSearchToolResult(_)
            | ProtoContentBlock::ContainerUpload(_)
            | ProtoContentBlock::AdvisorToolResult(_)
            | ProtoContentBlock::McpToolUse(_)
            | ProtoContentBlock::McpToolResult(_)
            | ProtoContentBlock::McpToolListing(_)
            | ProtoContentBlock::Fallback(_) => Err(protocol_error(
                PROVIDER,
                "received compaction_delta for non-compaction block",
            )),
        },
        ProtoContentBlockDelta::Unknown => Ok(()),
    }
}

fn normalize_block(
    block: &mut ProtoContentBlock,
    usage: Option<Usage>,
) -> Result<(), TransportError> {
    match block {
        ProtoContentBlock::ToolUse(tu) => {
            if !tu.partial_json.is_empty() {
                tu.input = parse_tool_arguments_map(&tu.partial_json, usage)?;
            }
            Ok(())
        }
        ProtoContentBlock::ServerToolUse(ServerToolUseBlock {
            partial_json,
            input,
            ..
        })
        | ProtoContentBlock::McpToolUse(McpToolUseBlock {
            partial_json,
            input,
            ..
        }) => {
            if !partial_json.is_empty() {
                *input = parse_tool_arguments_map(partial_json, usage)?;
            }
            Ok(())
        }
        ProtoContentBlock::Text(_)
        | ProtoContentBlock::Image(_)
        | ProtoContentBlock::Thinking(_)
        | ProtoContentBlock::RedactedThinking(_)
        | ProtoContentBlock::WebSearchToolResult(_)
        | ProtoContentBlock::WebFetchToolResult(_)
        | ProtoContentBlock::CodeExecutionToolResult(_)
        | ProtoContentBlock::BashCodeExecutionToolResult(_)
        | ProtoContentBlock::TextEditorCodeExecutionToolResult(_)
        | ProtoContentBlock::ToolSearchToolResult(_)
        | ProtoContentBlock::ContainerUpload(_)
        | ProtoContentBlock::AdvisorToolResult(_)
        | ProtoContentBlock::McpToolResult(_)
        | ProtoContentBlock::McpToolListing(_)
        | ProtoContentBlock::Compaction(_)
        | ProtoContentBlock::Fallback(_)
        | ProtoContentBlock::Unknown => Ok(()),
    }
}

fn build_tool_use_from_block(block: &ProtoToolUseBlock) -> Result<ToolUse, TransportError> {
    let id = parse_tool_call_id(&block.id, PROVIDER, "tool_use.id")?;
    let name = parse_tool_name(&block.name, PROVIDER, "tool_use.name")?;
    let input = map_to_tool_input(&block.input);
    let mut tool_use = ToolUse::new(id, name, input);
    if !block.partial_json.is_empty() {
        tool_use = tool_use.with_raw_arguments(block.partial_json.as_str());
    }
    Ok(tool_use)
}

fn convert_anthropic_block(
    block: &ProtoContentBlock,
) -> Result<Option<ContentBlock>, TransportError> {
    match block {
        ProtoContentBlock::ToolUse(tu) => {
            Ok(Some(ContentBlock::ToolUse(build_tool_use_from_block(tu)?)))
        }
        ProtoContentBlock::Text(text) => {
            if text.text.is_empty() {
                Ok(None)
            } else {
                Ok(Some(ContentBlock::Text(Text::plain(text.text.as_str()))))
            }
        }
        ProtoContentBlock::Thinking(thinking) => Ok(Some(ContentBlock::Thinking(
            Thinking::from_anthropic(thinking.thinking.as_str(), thinking.signature.as_deref()),
        ))),
        ProtoContentBlock::RedactedThinking(redacted) => {
            Ok(Some(ContentBlock::RedactedThinking(redacted.clone())))
        }
        ProtoContentBlock::WebSearchToolResult(result) => {
            let tool_use_id = parse_tool_call_id(
                &result.tool_use_id,
                PROVIDER,
                "web_search_tool_result.tool_use_id",
            )?;
            let text = match &result.content {
                WebSearchToolResultContent::Results(results) => {
                    let mut out = String::new();
                    for item in results {
                        if !out.is_empty() {
                            out.push('\n');
                        }
                        out.push('[');
                        out.push_str(&item.title);
                        out.push_str("](");
                        out.push_str(&item.url);
                        out.push(')');
                    }
                    out
                }
                WebSearchToolResultContent::Error(err) => {
                    format!("[web_search error: {}]", err.error_code)
                }
            };
            Ok(Some(ContentBlock::ToolResult(ToolCallResult::ok_text(
                tool_use_id,
                text,
            ))))
        }
        ProtoContentBlock::WebFetchToolResult(result) => {
            let tool_use_id = parse_tool_call_id(
                &result.tool_use_id,
                PROVIDER,
                "web_fetch_tool_result.tool_use_id",
            )?;
            let text = match &result.content {
                WebFetchToolResultContent::Result(item) => {
                    format!("[fetched from {}]", item.url)
                }
                WebFetchToolResultContent::Error(err) => {
                    format!("[web_fetch error: {}]", err.error_code)
                }
                WebFetchToolResultContent::Unknown => "[web_fetch result]".to_owned(),
            };
            Ok(Some(ContentBlock::ToolResult(ToolCallResult::ok_text(
                tool_use_id,
                text,
            ))))
        }
        ProtoContentBlock::CodeExecutionToolResult(result) => {
            let tool_use_id = parse_tool_call_id(
                &result.tool_use_id,
                PROVIDER,
                "code_execution_tool_result.tool_use_id",
            )?;
            let text = match &result.content {
                CodeExecutionToolResultContent::Result(item) => format!(
                    "[code_execution return_code={}]\nstdout:\n{}\nstderr:\n{}",
                    item.return_code, item.stdout, item.stderr
                ),
                CodeExecutionToolResultContent::EncryptedResult(item) => format!(
                    "[code_execution return_code={}]\nstderr:\n{}",
                    item.return_code, item.stderr
                ),
                CodeExecutionToolResultContent::Error(err) => {
                    format!("[code_execution error: {}]", err.error_code)
                }
                CodeExecutionToolResultContent::Unknown => "[code_execution result]".to_owned(),
            };
            Ok(Some(ContentBlock::ToolResult(ToolCallResult::ok_text(
                tool_use_id,
                text,
            ))))
        }
        ProtoContentBlock::ContainerUpload(upload) => Ok(Some(ContentBlock::Text(Text::plain(
            format!("[container_upload: {}]", upload.file_id),
        )))),
        ProtoContentBlock::Image(_)
        | ProtoContentBlock::ServerToolUse(_)
        | ProtoContentBlock::BashCodeExecutionToolResult(_)
        | ProtoContentBlock::TextEditorCodeExecutionToolResult(_)
        | ProtoContentBlock::ToolSearchToolResult(_)
        | ProtoContentBlock::AdvisorToolResult(_)
        | ProtoContentBlock::McpToolUse(_)
        | ProtoContentBlock::McpToolResult(_)
        | ProtoContentBlock::McpToolListing(_)
        | ProtoContentBlock::Compaction(_)
        | ProtoContentBlock::Fallback(_)
        | ProtoContentBlock::Unknown => Ok(None),
    }
}

fn push_terminal_events(
    state: AnthropicStreamDecoder,
    ended_at: Instant,
    latency: &mut LatencyTracker,
    pending: &mut VecDeque<StreamEvent>,
    doom_loop_signals: Vec<DoomLoopSignal>,
) -> Result<(), TransportError> {
    if state.operation == Operation::MessagesCompact {
        validate_summary(&state.native_content, state.stop_reason.as_ref())?;
    }
    let stop_reason = state
        .stop_reason
        .as_ref()
        .map(convert_anthropic_stop_reason);
    if stop_reason == Some(StopReason::MaxTokens) && state.saw_empty_tool_use {
        return Err(TransportError::MaxTokensTruncation);
    }
    if !state.active_blocks.is_empty() && stop_reason != Some(StopReason::MaxTokens) {
        return Err(protocol_error(
            PROVIDER,
            "message_stop received while content blocks remain open",
        ));
    }
    let usage = state.usage.as_ref().map(convert_anthropic_usage);
    let model_id = match state.wire_model_id {
        Some(id) => id,
        None => state.decode.model_id,
    };

    let mut unified = state.unified_content;
    let mut native = state.native_content;
    for (open_idx, open_block) in state.active_blocks {
        match open_block {
            ProtoContentBlock::Text(tb) if !tb.text.is_empty() => {
                let block = ContentBlock::Text(Text::plain(tb.text.as_str()));
                pending.push_back(StreamEvent::ContentBlock(StreamContentBlock {
                    index: open_idx as usize,
                    block: block.clone(),
                }));
                unified.push(block);
                native.push(ProtoContentBlock::Text(tb));
            }
            ProtoContentBlock::Thinking(tb) if tb.signature.is_some() => {
                let block = ContentBlock::Thinking(Thinking::from_anthropic(
                    tb.thinking.as_str(),
                    tb.signature.as_deref(),
                ));
                pending.push_back(StreamEvent::ContentBlock(StreamContentBlock {
                    index: open_idx as usize,
                    block: block.clone(),
                }));
                unified.push(block);
                native.push(ProtoContentBlock::Thinking(tb));
            }
            ProtoContentBlock::ToolUse(_) => {
                return Err(TransportError::MaxTokensTruncation);
            }
            ProtoContentBlock::Text(_)
            | ProtoContentBlock::Thinking(_)
            | ProtoContentBlock::Image(_)
            | ProtoContentBlock::RedactedThinking(_)
            | ProtoContentBlock::ServerToolUse(_)
            | ProtoContentBlock::WebSearchToolResult(_)
            | ProtoContentBlock::WebFetchToolResult(_)
            | ProtoContentBlock::CodeExecutionToolResult(_)
            | ProtoContentBlock::BashCodeExecutionToolResult(_)
            | ProtoContentBlock::TextEditorCodeExecutionToolResult(_)
            | ProtoContentBlock::ToolSearchToolResult(_)
            | ProtoContentBlock::ContainerUpload(_)
            | ProtoContentBlock::AdvisorToolResult(_)
            | ProtoContentBlock::McpToolUse(_)
            | ProtoContentBlock::McpToolResult(_)
            | ProtoContentBlock::McpToolListing(_)
            | ProtoContentBlock::Compaction(_)
            | ProtoContentBlock::Fallback(_)
            | ProtoContentBlock::Unknown => {}
        }
    }

    let mut messages = Vec::new();
    if !unified.is_empty() || !native.is_empty() || state.stop_reason.is_some() {
        let mut assistant = AssistantItem::new(
            ResponseId::now_v7(),
            state.received_at,
            model_id,
            state.decode.reasoning_effort,
            unified,
        );
        if !native.is_empty() {
            assistant = assistant.with_messages_content(Arc::from(native));
        }
        if let Some(id) = state.response_id.as_ref() {
            assistant = assistant.with_provider_id(id.clone())
        }
        messages.push(assistant);
    }

    latency.finish_span_without_content(TtftOutcome::EndOfStream);
    pending.push_back(StreamEvent::Message(CompletedMessage {
        id: state.response_id,
        messages,
        complete: state.complete,
        stop_reason,
        stop_sequence: state.stop_sequence,
        usage,
    }));
    pending.push_back(StreamEvent::StreamEnded(StreamEnded {
        ended_at: now_timestamp(),
        metrics: Box::new(latency.finish(ended_at)),
        doom_loop_signals,
    }));
    Ok(())
}

// 摘要成功时只返回一个有签名的压缩块。截断、拒绝等无摘要结果保留原停止原因和用量。
fn validate_summary(
    content: &[ProtoContentBlock],
    reason: Option<&ProtoStopReason>,
) -> Result<(), TransportError> {
    if reason != Some(&ProtoStopReason::Compaction) && content.is_empty() {
        return Ok(());
    }
    let [ProtoContentBlock::Compaction(block)] = content else {
        return Err(protocol_error(
            PROVIDER,
            "expected a single compaction block for Messages summarization",
        ));
    };
    if reason != Some(&ProtoStopReason::Compaction)
        || block.content.as_deref().is_none_or(str::is_empty)
        || block.signature.as_deref().is_none_or(str::is_empty)
    {
        return Err(protocol_error(
            PROVIDER,
            "Messages summary requires stop_reason=compaction, content and signature",
        ));
    }
    Ok(())
}

fn raw_message_to_completed(
    raw: RawMessage,
    decode: &DecodeContext,
    operation: Operation,
    received_at: Timestamp,
    usage: Option<Usage>,
) -> Result<CompletedMessage, TransportError> {
    if operation == Operation::MessagesCompact {
        validate_summary(&raw.content, raw.stop_reason.as_ref())?;
    }
    let provider_id = parse_provider_message_id(&raw.id);
    let model_id = parse_model_id_or(Some(raw.model.as_str()), &decode.model_id);
    let stop_reason = raw.stop_reason.as_ref().map(convert_anthropic_stop_reason);
    let stop_sequence = raw.stop_sequence.filter(|s| !s.is_empty());

    let mut unified = Vec::with_capacity(raw.content.len());
    for block in &raw.content {
        if let Some(converted) = convert_anthropic_block(block)? {
            unified.push(converted)
        }
    }

    let mut assistant = AssistantItem::new(
        ResponseId::now_v7(),
        received_at,
        model_id,
        decode.reasoning_effort,
        unified,
    );
    let native: Vec<ProtoContentBlock> = raw
        .content
        .into_iter()
        .filter(|block| !matches!(block, ProtoContentBlock::Unknown))
        .collect();
    if !native.is_empty() {
        assistant = assistant.with_messages_content(Arc::from(native));
    }
    if let Some(id) = provider_id.as_ref() {
        assistant = assistant.with_provider_id(id.clone())
    }

    Ok(CompletedMessage {
        id: provider_id,
        messages: vec![assistant],
        complete: stop_reason.is_some(),
        stop_reason,
        stop_sequence,
        usage,
    })
}

fn convert_anthropic_usage(usage: &ProtoUsage) -> Usage {
    // 服务端压缩可能把顶层输入和输出都置零。完整的 iterations 包含生成和压缩两部分，不能再加顶层值。
    let top_level = (
        usage.input_tokens,
        usage.output_tokens,
        usage.cache_read_input_tokens.unwrap_or(0),
        usage.cache_creation_input_tokens.unwrap_or(0),
    );
    let (input, output, cache_read, cache_creation) = match usage.iterations.as_deref() {
        Some(items) if !items.is_empty() => {
            let mut input = 0_u64;
            let mut output = 0_u64;
            let mut cache_read = 0_u64;
            let mut cache_creation = 0_u64;
            for item in items {
                match item {
                    UsageIteration::Message {
                        input_tokens,
                        output_tokens,
                        cache_read_input_tokens,
                        cache_creation_input_tokens,
                        ..
                    }
                    | UsageIteration::Compaction {
                        input_tokens,
                        output_tokens,
                        cache_read_input_tokens,
                        cache_creation_input_tokens,
                        ..
                    }
                    | UsageIteration::AdvisorMessage {
                        input_tokens,
                        output_tokens,
                        cache_read_input_tokens,
                        cache_creation_input_tokens,
                        ..
                    }
                    | UsageIteration::FallbackMessage {
                        input_tokens,
                        output_tokens,
                        cache_read_input_tokens,
                        cache_creation_input_tokens,
                        ..
                    } => {
                        input = input.saturating_add(*input_tokens);
                        output = output.saturating_add(*output_tokens);
                        cache_read = cache_read.saturating_add(*cache_read_input_tokens);
                        cache_creation =
                            cache_creation.saturating_add(*cache_creation_input_tokens);
                    }
                    UsageIteration::Unknown => {
                        // 未知迭代无法可靠汇总，沿用服务端给出的顶层计数。
                        (input, output, cache_read, cache_creation) = top_level;
                        break;
                    }
                }
            }
            (input, output, cache_read, cache_creation)
        }
        Some(_) | None => top_level,
    };
    let prompt_tokens = input
        .saturating_add(cache_read)
        .saturating_add(cache_creation);
    let reasoning_tokens = match usage.output_tokens_details.as_ref() {
        Some(d) => d.thinking_tokens,
        None => 0,
    };
    let server_tool_calls = match usage.server_tool_use.as_ref() {
        Some(s) => s.web_search_requests.saturating_add(s.web_fetch_requests),
        None => 0,
    };
    Usage {
        prompt_tokens,
        completion_tokens: output,
        total_tokens: prompt_tokens.saturating_add(output),
        reasoning_tokens,
        cached_prompt_tokens: cache_read,
        cache_creation_prompt_tokens: cache_creation,
        server_tool_calls,
    }
}

fn merge_delta_usage(usage: &mut ProtoUsage, delta: MessageDeltaUsage) {
    // message_delta 是累计快照。只替换本次返回的字段，保留 message_start 中其他计数。
    usage.output_tokens = delta.output_tokens;
    usage.input_tokens = delta.input_tokens.unwrap_or(usage.input_tokens);
    usage.cache_read_input_tokens = delta
        .cache_read_input_tokens
        .or(usage.cache_read_input_tokens);
    usage.cache_creation_input_tokens = delta
        .cache_creation_input_tokens
        .or(usage.cache_creation_input_tokens);
    usage.output_tokens_details = delta
        .output_tokens_details
        .or_else(|| usage.output_tokens_details.take());
    usage.server_tool_use = delta
        .server_tool_use
        .or_else(|| usage.server_tool_use.take());
    usage.iterations = delta.iterations.or_else(|| usage.iterations.take());
}

fn convert_anthropic_stop_reason(reason: &ProtoStopReason) -> StopReason {
    match reason {
        ProtoStopReason::EndTurn | ProtoStopReason::StopSequence | ProtoStopReason::Compaction => {
            StopReason::EndTurn
        }
        ProtoStopReason::MaxTokens | ProtoStopReason::ModelContextWindowExceeded => {
            StopReason::MaxTokens
        }
        ProtoStopReason::ToolUse => StopReason::ToolUse,
        ProtoStopReason::PauseTurn => StopReason::PauseTurn,
        ProtoStopReason::Refusal => StopReason::Refusal,
        ProtoStopReason::Unknown(raw) => {
            tracing::warn!(
                provider = PROVIDER,
                stop_reason = %raw,
                "unknown Anthropic stop_reason mapped to EndTurn"
            );
            StopReason::EndTurn
        }
    }
}

fn block_to_content_type(block: &ProtoContentBlock) -> ContentBlockType {
    match block {
        ProtoContentBlock::Thinking(_) | ProtoContentBlock::RedactedThinking(_) => {
            ContentBlockType::Thinking
        }
        ProtoContentBlock::ToolUse(tu) => ContentBlockType::ToolUse(ToolUseIdentity {
            id: non_empty_owned(&tu.id),
            name: non_empty_owned(&tu.name),
        }),
        ProtoContentBlock::ServerToolUse(tu) => ContentBlockType::ToolUse(ToolUseIdentity {
            id: non_empty_owned(&tu.id),
            name: non_empty_owned(tu.name.as_str()),
        }),
        ProtoContentBlock::McpToolUse(tu) => ContentBlockType::ToolUse(ToolUseIdentity {
            id: non_empty_owned(&tu.id),
            name: non_empty_owned(&tu.name),
        }),
        ProtoContentBlock::Text(_)
        | ProtoContentBlock::Image(_)
        | ProtoContentBlock::WebSearchToolResult(_)
        | ProtoContentBlock::WebFetchToolResult(_)
        | ProtoContentBlock::CodeExecutionToolResult(_)
        | ProtoContentBlock::BashCodeExecutionToolResult(_)
        | ProtoContentBlock::TextEditorCodeExecutionToolResult(_)
        | ProtoContentBlock::ToolSearchToolResult(_)
        | ProtoContentBlock::ContainerUpload(_)
        | ProtoContentBlock::AdvisorToolResult(_)
        | ProtoContentBlock::McpToolResult(_)
        | ProtoContentBlock::McpToolListing(_)
        | ProtoContentBlock::Compaction(_)
        | ProtoContentBlock::Fallback(_)
        | ProtoContentBlock::Unknown => ContentBlockType::Text,
    }
}

fn convert_anthropic_citation(citation: &ProtoCitation) -> Option<Annotation> {
    match citation {
        ProtoCitation::CharLocation(c) => Some(Annotation::DocumentCitation(DocumentCitation {
            cited_text: c.cited_text.clone(),
            document_index: Some(c.document_index),
            document_title: c.document_title.clone(),
            file_id: c.file_id.clone(),
            location: DocumentCitationLocation::CharRange(CharCitationRange {
                start_char_index: c.start_char_index,
                end_char_index: c.end_char_index,
            }),
        })),
        ProtoCitation::PageLocation(c) => Some(Annotation::DocumentCitation(DocumentCitation {
            cited_text: c.cited_text.clone(),
            document_index: Some(c.document_index),
            document_title: c.document_title.clone(),
            file_id: c.file_id.clone(),
            location: DocumentCitationLocation::PageRange(PageCitationRange {
                start_page_number: c.start_page_number,
                end_page_number: c.end_page_number,
            }),
        })),
        ProtoCitation::ContentBlockLocation(c) => {
            Some(Annotation::DocumentCitation(DocumentCitation {
                cited_text: c.cited_text.clone(),
                document_index: Some(c.document_index),
                document_title: c.document_title.clone(),
                file_id: c.file_id.clone(),
                location: DocumentCitationLocation::BlockRange(BlockCitationRange {
                    start_block_index: c.start_block_index,
                    end_block_index: c.end_block_index,
                }),
            }))
        }
        ProtoCitation::WebSearchResultLocation(c) => Some(Annotation::UrlCitation(UrlCitation {
            url: c.url.clone(),
            title: c.title.clone(),
            start_index: None,
            end_index: None,
            cited_text: Some(c.cited_text.clone()),
        })),
        ProtoCitation::SearchResultLocation(c) => {
            Some(Annotation::DocumentCitation(DocumentCitation {
                cited_text: c.cited_text.clone(),
                document_index: None,
                document_title: c.title.clone(),
                file_id: None,
                location: DocumentCitationLocation::SearchResult(SearchResultCitationLocation {
                    source: c.source.clone(),
                    search_result_index: c.search_result_index,
                    start_block_index: c.start_block_index,
                    end_block_index: c.end_block_index,
                }),
            }))
        }
        ProtoCitation::Unknown => None,
    }
}

fn non_empty_owned(raw: &str) -> Option<String> {
    if raw.is_empty() {
        None
    } else {
        Some(raw.to_owned())
    }
}
