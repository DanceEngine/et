//! OpenAI Chat Completions 流式与整包解码状态机。

use std::collections::BTreeMap;
use std::mem;
use std::sync::Arc;

use aelita_protocol::openai::completions::types::{
    ChatCompletionMessageToolCall, ChatCompletionResponse, ChatCompletionStreamResponse,
    CompletionUsage, FinishReason,
};
use aelita_types::basic_types::{ContentBlock, Text, Thinking, ToolInput, ToolUse};
use aelita_types::context::{AssistantItem, ConversationItem, ReasoningItem};
use aelita_types::id::{ResponseId, Timestamp};
use aelita_types::openai::completions::{AudioReference, RefusalContent};
use serde::Deserialize;
use serde_json::Value;

use crate::error::TransportError;
use crate::event::{MalformedToolCall, SamplerEvent, SamplingChannel, StopReason, Usage};
use crate::request::ProtocolDecodeContext;
use crate::stream::metadata::{
    contains_bytes, decode_openai_response, parse_model_fingerprint, parse_model_id,
    parse_provider_message_id, parse_tool_call_id, parse_tool_name, probe_openai_in_stream_error,
    reported_cost_ticks, trim_ascii_bytes,
};
use crate::stream::{CompletedParts, StreamStep, StreamTerminal, TerminalStep, UnaryDecodeFailure};
use crate::types::RequestId;

const LEGACY_FUNCTION_CALL_ID: &str = "function_call_0";

fn take_first_non_empty(
    first: Option<String>,
    second: Option<String>,
    third: Option<String>,
) -> Option<String> {
    first
        .filter(|s| !s.is_empty())
        .or_else(|| second.filter(|s| !s.is_empty()))
        .or_else(|| third.filter(|s| !s.is_empty()))
}

#[derive(Default)]
struct AccumulatedToolCall {
    id: String,
    name: String,
    arguments: String,
    /// 流式单遍解析后已发射的强类型调用（终态直接移出，零重复解析）。
    emitted_call: Option<ToolUse>,
}

fn parse_tool_arguments_object(raw: &str) -> Result<ToolInput, Arc<str>> {
    match serde_json::from_str::<Value>(raw) {
        Ok(val) if val.is_object() => Ok(ToolInput::new(val)),
        Ok(_) => Err(Arc::from("tool arguments JSON must be an object")),
        Err(err) => Err(Arc::from(err.to_string())),
    }
}

#[derive(Default)]
struct AccumulatedAudio {
    id: Option<String>,
    expires_at: Option<u64>,
    transcript: String,
}

impl AccumulatedAudio {
    fn into_reference(self) -> Option<AudioReference> {
        let id = self.id.filter(|s| !s.is_empty())?;
        Some(AudioReference {
            id: Arc::<str>::from(id),
            expires_at: self.expires_at,
            transcript: (!self.transcript.is_empty()).then(|| Arc::<str>::from(self.transcript)),
        })
    }
}

#[derive(Deserialize)]
struct ChatUsageExtrasEnvelope {
    #[serde(default)]
    usage: Option<ChatUsageExtras>,
}

#[derive(Default, Deserialize)]
struct ChatUsageExtras {
    #[serde(default)]
    cost_in_usd_ticks: Option<i64>,
    #[serde(default)]
    num_sources_used: Option<u64>,
}

fn probe_chat_usage_extras(raw: &[u8]) -> ChatUsageExtras {
    if !contains_bytes(raw, b"cost_in_usd_ticks") && !contains_bytes(raw, b"num_sources_used") {
        return ChatUsageExtras::default();
    }
    serde_json::from_slice::<ChatUsageExtrasEnvelope>(raw)
        .ok()
        .and_then(|env| env.usage)
        .unwrap_or_default()
}

/// 将 Chat Completions 原始用量转换为跨协议归一化 [`Usage`]。
#[must_use]
pub(crate) fn chat_usage_to_usage(usage: &CompletionUsage, server_tool_calls: u64) -> Usage {
    let reasoning = usage
        .completion_tokens_details
        .as_ref()
        .and_then(|details| details.reasoning_tokens)
        .unwrap_or(0);
    Usage {
        prompt_tokens: usage.prompt_tokens,
        completion_tokens: usage.completion_tokens,
        total_tokens: usage.total_tokens,
        reasoning_tokens: reasoning,
        cached_prompt_tokens: usage.cache_read_tokens(),
        cache_creation_prompt_tokens: usage.cache_write_tokens(),
        server_tool_calls,
    }
}

