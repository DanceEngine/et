//! OpenAI Responses API 流式与整包解码状态机。

use std::collections::{BTreeMap, HashMap, HashSet};
use std::mem;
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
use crate::event::{MalformedToolCall, SamplerEvent, SamplingChannel, StopReason, Usage};
use crate::request::ProtocolDecodeContext;
use crate::stream::convert_responses::{convert_proto_output_item, convert_proto_reasoning};
use crate::stream::metadata::{
    contains_bytes, decode_openai_response, parse_model_fingerprint, parse_model_id,
    parse_provider_message_id, parse_tool_call_id, parse_tool_name, probe_openai_in_stream_error,
    reported_cost_ticks, trim_ascii_bytes,
};
use crate::stream::{CompletedParts, StreamStep, StreamTerminal, TerminalStep, UnaryDecodeFailure};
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
struct TopUsageExtrasProbe {
    #[serde(default)]
    usage: Option<ResponsesUsageExtras>,
}

#[derive(Deserialize)]
struct NestedResponseUsageProbe {
    #[serde(default)]
    response: Option<TopUsageExtrasProbe>,
}

#[derive(Deserialize)]
struct CancelledEnvelope {
    response: Box<Response>,
}

fn probe_usage_extras(raw: &[u8], nested: bool) -> ResponsesUsageExtras {
    if !contains_bytes(raw, b"context_details") && !contains_bytes(raw, b"cost_in_usd_ticks") {
        return ResponsesUsageExtras::default();
    }
    if nested {
        serde_json::from_slice::<NestedResponseUsageProbe>(raw)
            .ok()
            .and_then(|env| env.response)
            .and_then(|resp| resp.usage)
            .unwrap_or_default()
    } else {
        serde_json::from_slice::<TopUsageExtrasProbe>(raw)
            .ok()
            .and_then(|resp| resp.usage)
            .unwrap_or_default()
    }
}

/// 将 OpenAI Responses 原始用量转换为跨协议归一化 [`Usage`]（优先采用 `context_details` 实时上下文总量）。
#[must_use]
fn responses_usage_to_usage(
    usage: &ResponseUsage,
    extras: &ResponsesUsageExtras,
    server_tool_calls: u64,
) -> Usage {
    let total_tokens = match extras.context_details.as_ref() {
        Some(ctx) => {
            let context_total = ctx.input_tokens.saturating_add(ctx.output_tokens);
            if context_total > 0 {
                context_total
            } else {
                usage.total_tokens
            }
        }
        None => usage.total_tokens,
    };
    let cached_tokens = usage
        .input_tokens_details
        .as_ref()
        .map_or(0, |d| d.cached_tokens);
    let cache_write_tokens = usage
        .input_tokens_details
        .as_ref()
        .map_or(0, |d| d.cache_write_tokens);
    let reasoning_tokens = usage
        .output_tokens_details
        .as_ref()
        .map_or(0, |d| d.reasoning_tokens);
    Usage {
        prompt_tokens: usage.input_tokens,
        completion_tokens: usage.output_tokens,
        total_tokens,
        reasoning_tokens,
        cached_prompt_tokens: cached_tokens,
        cache_creation_prompt_tokens: cache_write_tokens,
        server_tool_calls,
    }
}

fn is_server_tool_output(item: &ProtoOutputItem) -> bool {
    matches!(
        item,
        ProtoOutputItem::WebSearchCall { .. }
            | ProtoOutputItem::CustomToolCall { .. }
            | ProtoOutputItem::CodeInterpreterCall { .. }
            | ProtoOutputItem::McpCall { .. }
            | ProtoOutputItem::FileSearchCall { .. }
            | ProtoOutputItem::ComputerCall { .. }
            | ProtoOutputItem::ImageGenerationCall { .. }
            | ProtoOutputItem::LocalShellCall { .. }
            | ProtoOutputItem::ShellCall { .. }
            | ProtoOutputItem::ApplyPatchCall { .. }
            | ProtoOutputItem::Program { .. }
            | ProtoOutputItem::MultiAgentCall { .. }
    )
}

fn count_server_tool_calls(output: &[ProtoOutputItem]) -> u64 {
    u64::try_from(
        output
            .iter()
            .filter(|item| is_server_tool_output(item))
            .count(),
    )
    .unwrap_or(u64::MAX)
}

