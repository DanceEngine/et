//! OpenAI Responses API 纯函数式流式与非流式采样实现及可复用帧解码器。

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Instant;

use aelita_protocol::openai::completions::input::RefusalContentPart;
use aelita_protocol::openai::responses::events::ResponsesStreamEvent;
use aelita_protocol::openai::responses::items::{
    Annotation as ProtoAnnotation, ItemStatus, OutputContent as ProtoOutputContent,
    OutputItem as ProtoOutputItem, WebSearchAction,
};
use aelita_protocol::openai::responses::types::{
    IncompleteDetails, IncompleteReason, Response, ResponseError, ResponseStatus, ResponseUsage,
};
use aelita_types::basic_types::{ContentBlock, Text, Thinking, ToolCallResult, ToolInput, ToolUse};
use aelita_types::context::AssistantItem;
use aelita_types::id::{
    DurationMs, ModelFingerprint, ModelId, ProviderMessageId, ResponseId, Timestamp, ToolCallId,
};
use aelita_types::protocol::{ReasoningEffort, StopReason, Usage};
use bytes::Bytes;
use futures::Stream;
use pin_project_lite::pin_project;
use serde::Serialize;

use crate::anthropic::{FrameStepOutcome, UnaryDecodeError};
use crate::client::{
    DecodeContext, RequestConfig, build_openai_headers, build_post_request, join_endpoint_url,
    parse_http_status,
};
use crate::doom_loop::DoomLoopSignal;
use crate::error::{
    ApiErrorCode, TransportError, collect_header_pairs, decode_http_error, incomplete_stream,
    is_recoverable_stream_error, parse_retry_after_struct, probe_wire_error, protocol_error,
};
use crate::event::{
    Annotation, CompletedMessage, ContentBlockBoundary, ContentBlockType, DeltaEvent, FileCitation,
    FilePathAnnotation, FirstToken, ModelMetadata, StreamContentBlock, StreamEnded, StreamEvent,
    StreamStarted, ToolInputJsonDelta, ToolUseIdentity, UnaryResponse, UrlCitation,
};
use crate::metadata::{
    extract_header_metadata, now_timestamp, parse_custom_tool_input, parse_model_fingerprint,
    parse_model_id_opt, parse_model_id_or, parse_provider_message_id, parse_tool_arguments_object,
    parse_tool_call_id, parse_tool_call_id_opt, parse_tool_name, parse_tool_name_opt,
};
use crate::metrics::{LatencyTracker, TtftOutcome};
use crate::sse::SseStream;
use crate::types::AttemptNumber;

const PROVIDER: &str = "openai-responses";

/// OpenAI Responses 单函数请求配置。
pub struct OpenAiResponsesConfig<'a> {
    pub request: RequestConfig<'a>,
    pub user_agent: &'a str,
}

/// 发起 OpenAI Responses 流式请求并实时返回统一的协议无关流。
pub async fn stream(
    config: OpenAiResponsesConfig<'_>,
    body: &(impl Serialize + Sync),
) -> Result<
    impl Stream<Item = Result<StreamEvent, TransportError>> + Send + Sync + 'static,
    TransportError,
> {
    let mut latency = LatencyTracker::new(DurationMs::from(0));
    latency.begin_attempt();
    let body_bytes = serde_json::to_vec(body)?;
    let url = join_endpoint_url(config.request.provider.base_url, "/responses");
    let (headers, sent_credential) =
        build_openai_headers(config.request.provider, config.user_agent, true)?;
    let http_req = build_post_request(
        config.request.client,
        &url,
        headers,
        body_bytes,
        config.request.provider.timeout,
    )?;
    latency.mark_request_built();

    let resp = config.request.client.execute(http_req).await?;
    if !resp.status().is_success() {
        return Err(decode_http_error(resp, sent_credential).await?);
    }

    let status = parse_http_status(resp.status().as_u16())?;
    let response_headers_ms = latency.mark_headers_received();
    let resp_headers = collect_header_pairs(resp.headers());
    let header_metadata = extract_header_metadata(resp.headers());
    let started = StreamStarted {
        status,
        headers: resp_headers,
        started_at: now_timestamp(),
        queue_wait_ms: DurationMs::from(0),
        response_headers_ms,
        attempt: AttemptNumber::first(),
    };
    let sse = SseStream::new(resp.bytes_stream());

    Ok(OpenAiResponsesUnifiedStream::new(
        sse,
        config.request.decode,
        config.request.stream_options.emit_deltas,
        latency,
        started,
        header_metadata,
    ))
}

/// 发起 OpenAI Responses 非流式请求并返回统一的终态响应。
pub async fn complete(
    config: OpenAiResponsesConfig<'_>,
    body: &(impl Serialize + Sync),
) -> Result<UnaryResponse, TransportError> {
    let mut latency = LatencyTracker::new(DurationMs::from(0));
    latency.begin_attempt();
    let body_bytes = serde_json::to_vec(body)?;
    let url = join_endpoint_url(config.request.provider.base_url, "/responses");
    let (headers, sent_credential) =
        build_openai_headers(config.request.provider, config.user_agent, false)?;
    let http_req = build_post_request(
        config.request.client,
        &url,
        headers,
        body_bytes,
        config.request.provider.timeout,
    )?;
    latency.mark_request_built();

    let resp = config.request.client.execute(http_req).await?;
    if !resp.status().is_success() {
        return Err(decode_http_error(resp, sent_credential).await?);
    }

    let status = parse_http_status(resp.status().as_u16())?;
    let response_headers_ms = latency.mark_headers_received();
    let resp_headers = collect_header_pairs(resp.headers());
    let header_metadata = extract_header_metadata(resp.headers());
    let started_at = now_timestamp();
    let started = StreamStarted {
        status,
        headers: resp_headers,
        started_at,
        queue_wait_ms: DurationMs::from(0),
        response_headers_ms,
        attempt: AttemptNumber::first(),
    };
    let raw_bytes = resp.bytes().await?;
    let received = Instant::now();
    latency.record_content_frame_at(received);
    let (wire_meta, message) =
        decode_unary_bytes(&raw_bytes, &config.request.decode, started_at).map_err(|e| e.error)?;
    let metadata = merge_header_and_wire_metadata(header_metadata, wire_meta);
    let ended = StreamEnded {
        ended_at: now_timestamp(),
        metrics: Box::new(latency.finish(received)),
        doom_loop_signals: Vec::new(),
    };
    Ok(UnaryResponse {
        started,
        metadata,
        message,
        ended,
    })
}

pub(crate) fn decode_unary_bytes(
    raw_bytes: &[u8],
    decode: &DecodeContext,
    received_at: Timestamp,
) -> Result<(Option<ModelMetadata>, CompletedMessage), Box<UnaryDecodeError>> {
    let raw: Response = match serde_json::from_slice(raw_bytes) {
        Ok(resp) => resp,
        Err(err) => {
            let error = match probe_wire_error(raw_bytes) {
                Some(remote) => remote,
                None => TransportError::from(err),
            };
            return Err(Box::new(UnaryDecodeError {
                error,
                received_usage: None,
            }));
        }
    };
    let usage = raw
        .usage
        .as_ref()
        .map(|u| convert_responses_usage(u, count_server_tools(&raw.output)));
    let wire_model = raw.model.as_deref().and_then(parse_model_id_opt);
    let wire_fp = parse_model_fingerprint(
        raw.metadata
            .as_ref()
            .and_then(|m| m.get("system_fingerprint").map(String::as_str)),
    );
    let wire_meta = ModelMetadata {
        model_id: wire_model,
        model_fingerprint: wire_fp,
        context_window: None,
        max_completion_tokens: None,
        models_etag: None,
    };
    let wire_meta_opt = if wire_meta.is_empty() {
        None
    } else {
        Some(wire_meta)
    };
    let message = raw_response_to_completed(raw, decode, received_at).map_err(|error| {
        Box::new(UnaryDecodeError {
            error,
            received_usage: usage,
        })
    })?;
    Ok((wire_meta_opt, message))
}

