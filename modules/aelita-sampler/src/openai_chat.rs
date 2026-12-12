//! OpenAI Chat Completions API 纯函数式流式与非流式采样实现及可复用帧解码器。

use std::borrow::Cow;
use std::collections::{BTreeMap, VecDeque};
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Instant;

use aelita_protocol::openai::completions::input::{AssistantAudioRef, RefusalContentPart};
use aelita_protocol::openai::completions::types::{
    ChatChoiceStream, ChatCompletionAnnotation, ChatCompletionMessageToolCall,
    ChatCompletionResponse, ChatCompletionStreamResponse, CompletionUsage, FinishReason,
    ToolCallType,
};
use aelita_types::basic_types::{ContentBlock, Text, Thinking, ToolUse};
use aelita_types::context::AssistantItem;
use aelita_types::id::{
    DurationMs, ModelFingerprint, ModelId, ProviderMessageId, ResponseId, Timestamp,
};
use aelita_types::protocol::{StopReason, Usage};
use bytes::Bytes;
use futures::Stream;
use pin_project_lite::pin_project;
use serde::{Deserialize, Serialize};

use crate::anthropic::{FrameStepOutcome, UnaryDecodeError};
use crate::client::{
    DecodeContext, RequestConfig, build_openai_headers, build_post_request, join_endpoint_url,
    parse_http_status,
};
use crate::doom_loop::DoomLoopSignal;
use crate::error::{
    TransportError, collect_header_pairs, decode_http_error, decode_openai_wire, incomplete_stream,
    protocol_error,
};
use crate::event::{
    Annotation, CompletedMessage, ContentBlockBoundary, ContentBlockType, DeltaEvent, FirstToken,
    ModelMetadata, StreamContentBlock, StreamEnded, StreamEvent, StreamStarted, ToolInputJsonDelta,
    ToolUseIdentity, UnaryResponse, UrlCitation,
};
use crate::metadata::{
    extract_header_metadata, merge_tool_name, now_timestamp, parse_custom_tool_input,
    parse_model_fingerprint, parse_model_id_opt, parse_model_id_or, parse_provider_message_id,
    parse_tool_arguments_object, parse_tool_call_id, parse_tool_call_id_opt, parse_tool_name,
    parse_tool_name_opt,
};
use crate::metrics::{LatencyTracker, TtftOutcome};
use crate::sse::SseStream;
use crate::types::AttemptNumber;

const PROVIDER: &str = "openai-chat";
const LEGACY_FUNCTION_CALL_ID: &str = "fn_call";

/// OpenAI Chat Completions 单函数请求配置。
pub struct OpenAiChatConfig<'a> {
    pub request: RequestConfig<'a>,
    /// 推理增量是否为累积全文模式（如部分兼容网关每次返回截至目前的完整推理文本）。
    pub reasoning_deltas_cumulative: bool,
    pub user_agent: &'a str,
}

#[derive(Deserialize)]
struct ChoiceCountProbe {
    n: Option<u64>,
}

fn validate_single_choice(body: &[u8]) -> Result<(), TransportError> {
    let probe: ChoiceCountProbe =
        serde_json::from_slice(body).map_err(|err| TransportError::InvalidRequest {
            detail: format!(
                "OpenAI Chat Completions unified stream requires `n` to be 1, null, or omitted: {err}"
            ),
        })?;
    match probe.n {
        None | Some(1) => Ok(()),
        Some(n) => Err(TransportError::InvalidRequest {
            detail: format!(
                "OpenAI Chat Completions unified stream requires `n` to be 1, null, or omitted, got {n}"
            ),
        }),
    }
}

/// 发起 OpenAI Chat Completions 流式请求并实时返回统一的协议无关流。
pub async fn stream(
    config: OpenAiChatConfig<'_>,
    body: &(impl Serialize + Sync),
) -> Result<
    impl Stream<Item = Result<StreamEvent, TransportError>> + Send + Sync + 'static,
    TransportError,
> {
    let mut latency = LatencyTracker::new(DurationMs::from(0));
    latency.begin_attempt();
    let body_bytes = serde_json::to_vec(body)?;
    validate_single_choice(&body_bytes)?;
    let url = join_endpoint_url(config.request.provider.base_url, "/chat/completions");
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

    Ok(OpenAiChatUnifiedStream::new(
        sse,
        config.request.decode,
        config.request.stream_options.emit_deltas,
        config.reasoning_deltas_cumulative,
        latency,
        started,
        header_metadata,
    ))
}

