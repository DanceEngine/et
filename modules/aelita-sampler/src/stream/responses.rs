//! OpenAI Responses API 流式与整包解码状态机。

use std::collections::hash_map::Entry;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;

use aelita_protocol::openai::responses::types::{
    OutputContent as ProtoOutputContent, OutputItem as ProtoOutputItem, Response, ResponseError,
    ResponseStatus, ResponseUsage, ResponsesStreamEvent, ToolSearchExecution,
};
use aelita_types::basic_types::{ContentBlock, Text, ToolInput, ToolUse};
use aelita_types::context::{
    AssistantItem, BackendToolCallItem, BackendToolKind, ConversationItem,
    ReasoningItem as ContextReasoningItem, ResponsesOutputHistory,
};
use aelita_types::id::{ResponseId, Timestamp, ToolCallId, ToolName};
use aelita_types::openai::completions::RefusalContent;
use aelita_types::openai::responses::{
    OutputContent as TypesOutputContent, OutputItem as TypesOutputItem,
    ReasoningItem as TypesReasoningItem, ResponsesToolCall,
};
use aelita_types::protocol::{AssistantPhase, ReasoningEffort};
use serde::Deserialize;
use serde_json::Value;

use crate::error::{ApiErrorCode, TransportError, is_recoverable_stream_error};
use crate::event::{MalformedToolCall, SamplingChannel, StopReason, Usage};
use crate::request::ProtocolDecodeContext;
use crate::stream::convert_responses::{convert_proto_output_item, convert_proto_reasoning};
use crate::stream::metadata::{
    contains_bytes, decode_openai_response, parse_model_fingerprint, parse_model_id,
    parse_provider_message_id, parse_tool_arguments_object, parse_tool_call_id, parse_tool_name,
    probe_openai_in_stream_error, protocol_err, reported_cost_ticks, trim_ascii_bytes,
};
use crate::stream::{
    CompletedParts, StreamEmitter, StreamStep, StreamTerminal, TerminalStep, UnaryDecodeFailure,
};
use crate::types::RequestId;

#[derive(Default, Deserialize)]
struct ContextDetails {
    #[serde(default)]
    input_tokens: u64,
    #[serde(default)]
    output_tokens: u64,
}
#[derive(Default, Deserialize)]
struct ResponsesUsageExtras {
    #[serde(default)]
    context_details: Option<ContextDetails>,
    #[serde(default)]
    cost_in_usd_ticks: Option<i64>,
}
#[derive(Deserialize)]
struct UsageProbe<T> {
    #[serde(default)]
    usage: Option<T>,
}
#[derive(Deserialize)]
struct NestedUsageProbe {
    #[serde(default)]
    response: Option<UsageProbe<ResponsesUsageExtras>>,
}
#[derive(Deserialize)]
struct CancelledEnvelope {
    #[serde(rename = "type")]
    event_type: String,
    response: Box<Response>,
}

fn probe_usage_extras(raw: &[u8], nested: bool) -> ResponsesUsageExtras {
    if !contains_bytes(raw, b"context_details") && !contains_bytes(raw, b"cost_in_usd_ticks") {
        return ResponsesUsageExtras::default();
    }
    let parsed = if nested {
        serde_json::from_slice::<NestedUsageProbe>(raw).map(|e| e.response.and_then(|r| r.usage))
    } else {
        serde_json::from_slice::<UsageProbe<ResponsesUsageExtras>>(raw).map(|r| r.usage)
    };
    match parsed {
        Ok(opt) => opt.unwrap_or_default(),
        Err(err) => {
            tracing::trace!(%err, "failed to parse Responses usage extras");
            ResponsesUsageExtras::default()
        }
    }
}

fn responses_usage_to_usage(
    u: &ResponseUsage,
    extras: &ResponsesUsageExtras,
    server_tool_calls: u64,
) -> Usage {
    let total_tokens = extras
        .context_details
        .as_ref()
        .map(|c| c.input_tokens.saturating_add(c.output_tokens))
        .filter(|&t| t > 0)
        .unwrap_or(u.total_tokens);
    let in_d = u.input_tokens_details.as_ref();
    Usage {
        prompt_tokens: u.input_tokens,
        completion_tokens: u.output_tokens,
        total_tokens,
        reasoning_tokens: u
            .output_tokens_details
            .as_ref()
            .map_or(0, |d| d.reasoning_tokens),
        cached_prompt_tokens: in_d.map_or(0, |d| d.cached_tokens),
        cache_creation_prompt_tokens: in_d.map_or(0, |d| d.cache_write_tokens),
        server_tool_calls,
    }
}