fn merge_header_and_wire_metadata(
    header_metadata: Option<ModelMetadata>,
    wire_metadata: Option<ModelMetadata>,
) -> Option<ModelMetadata> {
    match (header_metadata, wire_metadata) {
        (Some(mut header), Some(wire)) => {
            header.model_id = wire.model_id;
            header.model_fingerprint = wire.model_fingerprint;
            Some(header)
        }
        (Some(header), None) => Some(header),
        (None, Some(wire)) => Some(wire),
        (None, None) => None,
    }
}

struct ResponsesItemState {
    call_id: Option<String>,
    name: Option<String>,
    done: Option<ProtoOutputItem>,
    blocks_emitted: bool,
    text_block_opened: bool,
    thinking_block_opened: bool,
    refusal_block_opened: bool,
    tool_block_opened: bool,
}

impl ResponsesItemState {
    const fn new() -> Self {
        Self {
            call_id: None,
            name: None,
            done: None,
            blocks_emitted: false,
            text_block_opened: false,
            thinking_block_opened: false,
            refusal_block_opened: false,
            tool_block_opened: false,
        }
    }
}

/// 可被直接拉取流与 Actor 任务复用的 OpenAI Responses SSE 帧解码状态机。
pub(crate) struct OpenAiResponsesStreamDecoder {
    decode: DecodeContext,
    emit_deltas: bool,
    received_at: Timestamp,
    wire_metadata_emitted: bool,
    items: BTreeMap<usize, ResponsesItemState>,
    parsed_tool_inputs: HashMap<ToolCallId, ToolInput>,
    usage: Option<Usage>,
    next_delta_block_index: usize,
    open_delta_blocks: Vec<ContentBlockBoundary>,
    terminal_response: Option<Box<Response>>,
}

impl OpenAiResponsesStreamDecoder {
    pub(crate) fn new(decode: DecodeContext, emit_deltas: bool, received_at: Timestamp) -> Self {
        Self {
            decode,
            emit_deltas,
            received_at,
            wire_metadata_emitted: false,
            items: BTreeMap::new(),
            parsed_tool_inputs: HashMap::new(),
            usage: None,
            next_delta_block_index: 0,
            open_delta_blocks: Vec::new(),
            terminal_response: None,
        }
    }

    #[must_use]
    pub(crate) fn received_usage(&self) -> Option<Usage> {
        match self.terminal_response.as_ref().and_then(|r| {
            r.usage
                .as_ref()
                .map(|u| convert_responses_usage(u, count_server_tools(&r.output)))
        }) {
            Some(u) => Some(u),
            None => self.usage,
        }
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
            let ev = decode_responses_sse_event(trimmed)?;
            return process_wire_event(ev, self, received_at, latency, pending);
        }
        if trimmed.is_empty() || trimmed == b"[DONE]" {
            return Ok(FrameStepOutcome {
                meaningful_progress: false,
                finished: false,
            });
        }
        let ev = decode_responses_sse_event(trimmed)?;
        process_wire_event(ev, self, received_at, latency, pending)
    }

    pub(crate) fn finish_terminal(
        mut self,
        ended_at: Instant,
        latency: &mut LatencyTracker,
        pending: &mut VecDeque<StreamEvent>,
        doom_loop_signals: Vec<DoomLoopSignal>,
    ) -> Result<(), TransportError> {
        let response = match self.terminal_response.take() {
            Some(resp) => *resp,
            None => {
                return Err(protocol_error(
                    PROVIDER,
                    "finish_terminal invoked without terminal response",
                ));
            }
        };
        terminal_flush(
            response,
            self,
            ended_at,
            latency,
            pending,
            doom_loop_signals,
        )
    }

    pub(crate) fn finish_eof(self, frames_delivered: u64) -> Result<(), TransportError> {
        Err(incomplete_stream(
            PROVIDER,
            frames_delivered,
            "unexpected EOF before response.completed or response.incomplete",
        ))
    }
}

pin_project! {
    struct OpenAiResponsesUnifiedStream<S> {
        #[pin]
        inner: Option<SseStream<S>>,
        decoder: Option<OpenAiResponsesStreamDecoder>,
        latency: LatencyTracker,
        frames_delivered: u64,
        pending: VecDeque<StreamEvent>,
    }
}

impl<S> OpenAiResponsesUnifiedStream<S> {
    fn new(
        sse: SseStream<S>,
        decode: DecodeContext,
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
            decoder: Some(OpenAiResponsesStreamDecoder::new(
                decode,
                emit_deltas,
                received_at,
            )),
            latency,
            frames_delivered: 0,
            pending,
        }
    }
}

impl<S> Stream for OpenAiResponsesUnifiedStream<S>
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
                    this.pending.clear();
                    return match dec.finish_eof(*this.frames_delivered) {
                        Ok(()) => Poll::Ready(None),
                        Err(err) => Poll::Ready(Some(Err(err))),
                    };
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

fn decode_responses_sse_event(trimmed: &[u8]) -> Result<ResponsesStreamEvent, TransportError> {
    match serde_json::from_slice::<ResponsesStreamEvent>(trimmed) {
        Ok(ResponsesStreamEvent::Unknown) => match probe_wire_error(trimmed) {
            Some(remote) => Err(remote),
            None => Ok(ResponsesStreamEvent::Unknown),
        },
        Ok(ev) => Ok(ev),
        Err(err) => match probe_wire_error(trimmed) {
            Some(remote) => Err(remote),
            None => Err(TransportError::from(err)),
        },
    }
}

fn open_delta_block(
    state: &mut OpenAiResponsesStreamDecoder,
    content_type: ContentBlockType,
    pending: &mut VecDeque<StreamEvent>,
) -> usize {
    let index = state.next_delta_block_index;
    state.next_delta_block_index = state.next_delta_block_index.saturating_add(1);
    let boundary = ContentBlockBoundary {
        index,
        content_type,
    };
    state.open_delta_blocks.push(boundary.clone());
    pending.push_back(StreamEvent::Delta(DeltaEvent::ContentBlockStart(boundary)));
    index
}

fn emit_wire_metadata_if_new(
    response: &Response,
    state: &mut OpenAiResponsesStreamDecoder,
    pending: &mut VecDeque<StreamEvent>,
) {
    if state.wire_metadata_emitted {
        return;
    }
    let model_id = response.model.as_deref().and_then(parse_model_id_opt);
    let model_fingerprint = parse_model_fingerprint(
        response
            .metadata
            .as_ref()
            .and_then(|m| m.get("system_fingerprint").map(String::as_str)),
    );
    if model_id.is_some() || model_fingerprint.is_some() {
        state.wire_metadata_emitted = true;
        pending.push_back(StreamEvent::ModelMetadata(ModelMetadata {
            model_id,
            model_fingerprint,
            context_window: None,
            max_completion_tokens: None,
            models_etag: None,
        }));
    }
}