/// 发起 OpenAI Chat Completions 非流式请求并返回统一的终态响应。
pub async fn complete(
    config: OpenAiChatConfig<'_>,
    body: &(impl Serialize + Sync),
) -> Result<UnaryResponse, TransportError> {
    let mut latency = LatencyTracker::new(DurationMs::from(0));
    latency.begin_attempt();
    let body_bytes = serde_json::to_vec(body)?;
    validate_single_choice(&body_bytes)?;
    let url = join_endpoint_url(config.request.provider.base_url, "/chat/completions");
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
    let raw: ChatCompletionResponse = decode_openai_wire(raw_bytes).map_err(|error| {
        Box::new(UnaryDecodeError {
            error,
            received_usage: None,
        })
    })?;
    let usage = raw.usage.as_ref().map(convert_chat_usage);
    let wire_model = parse_model_id_opt(&raw.model);
    let wire_fp = parse_model_fingerprint(raw.system_fingerprint.as_deref());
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

struct ChatToolCallState {
    id: Option<String>,
    name: Option<String>,
    arguments: String,
    is_custom: bool,
    delta_block_opened: bool,
    emitted: bool,
}

impl ChatToolCallState {
    const fn new() -> Self {
        Self {
            id: None,
            name: None,
            arguments: String::new(),
            is_custom: false,
            delta_block_opened: false,
            emitted: false,
        }
    }
}

struct LegacyFunctionCallState {
    name: Option<String>,
    arguments: String,
}

impl LegacyFunctionCallState {
    const fn new() -> Self {
        Self {
            name: None,
            arguments: String::new(),
        }
    }
}

/// 可被直接拉取流与 Actor 任务复用的 OpenAI Chat Completions SSE 帧解码状态机。
pub(crate) struct OpenAiChatStreamDecoder {
    decode: DecodeContext,
    emit_deltas: bool,
    reasoning_cumulative: bool,
    received_at: Timestamp,
    wire_metadata_emitted: bool,
    response_id: Option<ProviderMessageId>,
    wire_model_id: Option<ModelId>,
    model_fingerprint: Option<ModelFingerprint>,
    open_reasoning: Option<String>,
    last_reasoning: String,
    open_text: Option<String>,
    open_refusal: Option<String>,
    audio_id: Option<String>,
    tool_calls: BTreeMap<usize, ChatToolCallState>,
    legacy_function_call: LegacyFunctionCallState,
    completed_blocks: Vec<ContentBlock>,
    has_tool_use: bool,
    next_block_index: usize,
    usage: Option<Usage>,
    pending_stop_reason: Option<StopReason>,
    terminal_stop_reason: Option<StopReason>,
    saw_finish_reason: bool,
    next_delta_block_index: usize,
    text_block_opened: bool,
    thinking_block_opened: bool,
    refusal_block_opened: bool,
    open_delta_blocks: Vec<ContentBlockBoundary>,
}

impl OpenAiChatStreamDecoder {
    pub(crate) fn new(
        decode: DecodeContext,
        emit_deltas: bool,
        reasoning_cumulative: bool,
        received_at: Timestamp,
    ) -> Self {
        Self {
            decode,
            emit_deltas,
            reasoning_cumulative,
            received_at,
            wire_metadata_emitted: false,
            response_id: None,
            wire_model_id: None,
            model_fingerprint: None,
            open_reasoning: None,
            last_reasoning: String::new(),
            open_text: None,
            open_refusal: None,
            audio_id: None,
            tool_calls: BTreeMap::new(),
            legacy_function_call: LegacyFunctionCallState::new(),
            completed_blocks: Vec::new(),
            has_tool_use: false,
            next_block_index: 0,
            usage: None,
            pending_stop_reason: None,
            terminal_stop_reason: None,
            saw_finish_reason: false,
            next_delta_block_index: 0,
            text_block_opened: false,
            thinking_block_opened: false,
            refusal_block_opened: false,
            open_delta_blocks: Vec::new(),
        }
    }

    #[must_use]
    pub(crate) const fn received_usage(&self) -> Option<Usage> {
        self.usage
    }

    pub(crate) fn push_sse_frame(
        &mut self,
        data: &[u8],
        received_at: Instant,
        latency: &mut LatencyTracker,
        pending: &mut VecDeque<StreamEvent>,
    ) -> Result<FrameStepOutcome, TransportError> {
        let trimmed = data.trim_ascii();
        if trimmed.is_empty() {
            return Ok(FrameStepOutcome {
                meaningful_progress: false,
                finished: false,
            });
        }
        if trimmed == b"[DONE]" {
            self.terminal_stop_reason = self
                .pending_stop_reason
                .take()
                .or(Some(StopReason::EndTurn));
            return Ok(FrameStepOutcome {
                meaningful_progress: true,
                finished: true,
            });
        }
        let chunk: ChatCompletionStreamResponse = decode_openai_wire(trimmed)?;

        if self.response_id.is_none() {
            self.response_id = parse_provider_message_id(&chunk.id);
        }
        if self.wire_model_id.is_none() {
            self.wire_model_id = parse_model_id_opt(&chunk.model);
        }
        if self.model_fingerprint.is_none() {
            self.model_fingerprint = parse_model_fingerprint(chunk.system_fingerprint.as_deref());
        }
        if !self.wire_metadata_emitted
            && (self.wire_model_id.is_some() || self.model_fingerprint.is_some())
        {
            self.wire_metadata_emitted = true;
            pending.push_back(StreamEvent::ModelMetadata(ModelMetadata {
                model_id: self.wire_model_id.clone(),
                model_fingerprint: self.model_fingerprint.clone(),
                context_window: None,
                max_completion_tokens: None,
                models_etag: None,
            }));
        }

        let has_usage = chunk.usage.is_some();
        if let Some(raw_usage) = chunk.usage.as_ref() {
            let converted = convert_chat_usage(raw_usage);
            self.usage = Some(converted);
            if self.emit_deltas {
                pending.push_back(StreamEvent::Delta(DeltaEvent::Usage(converted)));
            }
        }

        if chunk.choices.is_empty() {
            if has_usage && let Some(stop_reason) = self.pending_stop_reason.take() {
                self.terminal_stop_reason = Some(stop_reason);
                return Ok(FrameStepOutcome {
                    meaningful_progress: true,
                    finished: true,
                });
            }
            return Ok(FrameStepOutcome {
                meaningful_progress: has_usage,
                finished: false,
            });
        }

        let mut chunk_finish_reason: Option<StopReason> = None;
        for mut choice in chunk.choices {
            if choice.index != 0 {
                continue;
            }
            let finish_opt = choice.finish_reason.take();
            process_chat_choice(choice, self, received_at, latency, pending);
            if let Some(reason) = finish_opt {
                self.saw_finish_reason = true;
                let mapped = convert_finish_reason(&reason);
                flush_open_reasoning(self, pending);
                flush_open_text(self, pending);
                flush_open_refusal(self, pending);
                if reason != FinishReason::Length {
                    flush_ready_tool_calls(self, None, pending);
                }
                chunk_finish_reason = Some(mapped);
            }
        }

        if let Some(stop_reason) = chunk_finish_reason {
            if has_usage {
                self.terminal_stop_reason = Some(stop_reason);
                return Ok(FrameStepOutcome {
                    meaningful_progress: true,
                    finished: true,
                });
            }
            self.pending_stop_reason = Some(stop_reason);
        }

        Ok(FrameStepOutcome {
            meaningful_progress: true,
            finished: false,
        })
    }

    pub(crate) fn finish_terminal(
        mut self,
        ended_at: Instant,
        latency: &mut LatencyTracker,
        pending: &mut VecDeque<StreamEvent>,
        doom_loop_signals: Vec<DoomLoopSignal>,
    ) -> Result<(), TransportError> {
        let stop_reason = self
            .terminal_stop_reason
            .take()
            .or_else(|| self.pending_stop_reason.take())
            .or(Some(StopReason::EndTurn));
        flush_chat_state(
            self,
            stop_reason,
            true,
            ended_at,
            latency,
            pending,
            doom_loop_signals,
        )
    }

    pub(crate) fn finish_eof(
        mut self,
        frames_delivered: u64,
        ended_at: Instant,
        latency: &mut LatencyTracker,
        pending: &mut VecDeque<StreamEvent>,
        doom_loop_signals: Vec<DoomLoopSignal>,
    ) -> Result<(), TransportError> {
        if !self.saw_finish_reason {
            return Err(incomplete_stream(
                PROVIDER,
                frames_delivered,
                "unexpected EOF before finish_reason or [DONE]",
            ));
        }
        let stop_reason = self
            .pending_stop_reason
            .take()
            .or(Some(StopReason::EndTurn));
        flush_chat_state(
            self,
            stop_reason,
            true,
            ended_at,
            latency,
            pending,
            doom_loop_signals,
        )
    }
}

pin_project! {
    struct OpenAiChatUnifiedStream<S> {
        #[pin]
        inner: Option<SseStream<S>>,
        decoder: Option<OpenAiChatStreamDecoder>,
        latency: LatencyTracker,
        frames_delivered: u64,
        pending: VecDeque<StreamEvent>,
    }
}

impl<S> OpenAiChatUnifiedStream<S> {
    fn new(
        sse: SseStream<S>,
        decode: DecodeContext,
        emit_deltas: bool,
        reasoning_cumulative: bool,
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
            decoder: Some(OpenAiChatStreamDecoder::new(
                decode,
                emit_deltas,
                reasoning_cumulative,
                received_at,
            )),
            latency,
            frames_delivered: 0,
            pending,
        }
    }
}