fn map_stop_reason(
    finish_reason: Option<&FinishReason>,
    has_tool_calls: bool,
    has_refusal_only: bool,
) -> Option<StopReason> {
    // 输出长度截断优先级高于 `has_tool_calls`，防止工具参数半截截断时丢失 `MaxTokens` 终态。
    if matches!(finish_reason, Some(FinishReason::Length)) {
        return Some(StopReason::MaxTokens);
    }
    if has_tool_calls {
        return Some(StopReason::ToolUse);
    }
    if has_refusal_only {
        return Some(StopReason::Refusal);
    }
    match finish_reason {
        Some(FinishReason::ToolCalls | FinishReason::FunctionCall) => Some(StopReason::ToolUse),
        Some(FinishReason::Stop | FinishReason::Unknown(_)) | None => Some(StopReason::EndTurn),
        Some(FinishReason::Length) => Some(StopReason::MaxTokens),
        Some(FinishReason::ContentFilter) => Some(StopReason::ContentFilter),
    }
}

/// 单请求独占的 OpenAI Chat Completions 流式解码状态机。
pub(crate) struct ChatCompletionsDecoder {
    request_id: RequestId,
    ctx: ProtocolDecodeContext,
    response_id: ResponseId,
    received_at: Timestamp,
    response_started_emitted: bool,
    first_token_emitted: bool,
    flushed_reasoning: Option<Arc<str>>,
    chunk_index: u64,
    message_chunks_emitted: u64,
    frames_seen: u64,
    content: String,
    reasoning: String,
    refusal: String,
    audio: AccumulatedAudio,
    tool_calls: BTreeMap<u32, AccumulatedToolCall>,
    finish_reason: Option<FinishReason>,
    usage: Option<Usage>,
    cost_usd_ticks: Option<u64>,
    model: Option<String>,
    model_fingerprint: Option<String>,
    message_id: Option<String>,
}

impl ChatCompletionsDecoder {
    pub(crate) fn new(
        request_id: RequestId,
        ctx: ProtocolDecodeContext,
        received_at: Timestamp,
    ) -> Self {
        Self {
            request_id,
            ctx,
            response_id: ResponseId::now_v7(),
            received_at,
            response_started_emitted: false,
            first_token_emitted: false,
            flushed_reasoning: None,
            chunk_index: 0,
            message_chunks_emitted: 0,
            frames_seen: 0,
            content: String::new(),
            reasoning: String::new(),
            refusal: String::new(),
            audio: AccumulatedAudio::default(),
            tool_calls: BTreeMap::new(),
            finish_reason: None,
            usage: None,
            cost_usd_ticks: None,
            model: None,
            model_fingerprint: None,
            message_id: None,
        }
    }

    pub(crate) fn received_usage(&self) -> Option<Usage> {
        self.usage
    }

    fn flush_reasoning_completed(&mut self, events: &mut Vec<SamplerEvent>) {
        if self.flushed_reasoning.is_none() && !self.reasoning.is_empty() {
            let arc = Arc::<str>::from(mem::take(&mut self.reasoning));
            self.flushed_reasoning = Some(Arc::clone(&arc));
            events.push(SamplerEvent::ReasoningCompleted {
                request_id: self.request_id,
                reasoning: ReasoningItem::from_text(arc),
            });
        }
    }

    fn flush_completed_tool_calls(
        &mut self,
        max_exclusive_index: Option<u32>,
        events: &mut Vec<SamplerEvent>,
    ) {
        for (&tool_index, tc) in &mut self.tool_calls {
            if tc.emitted_call.is_some() {
                continue;
            }
            if let Some(limit) = max_exclusive_index
                && tool_index >= limit
            {
                break;
            }
            if let (Some(id), Some(name)) =
                (parse_tool_call_id(&tc.id), parse_tool_name(&tc.name))
                && let Ok(input) = parse_tool_arguments_object(&tc.arguments)
            {
                let tool_use =
                    ToolUse::new(id, name, input).with_raw_arguments(tc.arguments.as_str());
                events.push(SamplerEvent::ToolCallCompleted {
                    request_id: self.request_id,
                    tool_index,
                    tool_use: tool_use.clone(),
                });
                tc.emitted_call = Some(tool_use);
            }
        }
    }

