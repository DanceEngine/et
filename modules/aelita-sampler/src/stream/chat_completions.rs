//! OpenAI Chat Completions 流式与整包解码状态机。

use std::collections::BTreeMap;
use std::sync::Arc;

use aelita_protocol::openai::completions::types::{
    ChatCompletionMessageToolCall, ChatCompletionResponse, ChatCompletionStreamResponse,
    CompletionUsage, FinishReason,
};
use aelita_types::basic_types::{ContentBlock, Text, Thinking, ToolUse};
use aelita_types::context::{AssistantItem, ConversationItem, ReasoningItem};
use aelita_types::id::{ModelFingerprint, ProviderMessageId, ResponseId, Timestamp};
use aelita_types::openai::completions::{AudioReference, RefusalContent};
use serde::Deserialize;

use crate::error::TransportError;
use crate::event::{MalformedToolCall, SamplerEvent, SamplingChannel, StopReason, Usage};
use crate::request::ProtocolDecodeContext;
use crate::stream::metadata::{
    contains_bytes, decode_openai_response, parse_model_fingerprint, parse_model_id,
    parse_provider_message_id, parse_tool_arguments_object, parse_tool_call_id, parse_tool_name,
    probe_openai_in_stream_error, protocol_err, reported_cost_ticks, trim_ascii_bytes,
};
use crate::stream::{
    CompletedParts, StreamEmitter, StreamStep, StreamTerminal, TerminalStep, UnaryDecodeFailure,
};
use crate::types::RequestId;

const LEGACY_FUNCTION_CALL_ID: &str = "function_call_0";

fn first_non_empty(a: Option<String>, b: Option<String>, c: Option<String>) -> Option<String> {
    a.filter(|s| !s.is_empty())
        .or_else(|| b.filter(|s| !s.is_empty()))
        .or_else(|| c.filter(|s| !s.is_empty()))
}

#[derive(Default)]
struct AccumulatedToolCall {
    id: String,
    name: String,
    arguments: String,
    emitted_call: Option<ToolUse>,
}