fn process_wire_event(
    event: ResponsesStreamEvent,
    state: &mut OpenAiResponsesStreamDecoder,
    received_at: Instant,
    latency: &mut LatencyTracker,
    pending: &mut VecDeque<StreamEvent>,
) -> Result<FrameStepOutcome, TransportError> {
    let emit_deltas = state.emit_deltas;
    match event {
        ResponsesStreamEvent::Created { response, .. }
        | ResponsesStreamEvent::InProgress { response, .. }
        | ResponsesStreamEvent::Queued { response, .. } => {
            emit_wire_metadata_if_new(&response, state, pending);
            if let Some(u) = response.usage.as_ref() {
                let converted = convert_responses_usage(u, count_server_tools(&response.output));
                state.usage = Some(converted);
                if emit_deltas {
                    pending.push_back(StreamEvent::Delta(DeltaEvent::Usage(converted)));
                }
            }
            Ok(FrameStepOutcome {
                meaningful_progress: true,
                finished: false,
            })
        }
        ResponsesStreamEvent::OutputItemAdded {
            output_index, item, ..
        } => {
            match *item {
                ProtoOutputItem::FunctionCall(fc) => {
                    let entry = state
                        .items
                        .entry(output_index as usize)
                        .or_insert_with(ResponsesItemState::new);
                    if let Some(call_id) = fc.call_id.filter(|s| !s.is_empty()) {
                        entry.call_id = Some(call_id)
                    }
                    if let Some(name) = fc.name.filter(|s| !s.is_empty()) {
                        entry.name = Some(name)
                    }
                }
                ProtoOutputItem::CustomToolCall(ctc) => {
                    let entry = state
                        .items
                        .entry(output_index as usize)
                        .or_insert_with(ResponsesItemState::new);
                    if !ctc.call_id.is_empty() {
                        entry.call_id = Some(ctc.call_id)
                    }
                    if !ctc.name.is_empty() {
                        entry.name = Some(ctc.name)
                    }
                }
                ProtoOutputItem::Compaction(_)
                | ProtoOutputItem::Message(_)
                | ProtoOutputItem::FunctionCallOutput(_)
                | ProtoOutputItem::Reasoning(_)
                | ProtoOutputItem::WebSearchCall(_)
                | ProtoOutputItem::FileSearchCall(_)
                | ProtoOutputItem::ComputerCall(_)
                | ProtoOutputItem::ComputerCallOutput(_)
                | ProtoOutputItem::CodeInterpreterCall(_)
                | ProtoOutputItem::ImageGenerationCall(_)
                | ProtoOutputItem::LocalShellCall(_)
                | ProtoOutputItem::LocalShellCallOutput(_)
                | ProtoOutputItem::ShellCall(_)
                | ProtoOutputItem::ShellCallOutput(_)
                | ProtoOutputItem::ApplyPatchCall(_)
                | ProtoOutputItem::ApplyPatchCallOutput(_)
                | ProtoOutputItem::McpCall(_)
                | ProtoOutputItem::McpListTools(_)
                | ProtoOutputItem::McpApprovalRequest(_)
                | ProtoOutputItem::McpApprovalResponse(_)
                | ProtoOutputItem::CustomToolCallOutput(_)
                | ProtoOutputItem::Program(_)
                | ProtoOutputItem::ProgramOutput(_)
                | ProtoOutputItem::ToolSearchCall(_)
                | ProtoOutputItem::ToolSearchOutput(_)
                | ProtoOutputItem::AdditionalTools(_)
                | ProtoOutputItem::AgentMessage(_)
                | ProtoOutputItem::MultiAgentCall(_)
                | ProtoOutputItem::MultiAgentCallOutput(_)
                | ProtoOutputItem::Unknown => {}
            }
            Ok(FrameStepOutcome {
                meaningful_progress: true,
                finished: false,
            })
        }
        ResponsesStreamEvent::OutputItemDone {
            output_index, item, ..
        } => {
            let output_idx = output_index as usize;
            let emitted = emit_done_item_blocks(output_idx, item.as_ref(), state, pending)?;
            let entry = state
                .items
                .entry(output_idx)
                .or_insert_with(ResponsesItemState::new);
            if emitted {
                entry.blocks_emitted = true;
            }
            entry.done = Some(*item);
            Ok(FrameStepOutcome {
                meaningful_progress: true,
                finished: false,
            })
        }
        ResponsesStreamEvent::OutputTextDelta {
            output_index,
            delta,
            ..
        } => {
            if !delta.is_empty() {
                record_first_token(received_at, latency, pending);
                if emit_deltas {
                    let opened = {
                        let entry = state
                            .items
                            .entry(output_index as usize)
                            .or_insert_with(ResponsesItemState::new);
                        if !entry.text_block_opened {
                            entry.text_block_opened = true;
                            true
                        } else {
                            false
                        }
                    };
                    if opened {
                        let _idx = open_delta_block(state, ContentBlockType::Text, pending);
                    }
                    pending.push_back(StreamEvent::Delta(DeltaEvent::TextDelta(delta)));
                }
            }
            Ok(FrameStepOutcome {
                meaningful_progress: true,
                finished: false,
            })
        }
        ResponsesStreamEvent::ReasoningTextDelta {
            output_index,
            delta,
            ..
        }
        | ResponsesStreamEvent::ReasoningSummaryTextDelta {
            output_index,
            delta,
            ..
        } => {
            if !delta.is_empty() {
                record_first_token(received_at, latency, pending);
                if emit_deltas {
                    let opened = {
                        let entry = state
                            .items
                            .entry(output_index as usize)
                            .or_insert_with(ResponsesItemState::new);
                        if !entry.thinking_block_opened {
                            entry.thinking_block_opened = true;
                            true
                        } else {
                            false
                        }
                    };
                    if opened {
                        let _idx = open_delta_block(state, ContentBlockType::Thinking, pending);
                    }
                    pending.push_back(StreamEvent::Delta(DeltaEvent::ThinkingDelta(delta)));
                }
            }
            Ok(FrameStepOutcome {
                meaningful_progress: true,
                finished: false,
            })
        }
        ResponsesStreamEvent::RefusalDelta {
            output_index,
            delta,
            ..
        } => {
            if !delta.is_empty() {
                record_first_token(received_at, latency, pending);
                if emit_deltas {
                    let opened = {
                        let entry = state
                            .items
                            .entry(output_index as usize)
                            .or_insert_with(ResponsesItemState::new);
                        if !entry.refusal_block_opened {
                            entry.refusal_block_opened = true;
                            true
                        } else {
                            false
                        }
                    };
                    if opened {
                        let _idx = open_delta_block(state, ContentBlockType::Refusal, pending);
                    }
                    pending.push_back(StreamEvent::Delta(DeltaEvent::RefusalDelta(delta)));
                }
            }
            Ok(FrameStepOutcome {
                meaningful_progress: true,
                finished: false,
            })
        }
        ResponsesStreamEvent::FunctionCallArgumentsDelta {
            output_index,
            delta,
            ..
        }
        | ResponsesStreamEvent::CustomToolCallInputDelta {
            output_index,
            delta,
            ..
        } => {
            if !delta.is_empty() {
                record_first_token(received_at, latency, pending);
                if emit_deltas {
                    let idx = output_index as usize;
                    let (opened_identity, call_id, name) = {
                        let entry = state
                            .items
                            .entry(idx)
                            .or_insert_with(ResponsesItemState::new);
                        let opened = if !entry.tool_block_opened {
                            entry.tool_block_opened = true;
                            Some(ToolUseIdentity {
                                id: entry.call_id.clone(),
                                name: entry.name.clone(),
                            })
                        } else {
                            None
                        };
                        (opened, entry.call_id.clone(), entry.name.clone())
                    };
                    if let Some(identity) = opened_identity {
                        let _idx =
                            open_delta_block(state, ContentBlockType::ToolUse(identity), pending);
                    }
                    pending.push_back(StreamEvent::Delta(DeltaEvent::ToolInputJsonDelta(
                        ToolInputJsonDelta {
                            index: idx,
                            call_id,
                            name,
                            delta,
                        },
                    )));
                }
            }
            Ok(FrameStepOutcome {
                meaningful_progress: true,
                finished: false,
            })
        }
        ResponsesStreamEvent::FunctionCallArgumentsDone {
            output_index, name, ..
        } => {
            if let Some(name) = name.filter(|s| !s.is_empty()) {
                state
                    .items
                    .entry(output_index as usize)
                    .or_insert_with(ResponsesItemState::new)
                    .name = Some(name);
            }
            Ok(FrameStepOutcome {
                meaningful_progress: true,
                finished: false,
            })
        }
        ResponsesStreamEvent::OutputTextAnnotationAdded { annotation, .. } => {
            if emit_deltas
                && let Some(converted) = annotation.and_then(convert_responses_annotation)
            {
                pending.push_back(StreamEvent::Delta(DeltaEvent::AnnotationDelta(converted)))
            }
            Ok(FrameStepOutcome {
                meaningful_progress: true,
                finished: false,
            })
        }
        ResponsesStreamEvent::Completed { response, .. }
        | ResponsesStreamEvent::Incomplete { response, .. } => {
            if let Some(u) = response.usage.as_ref() {
                state.usage = Some(convert_responses_usage(
                    u,
                    count_server_tools(&response.output),
                ));
            }
            state.terminal_response = Some(response);
            Ok(FrameStepOutcome {
                meaningful_progress: true,
                finished: true,
            })
        }
        ResponsesStreamEvent::Failed { response, .. } => {
            if let Some(u) = response.usage.as_ref() {
                state.usage = Some(convert_responses_usage(
                    u,
                    count_server_tools(&response.output),
                ));
            }
            Err(failed_response_error(response.error))
        }
        ResponsesStreamEvent::Cancelled { response, .. } => {
            if let Some(u) = response.usage.as_ref() {
                state.usage = Some(convert_responses_usage(
                    u,
                    count_server_tools(&response.output),
                ));
            }
            Err(TransportError::StreamError {
                error_type: "response.cancelled".to_owned(),
                message: "OpenAI Responses server cancelled the response".to_owned(),
                code: Some(ApiErrorCode::parse("response.cancelled")),
                retryable: false,
                retry_after: None,
            })
        }
        ResponsesStreamEvent::ResponseError {
            code,
            message,
            headers,
            ..
        } => {
            let code_obj = code.map(|c| ApiErrorCode::parse(c.as_str()));
            let error_type = match code_obj.as_ref() {
                Some(c) => c.as_str().to_owned(),
                None => "response_error".to_owned(),
            };
            let retryable = is_recoverable_stream_error(&error_type, code_obj.as_ref());
            Err(TransportError::StreamError {
                error_type,
                message,
                code: code_obj,
                retryable,
                retry_after: parse_retry_after_struct(headers.as_ref()),
            })
        }
        ResponsesStreamEvent::Metadata { .. }
        | ResponsesStreamEvent::ContentPartAdded { .. }
        | ResponsesStreamEvent::ContentPartDone { .. }
        | ResponsesStreamEvent::OutputTextDone { .. }
        | ResponsesStreamEvent::RefusalDone { .. }
        | ResponsesStreamEvent::ReasoningSummaryPartAdded { .. }
        | ResponsesStreamEvent::ReasoningSummaryPartDone { .. }
        | ResponsesStreamEvent::ReasoningSummaryTextDone { .. }
        | ResponsesStreamEvent::ReasoningTextDone { .. }
        | ResponsesStreamEvent::CustomToolCallInputDone { .. }
        | ResponsesStreamEvent::CodeInterpreterCallCodeDelta { .. }
        | ResponsesStreamEvent::CodeInterpreterCallCodeDone { .. }
        | ResponsesStreamEvent::McpCallArgumentsDelta { .. }
        | ResponsesStreamEvent::McpCallArgumentsDone { .. }
        | ResponsesStreamEvent::WebSearchCallInProgress { .. }
        | ResponsesStreamEvent::WebSearchCallSearching { .. }
        | ResponsesStreamEvent::WebSearchCallCompleted { .. }
        | ResponsesStreamEvent::FileSearchCallInProgress { .. }
        | ResponsesStreamEvent::FileSearchCallSearching { .. }
        | ResponsesStreamEvent::FileSearchCallCompleted { .. }
        | ResponsesStreamEvent::CodeInterpreterCallInProgress { .. }
        | ResponsesStreamEvent::CodeInterpreterCallInterpreting { .. }
        | ResponsesStreamEvent::CodeInterpreterCallCompleted { .. }
        | ResponsesStreamEvent::CompactionCompacting { .. }
        | ResponsesStreamEvent::ImageGenerationCallInProgress { .. }
        | ResponsesStreamEvent::ImageGenerationCallGenerating { .. }
        | ResponsesStreamEvent::ImageGenerationCallCompleted { .. }
        | ResponsesStreamEvent::ImageGenerationCallPartialImage { .. }
        | ResponsesStreamEvent::McpCallInProgress { .. }
        | ResponsesStreamEvent::McpCallCompleted { .. }
        | ResponsesStreamEvent::McpCallFailed { .. }
        | ResponsesStreamEvent::McpListToolsInProgress { .. }
        | ResponsesStreamEvent::McpListToolsCompleted { .. }
        | ResponsesStreamEvent::McpListToolsFailed { .. }
        | ResponsesStreamEvent::AudioDelta { .. }
        | ResponsesStreamEvent::AudioDone { .. }
        | ResponsesStreamEvent::AudioTranscriptDelta { .. }
        | ResponsesStreamEvent::AudioTranscriptDone { .. }
        | ResponsesStreamEvent::ShellCallCommandAdded { .. }
        | ResponsesStreamEvent::ShellCallCommandDelta { .. }
        | ResponsesStreamEvent::ShellCallCommandDone { .. }
        | ResponsesStreamEvent::ShellCallOutputContentDelta { .. }
        | ResponsesStreamEvent::ShellCallOutputContentDone { .. }
        | ResponsesStreamEvent::Unknown => Ok(FrameStepOutcome {
            meaningful_progress: true,
            finished: false,
        }),
    }
}