    pub(crate) fn push_sse_frame(
        mut self: Box<Self>,
        event_name: Option<&str>,
        data: &[u8],
    ) -> StreamStep<Box<Self>> {
        let trimmed = trim_ascii_bytes(data);
        if trimmed.is_empty() {
            return StreamStep::idle(self);
        }
        if event_name == Some("error") {
            let err = probe_openai_in_stream_error(trimmed).unwrap_or_else(|| {
                TransportError::StreamError {
                    error_type: "error".to_owned(),
                    message: String::from_utf8_lossy(trimmed).into_owned(),
                    code: None,
                    retryable: false,
                }
            });
            return StreamStep::failed(err, self.usage);
        }
        if trimmed == b"[DONE]" {
            let received_usage = self.usage;
            let (events, terminal) = self.finalize_on_end();
            return StreamStep::terminal(events, terminal, received_usage);
        }

        let chunk: ChatCompletionStreamResponse =
            match decode_openai_response(trimmed, "ChatCompletionStreamResponse") {
                Ok(chunk) => chunk,
                Err(err) => return StreamStep::failed(err, self.usage),
            };

        self.frames_seen = self.frames_seen.saturating_add(1);
        let mut events = Vec::new();
        let mut meaningful_progress = false;
        let mut content_frame = false;

        if !chunk.id.is_empty() {
            self.message_id = Some(chunk.id);
        }
        if !chunk.model.is_empty() {
            self.model = Some(chunk.model);
        }
        if let Some(fingerprint) = chunk.system_fingerprint.filter(|s| !s.is_empty()) {
            self.model_fingerprint = Some(fingerprint);
        }

        if !self.response_started_emitted && (self.message_id.is_some() || self.model.is_some()) {
            self.response_started_emitted = true;
            let model = match self.model.as_deref() {
                Some(raw) => parse_model_id(raw, &self.ctx.model_id),
                None => self.ctx.model_id.clone(),
            };
            let message_id = self
                .message_id
                .as_deref()
                .and_then(parse_provider_message_id);
            events.push(SamplerEvent::ResponseStarted {
                request_id: self.request_id,
                message_id,
                model,
                input_tokens: 0,
                cache_read_input_tokens: 0,
                cache_creation_input_tokens: 0,
            });
        }

        for choice in chunk.choices.into_iter().filter(|choice| choice.index == 0) {
            let delta = choice.delta;
            if let Some(reasoning_text) = take_first_non_empty(
                delta.reasoning_content,
                delta.reasoning,
                delta.reasoning_text,
            ) {
                meaningful_progress = true;
                content_frame = true;
                if !self.first_token_emitted {
                    self.first_token_emitted = true;
                    events.push(SamplerEvent::FirstToken {
                        request_id: self.request_id,
                    });
                }
                self.chunk_index = self.chunk_index.saturating_add(1);
                self.reasoning.push_str(&reasoning_text);
                events.push(SamplerEvent::ChannelToken {
                    request_id: self.request_id,
                    channel: SamplingChannel::Reasoning,
                    text: reasoning_text,
                    chunk_index: self.chunk_index,
                });
            }

            let content_opt = delta.content.filter(|s| !s.is_empty());
            let refusal_opt = delta.refusal.filter(|s| !s.is_empty());
            let has_non_reasoning_output = content_opt.is_some()
                || refusal_opt.is_some()
                || delta.tool_calls.as_ref().is_some_and(|v| !v.is_empty())
                || delta.function_call.is_some()
                || choice.finish_reason.is_some();
            if has_non_reasoning_output {
                self.flush_reasoning_completed(&mut events);
            }

            if let Some(text) = content_opt {
                meaningful_progress = true;
                content_frame = true;
                if !self.first_token_emitted {
                    self.first_token_emitted = true;
                    events.push(SamplerEvent::FirstToken {
                        request_id: self.request_id,
                    });
                }
                self.chunk_index = self.chunk_index.saturating_add(1);
                self.message_chunks_emitted = self.message_chunks_emitted.saturating_add(1);
                self.content.push_str(&text);
                events.push(SamplerEvent::ChannelToken {
                    request_id: self.request_id,
                    channel: SamplingChannel::Text,
                    text,
                    chunk_index: self.chunk_index,
                });
            }

            if let Some(refusal_text) = refusal_opt {
                meaningful_progress = true;
                self.refusal.push_str(&refusal_text);
            }

            if let Some(audio_delta) = delta.audio {
                meaningful_progress = true;
                if let Some(id) = audio_delta.id.filter(|s| !s.is_empty()) {
                    self.audio.id = Some(id);
                }
                if audio_delta.expires_at.is_some() {
                    self.audio.expires_at = audio_delta.expires_at;
                }
                if let Some(transcript) =
                    audio_delta.transcript.as_deref().filter(|s| !s.is_empty())
                {
                    self.audio.transcript.push_str(transcript);
                }
            }

            if let Some(tool_calls) = delta.tool_calls {
                for tc_delta in tool_calls {
                    meaningful_progress = true;
                    content_frame = true;
                    if !self.first_token_emitted {
                        self.first_token_emitted = true;
                        events.push(SamplerEvent::FirstToken {
                            request_id: self.request_id,
                        });
                    }
                    self.flush_completed_tool_calls(Some(tc_delta.index), &mut events);

                    let entry = self.tool_calls.entry(tc_delta.index).or_default();
                    let mut parsed_id = None;
                    if let Some(ref raw_id) = tc_delta.id
                        && !raw_id.is_empty()
                    {
                        entry.id.clone_from(raw_id);
                        parsed_id = parse_tool_call_id(raw_id);
                    }

                    let (parsed_name, args_delta) = if let Some(func) = tc_delta.function {
                        let mut name_out = None;
                        if let Some(ref raw_name) = func.name
                            && !raw_name.is_empty()
                        {
                            entry.name.clone_from(raw_name);
                            name_out = parse_tool_name(raw_name);
                        }
                        if let Some(ref raw_args) = func.arguments
                            && !raw_args.is_empty()
                        {
                            entry.arguments.push_str(raw_args);
                        }
                        (name_out, func.arguments)
                    } else if let Some(custom) = tc_delta.custom {
                        let mut name_out = None;
                        if let Some(ref raw_name) = custom.name
                            && !raw_name.is_empty()
                        {
                            entry.name.clone_from(raw_name);
                            name_out = parse_tool_name(raw_name);
                        }
                        if let Some(ref raw_input) = custom.input
                            && !raw_input.is_empty()
                        {
                            entry.arguments.push_str(raw_input);
                        }
                        (name_out, custom.input)
                    } else {
                        (None, None)
                    };

                    events.push(SamplerEvent::ToolCallDelta {
                        request_id: self.request_id,
                        tool_index: tc_delta.index,
                        id: parsed_id,
                        name: parsed_name,
                        arguments_delta: args_delta,
                    });
                }
            } else if let Some(func) = delta.function_call {
                meaningful_progress = true;
                content_frame = true;
                if !self.first_token_emitted {
                    self.first_token_emitted = true;
                    events.push(SamplerEvent::FirstToken {
                        request_id: self.request_id,
                    });
                }

                let entry = self.tool_calls.entry(0).or_default();
                let mut parsed_id = None;
                if entry.id.is_empty() {
                    LEGACY_FUNCTION_CALL_ID.clone_into(&mut entry.id);
                    parsed_id = parse_tool_call_id(LEGACY_FUNCTION_CALL_ID);
                }
                let mut parsed_name = None;
                if let Some(ref raw_name) = func.name
                    && !raw_name.is_empty()
                {
                    entry.name.clone_from(raw_name);
                    parsed_name = parse_tool_name(raw_name);
                }
                if let Some(ref raw_args) = func.arguments
                    && !raw_args.is_empty()
                {
                    entry.arguments.push_str(raw_args);
                }
                events.push(SamplerEvent::ToolCallDelta {
                    request_id: self.request_id,
                    tool_index: 0,
                    id: parsed_id,
                    name: parsed_name,
                    arguments_delta: func.arguments,
                });
            }

            if let Some(reason) = choice.finish_reason {
                meaningful_progress = true;
                if reason != FinishReason::Length {
                    self.flush_completed_tool_calls(None, &mut events);
                }
                self.finish_reason = Some(reason);
            }
        }

        if let Some(raw_usage) = chunk.usage {
            meaningful_progress = true;
            if self.finish_reason.is_some() {
                self.flush_reasoning_completed(&mut events);
            }
            let extras = probe_chat_usage_extras(trimmed);
            self.cost_usd_ticks =
                reported_cost_ticks(extras.cost_in_usd_ticks).or(self.cost_usd_ticks);
            let normalized = chat_usage_to_usage(&raw_usage, extras.num_sources_used.unwrap_or(0));
            self.usage = Some(normalized);
            events.push(SamplerEvent::UsageReported {
                request_id: self.request_id,
                usage: normalized,
            });
        }

        StreamStep::progress(self, events, meaningful_progress, content_frame)
    }