fn response_usage(resp: &Response, extras: &ResponsesUsageExtras) -> Option<Usage> {
    resp.usage
        .as_ref()
        .map(|u| responses_usage_to_usage(u, extras, count_server_tool_calls(&resp.output)))
}

fn backend_tool_identity(item: &ProtoOutputItem) -> Option<(&str, &str)> {
    match item {
        ProtoOutputItem::WebSearchCall { id, .. } => Some((id, "web_search")),
        ProtoOutputItem::CustomToolCall {
            id, call_id, name, ..
        } => Some((
            if !call_id.is_empty() {
                call_id.as_str()
            } else {
                id.as_deref().unwrap_or("")
            },
            if name.is_empty() {
                "custom_tool"
            } else {
                name.as_str()
            },
        )),
        ProtoOutputItem::CodeInterpreterCall { id, .. } => Some((id, "code_interpreter")),
        ProtoOutputItem::McpCall { id, name, .. } => Some((
            id,
            if name.is_empty() {
                "mcp_call"
            } else {
                name.as_str()
            },
        )),
        ProtoOutputItem::FileSearchCall { id, .. } => Some((id, "file_search")),
        ProtoOutputItem::ImageGenerationCall { id, .. } => Some((id, "image_generation")),
        ProtoOutputItem::ComputerCall { id, .. } => Some((id, "computer_call")),
        ProtoOutputItem::LocalShellCall { id, .. } => Some((id, "local_shell_call")),
        ProtoOutputItem::ShellCall { id, .. } => Some((id, "shell_call")),
        ProtoOutputItem::ApplyPatchCall { id, .. } => Some((id, "apply_patch_call")),
        ProtoOutputItem::Program { id, .. } => Some((id, "program")),
        ProtoOutputItem::MultiAgentCall { id, .. } => Some((id, "multi_agent_call")),
        _ => None,
    }
}

fn count_server_tool_calls(output: &[ProtoOutputItem]) -> u64 {
    u64::try_from(
        output
            .iter()
            .filter(|i| backend_tool_identity(i).is_some())
            .count(),
    )
    .unwrap_or(u64::MAX)
}

fn parse_backend_tool_ids(
    item: &ProtoOutputItem,
) -> Result<Option<(ToolCallId, ToolName)>, TransportError> {
    let Some((raw_id, raw_name)) = backend_tool_identity(item) else {
        return Ok(None);
    };
    let id = parse_tool_call_id(raw_id).ok_or_else(|| {
        protocol_err(format!(
            "Responses backend tool call `{raw_name}` missing required `id`"
        ))
    })?;
    let name = parse_tool_name(raw_name)
        .ok_or_else(|| protocol_err("Responses backend tool call missing non-empty name"))?;
    Ok(Some((id, name)))
}

fn response_error(
    event: &str,
    code: Option<&str>,
    message: Option<String>,
    fallback: &str,
) -> TransportError {
    let parsed_code = code.filter(|c| !c.is_empty()).map(ApiErrorCode::parse);
    let retryable = is_recoverable_stream_error(event, parsed_code.as_ref());
    let message = message
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| fallback.to_owned());
    TransportError::StreamError {
        error_type: event.to_owned(),
        message,
        code: parsed_code,
        retryable,
    }
}

fn failed_response_error(error: Option<ResponseError>) -> TransportError {
    match error {
        Some(e) => response_error(
            "response.failed",
            Some(&e.code),
            Some(e.message),
            "response failed",
        ),
        None => response_error("response.failed", None, None, "response failed"),
    }
}

fn cancelled_response_error() -> TransportError {
    TransportError::StreamError {
        error_type: "response.cancelled".to_owned(),
        message: "OpenAI Responses server cancelled the response".to_owned(),
        code: None,
        retryable: false,
    }
}