fn emit_done_item_blocks(
    output_idx: usize,
    item: &ProtoOutputItem,
    state: &mut OpenAiResponsesStreamDecoder,
    pending: &mut VecDeque<StreamEvent>,
) -> Result<bool, TransportError> {
    match item {
        ProtoOutputItem::Message(msg) => {
            let mut emitted = false;
            for part in &msg.content {
                match part {
                    ProtoOutputContent::OutputText { text, .. } if !text.is_empty() => {
                        pending.push_back(StreamEvent::ContentBlock(StreamContentBlock {
                            index: output_idx,
                            block: ContentBlock::Text(Text::plain(text.as_str())),
                        }));
                        emitted = true;
                    }
                    ProtoOutputContent::Refusal { refusal } if !refusal.is_empty() => {
                        pending.push_back(StreamEvent::ContentBlock(StreamContentBlock {
                            index: output_idx,
                            block: ContentBlock::Refusal(RefusalContentPart {
                                refusal: refusal.clone(),
                            }),
                        }));
                        emitted = true;
                    }
                    ProtoOutputContent::OutputText { .. }
                    | ProtoOutputContent::Refusal { .. }
                    | ProtoOutputContent::SummaryText { .. }
                    | ProtoOutputContent::ReasoningText { .. }
                    | ProtoOutputContent::Unknown => {}
                }
            }
            Ok(emitted)
        }
        ProtoOutputItem::Reasoning(reasoning) => {
            pending.push_back(StreamEvent::ContentBlock(StreamContentBlock {
                index: output_idx,
                block: ContentBlock::Thinking(Thinking::from_responses(reasoning.clone())),
            }));
            Ok(true)
        }
        ProtoOutputItem::FunctionCall(fc) => {
            let is_incomplete = match fc.status.as_ref() {
                Some(ItemStatus::Incomplete | ItemStatus::InProgress) => true,
                Some(ItemStatus::Completed | ItemStatus::Unknown(_)) | None => false,
            };
            if is_incomplete {
                return Ok(false);
            }
            let parsed_identity = match (
                fc.call_id.as_deref().and_then(parse_tool_call_id_opt),
                fc.name.as_deref().and_then(parse_tool_name_opt),
                fc.arguments.as_deref(),
            ) {
                (Some(call_id), Some(name), Some(raw_args)) => Some((call_id, name, raw_args)),
                (None, Some(_) | None, Some(_) | None)
                | (Some(_), None, Some(_) | None)
                | (Some(_), Some(_), None) => None,
            };
            match parsed_identity {
                Some((call_id, name, raw_args)) => {
                    match parse_tool_arguments_object(raw_args, state.usage) {
                        Ok(input) => {
                            state
                                .parsed_tool_inputs
                                .insert(call_id.clone(), input.clone());
                            let mut tool_use = ToolUse::new(call_id, name, input);
                            if !raw_args.is_empty() {
                                tool_use = tool_use.with_raw_arguments(raw_args);
                            }
                            pending.push_back(StreamEvent::ContentBlock(StreamContentBlock {
                                index: output_idx,
                                block: ContentBlock::ToolUse(tool_use),
                            }));
                            Ok(true)
                        }
                        Err(err) => {
                            tracing::trace!(%err, output_idx, "deferring unparseable function_call arguments in output_item.done");
                            Ok(false)
                        }
                    }
                }
                None => Ok(false),
            }
        }
        ProtoOutputItem::CustomToolCall(ctc) => {
            let parsed_identity = match (
                parse_tool_call_id_opt(&ctc.call_id),
                parse_tool_name_opt(&ctc.name),
            ) {
                (Some(call_id), Some(name)) => Some((call_id, name)),
                (None, Some(_) | None) | (Some(_), None) => None,
            };
            match parsed_identity {
                Some((call_id, name)) => {
                    let input = parse_custom_tool_input(&ctc.input);
                    state
                        .parsed_tool_inputs
                        .insert(call_id.clone(), input.clone());
                    let mut tool_use = ToolUse::new(call_id, name, input);
                    if !ctc.input.is_empty() {
                        tool_use = tool_use.with_raw_arguments(ctc.input.as_str());
                    }
                    pending.push_back(StreamEvent::ContentBlock(StreamContentBlock {
                        index: output_idx,
                        block: ContentBlock::ToolUse(tool_use),
                    }));
                    Ok(true)
                }
                None => Ok(false),
            }
        }
        ProtoOutputItem::WebSearchCall(ws) => {
            let text = format_web_search_text(
                &ws.id,
                ws.status.as_ref().map(|s| s.as_str()),
                ws.action.as_ref(),
            );
            let tool_use_id = parse_tool_call_id(&ws.id, PROVIDER, "web_search_call.id")?;
            pending.push_back(StreamEvent::ContentBlock(StreamContentBlock {
                index: output_idx,
                block: ContentBlock::ToolResult(ToolCallResult::ok_text(tool_use_id, text)),
            }));
            Ok(true)
        }
        ProtoOutputItem::Compaction(_) => Err(protocol_error(
            PROVIDER,
            "normal generation stream contained unexpected compaction output item",
        )),
        ProtoOutputItem::FunctionCallOutput(_)
        | ProtoOutputItem::FileSearchCall(_)
        | ProtoOutputItem::ComputerCall(_)
        | ProtoOutputItem::ComputerCallOutput(_)
        | ProtoOutputItem::CodeInterpreterCall(_)
        | ProtoOutputItem::ImageGenerationCall(_)
        | ProtoOutputItem::LocalShellCall(_)
        | ProtoOutputItem::LocalShellCallOutput(_)
        | ProtoOutputItem::ShellCall(_)
        | ProtoOutputItem::ShellCallOutput(_)
        | ProtoOutputItem::ApplyPatchCall(_)
        | ProtoOutputItem::ApplyPatchCallOutput(_)
        | ProtoOutputItem::McpCall(_)
        | ProtoOutputItem::McpListTools(_)
        | ProtoOutputItem::McpApprovalRequest(_)
        | ProtoOutputItem::McpApprovalResponse(_)
        | ProtoOutputItem::CustomToolCallOutput(_)
        | ProtoOutputItem::Program(_)
        | ProtoOutputItem::ProgramOutput(_)
        | ProtoOutputItem::ToolSearchCall(_)
        | ProtoOutputItem::ToolSearchOutput(_)
        | ProtoOutputItem::AdditionalTools(_)
        | ProtoOutputItem::AgentMessage(_)
        | ProtoOutputItem::MultiAgentCall(_)
        | ProtoOutputItem::MultiAgentCallOutput(_)
        | ProtoOutputItem::Unknown => Ok(false),
    }
}