fn backend_tool_identity(item: &ProtoOutputItem) -> Option<(&str, &str)> {
    match item {
        ProtoOutputItem::WebSearchCall { id, .. } => Some((id.as_str(), "web_search")),
        ProtoOutputItem::CustomToolCall {
            id, call_id, name, ..
        } => {
            let resolved_id = if !call_id.is_empty() {
                call_id.as_str()
            } else {
                id.as_deref().unwrap_or("")
            };
            let resolved_name = if name.is_empty() {
                "custom_tool"
            } else {
                name.as_str()
            };
            Some((resolved_id, resolved_name))
        }
        ProtoOutputItem::CodeInterpreterCall { id, .. } => Some((id.as_str(), "code_interpreter")),
        ProtoOutputItem::McpCall { id, name, .. } => {
            let resolved_name = if name.is_empty() {
                "mcp_call"
            } else {
                name.as_str()
            };
            Some((id.as_str(), resolved_name))
        }
        ProtoOutputItem::FileSearchCall { id, .. } => Some((id.as_str(), "file_search")),
        ProtoOutputItem::ImageGenerationCall { id, .. } => Some((id.as_str(), "image_generation")),
        ProtoOutputItem::ComputerCall { id, .. } => Some((id.as_str(), "computer_call")),
        ProtoOutputItem::LocalShellCall { id, .. } => Some((id.as_str(), "local_shell_call")),
        ProtoOutputItem::ShellCall { id, .. } => Some((id.as_str(), "shell_call")),
        ProtoOutputItem::ApplyPatchCall { id, .. } => Some((id.as_str(), "apply_patch_call")),
        ProtoOutputItem::Program { id, .. } => Some((id.as_str(), "program")),
        ProtoOutputItem::MultiAgentCall { id, .. } => Some((id.as_str(), "multi_agent_call")),
        _ => None,
    }
}

fn parse_backend_tool_ids(
    item: &ProtoOutputItem,
) -> Result<Option<(ToolCallId, ToolName)>, TransportError> {
    let Some((raw_id, raw_name)) = backend_tool_identity(item) else {
        return Ok(None);
    };
    let Some(call_id) = parse_tool_call_id(raw_id) else {
        return Err(TransportError::ProtocolDecode {
            detail: format!("Responses backend tool call `{raw_name}` missing required `id`"),
        });
    };
    let Some(name) = parse_tool_name(raw_name) else {
        return Err(TransportError::ProtocolDecode {
            detail: "Responses backend tool call missing non-empty name".to_owned(),
        });
    };
    Ok(Some((call_id, name)))
}

fn response_error(
    event: &str,
    code: Option<&str>,
    message: Option<String>,
    fallback: &str,
) -> TransportError {
    let parsed_code = code.filter(|c| !c.is_empty()).map(ApiErrorCode::parse);
    let retryable = is_recoverable_stream_error(event, parsed_code.as_ref());
    let resolved_message = match message {
        Some(text) if !text.is_empty() => text,
        _ => fallback.to_owned(),
    };
    TransportError::StreamError {
        error_type: event.to_owned(),
        message: resolved_message,
        code: parsed_code,
        retryable,
    }
}

fn failed_response_error(error: Option<ResponseError>) -> TransportError {
    match error {
        Some(err) => response_error(
            "response.failed",
            Some(&err.code),
            Some(err.message),
            "response failed",
        ),
        None => response_error("response.failed", None, None, "response failed"),
    }
}

fn validate_incomplete_status(
    status: ResponseStatus,
    raw_data: &[u8],
) -> Result<(), TransportError> {
    #[derive(Deserialize)]
    struct Envelope {
        response: Payload,
    }
    #[derive(Deserialize)]
    struct Payload {
        status: Option<ResponseStatus>,
    }

    if status == ResponseStatus::Incomplete {
        return Ok(());
    }
    if status == ResponseStatus::Unknown {
        let envelope: Envelope =
            serde_json::from_slice(raw_data).map_err(|err| TransportError::ProtocolDecode {
                detail: format!("failed to verify response.incomplete status: {err}"),
            })?;
        if envelope.response.status.is_none() {
            return Ok(());
        }
    }
    Err(TransportError::ProtocolDecode {
        detail: format!("response.incomplete carried status {status:?}"),
    })
}