fn validate_incomplete_status(status: ResponseStatus, raw: &[u8]) -> Result<(), TransportError> {
    #[derive(Deserialize)]
    struct Payload {
        status: Option<ResponseStatus>,
    }
    #[derive(Deserialize)]
    struct Env {
        response: Payload,
    }
    if status == ResponseStatus::Incomplete {
        return Ok(());
    }
    if status == ResponseStatus::Unknown {
        let env: Env = serde_json::from_slice(raw).map_err(|e| {
            protocol_err(format!("failed to verify response.incomplete status: {e}"))
        })?;
        if env.response.status.is_none() {
            return Ok(());
        }
    }
    Err(protocol_err(format!(
        "response.incomplete carried status {status:?}"
    )))
}

macro_rules! map_responses_backend_tool {
    ($item:expr, $($v:ident),+ $(,)?) => {
        match $item {
            TypesOutputItem::WebSearchCall(ws) => Some(BackendToolKind::WebSearch(ws.clone())),
            TypesOutputItem::CustomToolCall(ct) => Some(BackendToolKind::from_custom_tool_call(ct.clone())),
            TypesOutputItem::CodeInterpreterCall(ci) => Some(BackendToolKind::CodeInterpreter(ci.clone())),
            $(TypesOutputItem::$v(v) => Some(BackendToolKind::Responses { call: Box::new(ResponsesToolCall::$v(v.clone())) }),)+
            _ => None,
        }
    };
}

fn output_item_to_backend_tool_kind(item: &TypesOutputItem) -> Option<BackendToolKind> {
    map_responses_backend_tool!(
        item,
        FileSearchCall,
        ComputerCall,
        ComputerCallOutput,
        ImageGenerationCall,
        LocalShellCall,
        LocalShellCallOutput,
        ShellCall,
        ShellCallOutput,
        ApplyPatchCall,
        ApplyPatchCallOutput,
        McpCall,
        McpListTools,
        McpApprovalRequest,
        McpApprovalResponse,
        CustomToolCallOutput,
        Program,
        ProgramOutput,
        ToolSearchCall,
        ToolSearchOutput,
        MultiAgentCall,
        MultiAgentCallOutput,
    )
}

pub(crate) struct ResponsesDecoder {
    emitter: StreamEmitter,
    ctx: ProtocolDecodeContext,
    response_id: ResponseId,
    received_at: Timestamp,
    response_started_emitted: bool,
    frames_seen: u64,
    tool_index_by_output: HashMap<u32, u32>,
    next_tool_index: u32,
    parsed_tool_inputs: HashMap<ToolCallId, ToolInput>,
    completed_reasoning: BTreeMap<u32, TypesReasoningItem>,
    refusal: String,
    last_usage: Option<Usage>,
}