fn check_incomplete_context_overflow(
    status: ResponseStatus,
    details: Option<&IncompleteDetails>,
) -> Result<(), TransportError> {
    if status != ResponseStatus::Incomplete {
        return Ok(());
    }
    match details.and_then(|d| d.reason.as_ref()) {
        Some(IncompleteReason::Unknown(raw))
            if raw.eq_ignore_ascii_case("max_prompt_tokens")
                || raw.eq_ignore_ascii_case("context_length_exceeded") =>
        {
            Err(TransportError::StreamError {
                error_type: "context_length_exceeded".to_owned(),
                message: format!("response incomplete: {raw}"),
                code: Some(ApiErrorCode::ContextOverflow(
                    "context_length_exceeded".to_owned(),
                )),
                retryable: false,
                retry_after: None,
            })
        }
        Some(
            IncompleteReason::MaxOutputTokens
            | IncompleteReason::ContentFilter
            | IncompleteReason::MaxMessages
            | IncompleteReason::Steered
            | IncompleteReason::Unknown(_),
        )
        | None => Ok(()),
    }
}

fn terminal_flush(
    response: Response,
    mut state: OpenAiResponsesStreamDecoder,
    ended_at: Instant,
    latency: &mut LatencyTracker,
    pending: &mut VecDeque<StreamEvent>,
    doom_loop_signals: Vec<DoomLoopSignal>,
) -> Result<(), TransportError> {
    check_incomplete_context_overflow(response.status, response.incomplete_details.as_ref())?;
    emit_wire_metadata_if_new(&response, &mut state, pending);
    let reply_effort = parse_reply_effort(&response, state.decode.reasoning_effort);
    let (output, emitted_indices) = if response.output.is_empty() {
        let mut out = Vec::with_capacity(state.items.len());
        let mut emitted = HashSet::new();
        for entry in state.items.into_values() {
            if let Some(done_item) = entry.done {
                if entry.blocks_emitted {
                    emitted.insert(out.len());
                }
                out.push(done_item);
            }
        }
        (out, emitted)
    } else {
        backfill_reasoning_items(response.output, state.items)
    };

    let usage = match response.usage.as_ref() {
        Some(u) => Some(convert_responses_usage(u, count_server_tools(&output))),
        None => state.usage,
    };
    let status = response.status;
    let provider_id = parse_provider_message_id(&response.id);
    let model_id = parse_model_id_or(response.model.as_deref(), &state.decode.model_id);
    let fingerprint = parse_model_fingerprint(
        response
            .metadata
            .as_ref()
            .and_then(|m| m.get("system_fingerprint").map(String::as_str)),
    );

    let ctx = OutputItemsContext {
        status,
        usage,
        decode: &state.decode,
        model_id,
        reply_effort,
        provider_id: provider_id.as_ref(),
        fingerprint: fingerprint.as_ref(),
        received_at: state.received_at,
    };
    let converted = convert_output_items(
        output,
        &ctx,
        &mut state.parsed_tool_inputs,
        Some((&emitted_indices, pending)),
    )?;

    let stop_reason = stop_reason_for(
        status,
        response.incomplete_details.as_ref(),
        converted.has_tool_use,
        converted.has_refusal,
        converted.has_text,
    );

    if state.emit_deltas {
        for boundary in state.open_delta_blocks {
            pending.push_back(StreamEvent::Delta(DeltaEvent::ContentBlockEnd(boundary)));
        }
        if let Some(reason) = stop_reason {
            pending.push_back(StreamEvent::Delta(DeltaEvent::Stop(reason)))
        }
        if let Some(u) = usage {
            pending.push_back(StreamEvent::Delta(DeltaEvent::Usage(u)))
        }
    }

    latency.finish_span_without_content(TtftOutcome::EndOfStream);
    pending.push_back(StreamEvent::Message(CompletedMessage {
        id: provider_id,
        messages: converted.messages,
        complete: status == ResponseStatus::Completed,
        stop_reason,
        stop_sequence: None,
        usage,
    }));
    pending.push_back(StreamEvent::StreamEnded(StreamEnded {
        ended_at: now_timestamp(),
        metrics: Box::new(latency.finish(ended_at)),
        doom_loop_signals,
    }));
    Ok(())
}