impl<S> Stream for OpenAiChatUnifiedStream<S>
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
                    match decoder.push_sse_frame(&sse_frame.data, now, this.latency, this.pending) {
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

fn open_delta_block(
    state: &mut OpenAiChatStreamDecoder,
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

fn take_first_non_empty_reasoning(
    reasoning_content: &mut Option<String>,
    reasoning: &mut Option<String>,
    reasoning_text: &mut Option<String>,
) -> Option<String> {
    [reasoning_content, reasoning, reasoning_text]
        .into_iter()
        .find_map(|slot| slot.take().filter(|s| !s.is_empty()))
}

fn emit_content_block(
    state: &mut OpenAiChatStreamDecoder,
    block: ContentBlock,
    pending: &mut VecDeque<StreamEvent>,
) {
    let index = state.next_block_index;
    state.next_block_index = state.next_block_index.saturating_add(1);
    pending.push_back(StreamEvent::ContentBlock(StreamContentBlock {
        index,
        block: block.clone(),
    }));
    state.completed_blocks.push(block);
}

fn flush_open_reasoning(state: &mut OpenAiChatStreamDecoder, pending: &mut VecDeque<StreamEvent>) {
    match state.open_reasoning.take() {
        Some(text) if !text.is_empty() => {
            emit_content_block(
                state,
                ContentBlock::Thinking(Thinking::from_text(text)),
                pending,
            );
        }
        Some(_) | None => {}
    }
}

fn flush_open_text(state: &mut OpenAiChatStreamDecoder, pending: &mut VecDeque<StreamEvent>) {
    match state.open_text.take() {
        Some(text) if !text.is_empty() => {
            emit_content_block(state, ContentBlock::Text(Text::plain(text)), pending);
        }
        Some(_) | None => {}
    }
}

fn flush_open_refusal(state: &mut OpenAiChatStreamDecoder, pending: &mut VecDeque<StreamEvent>) {
    match state.open_refusal.take() {
        Some(refusal) if !refusal.is_empty() => {
            emit_content_block(
                state,
                ContentBlock::Refusal(RefusalContentPart { refusal }),
                pending,
            );
        }
        Some(_) | None => {}
    }
}

fn append_reasoning(
    delta: Cow<'_, str>,
    state: &mut OpenAiChatStreamDecoder,
    received_at: Instant,
    latency: &mut LatencyTracker,
    pending: &mut VecDeque<StreamEvent>,
) -> bool {
    if delta.is_empty() {
        return false;
    }
    record_first_token(received_at, latency, pending);
    if state.emit_deltas && !state.thinking_block_opened {
        state.thinking_block_opened = true;
        let _idx = open_delta_block(state, ContentBlockType::Thinking, pending);
    }
    state
        .open_reasoning
        .get_or_insert_with(String::new)
        .push_str(&delta);
    if state.emit_deltas {
        pending.push_back(StreamEvent::Delta(DeltaEvent::ThinkingDelta(
            delta.into_owned(),
        )));
    }
    true
}

fn flush_ready_tool_calls(
    state: &mut OpenAiChatStreamDecoder,
    max_exclusive: Option<usize>,
    pending: &mut VecDeque<StreamEvent>,
) {
    let mut ready = Vec::new();
    for (&tc_index, entry) in &mut state.tool_calls {
        if entry.emitted {
            continue;
        }
        match max_exclusive {
            Some(limit) if tc_index >= limit => break,
            // 并行工具调用交错发送时，首帧常带空 arguments: "" 或非自定界 custom 自由文本，
            // 流中索引切换禁止提前按空参数发射，保留到 finish_reason 再统一收敛。
            Some(_) if entry.is_custom || entry.arguments.trim().is_empty() => continue,
            Some(_) | None => {}
        }
        let id = match entry.id.as_deref().and_then(parse_tool_call_id_opt) {
            Some(id) => id,
            None => continue,
        };
        let name = match entry.name.as_deref().and_then(parse_tool_name_opt) {
            Some(name) => name,
            None => continue,
        };
        let parsed = if entry.is_custom {
            Ok(parse_custom_tool_input(&entry.arguments))
        } else {
            parse_tool_arguments_object(&entry.arguments, state.usage)
        };
        match parsed {
            Ok(input) => {
                let mut tool_use = ToolUse::new(id, name, input);
                if !entry.arguments.is_empty() {
                    tool_use = tool_use.with_raw_arguments(entry.arguments.as_str());
                }
                entry.emitted = true;
                ready.push(tool_use);
            }
            Err(err) => {
                tracing::trace!(%err, tc_index, "deferring incomplete tool call arguments until terminal flush");
            }
        }
    }
    for tool_use in ready {
        state.has_tool_use = true;
        emit_content_block(state, ContentBlock::ToolUse(tool_use), pending);
    }
}

fn process_chat_choice(
    mut choice: ChatChoiceStream,
    state: &mut OpenAiChatStreamDecoder,
    received_at: Instant,
    latency: &mut LatencyTracker,
    pending: &mut VecDeque<StreamEvent>,
) {
    let emit_deltas = state.emit_deltas;
    let mut content_frame = false;

    if let Some(reasoning_delta) = take_first_non_empty_reasoning(
        &mut choice.delta.reasoning_content,
        &mut choice.delta.reasoning,
        &mut choice.delta.reasoning_text,
    ) {
        if state.reasoning_cumulative {
            let suffix = match reasoning_delta.strip_prefix(state.last_reasoning.as_str()) {
                Some(tail) => tail,
                None => reasoning_delta.as_str(),
            };
            if append_reasoning(Cow::Borrowed(suffix), state, received_at, latency, pending) {
                content_frame = true;
            }
            state.last_reasoning = reasoning_delta;
        } else if append_reasoning(
            Cow::Owned(reasoning_delta),
            state,
            received_at,
            latency,
            pending,
        ) {
            content_frame = true;
        }
    }

    if let Some(text) = choice.delta.content.filter(|s| !s.is_empty()) {
        flush_open_reasoning(state, pending);
        if !content_frame {
            record_first_token(received_at, latency, pending);
            content_frame = true;
        }
        if emit_deltas && !state.text_block_opened {
            state.text_block_opened = true;
            let _idx = open_delta_block(state, ContentBlockType::Text, pending);
        }
        state
            .open_text
            .get_or_insert_with(String::new)
            .push_str(&text);
        if emit_deltas {
            pending.push_back(StreamEvent::Delta(DeltaEvent::TextDelta(text)));
        }
    }

    if let Some(refusal) = choice.delta.refusal.filter(|s| !s.is_empty()) {
        flush_open_reasoning(state, pending);
        flush_open_text(state, pending);
        if !content_frame {
            record_first_token(received_at, latency, pending);
            content_frame = true;
        }
        if emit_deltas && !state.refusal_block_opened {
            state.refusal_block_opened = true;
            let _idx = open_delta_block(state, ContentBlockType::Refusal, pending);
        }
        state
            .open_refusal
            .get_or_insert_with(String::new)
            .push_str(&refusal);
        if emit_deltas {
            pending.push_back(StreamEvent::Delta(DeltaEvent::RefusalDelta(refusal)));
        }
    }

    if emit_deltas && let Some(annotations) = choice.delta.annotations {
        for ann in annotations {
            if let Some(converted) = convert_chat_annotation(ann) {
                pending.push_back(StreamEvent::Delta(DeltaEvent::AnnotationDelta(converted)))
            }
        }
    }

    if let Some(audio) = choice.delta.audio
        && let Some(id) = audio.id.filter(|s| !s.is_empty())
    {
        state.audio_id = Some(id)
    }

    if let Some(tool_calls) = choice.delta.tool_calls {
        flush_open_reasoning(state, pending);
        flush_open_text(state, pending);
        flush_open_refusal(state, pending);
        for tc in tool_calls {
            let tc_index = tc.index as usize;
            flush_ready_tool_calls(state, Some(tc_index), pending);

            let is_custom = tc.custom.is_some() || matches!(tc.r#type, Some(ToolCallType::Custom));
            let (raw_name, raw_args) = match tc.function {
                Some(func) => (func.name, func.arguments),
                None => match tc.custom {
                    Some(custom) => (custom.name, custom.input),
                    None => (None, None),
                },
            };

            let open_identity = {
                let entry = state
                    .tool_calls
                    .entry(tc_index)
                    .or_insert_with(ChatToolCallState::new);
                entry.is_custom |= is_custom;
                if let Some(id) = tc.id.filter(|s| !s.is_empty()) {
                    match entry.id.as_deref() {
                        None => entry.id = Some(id),
                        Some(existing) if existing != id => {
                            tracing::debug!(
                                tc_index,
                                existing,
                                incoming = %id,
                                "ignoring conflicting repeated tool_call id on subsequent delta"
                            );
                        }
                        Some(_) => {}
                    }
                }
                if let Some(name) = raw_name.filter(|s| !s.is_empty()) {
                    merge_tool_name(&mut entry.name, name);
                }
                if emit_deltas && !entry.delta_block_opened {
                    entry.delta_block_opened = true;
                    Some(ToolUseIdentity {
                        id: entry.id.clone(),
                        name: entry.name.clone(),
                    })
                } else {
                    None
                }
            };

            if let Some(identity) = open_identity {
                let _idx = open_delta_block(state, ContentBlockType::ToolUse(identity), pending);
            }

            match raw_args {
                Some(args) if !args.is_empty() => {
                    if !content_frame {
                        record_first_token(received_at, latency, pending);
                        content_frame = true;
                    }
                    let (call_id, call_name) = match state.tool_calls.get_mut(&tc_index) {
                        Some(entry) => {
                            entry.arguments.push_str(&args);
                            if emit_deltas {
                                (entry.id.clone(), entry.name.clone())
                            } else {
                                (None, None)
                            }
                        }
                        None => (None, None),
                    };
                    if emit_deltas {
                        pending.push_back(StreamEvent::Delta(DeltaEvent::ToolInputJsonDelta(
                            ToolInputJsonDelta {
                                index: tc_index,
                                call_id,
                                name: call_name,
                                delta: args,
                            },
                        )));
                    }
                }
                Some(_) | None => {}
            }
        }
    }

    if let Some(func) = choice.delta.function_call {
        flush_open_reasoning(state, pending);
        flush_open_text(state, pending);
        flush_open_refusal(state, pending);
        if let Some(name) = func.name.filter(|s| !s.is_empty()) {
            merge_tool_name(&mut state.legacy_function_call.name, name);
        }
        match func.arguments {
            Some(args) if !args.is_empty() => {
                if !content_frame {
                    record_first_token(received_at, latency, pending);
                    content_frame = true;
                }
                state.legacy_function_call.arguments.push_str(&args);
            }
            Some(_) | None => {}
        }
    }
    let _ = content_frame;
}

fn flush_chat_state(
    mut state: OpenAiChatStreamDecoder,
    stop_reason: Option<StopReason>,
    complete: bool,
    ended_at: Instant,
    latency: &mut LatencyTracker,
    pending: &mut VecDeque<StreamEvent>,
    doom_loop_signals: Vec<DoomLoopSignal>,
) -> Result<(), TransportError> {
    flush_open_reasoning(&mut state, pending);
    flush_open_text(&mut state, pending);
    flush_open_refusal(&mut state, pending);

    let truncated_by_length = stop_reason == Some(StopReason::MaxTokens);
    let mut pending_tools = Vec::new();
    for (tc_index, entry) in state.tool_calls {
        if entry.emitted {
            continue;
        }
        let raw_id = match entry.id.as_deref() {
            Some(id) => id,
            None if truncated_by_length => {
                tracing::debug!(
                    tc_index,
                    "dropping truncated tool call missing id on MaxTokens"
                );
                continue;
            }
            None => {
                return Err(protocol_error(
                    PROVIDER,
                    format!("tool call at index {tc_index} missing id"),
                ));
            }
        };
        let raw_name = match entry.name.as_deref() {
            Some(name) => name,
            None if truncated_by_length => {
                tracing::debug!(
                    tc_index,
                    "dropping truncated tool call missing name on MaxTokens"
                );
                continue;
            }
            None => {
                return Err(protocol_error(
                    PROVIDER,
                    format!("tool call at index {tc_index} missing name"),
                ));
            }
        };
        let id = parse_tool_call_id(raw_id, PROVIDER, "tool_calls[].id")?;
        let name = parse_tool_name(raw_name, PROVIDER, "tool_calls[].function.name")?;
        let input = if entry.is_custom {
            parse_custom_tool_input(&entry.arguments)
        } else {
            match parse_tool_arguments_object(&entry.arguments, state.usage) {
                Ok(input) => input,
                Err(err) if truncated_by_length => {
                    tracing::debug!(%err, tc_index, "dropping truncated tool call arguments on MaxTokens");
                    continue;
                }
                Err(err) => return Err(err),
            }
        };
        let mut tu = ToolUse::new(id, name, input);
        if !entry.arguments.is_empty() {
            tu = tu.with_raw_arguments(entry.arguments);
        }
        pending_tools.push(tu);
    }
    state.tool_calls = BTreeMap::new();
    for tu in pending_tools {
        state.has_tool_use = true;
        emit_content_block(&mut state, ContentBlock::ToolUse(tu), pending);
    }

    if let Some(raw_name) = state.legacy_function_call.name.take() {
        let id = parse_tool_call_id(LEGACY_FUNCTION_CALL_ID, PROVIDER, "function_call.id")?;
        let name = parse_tool_name(&raw_name, PROVIDER, "function_call.name")?;
        match parse_tool_arguments_object(&state.legacy_function_call.arguments, state.usage) {
            Ok(input) => {
                let mut tu = ToolUse::new(id, name, input);
                if !state.legacy_function_call.arguments.is_empty() {
                    tu = tu.with_raw_arguments(state.legacy_function_call.arguments.as_str());
                }
                state.has_tool_use = true;
                emit_content_block(&mut state, ContentBlock::ToolUse(tu), pending);
            }
            Err(err) if truncated_by_length => {
                tracing::debug!(%err, "dropping truncated legacy function_call on MaxTokens");
            }
            Err(err) => return Err(err),
        }
    }

    let has_refusal = state
        .completed_blocks
        .iter()
        .any(|block| matches!(block, ContentBlock::Refusal(_)));
    let final_stop_reason = normalize_stop_reason(stop_reason, state.has_tool_use, has_refusal);

    if state.emit_deltas {
        for boundary in state.open_delta_blocks {
            pending.push_back(StreamEvent::Delta(DeltaEvent::ContentBlockEnd(boundary)));
        }
        if let Some(reason) = final_stop_reason {
            pending.push_back(StreamEvent::Delta(DeltaEvent::Stop(reason)))
        }
    }

    let model_id = match state.wire_model_id {
        Some(id) => id,
        None => state.decode.model_id,
    };

    let mut messages = Vec::new();
    if !state.completed_blocks.is_empty() || final_stop_reason.is_some() {
        let mut assistant = AssistantItem::new(
            ResponseId::now_v7(),
            state.received_at,
            model_id,
            state.decode.reasoning_effort,
            state.completed_blocks,
        );
        if let Some(id) = state.response_id.as_ref() {
            assistant = assistant.with_provider_id(id.clone())
        }
        if let Some(fp) = state.model_fingerprint {
            assistant = assistant.with_model_fingerprint(fp)
        }
        if let Some(id) = state.audio_id {
            assistant = assistant.with_audio(AssistantAudioRef { id })
        }
        messages.push(assistant);
    }

    latency.finish_span_without_content(TtftOutcome::EndOfStream);
    pending.push_back(StreamEvent::Message(CompletedMessage {
        id: state.response_id,
        messages,
        complete: complete && final_stop_reason.is_some(),
        stop_reason: final_stop_reason,
        stop_sequence: None,
        usage: state.usage,
    }));
    pending.push_back(StreamEvent::StreamEnded(StreamEnded {
        ended_at: now_timestamp(),
        metrics: Box::new(latency.finish(ended_at)),
        doom_loop_signals,
    }));
    Ok(())
}

fn raw_response_to_completed(
    raw: ChatCompletionResponse,
    decode: &DecodeContext,
    received_at: Timestamp,
) -> Result<CompletedMessage, TransportError> {
    let usage = raw.usage.as_ref().map(convert_chat_usage);
    let provider_id = parse_provider_message_id(&raw.id);
    let model_id = parse_model_id_or(Some(raw.model.as_str()), &decode.model_id);
    let model_fingerprint = parse_model_fingerprint(raw.system_fingerprint.as_deref());

    let mut choice = match raw.choices.into_iter().find(|c| c.index == 0) {
        Some(choice) => choice,
        None => {
            return Err(protocol_error(
                PROVIDER,
                "ChatCompletionResponse missing choice index 0",
            ));
        }
    };

    let mut content = Vec::new();
    let mut has_tool_use = false;

    if let Some(reasoning) = take_first_non_empty_reasoning(
        &mut choice.message.reasoning_content,
        &mut choice.message.reasoning,
        &mut choice.message.reasoning_text,
    ) {
        content.push(ContentBlock::Thinking(Thinking::from_text(reasoning)))
    }

    if let Some(text) = choice.message.content.filter(|s| !s.is_empty()) {
        content.push(ContentBlock::Text(Text::plain(text)))
    }

    if let Some(refusal) = choice.message.refusal.filter(|s| !s.is_empty()) {
        content.push(ContentBlock::Refusal(RefusalContentPart { refusal }))
    }

    match choice.message.tool_calls {
        Some(calls) => {
            for call in calls {
                match call {
                    ChatCompletionMessageToolCall::Function(func_call) => {
                        let id = parse_tool_call_id(&func_call.id, PROVIDER, "tool_calls[].id")?;
                        let name = parse_tool_name(
                            &func_call.function.name,
                            PROVIDER,
                            "tool_calls[].function.name",
                        )?;
                        let input =
                            parse_tool_arguments_object(&func_call.function.arguments, usage)?;
                        let mut tu = ToolUse::new(id, name, input);
                        if !func_call.function.arguments.is_empty() {
                            tu = tu.with_raw_arguments(func_call.function.arguments);
                        }
                        has_tool_use = true;
                        content.push(ContentBlock::ToolUse(tu));
                    }
                    ChatCompletionMessageToolCall::Custom(custom_call) => {
                        let id = parse_tool_call_id(&custom_call.id, PROVIDER, "tool_calls[].id")?;
                        let name = parse_tool_name(
                            &custom_call.custom.name,
                            PROVIDER,
                            "tool_calls[].custom.name",
                        )?;
                        let input = parse_custom_tool_input(&custom_call.custom.input);
                        let mut tu = ToolUse::new(id, name, input);
                        if !custom_call.custom.input.is_empty() {
                            tu = tu.with_raw_arguments(custom_call.custom.input);
                        }
                        has_tool_use = true;
                        content.push(ContentBlock::ToolUse(tu));
                    }
                    ChatCompletionMessageToolCall::Unknown => {}
                }
            }
        }
        None => {
            if let Some(fc) = choice.message.function_call {
                let id = parse_tool_call_id(LEGACY_FUNCTION_CALL_ID, PROVIDER, "function_call.id")?;
                let name = parse_tool_name(&fc.name, PROVIDER, "function_call.name")?;
                let input = parse_tool_arguments_object(&fc.arguments, usage)?;
                let mut tu = ToolUse::new(id, name, input);
                if !fc.arguments.is_empty() {
                    tu = tu.with_raw_arguments(fc.arguments);
                }
                has_tool_use = true;
                content.push(ContentBlock::ToolUse(tu));
            }
        }
    }

    let raw_stop = choice.finish_reason.as_ref().map(convert_finish_reason);
    let has_refusal = content
        .iter()
        .any(|block| matches!(block, ContentBlock::Refusal(_)));
    let stop_reason = normalize_stop_reason(raw_stop, has_tool_use, has_refusal);

    let mut assistant = AssistantItem::new(
        ResponseId::now_v7(),
        received_at,
        model_id,
        decode.reasoning_effort,
        content,
    );
    if let Some(id) = provider_id.as_ref() {
        assistant = assistant.with_provider_id(id.clone())
    }
    if let Some(fp) = model_fingerprint {
        assistant = assistant.with_model_fingerprint(fp)
    }
    match choice.message.audio {
        Some(audio) if !audio.id.is_empty() => {
            assistant = assistant.with_audio(AssistantAudioRef { id: audio.id });
        }
        Some(_) | None => {}
    }

    Ok(CompletedMessage {
        id: provider_id,
        messages: vec![assistant],
        complete: stop_reason.is_some(),
        stop_reason,
        stop_sequence: None,
        usage,
    })
}

fn normalize_stop_reason(
    stop_reason: Option<StopReason>,
    has_tool_use: bool,
    has_refusal: bool,
) -> Option<StopReason> {
    match stop_reason {
        Some(StopReason::EndTurn) if has_tool_use => Some(StopReason::ToolUse),
        Some(StopReason::EndTurn) if has_refusal => Some(StopReason::Refusal),
        Some(
            StopReason::EndTurn
            | StopReason::MaxTokens
            | StopReason::ToolUse
            | StopReason::PauseTurn
            | StopReason::Refusal
            | StopReason::ContentFilter,
        )
        | None => stop_reason,
    }
}

fn convert_chat_usage(u: &CompletionUsage) -> Usage {
    let reasoning_tokens = match u.completion_tokens_details.as_ref() {
        Some(details) => details.reasoning_tokens.unwrap_or_default(),
        None => 0,
    };
    Usage {
        prompt_tokens: u.prompt_tokens,
        completion_tokens: u.completion_tokens,
        total_tokens: u.total_tokens,
        reasoning_tokens,
        cached_prompt_tokens: u.cache_read_tokens(),
        cache_creation_prompt_tokens: u.cache_write_tokens(),
        server_tool_calls: 0,
    }
}

fn convert_finish_reason(reason: &FinishReason) -> StopReason {
    match reason {
        FinishReason::Stop => StopReason::EndTurn,
        FinishReason::Length => StopReason::MaxTokens,
        FinishReason::ToolCalls | FinishReason::FunctionCall => StopReason::ToolUse,
        FinishReason::ContentFilter => StopReason::ContentFilter,
        FinishReason::Unknown(raw) => {
            tracing::warn!(
                provider = PROVIDER,
                finish_reason = %raw,
                "unknown OpenAI Chat finish_reason mapped to EndTurn"
            );
            StopReason::EndTurn
        }
    }
}

fn convert_chat_annotation(annotation: ChatCompletionAnnotation) -> Option<Annotation> {
    match annotation {
        ChatCompletionAnnotation::UrlCitation(wrapper) => {
            let cit = wrapper.url_citation;
            Some(Annotation::UrlCitation(UrlCitation {
                url: cit.url,
                title: if cit.title.is_empty() {
                    None
                } else {
                    Some(cit.title)
                },
                start_index: Some(cit.start_index),
                end_index: Some(cit.end_index),
                cited_text: None,
            }))
        }
        ChatCompletionAnnotation::Unknown => None,
    }
}