fn output_item_to_backend_tool_kind(item: &TypesOutputItem) -> Option<BackendToolKind> {
    match item {
        TypesOutputItem::WebSearchCall(ws) => Some(BackendToolKind::WebSearch(ws.clone())),
        TypesOutputItem::CustomToolCall(ct) => {
            Some(BackendToolKind::from_custom_tool_call(ct.clone()))
        }
        TypesOutputItem::CodeInterpreterCall(ci) => {
            Some(BackendToolKind::CodeInterpreter(ci.clone()))
        }
        TypesOutputItem::FileSearchCall(v) => Some(BackendToolKind::Responses {
            call: Box::new(ResponsesToolCall::FileSearchCall(v.clone())),
        }),
        TypesOutputItem::ComputerCall(v) => Some(BackendToolKind::Responses {
            call: Box::new(ResponsesToolCall::ComputerCall(v.clone())),
        }),
        TypesOutputItem::ComputerCallOutput(v) => Some(BackendToolKind::Responses {
            call: Box::new(ResponsesToolCall::ComputerCallOutput(v.clone())),
        }),
        TypesOutputItem::ImageGenerationCall(v) => Some(BackendToolKind::Responses {
            call: Box::new(ResponsesToolCall::ImageGenerationCall(v.clone())),
        }),
        TypesOutputItem::LocalShellCall(v) => Some(BackendToolKind::Responses {
            call: Box::new(ResponsesToolCall::LocalShellCall(v.clone())),
        }),
        TypesOutputItem::LocalShellCallOutput(v) => Some(BackendToolKind::Responses {
            call: Box::new(ResponsesToolCall::LocalShellCallOutput(v.clone())),
        }),
        TypesOutputItem::ShellCall(v) => Some(BackendToolKind::Responses {
            call: Box::new(ResponsesToolCall::ShellCall(v.clone())),
        }),
        TypesOutputItem::ShellCallOutput(v) => Some(BackendToolKind::Responses {
            call: Box::new(ResponsesToolCall::ShellCallOutput(v.clone())),
        }),
        TypesOutputItem::ApplyPatchCall(v) => Some(BackendToolKind::Responses {
            call: Box::new(ResponsesToolCall::ApplyPatchCall(v.clone())),
        }),
        TypesOutputItem::ApplyPatchCallOutput(v) => Some(BackendToolKind::Responses {
            call: Box::new(ResponsesToolCall::ApplyPatchCallOutput(v.clone())),
        }),
        TypesOutputItem::McpCall(v) => Some(BackendToolKind::Responses {
            call: Box::new(ResponsesToolCall::McpCall(v.clone())),
        }),
        TypesOutputItem::McpListTools(v) => Some(BackendToolKind::Responses {
            call: Box::new(ResponsesToolCall::McpListTools(v.clone())),
        }),
        TypesOutputItem::McpApprovalRequest(v) => Some(BackendToolKind::Responses {
            call: Box::new(ResponsesToolCall::McpApprovalRequest(v.clone())),
        }),
        TypesOutputItem::McpApprovalResponse(v) => Some(BackendToolKind::Responses {
            call: Box::new(ResponsesToolCall::McpApprovalResponse(v.clone())),
        }),
        TypesOutputItem::CustomToolCallOutput(v) => Some(BackendToolKind::Responses {
            call: Box::new(ResponsesToolCall::CustomToolCallOutput(v.clone())),
        }),
        TypesOutputItem::Program(v) => Some(BackendToolKind::Responses {
            call: Box::new(ResponsesToolCall::Program(v.clone())),
        }),
        TypesOutputItem::ProgramOutput(v) => Some(BackendToolKind::Responses {
            call: Box::new(ResponsesToolCall::ProgramOutput(v.clone())),
        }),
        TypesOutputItem::ToolSearchCall(v) => Some(BackendToolKind::Responses {
            call: Box::new(ResponsesToolCall::ToolSearchCall(v.clone())),
        }),
        TypesOutputItem::ToolSearchOutput(v) => Some(BackendToolKind::Responses {
            call: Box::new(ResponsesToolCall::ToolSearchOutput(v.clone())),
        }),
        TypesOutputItem::MultiAgentCall(v) => Some(BackendToolKind::Responses {
            call: Box::new(ResponsesToolCall::MultiAgentCall(v.clone())),
        }),
        TypesOutputItem::MultiAgentCallOutput(v) => Some(BackendToolKind::Responses {
            call: Box::new(ResponsesToolCall::MultiAgentCallOutput(v.clone())),
        }),
        _ => None,
    }
}