fn raw_response_to_completed(
    raw: Response,
    decode: &DecodeContext,
    received_at: Timestamp,
) -> Result<CompletedMessage, TransportError> {
    if raw.status == ResponseStatus::Failed {
        return Err(failed_response_error(raw.error));
    }
    if raw.status == ResponseStatus::Cancelled {
        return Err(TransportError::StreamError {
            error_type: "response.cancelled".to_owned(),
            message: "OpenAI Responses server cancelled the response".to_owned(),
            code: Some(ApiErrorCode::parse("response.cancelled")),
            retryable: false,
            retry_after: None,
        });
    }
    check_incomplete_context_overflow(raw.status, raw.incomplete_details.as_ref())?;

    let status = raw.status;
    let provider_id = parse_provider_message_id(&raw.id);
    let model_id = parse_model_id_or(raw.model.as_deref(), &decode.model_id);
    let reply_effort = parse_reply_effort(&raw, decode.reasoning_effort);
    let fingerprint = parse_model_fingerprint(
        raw.metadata
            .as_ref()
            .and_then(|m| m.get("system_fingerprint").map(String::as_str)),
    );
    let usage = raw
        .usage
        .as_ref()
        .map(|u| convert_responses_usage(u, count_server_tools(&raw.output)));
    let mut cached_inputs = HashMap::new();
    let ctx = OutputItemsContext {
        status,
        usage,
        decode,
        model_id,
        reply_effort,
        provider_id: provider_id.as_ref(),
        fingerprint: fingerprint.as_ref(),
        received_at,
    };
    let converted = convert_output_items(raw.output, &ctx, &mut cached_inputs, None)?;
    let stop_reason = stop_reason_for(
        status,
        raw.incomplete_details.as_ref(),
        converted.has_tool_use,
        converted.has_refusal,
        converted.has_text,
    );

    Ok(CompletedMessage {
        id: provider_id,
        messages: converted.messages,
        complete: status == ResponseStatus::Completed,
        stop_reason,
        stop_sequence: None,
        usage,
    })
}

struct OutputItemsContext<'a> {
    status: ResponseStatus,
    usage: Option<Usage>,
    decode: &'a DecodeContext,
    model_id: ModelId,
    reply_effort: ReasoningEffort,
    provider_id: Option<&'a ProviderMessageId>,
    fingerprint: Option<&'a ModelFingerprint>,
    received_at: Timestamp,
}

fn take_matching_encrypted_content(
    done_item: &mut ProtoOutputItem,
    expected_id: &str,
) -> Option<String> {
    match done_item {
        ProtoOutputItem::Reasoning(done_reasoning) if done_reasoning.id == expected_id => {
            done_reasoning.encrypted_content.take()
        }
        ProtoOutputItem::Reasoning(_)
        | ProtoOutputItem::Compaction(_)
        | ProtoOutputItem::Message(_)
        | ProtoOutputItem::FunctionCall(_)
        | ProtoOutputItem::FunctionCallOutput(_)
        | ProtoOutputItem::WebSearchCall(_)
        | ProtoOutputItem::FileSearchCall(_)
        | ProtoOutputItem::ComputerCall(_)
        | ProtoOutputItem::ComputerCallOutput(_)
        | ProtoOutputItem::CodeInterpreterCall(_)
        | ProtoOutputItem::ImageGenerationCall(_)
        | ProtoOutputItem::LocalShellCall(_)
        | ProtoOutputItem::LocalShellCallOutput(_)
        | ProtoOutputItem::ShellCall(_)
        | ProtoOutputItem::ShellCallOutput(_)
        | ProtoOutputItem::ApplyPatchCall(_)
        | ProtoOutputItem::ApplyPatchCallOutput(_)
        | ProtoOutputItem::McpCall(_)
        | ProtoOutputItem::McpListTools(_)
        | ProtoOutputItem::McpApprovalRequest(_)
        | ProtoOutputItem::McpApprovalResponse(_)
        | ProtoOutputItem::CustomToolCall(_)
        | ProtoOutputItem::CustomToolCallOutput(_)
        | ProtoOutputItem::Program(_)
        | ProtoOutputItem::ProgramOutput(_)
        | ProtoOutputItem::ToolSearchCall(_)
        | ProtoOutputItem::ToolSearchOutput(_)
        | ProtoOutputItem::AdditionalTools(_)
        | ProtoOutputItem::AgentMessage(_)
        | ProtoOutputItem::MultiAgentCall(_)
        | ProtoOutputItem::MultiAgentCallOutput(_)
        | ProtoOutputItem::Unknown => None,
    }
}

fn backfill_reasoning_items(
    mut response_output: Vec<ProtoOutputItem>,
    mut items: BTreeMap<usize, ResponsesItemState>,
) -> (Vec<ProtoOutputItem>, HashSet<usize>) {
    let mut present_reasoning_ids: HashSet<String> = HashSet::new();
    for item in &mut response_output {
        match item {
            ProtoOutputItem::Reasoning(reasoning) => {
                present_reasoning_ids.insert(reasoning.id.clone());
                if reasoning.encrypted_content.is_none() {
                    for entry in items.values_mut() {
                        if let Some(done_item) = entry.done.as_mut()
                            && let Some(enc) =
                                take_matching_encrypted_content(done_item, reasoning.id.as_str())
                        {
                            reasoning.encrypted_content = Some(enc);
                            break;
                        }
                    }
                }
            }
            ProtoOutputItem::Compaction(_)
            | ProtoOutputItem::Message(_)
            | ProtoOutputItem::FunctionCall(_)
            | ProtoOutputItem::FunctionCallOutput(_)
            | ProtoOutputItem::WebSearchCall(_)
            | ProtoOutputItem::FileSearchCall(_)
            | ProtoOutputItem::ComputerCall(_)
            | ProtoOutputItem::ComputerCallOutput(_)
            | ProtoOutputItem::CodeInterpreterCall(_)
            | ProtoOutputItem::ImageGenerationCall(_)
            | ProtoOutputItem::LocalShellCall(_)
            | ProtoOutputItem::LocalShellCallOutput(_)
            | ProtoOutputItem::ShellCall(_)
            | ProtoOutputItem::ShellCallOutput(_)
            | ProtoOutputItem::ApplyPatchCall(_)
            | ProtoOutputItem::ApplyPatchCallOutput(_)
            | ProtoOutputItem::McpCall(_)
            | ProtoOutputItem::McpListTools(_)
            | ProtoOutputItem::McpApprovalRequest(_)
            | ProtoOutputItem::McpApprovalResponse(_)
            | ProtoOutputItem::CustomToolCall(_)
            | ProtoOutputItem::CustomToolCallOutput(_)
            | ProtoOutputItem::Program(_)
            | ProtoOutputItem::ProgramOutput(_)
            | ProtoOutputItem::ToolSearchCall(_)
            | ProtoOutputItem::ToolSearchOutput(_)
            | ProtoOutputItem::AdditionalTools(_)
            | ProtoOutputItem::AgentMessage(_)
            | ProtoOutputItem::MultiAgentCall(_)
            | ProtoOutputItem::MultiAgentCallOutput(_)
            | ProtoOutputItem::Unknown => {}
        }
    }

    let mut prepended: Vec<(ProtoOutputItem, bool)> = Vec::new();
    let mut emitted_orig_indices: HashSet<usize> = HashSet::new();
    for (idx, entry) in items {
        if entry.blocks_emitted {
            emitted_orig_indices.insert(idx);
        }
        match entry.done {
            Some(ProtoOutputItem::Reasoning(r)) if !present_reasoning_ids.contains(&r.id) => {
                prepended.push((ProtoOutputItem::Reasoning(r), entry.blocks_emitted));
            }
            Some(_) | None => {}
        }
    }

    let prepend_count = prepended.len();
    let mut merged = Vec::with_capacity(prepend_count + response_output.len());
    let mut emitted = HashSet::new();
    for (item, was_emitted) in prepended {
        if was_emitted {
            emitted.insert(merged.len());
        }
        merged.push(item);
    }
    for (orig_idx, item) in response_output.into_iter().enumerate() {
        let lookup_idx = orig_idx + prepend_count;
        if emitted_orig_indices.contains(&lookup_idx) {
            emitted.insert(merged.len());
        }
        merged.push(item);
    }
    (merged, emitted)
}