    pub(crate) fn finish_eof(self: Box<Self>) -> TerminalStep {
        let received_usage = self.usage;
        let (events, terminal) = self.finalize_on_end();
        TerminalStep {
            events,
            terminal,
            received_usage,
        }
    }

    fn finalize_on_end(self) -> (Vec<SamplerEvent>, StreamTerminal) {
        if self.finish_reason.is_none() {
            return (
                Vec::new(),
                StreamTerminal::Failed {
                    error: TransportError::IncompleteStream {
                        frames_delivered: self.frames_seen,
                        detail: "Chat Completions stream ended before finish_reason".to_owned(),
                    },
                    received_usage: self.usage,
                },
            );
        }

        let mut pre_terminal_events = Vec::new();
        let emit_remaining_tools = self.finish_reason != Some(FinishReason::Length);
        let mut assembled_calls = Vec::with_capacity(self.tool_calls.len());
        let mut malformed_tool_calls = Vec::new();
        for (idx, tc) in self.tool_calls {
            if let Some(tool_use) = tc.emitted_call {
                assembled_calls.push(tool_use);
                continue;
            }
            let Some(id) = parse_tool_call_id(&tc.id) else {
                return (
                    Vec::new(),
                    StreamTerminal::Failed {
                        error: TransportError::ProtocolDecode {
                            detail: format!(
                                "Chat Completions tool call at index {idx} missing non-empty id"
                            ),
                        },
                        received_usage: self.usage,
                    },
                );
            };
            let Some(name) = parse_tool_name(&tc.name) else {
                return (
                    Vec::new(),
                    StreamTerminal::Failed {
                        error: TransportError::ProtocolDecode {
                            detail: format!(
                                "Chat Completions tool call at index {idx} missing non-empty name"
                            ),
                        },
                        received_usage: self.usage,
                    },
                );
            };
            match parse_tool_arguments_object(&tc.arguments) {
                Ok(input) => {
                    let mut tool_use = ToolUse::new(id, name, input);
                    if !tc.arguments.is_empty() {
                        tool_use = tool_use.with_raw_arguments(tc.arguments);
                    }
                    if emit_remaining_tools {
                        pre_terminal_events.push(SamplerEvent::ToolCallCompleted {
                            request_id: self.request_id,
                            tool_index: idx,
                            tool_use: tool_use.clone(),
                        });
                    }
                    assembled_calls.push(tool_use);
                }
                Err(detail) => {
                    malformed_tool_calls.push(MalformedToolCall {
                        tool_call_id: id,
                        tool_name: name,
                        detail,
                    });
                }
            }
        }

        let mut blocks = Vec::new();
        match (self.flushed_reasoning, self.reasoning.is_empty()) {
            (Some(arc), true) => {
                blocks.push(ContentBlock::Thinking(Thinking::from_text(arc)));
            }
            (Some(arc), false) => {
                let mut combined = String::with_capacity(arc.len() + self.reasoning.len());
                combined.push_str(&arc);
                combined.push_str(&self.reasoning);
                blocks.push(ContentBlock::Thinking(Thinking::from_text(combined)));
            }
            (None, false) => {
                let reasoning_arc = Arc::<str>::from(self.reasoning);
                pre_terminal_events.push(SamplerEvent::ReasoningCompleted {
                    request_id: self.request_id,
                    reasoning: ReasoningItem::from_text(Arc::clone(&reasoning_arc)),
                });
                blocks.push(ContentBlock::Thinking(Thinking::from_text(reasoning_arc)));
            }
            (None, true) => {}
        }
        let has_content = !self.content.is_empty();
        if has_content {
            blocks.push(ContentBlock::Text(Text::plain(self.content)));
        }
        let has_refusal = !self.refusal.is_empty();
        if has_refusal {
            blocks.push(ContentBlock::Refusal(RefusalContent::new(
                self.refusal.as_str(),
            )));
        }
        let has_tool_calls = !assembled_calls.is_empty() || !malformed_tool_calls.is_empty();
        for tool_use in assembled_calls {
            blocks.push(ContentBlock::ToolUse(tool_use));
        }

        let has_refusal_only = !has_content && has_refusal;
        let stop_reason = map_stop_reason(
            self.finish_reason.as_ref(),
            has_tool_calls,
            has_refusal_only,
        );
        let stop_message = has_refusal.then_some(self.refusal);
        let model_id = match self.model.as_deref() {
            Some(raw) => parse_model_id(raw, &self.ctx.model_id),
            None => self.ctx.model_id.clone(),
        };

        let mut item = AssistantItem::new(
            self.response_id,
            self.received_at,
            model_id,
            self.ctx.reasoning_effort,
            blocks,
        );
        if let Some(id) = self
            .message_id
            .as_deref()
            .and_then(parse_provider_message_id)
        {
            item = item.with_provider_id(id);
        }
        if let Some(fp) = parse_model_fingerprint(self.model_fingerprint.as_deref()) {
            item = item.with_model_fingerprint(fp);
        }
        if let Some(audio) = self.audio.into_reference() {
            item = item.with_audio(audio);
        }

        let items = vec![ConversationItem::Assistant(item)];

        (
            pre_terminal_events,
            StreamTerminal::Completed(Box::new(CompletedParts {
                items,
                malformed_tool_calls,
                usage: self.usage,
                stop_reason,
                stop_message,
                stop_sequence: None,
                cost_usd_ticks: self.cost_usd_ticks,
                message_chunks_emitted: self.message_chunks_emitted,
            })),
        )
    }
}