/// 单请求独占的 OpenAI Responses 流式解码状态机。
pub(crate) struct ResponsesDecoder {
    request_id: RequestId,
    ctx: ProtocolDecodeContext,
    response_id: ResponseId,
    received_at: Timestamp,
    response_started_emitted: bool,
    first_token_emitted: bool,
    chunk_index: u64,
    message_chunks_emitted: u64,
    frames_seen: u64,
    tool_index_by_output: HashMap<u32, u32>,
    next_tool_index: u32,
    /// `OutputItemDone` 单遍解析后的函数调用参数缓存（终态 `finalize_responses_output` 直接移出，零重复解析）。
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
            request_id,
            ctx,
            response_id: ResponseId::now_v7(),
            received_at,
            response_started_emitted: false,
            first_token_emitted: false,
            chunk_index: 0,
            message_chunks_emitted: 0,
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
                    let model = match response.model.as_deref() {
                        Some(raw) => parse_model_id(raw, &self.ctx.model_id),
                        None => self.ctx.model_id.clone(),
                    };
                    let message_id = parse_provider_message_id(&response.id);
                    let (input_tokens, cache_read, cache_creation) =
                        response.usage.as_ref().map_or((0, 0, 0), |u| {
                            let details = u.input_tokens_details.as_ref();
                            (
                                u.input_tokens,
                                details.map_or(0, |d| d.cached_tokens),
                                details.map_or(0, |d| d.cache_write_tokens),
                            )
                        });
                    events.push(SamplerEvent::ResponseStarted {
                        request_id: self.request_id,
                        message_id,
                        model,
                        input_tokens,
                        cache_read_input_tokens: cache_read,
                        cache_creation_input_tokens: cache_creation,
                    });
                }
                if let Some(ref raw_usage) = response.usage {
                    let extras = probe_usage_extras(trimmed, true);
                    let normalized = responses_usage_to_usage(
                        raw_usage,
                        &extras,
                        count_server_tool_calls(&response.output),
                    );
                    self.last_usage = Some(normalized);
                    events.push(SamplerEvent::UsageReported {
                        request_id: self.request_id,
                        usage: normalized,
                    });
                }
                StreamStep::progress(self, events, true, false)
            }
            ResponsesStreamEvent::OutputTextDelta { delta, .. } => {
                if delta.is_empty() {
                    return StreamStep::idle(self);
                }
                let mut events = Vec::new();
                if !self.first_token_emitted {
                    self.first_token_emitted = true;
                    events.push(SamplerEvent::FirstToken {
                        request_id: self.request_id,
                    });
                }
                self.chunk_index = self.chunk_index.saturating_add(1);
                self.message_chunks_emitted = self.message_chunks_emitted.saturating_add(1);
                events.push(SamplerEvent::ChannelToken {
                    request_id: self.request_id,
                    channel: SamplingChannel::Text,
                    text: delta,
                    chunk_index: self.chunk_index,
                });
                StreamStep::progress(self, events, true, true)
            }
            ResponsesStreamEvent::ReasoningTextDelta { delta, .. }
            | ResponsesStreamEvent::ReasoningSummaryTextDelta { delta, .. } => {
                self.push_reasoning_delta(delta)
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
                let mut events = Vec::new();
                let mut content_frame = false;
                match *item {
                    ProtoOutputItem::FunctionCall {
                        call_id,
                        name,
                        arguments,
                        ..
                    } => {
                        let tool_index = self.tool_index_for(output_index);
                        content_frame = true;
                        if !self.first_token_emitted {
                            self.first_token_emitted = true;
                            events.push(SamplerEvent::FirstToken {
                                request_id: self.request_id,
                            });
                        }
                        let parsed_id = call_id.as_deref().and_then(parse_tool_call_id);
                        let parsed_name = name.as_deref().and_then(parse_tool_name);
                        let args_delta = arguments.filter(|s| !s.is_empty());
                        events.push(SamplerEvent::ToolCallDelta {
                            request_id: self.request_id,
                            tool_index,
                            id: parsed_id,
                            name: parsed_name,
                            arguments_delta: args_delta,
                        });
                    }
                    other => match parse_backend_tool_ids(&other) {
                        Ok(Some((call_id, name))) => {
                            events.push(SamplerEvent::BackendToolCallStarted {
                                request_id: self.request_id,
                                call_id,
                                name,
                            });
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
                let tool_index = self.tool_index_for(output_index);
                let mut events = Vec::new();
                if !self.first_token_emitted {
                    self.first_token_emitted = true;
                    events.push(SamplerEvent::FirstToken {
                        request_id: self.request_id,
                    });
                }
                events.push(SamplerEvent::ToolCallDelta {
                    request_id: self.request_id,
                    tool_index,
                    id: None,
                    name: None,
                    arguments_delta: Some(delta),
                });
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
                        if let (Some(call_id), Some(name), Some(raw)) = (
                            call_id.as_deref().and_then(parse_tool_call_id),
                            name.as_deref().and_then(parse_tool_name),
                            arguments.as_deref(),
                        ) && !call_status.as_deref().is_some_and(|s| s != "completed")
                            && let Ok(val) = serde_json::from_str::<Value>(raw)
                            && val.is_object()
                        {
                            let tool_index = self.tool_index_for(output_index);
                            let input = ToolInput::new(val);
                            self.parsed_tool_inputs
                                .insert(call_id.clone(), input.clone());
                            let tool_use = ToolUse::new(call_id, name, input)
                                .with_raw_arguments(raw);
                            events.push(SamplerEvent::ToolCallCompleted {
                                request_id: self.request_id,
                                tool_index,
                                tool_use,
                            });
                        }
                    }
                    ProtoOutputItem::Reasoning {
                        id,
                        summary,
                        content,
                        encrypted_content,
                        status,
                    } => {
                        let reasoning = convert_proto_reasoning(
                            id,
                            summary,
                            content,
                            encrypted_content,
                            status,
                        );
                        events.push(SamplerEvent::ReasoningCompleted {
                            request_id: self.request_id,
                            reasoning: ContextReasoningItem::from_responses(reasoning.clone()),
                        });
                        self.completed_reasoning.insert(output_index, reasoning);
                    }
                    other => match parse_backend_tool_ids(&other) {
                        Ok(Some((call_id, name))) => {
                            let result = match serde_json::to_value(&other) {
                                Ok(val) => Some(val),
                                Err(err) => {
                                    return StreamStep::failed(
                                        TransportError::ProtocolDecode {
                                            detail: format!(
                                                "failed to serialize Responses backend tool result: {err}"
                                            ),
                                        },
                                        self.last_usage,
                                    );
                                }
                            };
                            events.push(SamplerEvent::BackendToolCallCompleted {
                                request_id: self.request_id,
                                call_id,
                                name,
                                result,
                            });
                        }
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
                let extras = probe_usage_extras(trimmed, true);
                let usage = response
                    .usage
                    .as_ref()
                    .map(|raw_usage| {
                        responses_usage_to_usage(
                            raw_usage,
                            &extras,
                            count_server_tool_calls(&response.output),
                        )
                    })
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
            ResponsesStreamEvent::Metadata { .. }
            | ResponsesStreamEvent::OutputTextDone { .. }
            | ResponsesStreamEvent::OutputTextAnnotationAdded { .. }
            | ResponsesStreamEvent::RefusalDone { .. }
            | ResponsesStreamEvent::FunctionCallArgumentsDone { .. }
            | ResponsesStreamEvent::ContentPartAdded { .. }
            | ResponsesStreamEvent::ContentPartDone { .. }
            | ResponsesStreamEvent::ReasoningSummaryPartAdded { .. }
            | ResponsesStreamEvent::ReasoningSummaryPartDone { .. }
            | ResponsesStreamEvent::ReasoningSummaryTextDone { .. }
            | ResponsesStreamEvent::ReasoningTextDone { .. }
            | ResponsesStreamEvent::CustomToolCallInputDelta { .. }
            | ResponsesStreamEvent::CustomToolCallInputDone { .. }
            | ResponsesStreamEvent::AudioDelta { .. }
            | ResponsesStreamEvent::AudioDone { .. }
            | ResponsesStreamEvent::AudioTranscriptDelta { .. }
            | ResponsesStreamEvent::AudioTranscriptDone { .. }
            | ResponsesStreamEvent::WebSearchCallInProgress { .. }
            | ResponsesStreamEvent::WebSearchCallSearching { .. }
            | ResponsesStreamEvent::WebSearchCallCompleted { .. }
            | ResponsesStreamEvent::FileSearchCallInProgress { .. }
            | ResponsesStreamEvent::FileSearchCallSearching { .. }
            | ResponsesStreamEvent::FileSearchCallCompleted { .. }
            | ResponsesStreamEvent::CodeInterpreterCallInProgress { .. }
            | ResponsesStreamEvent::CodeInterpreterCallInterpreting { .. }
            | ResponsesStreamEvent::CodeInterpreterCallCompleted { .. }
            | ResponsesStreamEvent::CodeInterpreterCallCodeDelta { .. }
            | ResponsesStreamEvent::CodeInterpreterCallCodeDone { .. }
            | ResponsesStreamEvent::CompactionCompacting { .. }
            | ResponsesStreamEvent::ImageGenerationCallInProgress { .. }
            | ResponsesStreamEvent::ImageGenerationCallGenerating { .. }
            | ResponsesStreamEvent::ImageGenerationCallPartialImage { .. }
            | ResponsesStreamEvent::ImageGenerationCallCompleted { .. }
            | ResponsesStreamEvent::McpCallInProgress { .. }
            | ResponsesStreamEvent::McpCallCompleted { .. }
            | ResponsesStreamEvent::McpCallFailed { .. }
            | ResponsesStreamEvent::McpCallArgumentsDelta { .. }
            | ResponsesStreamEvent::McpCallArgumentsDone { .. }
            | ResponsesStreamEvent::McpListToolsInProgress { .. }
            | ResponsesStreamEvent::McpListToolsCompleted { .. }
            | ResponsesStreamEvent::McpListToolsFailed { .. }
            | ResponsesStreamEvent::ShellCallCommandAdded { .. }
            | ResponsesStreamEvent::ShellCallCommandDelta { .. }
            | ResponsesStreamEvent::ShellCallCommandDone { .. }
            | ResponsesStreamEvent::ShellCallOutputContentDelta { .. }
            | ResponsesStreamEvent::ShellCallOutputContentDone { .. } => {
                StreamStep::progress(self, Vec::new(), true, false)
            }
            ResponsesStreamEvent::Unknown => {
                if contains_bytes(trimmed, b"response.cancelled")
                    && let Ok(env) = serde_json::from_slice::<CancelledEnvelope>(trimmed)
                {
                    let extras = probe_usage_extras(trimmed, true);
                    let usage = env
                        .response
                        .usage
                        .as_ref()
                        .map(|raw_usage| {
                            responses_usage_to_usage(
                                raw_usage,
                                &extras,
                                count_server_tool_calls(&env.response.output),
                            )
                        })
                        .or(self.last_usage);
                    return StreamStep::failed(
                        TransportError::StreamError {
                            error_type: "response.cancelled".to_owned(),
                            message: "OpenAI Responses server cancelled the response".to_owned(),
                            code: None,
                            retryable: false,
                        },
                        usage,
                    );
                }
                StreamStep::idle(self)
            }
        }
    }

    fn push_reasoning_delta(mut self: Box<Self>, delta: String) -> StreamStep<Box<Self>> {
        if delta.is_empty() {
            return StreamStep::idle(self);
        }
        let mut events = Vec::new();
        if !self.first_token_emitted {
            self.first_token_emitted = true;
            events.push(SamplerEvent::FirstToken {
                request_id: self.request_id,
            });
        }
        self.chunk_index = self.chunk_index.saturating_add(1);
        events.push(SamplerEvent::ChannelToken {
            request_id: self.request_id,
            channel: SamplingChannel::Reasoning,
            text: delta,
            chunk_index: self.chunk_index,
        });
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
        expected_status: ResponseStatus,
        raw_data: &[u8],
    ) -> StreamStep<Box<Self>> {
        let Self {
            request_id,
            ctx,
            response_id,
            received_at,
            message_chunks_emitted,
            parsed_tool_inputs,
            completed_reasoning,
            refusal,
            mut last_usage,
            ..
        } = *self;

        let extras = probe_usage_extras(raw_data, true);
        let mut events = Vec::new();
        if let Some(ref raw_usage) = response.usage {
            let normalized = responses_usage_to_usage(
                raw_usage,
                &extras,
                count_server_tool_calls(&response.output),
            );
            last_usage = Some(normalized);
            events.push(SamplerEvent::UsageReported {
                request_id,
                usage: normalized,
            });
        }

        let terminal = match finalize_responses_output(
            response,
            expected_status,
            &extras,
            parsed_tool_inputs,
            completed_reasoning,
            &refusal,
            &ctx,
            response_id,
            received_at,
            message_chunks_emitted,
        ) {
            Ok(parts) => StreamTerminal::Completed(Box::new(parts)),
            Err(err) => StreamTerminal::Failed {
                error: err,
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

/// 解码非流式 `UnaryBytes` 的 [`Response`]。
pub(crate) fn decode_unary(
    ctx: &ProtocolDecodeContext,
    received_at: Timestamp,
    body: &[u8],
) -> Result<CompletedParts, Box<UnaryDecodeFailure>> {
    let response: Response =
        decode_openai_response(body, "Responses Response").map_err(|error| {
            Box::new(UnaryDecodeFailure {
                error,
                received_usage: None,
            })
        })?;

    let extras = probe_usage_extras(body, false);
    let usage = response
        .usage
        .as_ref()
        .map(|u| responses_usage_to_usage(u, &extras, count_server_tool_calls(&response.output)));
    let status = response.status;
    if status == ResponseStatus::Failed {
        return Err(Box::new(UnaryDecodeFailure {
            error: failed_response_error(response.error),
            received_usage: usage,
        }));
    }
    if status == ResponseStatus::Cancelled {
        return Err(Box::new(UnaryDecodeFailure {
            error: TransportError::StreamError {
                error_type: "response.cancelled".to_owned(),
                message: "OpenAI Responses server cancelled the response".to_owned(),
                code: None,
                retryable: false,
            },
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
        return Err(TransportError::ProtocolDecode {
            detail: format!("response.completed carried status {:?}", response.status),
        });
    }

    let server_tool_calls = count_server_tool_calls(&response.output);
    let mut stop_message: Option<String> = None;
    let stop_reason: Option<StopReason> = match status {
        ResponseStatus::Completed => {
            let mut has_text = false;
            let mut has_refusal = !streamed_refusal.is_empty();
            for item in &response.output {
                if let ProtoOutputItem::Message { content, .. } = item {
                    for part in content {
                        match part {
                            ProtoOutputContent::OutputText { text, .. } => {
                                has_text |= !text.is_empty();
                            }
                            ProtoOutputContent::Refusal { refusal } => {
                                has_refusal = true;
                                if stop_message.is_none() && !refusal.is_empty() {
                                    stop_message = Some(refusal.clone());
                                }
                            }
                            ProtoOutputContent::SummaryText { .. }
                            | ProtoOutputContent::ReasoningText { .. }
                            | ProtoOutputContent::Unknown => {}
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
                    .retain(|item| !matches!(item, ProtoOutputItem::FunctionCall { .. }));
                Some(StopReason::Refusal)
            } else {
                let mut calls = HashSet::new();
                let mut has_client_tool_search = false;
                for item in &response.output {
                    if let ProtoOutputItem::ToolSearchCall {
                        execution, call_id, ..
                    } = item
                        && *execution == ToolSearchExecution::Client
                        && call_id.is_some()
                    {
                        has_client_tool_search = true;
                        continue;
                    }
                    let ProtoOutputItem::FunctionCall {
                        call_id,
                        name,
                        arguments,
                        status: call_status,
                        ..
                    } = item
                    else {
                        continue;
                    };
                    let call_id_str = call_id.as_deref().unwrap_or("");
                    let name_str = name.as_deref().unwrap_or("");
                    let args_str = arguments.as_deref().unwrap_or("");
                    let parsed_call_id = parse_tool_call_id(call_id_str);
                    let valid_call = if let (Some(cid), Some(_name)) =
                        (parsed_call_id.as_ref(), parse_tool_name(name_str))
                        && !call_status
                            .as_deref()
                            .is_some_and(|value| value != "completed")
                    {
                        if parsed_tool_inputs.contains_key(cid) {
                            true
                        } else if let Ok(val) = serde_json::from_str::<Value>(args_str)
                            && val.is_object()
                        {
                            parsed_tool_inputs.insert(cid.clone(), ToolInput::new(val));
                            true
                        } else {
                            false
                        }
                    } else {
                        false
                    };
                    if !valid_call {
                        return Err(TransportError::ProtocolDecode {
                            detail: format!(
                                "invalid function call `{name_str}` (`{call_id_str}`) in completed Responses output"
                            ),
                        });
                    }
                    if !calls.insert(call_id_str) {
                        return Err(TransportError::ProtocolDecode {
                            detail: format!(
                                "duplicate tool call_id `{call_id_str}` in completed Responses output"
                            ),
                        });
                    }
                }
                if calls.is_empty() && !has_client_tool_search {
                    Some(StopReason::EndTurn)
                } else {
                    Some(StopReason::ToolUse)
                }
            }
        }
        ResponseStatus::Incomplete => {
            let reason = response
                .incomplete_details
                .as_ref()
                .and_then(|value| value.reason.as_ref())
                .map_or("incomplete", |value| value.as_str());
            let mapped = match reason {
                "content_filter" => StopReason::ContentFilter,
                "max_output_tokens" => StopReason::MaxTokens,
                "max_messages" | "steered" | "max_time_limit" => {
                    stop_message = Some(reason.to_owned());
                    StopReason::EndTurn
                }
                _ => {
                    let msg = if reason.is_empty() {
                        "incomplete"
                    } else {
                        reason
                    };
                    return Err(TransportError::StreamError {
                        error_type: "response.incomplete".to_owned(),
                        message: msg.to_owned(),
                        code: (reason == "max_prompt_tokens")
                            .then(|| ApiErrorCode::parse("context_length_exceeded")),
                        retryable: false,
                    });
                }
            };
            let allow_incomplete_message = reason == "max_output_tokens";
            response.output.retain(|item| match item {
                ProtoOutputItem::Message {
                    status: msg_status, ..
                } => msg_status.as_deref().is_none_or(|s| {
                    s == "completed" || (allow_incomplete_message && s == "incomplete")
                }),
                ProtoOutputItem::Reasoning { .. }
                | ProtoOutputItem::FunctionCall { .. }
                | ProtoOutputItem::ToolSearchCall { .. }
                | ProtoOutputItem::ToolSearchOutput { .. } => true,
                _ => false,
            });
            Some(mapped)
        }
        other => {
            return Err(TransportError::ProtocolDecode {
                detail: format!("Responses request ended with unexpected status {other:?}"),
            });
        }
    };

    let cost_usd_ticks = reported_cost_ticks(extras.cost_in_usd_ticks);
    let usage = response
        .usage
        .as_ref()
        .map(|u| responses_usage_to_usage(u, extras, server_tool_calls));
    let id = parse_provider_message_id(&response.id);
    let model_id = match response.model.as_deref() {
        Some(raw) => parse_model_id(raw, &ctx.model_id),
        None => ctx.model_id.clone(),
    };
    let reply_reasoning_effort = response
        .reasoning
        .as_ref()
        .and_then(|r| r.effort.as_ref())
        .and_then(|effort| effort.as_str().parse::<ReasoningEffort>().ok())
        .unwrap_or(ctx.reasoning_effort);
    let model_fingerprint = parse_model_fingerprint(
        response
            .metadata
            .as_ref()
            .and_then(|m| m.get("system_fingerprint").map(String::as_str)),
    );

    let mut native_output: Vec<TypesOutputItem> = response
        .output
        .into_iter()
        .map(convert_proto_output_item)
        .collect();
    let has_reasoning_in_output = native_output
        .iter()
        .any(|item| matches!(item, TypesOutputItem::Reasoning(_)));
    if !has_reasoning_in_output && !completed_reasoning.is_empty() {
        let mut merged: Vec<TypesOutputItem> = completed_reasoning
            .into_values()
            .map(TypesOutputItem::Reasoning)
            .collect();
        merged.extend(native_output);
        native_output = merged;
    }

    let mut projected_items: Vec<ConversationItem> = Vec::new();
    let mut pending_assistant_blocks: Vec<ContentBlock> = Vec::new();
    let mut pending_phase: Option<AssistantPhase> = None;
    let mut saw_refusal_block = false;
    let mut malformed_tool_calls: Vec<MalformedToolCall> = Vec::new();

    let build_assistant = |content: Vec<ContentBlock>, phase: Option<AssistantPhase>| {
        let mut assistant = AssistantItem::new(
            response_id,
            received_at,
            model_id.clone(),
            ctx.reasoning_effort,
            content,
        )
        .with_reply_reasoning_effort(reply_reasoning_effort);
        if let Some(ref provider_id) = id {
            assistant = assistant.with_provider_id(provider_id.clone());
        }
        if let Some(ref fp) = model_fingerprint {
            assistant = assistant.with_model_fingerprint(fp.clone());
        }
        if let Some(p) = phase {
            assistant = assistant.with_phase(p);
        }
        assistant
    };

    for output_item in &native_output {
        match output_item {
            TypesOutputItem::Reasoning(reasoning) => {
                if !pending_assistant_blocks.is_empty() {
                    let flushed = mem::take(&mut pending_assistant_blocks);
                    projected_items.push(ConversationItem::Assistant(build_assistant(
                        flushed,
                        pending_phase.take(),
                    )));
                }
                projected_items.push(ConversationItem::Reasoning(
                    ContextReasoningItem::from_responses(reasoning.clone()),
                ));
            }
            TypesOutputItem::Message(message) => {
                if let Some(p) = message.phase {
                    pending_phase = Some(p);
                }
                for part in &message.content {
                    match part {
                        TypesOutputContent::OutputText { text, .. } if !text.is_empty() => {
                            pending_assistant_blocks
                                .push(ContentBlock::Text(Text::plain(text.as_str())));
                        }
                        TypesOutputContent::Refusal { refusal } if !refusal.is_empty() => {
                            saw_refusal_block = true;
                            pending_assistant_blocks
                                .push(ContentBlock::Refusal(RefusalContent::new(refusal.as_str())));
                        }
                        _ => {}
                    }
                }
            }
            TypesOutputItem::FunctionCall(fc) => {
                if let (Some(call_id), Some(name)) = (
                    fc.call_id.as_deref().and_then(parse_tool_call_id),
                    fc.name.as_deref().and_then(parse_tool_name),
                ) {
                    let cached_input = parsed_tool_inputs.remove(&call_id);
                    let parsed = match cached_input {
                        Some(input) => Ok(input),
                        None => match fc.arguments.as_deref() {
                            Some(raw) => match serde_json::from_str::<Value>(raw) {
                                Ok(val) if val.is_object() => Ok(ToolInput::new(val)),
                                Ok(_) => Err(Arc::from("function call arguments JSON must be an object")),
                                Err(err) => Err(Arc::from(err.to_string())),
                            },
                            None => Err(Arc::from("missing function call arguments")),
                        },
                    };
                    match parsed {
                        Ok(input) => {
                            let mut tool_use = ToolUse::new(call_id, name, input);
                            if let Some(raw_args) = fc.arguments.as_deref()
                                && !raw_args.is_empty()
                            {
                                tool_use = tool_use.with_raw_arguments(raw_args);
                            }
                            pending_assistant_blocks.push(ContentBlock::ToolUse(tool_use));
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
            }
            other => {
                if let Some(kind) = output_item_to_backend_tool_kind(other) {
                    if !pending_assistant_blocks.is_empty() {
                        let flushed = mem::take(&mut pending_assistant_blocks);
                        projected_items.push(ConversationItem::Assistant(build_assistant(
                            flushed,
                            pending_phase.take(),
                        )));
                    }
                    projected_items.push(ConversationItem::BackendToolCall(
                        BackendToolCallItem::new(kind),
                    ));
                }
            }
        }
    }

    if !streamed_refusal.is_empty() && !saw_refusal_block {
        pending_assistant_blocks.push(ContentBlock::Refusal(RefusalContent::new(streamed_refusal)));
    }

    if !pending_assistant_blocks.is_empty() {
        projected_items.push(ConversationItem::Assistant(build_assistant(
            pending_assistant_blocks,
            pending_phase,
        )));
    }

    let native_arc: Arc<[TypesOutputItem]> = Arc::from(native_output);
    let items = vec![ConversationItem::ResponsesOutput(
        ResponsesOutputHistory::new(native_arc, projected_items),
    )];

    Ok(CompletedParts {
        items,
        malformed_tool_calls,
        usage,
        stop_reason,
        stop_message,
        stop_sequence: None,
        cost_usd_ticks,
        message_chunks_emitted,
    })
}