impl ResponsesDecoder {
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
            frames_seen: 0,
            tool_index_by_output: HashMap::new(),
            next_tool_index: 0,
            parsed_tool_inputs: HashMap::new(),
            completed_reasoning: BTreeMap::new(),
            refusal: String::new(),
            last_usage: None,
        }
    }

    pub(crate) fn received_usage(&self) -> Option<Usage> {
        self.last_usage
    }

    pub(crate) fn push_sse_frame(
        mut self: Box<Self>,
        event_name: Option<&str>,
        data: &[u8],
    ) -> StreamStep<Box<Self>> {
        let trimmed = trim_ascii_bytes(data);
        if trimmed.is_empty() || trimmed == b"[DONE]" {
            return StreamStep::idle(self);
        }
        if event_name == Some("error")
            && let Some(err) = probe_openai_in_stream_error(trimmed)
        {
            return StreamStep::failed(err, self.last_usage);
        }
        let event: ResponsesStreamEvent =
            match decode_openai_response(trimmed, "ResponsesStreamEvent") {
                Ok(ev) => ev,
                Err(err) => return StreamStep::failed(err, self.last_usage),
            };
        self.frames_seen = self.frames_seen.saturating_add(1);
        match event {
            ResponsesStreamEvent::Created { response, .. }
            | ResponsesStreamEvent::InProgress { response, .. }
            | ResponsesStreamEvent::Queued { response, .. } => {
                let mut events = Vec::new();
                if !self.response_started_emitted {
                    self.response_started_emitted = true;
                    let model = response.model.as_deref().map_or_else(
                        || self.ctx.model_id.clone(),
                        |r| parse_model_id(r, &self.ctx.model_id),
                    );
                    let (inp, cr, cc) = response.usage.as_ref().map_or((0, 0, 0), |u| {
                        let d = u.input_tokens_details.as_ref();
                        (
                            u.input_tokens,
                            d.map_or(0, |d| d.cached_tokens),
                            d.map_or(0, |d| d.cache_write_tokens),
                        )
                    });
                    self.emitter.push_response_started(
                        &mut events,
                        parse_provider_message_id(&response.id),
                        model,
                        inp,
                        cr,
                        cc,
                    );
                }
                if response.usage.is_some()
                    && let Some(u) = response_usage(&response, &probe_usage_extras(trimmed, true))
                {
                    self.last_usage = Some(u);
                    self.emitter.push_usage(&mut events, u);
                }
                StreamStep::progress(self, events, true, false)
            }
            ResponsesStreamEvent::OutputTextDelta { delta, .. } => {
                self.push_channel_delta(SamplingChannel::Text, delta)
            }
            ResponsesStreamEvent::ReasoningTextDelta { delta, .. }
            | ResponsesStreamEvent::ReasoningSummaryTextDelta { delta, .. } => {
                self.push_channel_delta(SamplingChannel::Reasoning, delta)
            }
            ResponsesStreamEvent::RefusalDelta { delta, .. } => {
                if delta.is_empty() {
                    return StreamStep::idle(self);
                }
                self.refusal.push_str(&delta);
                StreamStep::progress(self, Vec::new(), true, false)
            }
            ResponsesStreamEvent::OutputItemAdded {
                output_index, item, ..
            } => {
                let (mut events, mut content_frame) = (Vec::new(), false);
                match *item {
                    ProtoOutputItem::FunctionCall {
                        call_id,
                        name,
                        arguments,
                        ..
                    } => {
                        let idx = self.tool_index_for(output_index);
                        content_frame = true;
                        self.emitter.push_tool_delta(
                            &mut events,
                            idx,
                            call_id.as_deref().and_then(parse_tool_call_id),
                            name.as_deref().and_then(parse_tool_name),
                            arguments.filter(|s| !s.is_empty()),
                        );
                    }
                    other => match parse_backend_tool_ids(&other) {
                        Ok(Some((id, name))) => {
                            self.emitter.push_backend_started(&mut events, id, name)
                        }
                        Ok(None) => {}
                        Err(err) => return StreamStep::failed(err, self.last_usage),
                    },
                }
                StreamStep::progress(self, events, true, content_frame)
            }
            ResponsesStreamEvent::FunctionCallArgumentsDelta {
                output_index,
                delta,
                ..
            } => {
                if delta.is_empty() {
                    return StreamStep::idle(self);
                }
                let idx = self.tool_index_for(output_index);
                let mut events = Vec::new();
                self.emitter
                    .push_tool_delta(&mut events, idx, None, None, Some(delta));
                StreamStep::progress(self, events, true, true)
            }
            ResponsesStreamEvent::OutputItemDone {
                output_index, item, ..
            } => {
                let mut events = Vec::new();
                match *item {
                    ProtoOutputItem::FunctionCall {
                        call_id,
                        name,
                        arguments,
                        status: call_status,
                        ..
                    } => {
                        if let (Some(cid), Some(nm), Some(raw)) = (
                            call_id.as_deref().and_then(parse_tool_call_id),
                            name.as_deref().and_then(parse_tool_name),
                            arguments.as_deref(),
                        ) && !call_status.as_deref().is_some_and(|s| s != "completed")
                            && let Ok(val) = serde_json::from_str::<Value>(raw)
                            && val.is_object()
                        {
                            let idx = self.tool_index_for(output_index);
                            let input = ToolInput::new(val);
                            self.parsed_tool_inputs.insert(cid.clone(), input.clone());
                            self.emitter.push_tool_completed(
                                &mut events,
                                idx,
                                ToolUse::new(cid, nm, input).with_raw_arguments(raw),
                            );
                        }
                    }
                    ProtoOutputItem::Reasoning {
                        id,
                        summary,
                        content,
                        encrypted_content,
                        status,
                    } => {
                        let r = convert_proto_reasoning(
                            id,
                            summary,
                            content,
                            encrypted_content,
                            status,
                        );
                        self.emitter.push_reasoning(
                            &mut events,
                            ContextReasoningItem::from_responses(r.clone()),
                        );
                        self.completed_reasoning.insert(output_index, r);
                    }
                    other => match parse_backend_tool_ids(&other) {
                        Ok(Some((id, name))) => match serde_json::to_value(&other) {
                            Ok(val) => self.emitter.push_backend_completed(
                                &mut events,
                                id,
                                name,
                                Some(val),
                            ),
                            Err(err) => {
                                return StreamStep::failed(
                                    protocol_err(format!(
                                        "failed to serialize Responses backend tool result: {err}"
                                    )),
                                    self.last_usage,
                                );
                            }
                        },
                        Ok(None) => {}
                        Err(err) => return StreamStep::failed(err, self.last_usage),
                    },
                }
                StreamStep::progress(self, events, true, false)
            }
            ResponsesStreamEvent::Completed { response, .. } => {
                self.finalize_terminal(*response, ResponseStatus::Completed, trimmed)
            }
            ResponsesStreamEvent::Incomplete { response, .. } => {
                if let Err(err) = validate_incomplete_status(response.status, trimmed) {
                    return StreamStep::failed(err, self.last_usage);
                }
                self.finalize_terminal(*response, ResponseStatus::Incomplete, trimmed)
            }
            ResponsesStreamEvent::Failed { response, .. } => {
                let usage = response_usage(&response, &probe_usage_extras(trimmed, true))
                    .or(self.last_usage);
                StreamStep::failed(failed_response_error(response.error), usage)
            }
            ResponsesStreamEvent::ResponseError { code, message, .. } => StreamStep::failed(
                response_error(
                    "response.error",
                    code.as_deref(),
                    Some(message),
                    "Server stream error",
                ),
                self.last_usage,
            ),
            ResponsesStreamEvent::Unknown => {
                if contains_bytes(trimmed, b"response.cancelled")
                    && let Ok(env) = serde_json::from_slice::<CancelledEnvelope>(trimmed)
                    && env.event_type == "response.cancelled"
                {
                    let usage = response_usage(&env.response, &probe_usage_extras(trimmed, true))
                        .or(self.last_usage);
                    return StreamStep::failed(cancelled_response_error(), usage);
                }
                StreamStep::idle(self)
            }
            _ => StreamStep::progress(self, Vec::new(), true, false),
        }
    }

    fn push_channel_delta(
        mut self: Box<Self>,
        channel: SamplingChannel,
        delta: String,
    ) -> StreamStep<Box<Self>> {
        if delta.is_empty() {
            return StreamStep::idle(self);
        }
        let mut events = Vec::new();
        self.emitter.push_channel(&mut events, channel, delta);
        StreamStep::progress(self, events, true, true)
    }

    fn tool_index_for(&mut self, output_index: u32) -> u32 {
        *self
            .tool_index_by_output
            .entry(output_index)
            .or_insert_with(|| {
                let idx = self.next_tool_index;
                self.next_tool_index = self.next_tool_index.saturating_add(1);
                idx
            })
    }

    fn finalize_terminal(
        self: Box<Self>,
        response: Response,
        expected: ResponseStatus,
        raw: &[u8],
    ) -> StreamStep<Box<Self>> {
        let Self {
            emitter,
            ctx,
            response_id,
            received_at,
            parsed_tool_inputs,
            completed_reasoning,
            refusal,
            mut last_usage,
            ..
        } = *self;
        let extras = probe_usage_extras(raw, true);
        let mut events = Vec::new();
        if let Some(u) = response_usage(&response, &extras) {
            last_usage = Some(u);
            emitter.push_usage(&mut events, u);
        }
        let terminal = match finalize_responses_output(
            response,
            expected,
            &extras,
            parsed_tool_inputs,
            completed_reasoning,
            &refusal,
            &ctx,
            response_id,
            received_at,
            emitter.message_chunks_emitted,
        ) {
            Ok(parts) => StreamTerminal::Completed(Box::new(parts)),
            Err(error) => StreamTerminal::Failed {
                error,
                received_usage: last_usage,
            },
        };
        StreamStep::terminal(events, terminal, last_usage)
    }

    pub(crate) fn finish_eof(self: Box<Self>) -> TerminalStep {
        let received_usage = self.last_usage;
        TerminalStep {
            events: Vec::new(),
            terminal: StreamTerminal::Failed {
                error: TransportError::IncompleteStream {
                    frames_delivered: self.frames_seen,
                    detail: "OpenAI Responses stream ended before terminal response event"
                        .to_owned(),
                },
                received_usage,
            },
            received_usage,
        }
    }
}