fn parse_raw_tool_call(
    raw_id: &str,
    raw_name: &str,
    raw_args: String,
    allow_empty: bool,
    label: &str,
) -> Result<Result<ToolUse, MalformedToolCall>, TransportError> {
    let call_id = parse_tool_call_id(raw_id)
        .ok_or_else(|| protocol_err(format!("{label} missing non-empty id")))?;
    let name = parse_tool_name(raw_name)
        .ok_or_else(|| protocol_err(format!("{label} missing non-empty name")))?;
    Ok(match parse_tool_arguments_object(&raw_args, allow_empty) {
        Ok(input) => {
            let mut tu = ToolUse::new(call_id, name, input);
            if !raw_args.is_empty() {
                tu = tu.with_raw_arguments(raw_args);
            }
            Ok(tu)
        }
        Err(detail) => Err(MalformedToolCall {
            tool_call_id: call_id,
            tool_name: name,
            detail,
        }),
    })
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
struct ChatUsageExtrasEnv {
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
    match serde_json::from_slice::<ChatUsageExtrasEnv>(raw) {
        Ok(env) => env.usage.unwrap_or_default(),
        Err(err) => {
            tracing::trace!(%err, "failed to parse Chat Completions usage extras");
            ChatUsageExtras::default()
        }
    }
}

#[must_use]
pub(crate) fn chat_usage_to_usage(u: &CompletionUsage, server_tool_calls: u64) -> Usage {
    Usage {
        prompt_tokens: u.prompt_tokens,
        completion_tokens: u.completion_tokens,
        total_tokens: u.total_tokens,
        reasoning_tokens: u
            .completion_tokens_details
            .as_ref()
            .and_then(|d| d.reasoning_tokens)
            .unwrap_or(0),
        cached_prompt_tokens: u.cache_read_tokens(),
        cache_creation_prompt_tokens: u.cache_write_tokens(),
        server_tool_calls,
    }
}

fn map_stop_reason(
    finish_reason: Option<&FinishReason>,
    has_tools: bool,
    refusal_only: bool,
) -> Option<StopReason> {
    if matches!(finish_reason, Some(FinishReason::Length)) {
        return Some(StopReason::MaxTokens);
    }
    if has_tools {
        return Some(StopReason::ToolUse);
    }
    if refusal_only {
        return Some(StopReason::Refusal);
    }
    Some(match finish_reason {
        Some(FinishReason::ToolCalls | FinishReason::FunctionCall) => StopReason::ToolUse,
        Some(FinishReason::Stop | FinishReason::Unknown(_)) | None => StopReason::EndTurn,
        Some(FinishReason::Length) => StopReason::MaxTokens,
        Some(FinishReason::ContentFilter) => StopReason::ContentFilter,
    })
}

struct ChatCompletedInput {
    ctx: ProtocolDecodeContext,
    response_id: ResponseId,
    received_at: Timestamp,
    provider_id: Option<ProviderMessageId>,
    model_raw: Option<String>,
    model_fingerprint: Option<ModelFingerprint>,
    thinking: Option<Thinking>,
    content: Option<String>,
    refusal: Option<String>,
    audio: Option<AudioReference>,
    tool_uses: Vec<ToolUse>,
    malformed_tool_calls: Vec<MalformedToolCall>,
    finish_reason: Option<FinishReason>,
    usage: Option<Usage>,
    cost_usd_ticks: Option<u64>,
    message_chunks_emitted: u64,
}

fn assemble_chat_completed(i: ChatCompletedInput) -> CompletedParts {
    let mut blocks = Vec::new();
    if let Some(t) = i.thinking {
        blocks.push(ContentBlock::Thinking(t));
    }
    let has_content = i.content.as_deref().is_some_and(|s| !s.is_empty());
    if let Some(c) = i.content.filter(|s| !s.is_empty()) {
        blocks.push(ContentBlock::Text(Text::plain(c)));
    }
    let refusal = i.refusal.filter(|s| !s.is_empty());
    if let Some(ref text) = refusal {
        blocks.push(ContentBlock::Refusal(RefusalContent::new(text.as_str())));
    }
    let has_tools = !i.tool_uses.is_empty() || !i.malformed_tool_calls.is_empty();
    blocks.extend(i.tool_uses.into_iter().map(ContentBlock::ToolUse));

    let stop_reason = map_stop_reason(
        i.finish_reason.as_ref(),
        has_tools,
        !has_content && refusal.is_some(),
    );
    let model_id = match i.model_raw.as_deref() {
        Some(r) => parse_model_id(r, &i.ctx.model_id),
        None => i.ctx.model_id,
    };
    let mut item = AssistantItem::new(
        i.response_id,
        i.received_at,
        model_id,
        i.ctx.reasoning_effort,
        blocks,
    );
    if let Some(id) = i.provider_id {
        item = item.with_provider_id(id);
    }
    if let Some(fp) = i.model_fingerprint {
        item = item.with_model_fingerprint(fp);
    }
    if let Some(audio) = i.audio {
        item = item.with_audio(audio);
    }

    CompletedParts {
        items: vec![ConversationItem::Assistant(item)],
        malformed_tool_calls: i.malformed_tool_calls,
        usage: i.usage,
        stop_reason,
        stop_message: refusal,
        stop_sequence: None,
        cost_usd_ticks: i.cost_usd_ticks,
        message_chunks_emitted: i.message_chunks_emitted,
    }
}

pub(crate) struct ChatCompletionsDecoder {
    emitter: StreamEmitter,
    ctx: ProtocolDecodeContext,
    response_id: ResponseId,
    received_at: Timestamp,
    response_started_emitted: bool,
    flushed_reasoning: Option<Arc<str>>,
    frames_seen: u64,
    content: String,
    reasoning: Option<String>,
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
            emitter: StreamEmitter::new(request_id),
            ctx,
            response_id: ResponseId::now_v7(),
            received_at,
            response_started_emitted: false,
            flushed_reasoning: None,
            frames_seen: 0,
            content: String::new(),
            reasoning: None,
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
        if self.flushed_reasoning.is_none()
            && let Some(text) = self.reasoning.take()
        {
            let arc = Arc::<str>::from(text);
            self.flushed_reasoning = Some(Arc::clone(&arc));
            self.emitter
                .push_reasoning(events, ReasoningItem::from_text(arc));
        }
    }

    fn flush_completed_tool_calls(
        &mut self,
        max_exclusive: Option<u32>,
        events: &mut Vec<SamplerEvent>,
    ) {
        for (&idx, tc) in &mut self.tool_calls {
            if tc.emitted_call.is_some() {
                continue;
            }
            if max_exclusive.is_some_and(|limit| idx >= limit) {
                break;
            }
            if let (Some(id), Some(name)) = (parse_tool_call_id(&tc.id), parse_tool_name(&tc.name))
                && let Ok(input) = parse_tool_arguments_object(&tc.arguments, true)
            {
                let mut tu = ToolUse::new(id, name, input);
                if !tc.arguments.is_empty() {
                    tu = tu.with_raw_arguments(tc.arguments.as_str());
                }
                self.emitter.push_tool_completed(events, idx, tu.clone());
                tc.emitted_call = Some(tu);
            }
        }
    }

    fn push_tool_delta(
        &mut self,
        idx: u32,
        raw_id: Option<&str>,
        raw_name: Option<&str>,
        raw_args: Option<String>,
        events: &mut Vec<SamplerEvent>,
    ) {
        let entry = self.tool_calls.entry(idx).or_default();
        let id = raw_id.filter(|s| !s.is_empty()).and_then(|r| {
            r.clone_into(&mut entry.id);
            parse_tool_call_id(r)
        });
        let name = raw_name.filter(|s| !s.is_empty()).and_then(|r| {
            r.clone_into(&mut entry.name);
            parse_tool_name(r)
        });
        if let Some(ref args) = raw_args
            && !args.is_empty()
        {
            entry.arguments.push_str(args);
        }
        self.emitter
            .push_tool_delta(events, idx, id, name, raw_args);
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
            let usage = self.usage;
            let (events, terminal) = self.finalize_on_end();
            return StreamStep::terminal(events, terminal, usage);
        }
        let chunk: ChatCompletionStreamResponse =
            match decode_openai_response(trimmed, "ChatCompletionStreamResponse") {
                Ok(c) => c,
                Err(err) => return StreamStep::failed(err, self.usage),
            };
        self.frames_seen = self.frames_seen.saturating_add(1);
        let (mut events, mut progress, mut content_frame) = (Vec::new(), false, false);

        if !chunk.id.is_empty() {
            self.message_id = Some(chunk.id);
        }
        if !chunk.model.is_empty() {
            self.model = Some(chunk.model);
        }
        if let Some(fp) = chunk.system_fingerprint.filter(|s| !s.is_empty()) {
            self.model_fingerprint = Some(fp);
        }
        if !self.response_started_emitted && (self.message_id.is_some() || self.model.is_some()) {
            self.response_started_emitted = true;
            let model = self.model.as_deref().map_or_else(
                || self.ctx.model_id.clone(),
                |r| parse_model_id(r, &self.ctx.model_id),
            );
            self.emitter.push_response_started(
                &mut events,
                self.message_id
                    .as_deref()
                    .and_then(parse_provider_message_id),
                model,
                0,
                0,
                0,
            );
        }

        for choice in chunk.choices.into_iter().filter(|c| c.index == 0) {
            let delta = choice.delta;
            if let Some(text) = first_non_empty(
                delta.reasoning_content,
                delta.reasoning,
                delta.reasoning_text,
            ) {
                (progress, content_frame) = (true, true);
                self.reasoning
                    .get_or_insert_with(String::new)
                    .push_str(&text);
                self.emitter
                    .push_channel(&mut events, SamplingChannel::Reasoning, text);
            }
            let content_opt = delta.content.filter(|s| !s.is_empty());
            let refusal_opt = delta.refusal.filter(|s| !s.is_empty());
            if content_opt.is_some()
                || refusal_opt.is_some()
                || delta.tool_calls.as_ref().is_some_and(|v| !v.is_empty())
                || delta.function_call.is_some()
                || choice.finish_reason.is_some()
            {
                self.flush_reasoning_completed(&mut events);
            }
            if let Some(text) = content_opt {
                (progress, content_frame) = (true, true);
                self.content.push_str(&text);
                self.emitter
                    .push_channel(&mut events, SamplingChannel::Text, text);
            }
            if let Some(text) = refusal_opt {
                progress = true;
                self.refusal.push_str(&text);
            }
            if let Some(audio) = delta.audio {
                progress = true;
                if let Some(id) = audio.id.filter(|s| !s.is_empty()) {
                    self.audio.id = Some(id);
                }
                if audio.expires_at.is_some() {
                    self.audio.expires_at = audio.expires_at;
                }
                if let Some(t) = audio.transcript.as_deref().filter(|s| !s.is_empty()) {
                    self.audio.transcript.push_str(t);
                }
            }
            if let Some(tool_calls) = delta.tool_calls {
                for tc in tool_calls {
                    (progress, content_frame) = (true, true);
                    self.flush_completed_tool_calls(Some(tc.index), &mut events);
                    let (name, args) = tc.function.map_or_else(
                        || tc.custom.map_or((None, None), |c| (c.name, c.input)),
                        |f| (f.name, f.arguments),
                    );
                    self.push_tool_delta(
                        tc.index,
                        tc.id.as_deref(),
                        name.as_deref(),
                        args,
                        &mut events,
                    );
                }
            } else if let Some(func) = delta.function_call {
                (progress, content_frame) = (true, true);
                let need_id = self.tool_calls.get(&0).is_none_or(|e| e.id.is_empty());
                self.push_tool_delta(
                    0,
                    need_id.then_some(LEGACY_FUNCTION_CALL_ID),
                    func.name.as_deref(),
                    func.arguments,
                    &mut events,
                );
            }
            if let Some(reason) = choice.finish_reason {
                progress = true;
                if reason != FinishReason::Length {
                    self.flush_completed_tool_calls(None, &mut events);
                }
                self.finish_reason = Some(reason);
            }
        }

        if let Some(raw_usage) = chunk.usage {
            progress = true;
            if self.finish_reason.is_some() {
                self.flush_reasoning_completed(&mut events);
            }
            let extras = probe_chat_usage_extras(trimmed);
            self.cost_usd_ticks =
                reported_cost_ticks(extras.cost_in_usd_ticks).or(self.cost_usd_ticks);
            let normalized = chat_usage_to_usage(&raw_usage, extras.num_sources_used.unwrap_or(0));
            self.usage = Some(normalized);
            self.emitter.push_usage(&mut events, normalized);
        }
        StreamStep::progress(self, events, progress, content_frame)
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
        let mut events = Vec::new();
        let allow_empty = self.finish_reason != Some(FinishReason::Length);
        let (mut tool_uses, mut malformed) =
            (Vec::with_capacity(self.tool_calls.len()), Vec::new());
        for (idx, tc) in self.tool_calls {
            if let Some(tu) = tc.emitted_call {
                tool_uses.push(tu);
                continue;
            }
            let label = format!("Chat Completions tool call at index {idx}");
            match parse_raw_tool_call(&tc.id, &tc.name, tc.arguments, allow_empty, &label) {
                Ok(Ok(tu)) => {
                    if allow_empty {
                        self.emitter
                            .push_tool_completed(&mut events, idx, tu.clone());
                    }
                    tool_uses.push(tu);
                }
                Ok(Err(m)) => malformed.push(m),
                Err(error) => {
                    return (
                        Vec::new(),
                        StreamTerminal::Failed {
                            error,
                            received_usage: self.usage,
                        },
                    );
                }
            }
        }
        let thinking = match (self.flushed_reasoning, self.reasoning) {
            (Some(arc), None) => Some(Thinking::from_text(arc)),
            (Some(arc), Some(rest)) => Some(Thinking::from_text(format!("{arc}{rest}"))),
            (None, Some(rest)) => {
                let arc = Arc::<str>::from(rest);
                self.emitter
                    .push_reasoning(&mut events, ReasoningItem::from_text(Arc::clone(&arc)));
                Some(Thinking::from_text(arc))
            }
            (None, None) => None,
        };
        let parts = assemble_chat_completed(ChatCompletedInput {
            ctx: self.ctx,
            response_id: self.response_id,
            received_at: self.received_at,
            provider_id: self
                .message_id
                .as_deref()
                .and_then(parse_provider_message_id),
            model_raw: self.model,
            model_fingerprint: parse_model_fingerprint(self.model_fingerprint.as_deref()),
            thinking,
            content: Some(self.content),
            refusal: Some(self.refusal),
            audio: self.audio.into_reference(),
            tool_uses,
            malformed_tool_calls: malformed,
            finish_reason: self.finish_reason,
            usage: self.usage,
            cost_usd_ticks: self.cost_usd_ticks,
            message_chunks_emitted: self.emitter.message_chunks_emitted,
        });
        (events, StreamTerminal::Completed(Box::new(parts)))
    }
}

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
    let usage = response
        .usage
        .as_ref()
        .map(|u| chat_usage_to_usage(u, extras.num_sources_used.unwrap_or(0)));
    let fail = |error| {
        Box::new(UnaryDecodeFailure {
            error,
            received_usage: usage,
        })
    };
    let choice = response
        .choices
        .into_iter()
        .find(|c| c.index == 0)
        .ok_or_else(|| {
            fail(protocol_err(
                "ChatCompletionResponse missing choice index 0",
            ))
        })?;

    let allow_empty = choice.finish_reason != Some(FinishReason::Length);
    let (mut tool_uses, mut malformed) = (Vec::new(), Vec::new());
    if let Some(raw_calls) = choice.message.tool_calls {
        tool_uses.reserve(raw_calls.len());
        for (idx, tc) in raw_calls.into_iter().enumerate() {
            let (id, name, args) = match tc {
                ChatCompletionMessageToolCall::Function { id, function } => {
                    (id, function.name, function.arguments)
                }
                ChatCompletionMessageToolCall::Custom { id, custom } => {
                    (id, custom.name, custom.input)
                }
                ChatCompletionMessageToolCall::Unknown => continue,
            };
            let label = format!("ChatCompletionResponse tool call at index {idx}");
            match parse_raw_tool_call(&id, &name, args, allow_empty, &label).map_err(fail)? {
                Ok(tu) => tool_uses.push(tu),
                Err(m) => malformed.push(m),
            }
        }
    } else if let Some(fc) = choice.message.function_call {
        match parse_raw_tool_call(
            LEGACY_FUNCTION_CALL_ID,
            &fc.name,
            fc.arguments,
            allow_empty,
            "ChatCompletionResponse function_call",
        )
        .map_err(fail)?
        {
            Ok(tu) => tool_uses.push(tu),
            Err(m) => malformed.push(m),
        }
    }
    let thinking = first_non_empty(
        choice.message.reasoning_content,
        choice.message.reasoning,
        choice.message.reasoning_text,
    )
    .map(Thinking::from_text);
    let audio = choice.message.audio.and_then(|a| {
        (!a.id.is_empty()).then(|| AudioReference {
            id: Arc::<str>::from(a.id),
            expires_at: Some(a.expires_at),
            transcript: (!a.transcript.is_empty()).then(|| Arc::<str>::from(a.transcript)),
        })
    });
    Ok(assemble_chat_completed(ChatCompletedInput {
        ctx: ctx.clone(),
        response_id: ResponseId::now_v7(),
        received_at,
        provider_id: parse_provider_message_id(&response.id),
        model_raw: Some(response.model),
        model_fingerprint: parse_model_fingerprint(response.system_fingerprint.as_deref()),
        thinking,
        content: choice.message.content,
        refusal: choice.message.refusal,
        audio,
        tool_uses,
        malformed_tool_calls: malformed,
        finish_reason: choice.finish_reason,
        usage,
        cost_usd_ticks: reported_cost_ticks(extras.cost_in_usd_ticks),
        message_chunks_emitted: 0,
    }))
}