struct ConvertedOutputItems {
    messages: Vec<AssistantItem>,
    has_tool_use: bool,
    has_refusal: bool,
    has_text: bool,
}

fn convert_output_items(
    items: Vec<ProtoOutputItem>,
    ctx: &OutputItemsContext<'_>,
    parsed_tool_inputs: &mut HashMap<ToolCallId, ToolInput>,
    mut stream_backfill: Option<(&HashSet<usize>, &mut VecDeque<StreamEvent>)>,
) -> Result<ConvertedOutputItems, TransportError> {
    let response_id = ResponseId::now_v7();
    let mut messages = Vec::with_capacity(items.len());
    let mut seen_call_ids: HashSet<ToolCallId> = HashSet::new();
    let mut has_tool_use = false;
    let mut has_refusal = false;
    let mut has_text = false;

    for (output_idx, item) in items.into_iter().enumerate() {
        let mut phase = None;
        let mut content = Vec::new();
        match item {
            ProtoOutputItem::Message(msg) => {
                phase = msg.phase;
                for part in msg.content {
                    match part {
                        ProtoOutputContent::OutputText { text, .. } if !text.is_empty() => {
                            has_text = true;
                            content.push(ContentBlock::Text(Text::plain(text)));
                        }
                        ProtoOutputContent::Refusal { refusal } if !refusal.is_empty() => {
                            has_refusal = true;
                            content.push(ContentBlock::Refusal(RefusalContentPart { refusal }));
                        }
                        ProtoOutputContent::OutputText { .. }
                        | ProtoOutputContent::Refusal { .. }
                        | ProtoOutputContent::SummaryText { .. }
                        | ProtoOutputContent::ReasoningText { .. }
                        | ProtoOutputContent::Unknown => {}
                    }
                }
            }
            ProtoOutputItem::FunctionCall(fc) => {
                if ctx.status == ResponseStatus::Incomplete
                    && fc.status != Some(ItemStatus::Completed)
                {
                    continue;
                }
                let raw_name = match fc.name {
                    Some(name) => name,
                    None => {
                        return Err(protocol_error(
                            PROVIDER,
                            "function_call output item missing required `name`",
                        ));
                    }
                };
                let raw_call_id = match fc.call_id {
                    Some(call_id) => call_id,
                    None => {
                        return Err(protocol_error(
                            PROVIDER,
                            "function_call output item missing required `call_id`",
                        ));
                    }
                };
                let name = parse_tool_name(&raw_name, PROVIDER, "function_call.name")?;
                let call_id = parse_tool_call_id(&raw_call_id, PROVIDER, "function_call.call_id")?;
                if !seen_call_ids.insert(call_id.clone()) {
                    return Err(protocol_error(
                        PROVIDER,
                        format!("duplicate function_call call_id `{call_id}`"),
                    ));
                }
                let raw_args = fc.arguments.as_deref().unwrap_or_default();
                let input = match parsed_tool_inputs.remove(&call_id) {
                    Some(cached) => cached,
                    None => parse_tool_arguments_object(raw_args, ctx.usage)?,
                };
                let mut tu = ToolUse::new(call_id, name, input);
                if !raw_args.is_empty() {
                    tu = tu.with_raw_arguments(raw_args);
                }
                has_tool_use = true;
                content.push(ContentBlock::ToolUse(tu));
            }
            ProtoOutputItem::CustomToolCall(ctc) => {
                let name = parse_tool_name(&ctc.name, PROVIDER, "custom_tool_call.name")?;
                let call_id =
                    parse_tool_call_id(&ctc.call_id, PROVIDER, "custom_tool_call.call_id")?;
                if !seen_call_ids.insert(call_id.clone()) {
                    return Err(protocol_error(
                        PROVIDER,
                        format!("duplicate custom_tool_call call_id `{call_id}`"),
                    ));
                }
                let input = match parsed_tool_inputs.remove(&call_id) {
                    Some(cached) => cached,
                    None => parse_custom_tool_input(&ctc.input),
                };
                let mut tu = ToolUse::new(call_id, name, input);
                if !ctc.input.is_empty() {
                    tu = tu.with_raw_arguments(ctc.input);
                }
                has_tool_use = true;
                content.push(ContentBlock::ToolUse(tu));
            }
            ProtoOutputItem::Reasoning(reasoning) => {
                content.push(ContentBlock::Thinking(Thinking::from_responses(reasoning)));
            }
            ProtoOutputItem::WebSearchCall(ws) => {
                let text = format_web_search_text(
                    &ws.id,
                    ws.status.as_ref().map(|s| s.as_str()),
                    ws.action.as_ref(),
                );
                let tool_use_id = parse_tool_call_id(&ws.id, PROVIDER, "web_search_call.id")?;
                content.push(ContentBlock::ToolResult(ToolCallResult::ok_text(
                    tool_use_id,
                    text,
                )));
            }
            ProtoOutputItem::Compaction(_) => {
                return Err(protocol_error(
                    PROVIDER,
                    "normal generation response contained unexpected compaction output item",
                ));
            }
            ProtoOutputItem::FunctionCallOutput(_)
            | ProtoOutputItem::FileSearchCall(_)
            | ProtoOutputItem::ComputerCall(_)
            | ProtoOutputItem::ComputerCallOutput(_)
            | ProtoOutputItem::CodeInterpreterCall(_)
            | ProtoOutputItem::ImageGenerationCall(_)
            | ProtoOutputItem::LocalShellCall(_)
            | ProtoOutputItem::LocalShellCallOutput(_)
            | ProtoOutputItem::ShellCall(_)
            | ProtoOutputItem::ShellCallOutput(_)
            | ProtoOutputItem::ApplyPatchCall(_)
            | ProtoOutputItem::ApplyPatchCallOutput(_)
            | ProtoOutputItem::McpCall(_)
            | ProtoOutputItem::McpListTools(_)
            | ProtoOutputItem::McpApprovalRequest(_)
            | ProtoOutputItem::McpApprovalResponse(_)
            | ProtoOutputItem::CustomToolCallOutput(_)
            | ProtoOutputItem::Program(_)
            | ProtoOutputItem::ProgramOutput(_)
            | ProtoOutputItem::ToolSearchCall(_)
            | ProtoOutputItem::ToolSearchOutput(_)
            | ProtoOutputItem::AdditionalTools(_)
            | ProtoOutputItem::AgentMessage(_)
            | ProtoOutputItem::MultiAgentCall(_)
            | ProtoOutputItem::MultiAgentCallOutput(_)
            | ProtoOutputItem::Unknown => {}
        }

        if !content.is_empty() {
            match stream_backfill.as_mut() {
                Some((emitted_indices, pending)) if !emitted_indices.contains(&output_idx) => {
                    for block in &content {
                        pending.push_back(StreamEvent::ContentBlock(StreamContentBlock {
                            index: output_idx,
                            block: block.clone(),
                        }));
                    }
                }
                Some(_) | None => {}
            }
        }

        if !content.is_empty() || phase.is_some() {
            let mut assistant = AssistantItem::new(
                response_id,
                ctx.received_at,
                ctx.model_id.clone(),
                ctx.decode.reasoning_effort,
                content,
            )
            .with_reply_reasoning_effort(ctx.reply_effort);
            if let Some(id) = ctx.provider_id {
                assistant = assistant.with_provider_id(id.clone())
            }
            if let Some(fp) = ctx.fingerprint {
                assistant = assistant.with_model_fingerprint(fp.clone())
            }
            if let Some(p) = phase {
                assistant = assistant.with_phase(p)
            }
            messages.push(assistant);
        }
    }

    Ok(ConvertedOutputItems {
        messages,
        has_tool_use,
        has_refusal,
        has_text,
    })
}