pub(crate) fn decode_unary(
    ctx: &ProtocolDecodeContext,
    received_at: Timestamp,
    body: &[u8],
) -> Result<CompletedParts, Box<UnaryDecodeFailure>> {
    let extras = probe_usage_extras(body, false);
    let response: Response = match serde_json::from_slice::<Response>(body) {
        Ok(resp) => resp,
        Err(decode_err) => {
            let received_usage = match serde_json::from_slice::<UsageProbe<ResponseUsage>>(body) {
                Ok(p) => p
                    .usage
                    .as_ref()
                    .map(|u| responses_usage_to_usage(u, &extras, 0)),
                Err(err) => {
                    tracing::trace!(%err, "failed to extract fallback usage");
                    None
                }
            };
            let error = probe_openai_in_stream_error(body).unwrap_or_else(|| {
                protocol_err(format!("failed to decode Responses Response: {decode_err}"))
            });
            return Err(Box::new(UnaryDecodeFailure {
                error,
                received_usage,
            }));
        }
    };
    let usage = response_usage(&response, &extras);
    let status = response.status;
    if status == ResponseStatus::Failed || response.error.is_some() {
        let error = if status == ResponseStatus::Failed {
            failed_response_error(response.error)
        } else {
            probe_openai_in_stream_error(body)
                .unwrap_or_else(|| failed_response_error(response.error))
        };
        return Err(Box::new(UnaryDecodeFailure {
            error,
            received_usage: usage,
        }));
    }
    if status == ResponseStatus::Cancelled {
        return Err(Box::new(UnaryDecodeFailure {
            error: cancelled_response_error(),
            received_usage: usage,
        }));
    }
    finalize_responses_output(
        response,
        status,
        &extras,
        HashMap::new(),
        BTreeMap::new(),
        "",
        ctx,
        ResponseId::now_v7(),
        received_at,
        0,
    )
    .map_err(|error| {
        Box::new(UnaryDecodeFailure {
            error,
            received_usage: usage,
        })
    })
}