/// 解码非流式 `UnaryBytes` 的 [`ChatCompletionResponse`]。
pub(crate) fn decode_unary(
    ctx: &ProtocolDecodeContext,
    received_at: Timestamp,
    body: &[u8],
) -> Result<CompletedParts, Box<UnaryDecodeFailure>> {
    let response: ChatCompletionResponse = decode_openai_response(body, "ChatCompletionResponse")
        .map_err(|error| {
        Box::new(UnaryDecodeFailure {
            error,
            received_usage: None,
        })
    })?;

    let extras = probe_chat_usage_extras(body);
    let cost_usd_ticks = reported_cost_ticks(extras.cost_in_usd_ticks);
    let usage = response
        .usage
        .as_ref()
        .map(|raw| chat_usage_to_usage(raw, extras.num_sources_used.unwrap_or(0)));
    let id = parse_provider_message_id(&response.id);
    let model_id = parse_model_id(&response.model, &ctx.model_id);
    let model_fingerprint = parse_model_fingerprint(response.system_fingerprint.as_deref());

    let Some(choice) = response
        .choices
        .into_iter()
        .find(|choice| choice.index == 0)
    else {
        return Err(Box::new(UnaryDecodeFailure {
            error: TransportError::ProtocolDecode {
                detail: "ChatCompletionResponse missing choice index 0".to_owned(),
            },
            received_usage: usage,
        }));
    };

    let reasoning_opt = take_first_non_empty(
        choice.message.reasoning_content,
        choice.message.reasoning,
        choice.message.reasoning_text,
    );
    let content_opt = choice.message.content.filter(|s| !s.is_empty());
    let refusal_opt = choice.message.refusal.filter(|s| !s.is_empty());
    let audio_ref = choice.message.audio.and_then(|audio| {
        if audio.id.is_empty() {
            return None;
        }
        Some(AudioReference {
            id: Arc::<str>::from(audio.id),
            expires_at: Some(audio.expires_at),
            transcript: (!audio.transcript.is_empty()).then(|| Arc::<str>::from(audio.transcript)),
        })
    });

    let mut tool_uses = Vec::new();
    let mut malformed_tool_calls = Vec::new();
    if let Some(raw_calls) = choice.message.tool_calls {
        tool_uses.reserve(raw_calls.len());
        for (idx, tc) in raw_calls.into_iter().enumerate() {
            let (raw_id, raw_name, raw_args) = match tc {
                ChatCompletionMessageToolCall::Function { id, function } => {
                    (id, function.name, function.arguments)
                }
                ChatCompletionMessageToolCall::Custom { id, custom } => {
                    (id, custom.name, custom.input)
                }
                ChatCompletionMessageToolCall::Unknown => continue,
            };
            let Some(call_id) = parse_tool_call_id(&raw_id) else {
                return Err(Box::new(UnaryDecodeFailure {
                    error: TransportError::ProtocolDecode {
                        detail: format!(
                            "ChatCompletionResponse tool call at index {idx} missing non-empty id"
                        ),
                    },
                    received_usage: usage,
                }));
            };
            let Some(name) = parse_tool_name(&raw_name) else {
                return Err(Box::new(UnaryDecodeFailure {
                    error: TransportError::ProtocolDecode {
                        detail: format!(
                            "ChatCompletionResponse tool call at index {idx} missing non-empty name"
                        ),
                    },
                    received_usage: usage,
                }));
            };
            match parse_tool_arguments_object(&raw_args) {
                Ok(input) => {
                    let mut tool_use = ToolUse::new(call_id, name, input);
                    if !raw_args.is_empty() {
                        tool_use = tool_use.with_raw_arguments(raw_args);
                    }
                    tool_uses.push(tool_use);
                }
                Err(detail) => {
                    malformed_tool_calls.push(MalformedToolCall {
                        tool_call_id: call_id,
                        tool_name: name,
                        detail,
                    });
                }
            }
        }
    } else if let Some(fc) = choice.message.function_call {
        let Some(call_id) = parse_tool_call_id(LEGACY_FUNCTION_CALL_ID) else {
            return Err(Box::new(UnaryDecodeFailure {
                error: TransportError::ProtocolDecode {
                    detail: "ChatCompletionResponse failed to construct legacy function_call id"
                        .to_owned(),
                },
                received_usage: usage,
            }));
        };
        let Some(name) = parse_tool_name(&fc.name) else {
            return Err(Box::new(UnaryDecodeFailure {
                error: TransportError::ProtocolDecode {
                    detail: "ChatCompletionResponse function_call missing non-empty name"
                        .to_owned(),
                },
                received_usage: usage,
            }));
        };
        match parse_tool_arguments_object(&fc.arguments) {
            Ok(input) => {
                let mut tool_use = ToolUse::new(call_id, name, input);
                if !fc.arguments.is_empty() {
                    tool_use = tool_use.with_raw_arguments(fc.arguments);
                }
                tool_uses.push(tool_use);
            }
            Err(detail) => {
                malformed_tool_calls.push(MalformedToolCall {
                    tool_call_id: call_id,
                    tool_name: name,
                    detail,
                });
            }
        }
    }

    let mut blocks = Vec::new();
    if let Some(reasoning) = reasoning_opt {
        blocks.push(ContentBlock::Thinking(Thinking::from_text(reasoning)));
    }
    let has_content = content_opt.is_some();
    if let Some(content) = content_opt {
        blocks.push(ContentBlock::Text(Text::plain(content)));
    }
    if let Some(ref refusal) = refusal_opt {
        blocks.push(ContentBlock::Refusal(RefusalContent::new(refusal.as_str())));
    }
    let has_tool_calls = !tool_uses.is_empty() || !malformed_tool_calls.is_empty();
    for tool_use in tool_uses {
        blocks.push(ContentBlock::ToolUse(tool_use));
    }

    let has_refusal_only = !has_content && refusal_opt.is_some();
    let stop_reason = map_stop_reason(
        choice.finish_reason.as_ref(),
        has_tool_calls,
        has_refusal_only,
    );

    let mut item = AssistantItem::new(
        ResponseId::now_v7(),
        received_at,
        model_id,
        ctx.reasoning_effort,
        blocks,
    );
    if let Some(id) = id {
        item = item.with_provider_id(id);
    }
    if let Some(fp) = model_fingerprint {
        item = item.with_model_fingerprint(fp);
    }
    if let Some(audio) = audio_ref {
        item = item.with_audio(audio);
    }

    let items = vec![ConversationItem::Assistant(item)];

    Ok(CompletedParts {
        items,
        malformed_tool_calls,
        usage,
        stop_reason,
        stop_message: refusal_opt,
        stop_sequence: None,
        cost_usd_ticks,
        message_chunks_emitted: 0,
    })
}