fn stop_reason_for(
    status: ResponseStatus,
    incomplete_details: Option<&IncompleteDetails>,
    has_tool_use: bool,
    has_refusal: bool,
    has_text: bool,
) -> Option<StopReason> {
    match status {
        ResponseStatus::Completed => Some(if has_tool_use {
            StopReason::ToolUse
        } else if has_refusal && !has_text {
            StopReason::Refusal
        } else {
            StopReason::EndTurn
        }),
        ResponseStatus::Incomplete => {
            let reason = incomplete_details.and_then(|d| d.reason.as_ref());
            match reason {
                Some(IncompleteReason::MaxOutputTokens) => Some(StopReason::MaxTokens),
                Some(IncompleteReason::ContentFilter) => Some(StopReason::ContentFilter),
                Some(
                    IncompleteReason::MaxMessages
                    | IncompleteReason::Steered
                    | IncompleteReason::Unknown(_),
                )
                | None => Some(StopReason::EndTurn),
            }
        }
        ResponseStatus::Failed
        | ResponseStatus::InProgress
        | ResponseStatus::Cancelled
        | ResponseStatus::Queued
        | ResponseStatus::Unknown => None,
    }
}

fn failed_response_error(error: Option<ResponseError>) -> TransportError {
    match error {
        Some(err) => {
            let code_str = err.code.as_str();
            let code = ApiErrorCode::parse(code_str);
            let retryable = is_recoverable_stream_error("response.failed", Some(&code));
            TransportError::StreamError {
                error_type: "response.failed".to_owned(),
                message: err.message,
                code: Some(code),
                retryable,
                retry_after: parse_retry_after_struct(err.headers.as_ref()),
            }
        }
        None => TransportError::StreamError {
            error_type: "response.failed".to_owned(),
            message: "model response failed".to_owned(),
            code: Some(ApiErrorCode::parse("response.failed")),
            retryable: false,
            retry_after: None,
        },
    }
}

fn parse_reply_effort(response: &Response, fallback: ReasoningEffort) -> ReasoningEffort {
    let raw = match response
        .reasoning
        .as_ref()
        .and_then(|r| r.effort.as_ref().map(|e| e.as_str()))
    {
        Some(raw) => raw,
        None => return fallback,
    };
    match raw.parse::<ReasoningEffort>() {
        Ok(effort) => effort,
        Err(err) => {
            tracing::trace!(%err, raw, "ignoring unrecognized wire reasoning effort");
            fallback
        }
    }
}

fn count_server_tools(output: &[ProtoOutputItem]) -> u64 {
    let mut count = 0u64;
    for item in output {
        match item {
            ProtoOutputItem::WebSearchCall(_)
            | ProtoOutputItem::FileSearchCall(_)
            | ProtoOutputItem::CodeInterpreterCall(_)
            | ProtoOutputItem::ImageGenerationCall(_)
            | ProtoOutputItem::ComputerCall(_)
            | ProtoOutputItem::LocalShellCall(_)
            | ProtoOutputItem::ShellCall(_)
            | ProtoOutputItem::ApplyPatchCall(_)
            | ProtoOutputItem::McpCall(_)
            | ProtoOutputItem::CustomToolCall(_)
            | ProtoOutputItem::Program(_)
            | ProtoOutputItem::MultiAgentCall(_) => {
                count = count.saturating_add(1);
            }
            ProtoOutputItem::Compaction(_)
            | ProtoOutputItem::Message(_)
            | ProtoOutputItem::FunctionCall(_)
            | ProtoOutputItem::FunctionCallOutput(_)
            | ProtoOutputItem::Reasoning(_)
            | ProtoOutputItem::ComputerCallOutput(_)
            | ProtoOutputItem::LocalShellCallOutput(_)
            | ProtoOutputItem::ShellCallOutput(_)
            | ProtoOutputItem::ApplyPatchCallOutput(_)
            | ProtoOutputItem::McpListTools(_)
            | ProtoOutputItem::McpApprovalRequest(_)
            | ProtoOutputItem::McpApprovalResponse(_)
            | ProtoOutputItem::CustomToolCallOutput(_)
            | ProtoOutputItem::ProgramOutput(_)
            | ProtoOutputItem::ToolSearchCall(_)
            | ProtoOutputItem::ToolSearchOutput(_)
            | ProtoOutputItem::AdditionalTools(_)
            | ProtoOutputItem::AgentMessage(_)
            | ProtoOutputItem::MultiAgentCallOutput(_)
            | ProtoOutputItem::Unknown => {}
        }
    }
    count
}

fn convert_responses_usage(u: &ResponseUsage, server_tool_calls: u64) -> Usage {
    let (cached_prompt_tokens, cache_creation_prompt_tokens) = match u.input_tokens_details.as_ref()
    {
        Some(details) => (details.cached_tokens, details.cache_write_tokens),
        None => (0, 0),
    };
    let reasoning_tokens = match u.output_tokens_details.as_ref() {
        Some(details) => details.reasoning_tokens,
        None => 0,
    };
    Usage {
        prompt_tokens: u.input_tokens,
        completion_tokens: u.output_tokens,
        total_tokens: u.total_tokens,
        reasoning_tokens,
        cached_prompt_tokens,
        cache_creation_prompt_tokens,
        server_tool_calls,
    }
}

fn convert_responses_annotation(annotation: ProtoAnnotation) -> Option<Annotation> {
    match annotation {
        ProtoAnnotation::FileCitation {
            file_id,
            index,
            filename,
        } => Some(Annotation::FileCitation(FileCitation {
            file_id,
            filename,
            container_id: None,
            index: Some(index),
            start_index: None,
            end_index: None,
        })),
        ProtoAnnotation::UrlCitation {
            url,
            start_index,
            end_index,
            title,
        } => Some(Annotation::UrlCitation(UrlCitation {
            url,
            title,
            start_index: Some(start_index),
            end_index: Some(end_index),
            cited_text: None,
        })),
        ProtoAnnotation::ContainerFileCitation {
            container_id,
            file_id,
            filename,
            start_index,
            end_index,
        } => Some(Annotation::FileCitation(FileCitation {
            file_id,
            filename: Some(filename),
            container_id: Some(container_id),
            index: None,
            start_index: Some(start_index),
            end_index: Some(end_index),
        })),
        ProtoAnnotation::FilePath { file_id, index } => {
            Some(Annotation::FilePath(FilePathAnnotation { file_id, index }))
        }
        ProtoAnnotation::Unknown => None,
    }
}

fn format_web_search_text(
    id: &str,
    status: Option<&str>,
    action: Option<&WebSearchAction>,
) -> String {
    let action_text = match action {
        Some(WebSearchAction::Search { queries, .. }) if !queries.is_empty() => {
            format!("search {queries:?}")
        }
        Some(WebSearchAction::Search {
            query: Some(query), ..
        }) => format!("search \"{query}\""),
        Some(WebSearchAction::Search { .. }) => "search".to_owned(),
        Some(WebSearchAction::OpenPage { url: Some(url) }) => format!("open_page {url}"),
        Some(WebSearchAction::OpenPage { url: None }) => "open_page".to_owned(),
        Some(WebSearchAction::FindInPage {
            pattern,
            url: Some(url),
        }) => format!("find_in_page \"{pattern}\" {url}"),
        Some(WebSearchAction::FindInPage { pattern, url: None }) => {
            format!("find_in_page \"{pattern}\"")
        }
        Some(WebSearchAction::Unknown) | None => "search".to_owned(),
    };
    let status_text = status.unwrap_or("completed");
    format!("[web_search_call: {action_text} ({status_text})] {id}")
}