#[allow(clippy::too_many_arguments)]
fn finalize_responses_output(
    mut response: Response,
    status: ResponseStatus,
    extras: &ResponsesUsageExtras,
    mut parsed_tool_inputs: HashMap<ToolCallId, ToolInput>,
    completed_reasoning: BTreeMap<u32, TypesReasoningItem>,
    streamed_refusal: &str,
    ctx: &ProtocolDecodeContext,
    response_id: ResponseId,
    received_at: Timestamp,
    message_chunks_emitted: u64,
) -> Result<CompletedParts, TransportError> {
    if status == ResponseStatus::Completed && response.status != ResponseStatus::Completed {
        return Err(protocol_err(format!(
            "response.completed carried status {:?}",
            response.status
        )));
    }
    let server_tool_calls = count_server_tool_calls(&response.output);
    let mut stop_message: Option<String> = None;
    let stop_reason = match status {
        ResponseStatus::Completed => {
            let (mut has_text, mut has_refusal) = (false, !streamed_refusal.is_empty());
            for item in &response.output {
                if let ProtoOutputItem::Message { content, .. } = item {
                    for part in content {
                        match part {
                            ProtoOutputContent::OutputText { text, .. } => {
                                has_text |= !text.is_empty()
                            }
                            ProtoOutputContent::Refusal { refusal } => {
                                has_refusal = true;
                                if stop_message.is_none() && !refusal.is_empty() {
                                    stop_message = Some(refusal.clone());
                                }
                            }
                            _ => {}
                        }
                    }
                }
            }
            if has_refusal && !has_text {
                if stop_message.is_none() && !streamed_refusal.is_empty() {
                    stop_message = Some(streamed_refusal.to_owned());
                }
                response
                    .output
                    .retain(|i| !matches!(i, ProtoOutputItem::FunctionCall { .. }));
                Some(StopReason::Refusal)
            } else {
                let (mut calls, mut has_client_search) = (HashSet::new(), false);
                for item in &response.output {
                    if let ProtoOutputItem::ToolSearchCall {
                        execution: ToolSearchExecution::Client,
                        call_id: Some(_),
                        ..
                    } = item
                    {
                        has_client_search = true;
                        continue;
                    }
                    let ProtoOutputItem::FunctionCall {
                        call_id,
                        name,
                        arguments,
                        status: st,
                        ..
                    } = item
                    else {
                        continue;
                    };
                    let (cid_s, nm_s, args_s) = (
                        call_id.as_deref().unwrap_or(""),
                        name.as_deref().unwrap_or(""),
                        arguments.as_deref().unwrap_or(""),
                    );
                    let valid = match (parse_tool_call_id(cid_s), parse_tool_name(nm_s)) {
                        (Some(cid), Some(_))
                            if !st.as_deref().is_some_and(|v| v != "completed") =>
                        {
                            match parsed_tool_inputs.entry(cid) {
                                Entry::Occupied(_) => true,
                                Entry::Vacant(slot) => {
                                    match serde_json::from_str::<Value>(args_s) {
                                        Ok(v) if v.is_object() => {
                                            slot.insert(ToolInput::new(v));
                                            true
                                        }
                                        Ok(_) => false,
                                        Err(err) => {
                                            tracing::trace!(%err, call_id = cid_s, "invalid function call arguments JSON");
                                            false
                                        }
                                    }
                                }
                            }
                        }
                        _ => false,
                    };
                    if !valid {
                        return Err(protocol_err(format!(
                            "invalid function call `{nm_s}` (`{cid_s}`) in completed Responses output"
                        )));
                    }
                    if !calls.insert(cid_s) {
                        return Err(protocol_err(format!(
                            "duplicate tool call_id `{cid_s}` in completed Responses output"
                        )));
                    }
                }
                Some(if calls.is_empty() && !has_client_search {
                    StopReason::EndTurn
                } else {
                    StopReason::ToolUse
                })
            }
        }
        ResponseStatus::Incomplete => {
            let reason = response
                .incomplete_details
                .as_ref()
                .and_then(|v| v.reason.as_ref().map(|r| r.as_str()))
                .unwrap_or("incomplete");
            let mapped = match reason {
                "content_filter" => StopReason::ContentFilter,
                "max_output_tokens" => StopReason::MaxTokens,
                "max_messages" | "steered" | "max_time_limit" => {
                    stop_message = Some(reason.to_owned());
                    StopReason::EndTurn
                }
                _ => {
                    return Err(TransportError::StreamError {
                        error_type: "response.incomplete".to_owned(),
                        message: if reason.is_empty() {
                            "incomplete"
                        } else {
                            reason
                        }
                        .to_owned(),
                        code: (reason == "max_prompt_tokens")
                            .then(|| ApiErrorCode::parse("context_length_exceeded")),
                        retryable: false,
                    });
                }
            };
            let allow_inc = reason == "max_output_tokens";
            response.output.retain(|item| match item {
                ProtoOutputItem::Message { status: ms, .. } => ms
                    .as_deref()
                    .is_none_or(|s| s == "completed" || (allow_inc && s == "incomplete")),
                ProtoOutputItem::Reasoning { .. }
                | ProtoOutputItem::FunctionCall { .. }
                | ProtoOutputItem::ToolSearchCall { .. }
                | ProtoOutputItem::ToolSearchOutput { .. } => true,
                _ => false,
            });
            Some(mapped)
        }
        other => {
            return Err(protocol_err(format!(
                "Responses request ended with unexpected status {other:?}"
            )));
        }
    };

    let usage = response
        .usage
        .as_ref()
        .map(|u| responses_usage_to_usage(u, extras, server_tool_calls));
    let id = parse_provider_message_id(&response.id);
    let model_id = response.model.as_deref().map_or_else(
        || ctx.model_id.clone(),
        |r| parse_model_id(r, &ctx.model_id),
    );
    let reply_effort = response
        .reasoning
        .as_ref()
        .and_then(|r| r.effort.as_ref().map(|e| e.as_str()))
        .and_then(|e| match e.parse::<ReasoningEffort>() {
            Ok(p) => Some(p),
            Err(err) => {
                tracing::trace!(%err, raw = e, "ignoring unknown reasoning effort");
                None
            }
        })
        .unwrap_or(ctx.reasoning_effort);
    let fingerprint = parse_model_fingerprint(
        response
            .metadata
            .as_ref()
            .and_then(|m| m.get("system_fingerprint").map(String::as_str)),
    );

    let mut native: Vec<TypesOutputItem> = response
        .output
        .into_iter()
        .map(convert_proto_output_item)
        .collect();
    if !native
        .iter()
        .any(|i| matches!(i, TypesOutputItem::Reasoning(_)))
        && !completed_reasoning.is_empty()
    {
        let mut merged: Vec<TypesOutputItem> = completed_reasoning
            .into_values()
            .map(TypesOutputItem::Reasoning)
            .collect();
        merged.extend(native);
        native = merged;
    }

    let (mut projected, mut pending, mut phase, mut saw_refusal, mut malformed) =
        (Vec::new(), None, None, false, Vec::new());
    let flush = |pending: &mut Option<Vec<ContentBlock>>,
                 phase: &mut Option<AssistantPhase>,
                 out: &mut Vec<ConversationItem>| {
        if let Some(content) = pending.take() {
            let mut item = AssistantItem::new(
                response_id,
                received_at,
                model_id.clone(),
                ctx.reasoning_effort,
                content,
            )
            .with_reply_reasoning_effort(reply_effort);
            if let Some(ref pid) = id {
                item = item.with_provider_id(pid.clone());
            }
            if let Some(ref fp) = fingerprint {
                item = item.with_model_fingerprint(fp.clone());
            }
            if let Some(p) = phase.take() {
                item = item.with_phase(p);
            }
            out.push(ConversationItem::Assistant(item));
        }
    };

    for item in &native {
        match item {
            TypesOutputItem::Reasoning(r) => {
                flush(&mut pending, &mut phase, &mut projected);
                projected.push(ConversationItem::Reasoning(
                    ContextReasoningItem::from_responses(r.clone()),
                ));
            }
            TypesOutputItem::Message(m) => {
                if let Some(p) = m.phase {
                    phase = Some(p);
                }
                for part in &m.content {
                    match part {
                        TypesOutputContent::OutputText { text, .. } if !text.is_empty() => pending
                            .get_or_insert_with(Vec::new)
                            .push(ContentBlock::Text(Text::plain(text.as_str()))),
                        TypesOutputContent::Refusal { refusal } if !refusal.is_empty() => {
                            saw_refusal = true;
                            pending
                                .get_or_insert_with(Vec::new)
                                .push(ContentBlock::Refusal(RefusalContent::new(refusal.as_str())));
                        }
                        _ => {}
                    }
                }
            }
            TypesOutputItem::FunctionCall(fc) => {
                if let (Some(cid), Some(nm)) = (
                    fc.call_id.as_deref().and_then(parse_tool_call_id),
                    fc.name.as_deref().and_then(parse_tool_name),
                ) {
                    let parsed = match parsed_tool_inputs.remove(&cid) {
                        Some(inp) => Ok(inp),
                        None => fc
                            .arguments
                            .as_deref()
                            .ok_or_else(|| Arc::from("missing function call arguments"))
                            .and_then(|raw| parse_tool_arguments_object(raw, false)),
                    };
                    match parsed {
                        Ok(inp) => {
                            let mut tu = ToolUse::new(cid, nm, inp);
                            if let Some(raw) = fc.arguments.as_deref()
                                && !raw.is_empty()
                            {
                                tu = tu.with_raw_arguments(raw);
                            }
                            pending
                                .get_or_insert_with(Vec::new)
                                .push(ContentBlock::ToolUse(tu));
                        }
                        Err(detail) => malformed.push(MalformedToolCall {
                            tool_call_id: cid,
                            tool_name: nm,
                            detail,
                        }),
                    }
                }
            }
            other => {
                if let Some(kind) = output_item_to_backend_tool_kind(other) {
                    flush(&mut pending, &mut phase, &mut projected);
                    projected.push(ConversationItem::BackendToolCall(BackendToolCallItem::new(
                        kind,
                    )));
                }
            }
        }
    }
    if !streamed_refusal.is_empty() && !saw_refusal {
        pending
            .get_or_insert_with(Vec::new)
            .push(ContentBlock::Refusal(RefusalContent::new(streamed_refusal)));
    }
    flush(&mut pending, &mut phase, &mut projected);

    Ok(CompletedParts {
        items: vec![ConversationItem::ResponsesOutput(
            ResponsesOutputHistory::new(Arc::from(native), projected),
        )],
        malformed_tool_calls: malformed,
        usage,
        stop_reason,
        stop_message,
        stop_sequence: None,
        cost_usd_ticks: reported_cost_ticks(extras.cost_in_usd_ticks),
        message_chunks_emitted,
    })
}
