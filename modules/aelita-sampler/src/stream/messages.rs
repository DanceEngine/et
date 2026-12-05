//! Anthropic Messages API 流式与整包解码状态机。

use std::collections::BTreeMap;
use std::sync::Arc;

use aelita_protocol::anthropic::types::content::{
    CompactionBlock as ProtoCompactionBlock, ContentBlock as ProtoContentBlock, McpToolUseBlock,
    RawMessage, RedactedThinkingBlock as ProtoRedactedThinkingBlock, ServerToolUseBlock,
    TextBlock as ProtoTextBlock, ThinkingBlock as ProtoThinkingBlock,
    ToolUseBlock as ProtoToolUseBlock,
};
use aelita_protocol::anthropic::types::error::{ErrorObject, ErrorResponse};
use aelita_protocol::anthropic::types::event::{
    ContentBlockDelta, MessageDelta, MessageDeltaUsage, StopReason as ProtoStopReason,
    StreamErrorEvent, StreamEvent,
};
use aelita_protocol::anthropic::types::usage::Usage as ProtoMessagesUsage;
use aelita_types::anthropic::{
    MessagesContentBlock, RedactedThinkingBlock as TypesRedactedThinkingBlock,
    ThinkingBlock as TypesThinkingBlock,
};
use aelita_types::basic_types::{ContentBlock, Text, Thinking, ToolInput, ToolUse};
use aelita_types::context::{AssistantItem, ConversationItem, MessagesPauseHistory, ReasoningItem};
use aelita_types::id::{ResponseId, Timestamp, ToolCallId, ToolName};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::error::{ApiErrorCode, TransportError, is_recoverable_stream_error};
use crate::event::{SamplerEvent, SamplingChannel, StopReason, Usage};
use crate::request::ProtocolDecodeContext;
use crate::stream::convert_messages::convert_proto_block;
use crate::stream::metadata::{
    parse_container_id, parse_model_id, parse_provider_message_id, parse_tool_call_id,
    parse_tool_name, probe_openai_in_stream_error, protocol_err, trim_ascii_bytes,
};
use crate::stream::{
    CompletedParts, StreamEmitter, StreamStep, StreamTerminal, TerminalStep, UnaryDecodeFailure,
};
use crate::types::RequestId;

type FrameUpdate = Option<(Vec<SamplerEvent>, bool)>;

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum MessagesExtensionEvent {
    MessageContainer {
        id: String,
    },
    ServerContentBlockStart {
        index: u32,
        content_block: Value,
    },
    #[serde(other)]
    Other,
}

enum HostedToolBlock {
    Server(ServerToolUseBlock),
    Mcp(McpToolUseBlock),
}

impl HostedToolBlock {
    fn id_and_name(&self) -> (&str, &str) {
        match self {
            Self::Server(b) => (&b.id, &b.name),
            Self::Mcp(b) => (&b.id, &b.name),
        }
    }
    fn partial_json_mut(&mut self) -> &mut String {
        match self {
            Self::Server(b) => &mut b.partial_json,
            Self::Mcp(b) => &mut b.partial_json,
        }
    }
    fn apply_partial_json(&mut self) -> Result<(), serde_json::Error> {
        let (partial, target) = match self {
            Self::Server(b) => (b.partial_json.as_str(), &mut b.input),
            Self::Mcp(b) => (b.partial_json.as_str(), &mut b.input),
        };
        if !partial.is_empty() {
            *target = Value::Object(serde_json::from_str::<Map<String, Value>>(partial)?);
        }
        Ok(())
    }
    fn serialize_value(&self) -> Option<Value> {
        match self {
            Self::Server(b) => serialize_backend_result(b),
            Self::Mcp(b) => serialize_backend_result(b),
        }
    }
    fn into_proto(self) -> ProtoContentBlock {
        match self {
            Self::Server(b) => ProtoContentBlock::ServerToolUse(b),
            Self::Mcp(b) => ProtoContentBlock::McpToolUse(b),
        }
    }
}

enum BlockState {
    Text(ProtoTextBlock),
    ToolUse {
        tool_index: u32,
        block: ProtoToolUseBlock,
    },
    Thinking {
        thinking: String,
        signature: String,
        signature_replaced: bool,
    },
    RedactedThinking(String),
    HostedTool(HostedToolBlock),
    Compaction(ProtoCompactionBlock),
    Whole(ProtoContentBlock),
    RawServer {
        content: Value,
        input_delta: String,
    },
}

enum ClosedBlock {
    Proto(ProtoContentBlock),
    RawServer(Value),
}

#[must_use]
pub(crate) fn messages_usage_to_usage(u: &ProtoMessagesUsage) -> Usage {
    let (cr, cc) = (
        u.cache_read_input_tokens.unwrap_or(0),
        u.cache_creation_input_tokens.unwrap_or(0),
    );
    let prompt_tokens = u.input_tokens.saturating_add(cr).saturating_add(cc);
    Usage {
        prompt_tokens,
        completion_tokens: u.output_tokens,
        total_tokens: prompt_tokens.saturating_add(u.output_tokens),
        reasoning_tokens: u
            .output_tokens_details
            .as_ref()
            .map_or(0, |d| d.thinking_tokens),
        cached_prompt_tokens: cr,
        cache_creation_prompt_tokens: cc,
        server_tool_calls: u.server_tool_use.as_ref().map_or(0, |s| {
            s.web_search_requests.saturating_add(s.web_fetch_requests)
        }),
    }
}

fn messages_stream_error(error: ErrorObject) -> TransportError {
    let error_type = error.error_type.as_str().to_owned();
    let detail_code = error
        .details
        .as_ref()
        .and_then(|d| d.get("error_code"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    let code = detail_code
        .or_else(|| (!error_type.is_empty()).then_some(error_type.as_str()))
        .map(ApiErrorCode::parse);
    let retryable = is_recoverable_stream_error(&error_type, code.as_ref());
    TransportError::StreamError {
        error_type,
        message: error.message,
        code,
        retryable,
    }
}

fn parse_sse_error_event(trimmed: &[u8]) -> TransportError {
    if let Ok(ev) = serde_json::from_slice::<StreamErrorEvent>(trimmed) {
        return messages_stream_error(ev.error);
    }
    if let Ok(resp) = serde_json::from_slice::<ErrorResponse>(trimmed) {
        return messages_stream_error(resp.error);
    }
    if let Ok(obj) = serde_json::from_slice::<ErrorObject>(trimmed) {
        return messages_stream_error(obj);
    }
    probe_openai_in_stream_error(trimmed).unwrap_or_else(|| TransportError::StreamError {
        error_type: "error".to_owned(),
        message: String::from_utf8_lossy(trimmed).into_owned(),
        code: None,
        retryable: false,
    })
}

fn has_visible_text_block(blocks: &[ClosedBlock]) -> bool {
    blocks
        .iter()
        .any(|b| matches!(b, ClosedBlock::Proto(ProtoContentBlock::Text(t)) if !t.text.is_empty()))
}

fn extract_server_block_identity(content: &Value) -> Option<(ToolCallId, ToolName)> {
    let raw_id = content.get("id").and_then(Value::as_str)?;
    let raw_name = content
        .get("name")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            content
                .get("type")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
        })?;
    Some((parse_tool_call_id(raw_id)?, parse_tool_name(raw_name)?))
}

fn serialize_backend_result<T: Serialize>(value: &T) -> Option<Value> {
    serde_json::to_value(value).map_or_else(
        |err| {
            tracing::debug!(%err, "failed to serialize Anthropic backend block");
            None
        },
        Some,
    )
}

pub(crate) struct MessagesDecoder {
    emitter: StreamEmitter,
    ctx: ProtocolDecodeContext,
    response_id: ResponseId,
    received_at: Timestamp,
    frames_seen: u64,
    message: Option<RawMessage>,
    active_blocks: BTreeMap<u32, BlockState>,
    closed_blocks: BTreeMap<u32, ClosedBlock>,
    container_id: Option<String>,
    invalid_tool_input: Option<serde_json::Error>,
    last_tool_had_json_delta: bool,
    next_tool_index: u32,
}

impl MessagesDecoder {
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
            frames_seen: 0,
            message: None,
            active_blocks: BTreeMap::new(),
            closed_blocks: BTreeMap::new(),
            container_id: None,
            invalid_tool_input: None,
            last_tool_had_json_delta: false,
            next_tool_index: 0,
        }
    }

    pub(crate) fn received_usage(&self) -> Option<Usage> {
        self.message
            .as_ref()
            .map(|msg| messages_usage_to_usage(&msg.usage))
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
        if event_name == Some("error") {
            return StreamStep::failed(parse_sse_error_event(trimmed), self.received_usage());
        }
        let event: StreamEvent = match serde_json::from_slice(trimmed) {
            Ok(ev) => ev,
            Err(err) => {
                let err = probe_openai_in_stream_error(trimmed).unwrap_or_else(|| {
                    protocol_err(format!("failed to decode Anthropic StreamEvent: {err}"))
                });
                return StreamStep::failed(err, self.received_usage());
            }
        };
        self.frames_seen = self.frames_seen.saturating_add(1);
        let outcome: Result<FrameUpdate, TransportError> = match event {
            StreamEvent::MessageStart(ev) => Ok(self.on_message_start(ev.message)),
            StreamEvent::ContentBlockStart(ev) => {
                self.on_known_block_start(ev.index, ev.content_block)
            }
            StreamEvent::ContentBlockDelta(ev) => self.on_content_block_delta(ev.index, ev.delta),
            StreamEvent::ContentBlockStop(ev) => self.on_content_block_stop(ev.index),
            StreamEvent::MessageDelta(ev) => self.on_message_delta(ev.delta, ev.usage),
            StreamEvent::MessageStop => return self.on_message_stop(),
            StreamEvent::Ping => return StreamStep::idle(self),
            StreamEvent::Error(ev) => {
                return StreamStep::failed(messages_stream_error(ev.error), self.received_usage());
            }
            StreamEvent::Unknown => match serde_json::from_slice::<MessagesExtensionEvent>(trimmed)
            {
                Ok(MessagesExtensionEvent::MessageContainer { id }) => {
                    if !id.is_empty() {
                        self.container_id = Some(id);
                    }
                    Ok(Some((Vec::new(), false)))
                }
                Ok(MessagesExtensionEvent::ServerContentBlockStart {
                    index,
                    content_block,
                }) => self.on_server_block_start(index, content_block),
                Ok(MessagesExtensionEvent::Other) => return StreamStep::idle(self),
                Err(err) => {
                    tracing::trace!(%err, "ignoring unrecognized Anthropic extension event");
                    return StreamStep::idle(self);
                }
            },
        };
        match outcome {
            Ok(Some((events, content))) => StreamStep::progress(self, events, true, content),
            Ok(None) => StreamStep::idle(self),
            Err(err) => StreamStep::failed(err, self.received_usage()),
        }
    }

    fn on_message_start(&mut self, mut start: RawMessage) -> FrameUpdate {
        if start.model.is_empty() {
            self.ctx.model_id.as_str().clone_into(&mut start.model);
        }
        if let Some(ref c) = start.container
            && !c.id.is_empty()
        {
            self.container_id = Some(c.id.clone());
        }
        let mut events = Vec::with_capacity(2);
        self.emitter.push_response_started(
            &mut events,
            parse_provider_message_id(&start.id),
            parse_model_id(&start.model, &self.ctx.model_id),
            start.usage.input_tokens,
            start.usage.cache_read_input_tokens.unwrap_or(0),
            start.usage.cache_creation_input_tokens.unwrap_or(0),
        );
        self.emitter
            .push_usage(&mut events, messages_usage_to_usage(&start.usage));
        self.message = Some(start);
        Some((events, false))
    }

    fn check_new_block(&self, index: u32, label: &str) -> Result<(), TransportError> {
        if self.active_blocks.contains_key(&index) || self.closed_blocks.contains_key(&index) {
            return Err(protocol_err(format!(
                "Anthropic repeated {label} block start at index {index}"
            )));
        }
        Ok(())
    }

    fn on_server_block_start(
        &mut self,
        index: u32,
        content: Value,
    ) -> Result<FrameUpdate, TransportError> {
        self.check_new_block(index, "server")?;
        if let Ok(parsed) = ProtoContentBlock::deserialize(&content)
            && !matches!(parsed, ProtoContentBlock::Unknown)
        {
            return self.on_known_block_start(index, parsed);
        }
        let mut events = Vec::new();
        if let Some((id, name)) = extract_server_block_identity(&content) {
            self.emitter.push_backend_started(&mut events, id, name);
        }
        self.active_blocks.insert(
            index,
            BlockState::RawServer {
                content,
                input_delta: String::new(),
            },
        );
        Ok(Some((events, false)))
    }

    fn on_known_block_start(
        &mut self,
        index: u32,
        block: ProtoContentBlock,
    ) -> Result<FrameUpdate, TransportError> {
        self.check_new_block(index, "content")?;
        let (mut events, mut content_frame) = (Vec::new(), false);
        let start_hosted = |hosted: HostedToolBlock, events: &mut Vec<SamplerEvent>| {
            let (raw_id, raw_name) = hosted.id_and_name();
            if let (Some(id), Some(name)) = (parse_tool_call_id(raw_id), parse_tool_name(raw_name))
            {
                self.emitter.push_backend_started(events, id, name);
            }
            BlockState::HostedTool(hosted)
        };
        let state = match block {
            ProtoContentBlock::Text(tb) => {
                if !tb.text.is_empty() {
                    content_frame = true;
                    self.emitter
                        .push_channel(&mut events, SamplingChannel::Text, tb.text.clone());
                }
                BlockState::Text(tb)
            }
            ProtoContentBlock::ToolUse(tb) => {
                let id = parse_tool_call_id(&tb.id).ok_or_else(|| {
                    protocol_err(format!(
                        "Anthropic tool_use block at index {index} missing non-empty id"
                    ))
                })?;
                let name = parse_tool_name(&tb.name).ok_or_else(|| {
                    protocol_err(format!(
                        "Anthropic tool_use block at index {index} missing non-empty name"
                    ))
                })?;
                let tool_index = self.next_tool_index;
                self.next_tool_index = self.next_tool_index.saturating_add(1);
                content_frame = true;
                self.emitter
                    .push_tool_delta(&mut events, tool_index, Some(id), Some(name), None);
                BlockState::ToolUse {
                    tool_index,
                    block: tb,
                }
            }
            ProtoContentBlock::Thinking(tb) => {
                if !tb.thinking.is_empty() {
                    content_frame = true;
                    self.emitter.push_channel(
                        &mut events,
                        SamplingChannel::Reasoning,
                        tb.thinking.clone(),
                    );
                }
                BlockState::Thinking {
                    thinking: tb.thinking,
                    signature: tb.signature.unwrap_or_default(),
                    signature_replaced: false,
                }
            }
            ProtoContentBlock::RedactedThinking(r) => BlockState::RedactedThinking(r.data),
            ProtoContentBlock::ServerToolUse(b) => {
                start_hosted(HostedToolBlock::Server(b), &mut events)
            }
            ProtoContentBlock::McpToolUse(b) => start_hosted(HostedToolBlock::Mcp(b), &mut events),
            ProtoContentBlock::Compaction(c) => BlockState::Compaction(c),
            other => BlockState::Whole(other),
        };
        self.active_blocks.insert(index, state);
        Ok(Some((events, content_frame)))
    }

    fn on_content_block_delta(
        &mut self,
        index: u32,
        delta: ContentBlockDelta,
    ) -> Result<FrameUpdate, TransportError> {
        let (mut events, mut content_frame) = (Vec::new(), false);
        match delta {
            ContentBlockDelta::TextDelta(td) => {
                let Some(BlockState::Text(b)) = self.active_blocks.get_mut(&index) else {
                    return Err(protocol_err(format!(
                        "Anthropic text delta without an open text block at index {index}"
                    )));
                };
                if td.text.is_empty() {
                    return Ok(None);
                }
                b.text.push_str(&td.text);
                content_frame = true;
                self.emitter
                    .push_channel(&mut events, SamplingChannel::Text, td.text);
            }
            ContentBlockDelta::ThinkingDelta(td) => {
                let Some(BlockState::Thinking { thinking, .. }) =
                    self.active_blocks.get_mut(&index)
                else {
                    return Err(protocol_err(format!(
                        "Anthropic thinking delta without an open thinking block at index {index}"
                    )));
                };
                if td.thinking.is_empty() {
                    return Ok(None);
                }
                thinking.push_str(&td.thinking);
                content_frame = true;
                self.emitter
                    .push_channel(&mut events, SamplingChannel::Reasoning, td.thinking);
            }
            ContentBlockDelta::SignatureDelta(sd) => {
                let Some(BlockState::Thinking {
                    signature,
                    signature_replaced,
                    ..
                }) = self.active_blocks.get_mut(&index)
                else {
                    return Err(protocol_err(format!(
                        "Anthropic signature delta without an open thinking block at index {index}"
                    )));
                };
                if !*signature_replaced {
                    *signature = sd.signature;
                    *signature_replaced = true;
                } else {
                    signature.push_str(&sd.signature);
                }
            }
            ContentBlockDelta::InputJsonDelta(jd) => match self.active_blocks.get_mut(&index) {
                Some(BlockState::HostedTool(hosted)) => {
                    hosted.partial_json_mut().push_str(&jd.partial_json)
                }
                Some(BlockState::RawServer {
                    content,
                    input_delta,
                }) if content.get("input").is_some() => input_delta.push_str(&jd.partial_json),
                Some(BlockState::ToolUse { tool_index, block }) => {
                    if jd.partial_json.is_empty() {
                        return Ok(None);
                    }
                    block.partial_json.push_str(&jd.partial_json);
                    content_frame = true;
                    self.emitter.push_tool_delta(
                        &mut events,
                        *tool_index,
                        None,
                        None,
                        Some(jd.partial_json),
                    );
                }
                _ => {
                    return Err(protocol_err(format!(
                        "Anthropic input JSON delta without an open tool use block at index {index}"
                    )));
                }
            },
            ContentBlockDelta::CitationsDelta(cd) => {
                if let Some(BlockState::Text(b)) = self.active_blocks.get_mut(&index) {
                    b.citations.get_or_insert_with(Vec::new).push(cd.citation);
                }
            }
            ContentBlockDelta::CompactionDelta(cd) => {
                if let Some(BlockState::Compaction(b)) = self.active_blocks.get_mut(&index) {
                    if let Some(c) = cd.content {
                        b.content.get_or_insert_with(String::new).push_str(&c);
                    }
                    if let Some(e) = cd.encrypted_content {
                        b.encrypted_content
                            .get_or_insert_with(String::new)
                            .push_str(&e);
                    }
                }
            }
            ContentBlockDelta::Unknown => return Ok(None),
        }
        Ok(Some((events, content_frame)))
    }

    fn on_content_block_stop(&mut self, index: u32) -> Result<FrameUpdate, TransportError> {
        let block = self.active_blocks.remove(&index).ok_or_else(|| {
            protocol_err(format!(
                "Anthropic content block stop without an open block at index {index}"
            ))
        })?;
        let mut events = Vec::new();
        let closed = match block {
            BlockState::Text(b) => ClosedBlock::Proto(ProtoContentBlock::Text(b)),
            BlockState::Compaction(b) => ClosedBlock::Proto(ProtoContentBlock::Compaction(b)),
            BlockState::Whole(b) => ClosedBlock::Proto(b),
            BlockState::ToolUse {
                tool_index,
                mut block,
            } => {
                let had_delta = !block.partial_json.is_empty();
                if had_delta {
                    match serde_json::from_str::<Value>(&block.partial_json) {
                        Ok(parsed) => block.input = parsed,
                        Err(err) => {
                            self.invalid_tool_input = Some(err);
                            return Ok(Some((events, false)));
                        }
                    }
                }
                if block.input.is_object()
                    && let (Some(id), Some(name)) =
                        (parse_tool_call_id(&block.id), parse_tool_name(&block.name))
                {
                    let mut tu = ToolUse::new(id, name, ToolInput::new(block.input.clone()));
                    if had_delta {
                        tu = tu.with_raw_arguments(block.partial_json.as_str());
                    }
                    self.emitter
                        .push_tool_completed(&mut events, tool_index, tu);
                }
                self.last_tool_had_json_delta = had_delta;
                ClosedBlock::Proto(ProtoContentBlock::ToolUse(block))
            }
            BlockState::Thinking {
                thinking,
                signature,
                ..
            } => {
                let has_sig = !signature.is_empty();
                if !thinking.is_empty() || has_sig {
                    self.emitter.push_reasoning(
                        &mut events,
                        ReasoningItem::from_anthropic(TypesThinkingBlock::new(
                            thinking.clone(),
                            has_sig.then(|| signature.clone()),
                        )),
                    );
                }
                if !thinking.is_empty() && is_narration_signature(&signature) {
                    self.emitter.push_channel_raw(
                        &mut events,
                        SamplingChannel::Narration,
                        thinking.clone(),
                    );
                }
                ClosedBlock::Proto(ProtoContentBlock::Thinking(ProtoThinkingBlock {
                    thinking,
                    signature: has_sig.then_some(signature),
                }))
            }
            BlockState::RedactedThinking(data) => {
                if !data.is_empty() {
                    self.emitter.push_reasoning(
                        &mut events,
                        ReasoningItem::from_anthropic_redacted(TypesRedactedThinkingBlock::new(
                            data.clone(),
                        )),
                    );
                }
                ClosedBlock::Proto(ProtoContentBlock::RedactedThinking(
                    ProtoRedactedThinkingBlock { data },
                ))
            }
            BlockState::HostedTool(mut hosted) => {
                if let Err(err) = hosted.apply_partial_json() {
                    self.invalid_tool_input = Some(err);
                    return Ok(Some((events, false)));
                }
                let (raw_id, raw_name) = hosted.id_and_name();
                if let (Some(id), Some(name)) =
                    (parse_tool_call_id(raw_id), parse_tool_name(raw_name))
                {
                    self.emitter.push_backend_completed(
                        &mut events,
                        id,
                        name,
                        hosted.serialize_value(),
                    );
                }
                ClosedBlock::Proto(hosted.into_proto())
            }
            BlockState::RawServer {
                mut content,
                input_delta,
            } => {
                if !input_delta.is_empty() {
                    match serde_json::from_str::<Map<String, Value>>(&input_delta) {
                        Ok(parsed) => {
                            if let Some(slot) = content.get_mut("input") {
                                *slot = Value::Object(parsed);
                            }
                        }
                        Err(err) => {
                            self.invalid_tool_input = Some(err);
                            return Ok(Some((events, false)));
                        }
                    }
                }
                if let Some((id, name)) = extract_server_block_identity(&content) {
                    self.emitter.push_backend_completed(
                        &mut events,
                        id,
                        name,
                        Some(content.clone()),
                    );
                }
                ClosedBlock::RawServer(content)
            }
        };
        self.closed_blocks.insert(index, closed);
        Ok(Some((events, false)))
    }

    fn on_message_delta(
        &mut self,
        delta: MessageDelta,
        usage: MessageDeltaUsage,
    ) -> Result<FrameUpdate, TransportError> {
        let msg = self
            .message
            .as_mut()
            .ok_or_else(|| protocol_err("Anthropic message_delta before message_start"))?;
        if delta.stop_reason.is_some() {
            msg.stop_reason = delta.stop_reason;
        }
        if delta.stop_sequence.is_some() {
            msg.stop_sequence = delta.stop_sequence;
        }
        if delta.stop_details.is_some() {
            msg.stop_details = delta.stop_details;
        }
        if let Some(c) = delta.container {
            if !c.id.is_empty() {
                self.container_id = Some(c.id.clone());
            }
            msg.container = Some(c);
        }
        msg.usage.output_tokens = usage.output_tokens;
        if let Some(v) = usage.input_tokens {
            msg.usage.input_tokens = v;
        }
        if usage.cache_read_input_tokens.is_some() {
            msg.usage.cache_read_input_tokens = usage.cache_read_input_tokens;
        }
        if usage.cache_creation_input_tokens.is_some() {
            msg.usage.cache_creation_input_tokens = usage.cache_creation_input_tokens;
        }
        if usage.output_tokens_details.is_some() {
            msg.usage.output_tokens_details = usage.output_tokens_details;
        }
        if usage.server_tool_use.is_some() {
            msg.usage.server_tool_use = usage.server_tool_use;
        }
        let mut events = Vec::with_capacity(1);
        self.emitter
            .push_usage(&mut events, messages_usage_to_usage(&msg.usage));
        Ok(Some((events, false)))
    }

    fn on_message_stop(self: Box<Self>) -> StreamStep<Box<Self>> {
        let received_usage = self.received_usage();
        let Self {
            emitter,
            ctx,
            response_id,
            received_at,
            frames_seen,
            message,
            active_blocks,
            mut closed_blocks,
            invalid_tool_input,
            last_tool_had_json_delta,
            container_id,
            ..
        } = *self;
        let Some(response) = message else {
            return StreamStep::failed(
                protocol_err("Anthropic message_stop before message_start"),
                received_usage,
            );
        };
        let is_length = matches!(
            response.stop_reason,
            Some(ProtoStopReason::MaxTokens | ProtoStopReason::ModelContextWindowExceeded)
        );
        let mut dropped_incomplete_tool = invalid_tool_input.is_some();
        if let Some(err) = invalid_tool_input
            && !is_length
        {
            return StreamStep::failed(
                protocol_err(format!("invalid Anthropic tool_use JSON input: {err}")),
                received_usage,
            );
        }
        if response.stop_reason.is_none() {
            return StreamStep::failed(
                TransportError::IncompleteStream {
                    frames_delivered: frames_seen,
                    detail: "Anthropic message_stop without a stop reason".to_owned(),
                },
                received_usage,
            );
        }
        if !active_blocks.is_empty() {
            if !is_length {
                return StreamStep::failed(
                    TransportError::IncompleteStream {
                        frames_delivered: frames_seen,
                        detail: "Anthropic message_stop without closed content blocks".to_owned(),
                    },
                    received_usage,
                );
            }
            for (idx, block) in active_blocks {
                match block {
                    BlockState::Text(b) if !b.text.is_empty() => {
                        closed_blocks.insert(idx, ClosedBlock::Proto(ProtoContentBlock::Text(b)));
                    }
                    BlockState::Thinking {
                        thinking,
                        signature,
                        ..
                    } if !signature.is_empty() => {
                        closed_blocks.insert(
                            idx,
                            ClosedBlock::Proto(ProtoContentBlock::Thinking(ProtoThinkingBlock {
                                thinking,
                                signature: Some(signature),
                            })),
                        );
                    }
                    BlockState::ToolUse { .. } => dropped_incomplete_tool = true,
                    _ => {}
                }
            }
        }
        let terminal = match finalize_messages_response(
            response,
            closed_blocks.into_values().collect(),
            container_id,
            &ctx,
            response_id,
            received_at,
            emitter.message_chunks_emitted,
            dropped_incomplete_tool,
            !last_tool_had_json_delta,
        ) {
            Ok(parts) => StreamTerminal::Completed(Box::new(parts)),
            Err(error) => StreamTerminal::Failed {
                error,
                received_usage,
            },
        };
        StreamStep::terminal(Vec::new(), terminal, received_usage)
    }

    pub(crate) fn finish_eof(self: Box<Self>) -> TerminalStep {
        let received_usage = self.received_usage();
        TerminalStep {
            events: Vec::new(),
            terminal: StreamTerminal::Failed {
                error: TransportError::IncompleteStream {
                    frames_delivered: self.frames_seen,
                    detail: "Anthropic Messages stream ended before message_stop".to_owned(),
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
    let response: RawMessage = match serde_json::from_slice(body) {
        Ok(r) => r,
        Err(err) => {
            let error = match serde_json::from_slice::<ErrorResponse>(body) {
                Ok(r) => messages_stream_error(r.error),
                Err(e2) => {
                    tracing::trace!(%e2, "body is not Anthropic ErrorResponse");
                    protocol_err(format!("failed to decode Anthropic RawMessage: {err}"))
                }
            };
            return Err(Box::new(UnaryDecodeFailure {
                error,
                received_usage: None,
            }));
        }
    };
    let usage = Some(messages_usage_to_usage(&response.usage));
    finalize_messages_response(
        response,
        Vec::new(),
        None,
        ctx,
        ResponseId::now_v7(),
        received_at,
        0,
        false,
        false,
    )
    .map_err(|error| {
        Box::new(UnaryDecodeFailure {
            error,
            received_usage: usage,
        })
    })
}

#[allow(clippy::too_many_arguments)]
fn finalize_messages_response(
    response: RawMessage,
    extra_blocks: Vec<ClosedBlock>,
    container_override: Option<String>,
    ctx: &ProtocolDecodeContext,
    response_id: ResponseId,
    received_at: Timestamp,
    message_chunks_emitted: u64,
    dropped_incomplete_tool: bool,
    check_empty_tool_truncation: bool,
) -> Result<CompletedParts, TransportError> {
    let RawMessage {
        id: raw_id,
        container,
        content,
        model,
        stop_details,
        stop_reason,
        stop_sequence,
        usage: raw_usage,
        ..
    } = response;
    let stop_reason = stop_reason.ok_or_else(|| TransportError::IncompleteStream {
        frames_delivered: 0,
        detail: "Anthropic Messages response has no stop_reason".to_owned(),
    })?;
    let mut blocks: Vec<ClosedBlock> = content
        .into_iter()
        .map(ClosedBlock::Proto)
        .chain(extra_blocks)
        .collect();
    if dropped_incomplete_tool && !has_visible_text_block(&blocks) {
        return Err(TransportError::MaxTokensTruncation);
    }
    let is_length = matches!(
        stop_reason,
        ProtoStopReason::MaxTokens | ProtoStopReason::ModelContextWindowExceeded
    );
    if is_length
        && check_empty_tool_truncation
        && matches!(blocks.last(), Some(ClosedBlock::Proto(ProtoContentBlock::ToolUse(tu))) if tu.input.as_object().is_some_and(Map::is_empty))
    {
        if has_visible_text_block(&blocks) {
            blocks.pop();
        } else {
            return Err(TransportError::MaxTokensTruncation);
        }
    }

    let is_pause = matches!(stop_reason, ProtoStopReason::PauseTurn);
    let mut has_tool = false;
    let mut unified = Vec::with_capacity(if is_pause { 0 } else { blocks.len() });
    let mut native = Vec::with_capacity(blocks.len());
    for closed in blocks {
        match closed {
            ClosedBlock::Proto(proto) => {
                match &proto {
                    ProtoContentBlock::Text(t) if !is_pause && !t.text.is_empty() => {
                        unified.push(ContentBlock::Text(Text::plain(t.text.as_str())))
                    }
                    ProtoContentBlock::Thinking(t) if !is_pause => {
                        unified.push(ContentBlock::Thinking(Thinking::from_anthropic(
                            t.thinking.as_str(),
                            t.signature.as_deref(),
                        )))
                    }
                    ProtoContentBlock::RedactedThinking(r) if !is_pause => {
                        unified.push(ContentBlock::RedactedThinking(
                            TypesRedactedThinkingBlock::new(r.data.as_str()),
                        ))
                    }
                    ProtoContentBlock::ToolUse(tool) => {
                        has_tool = true;
                        if !tool.input.is_object() {
                            return Err(if is_length {
                                TransportError::MaxTokensTruncation
                            } else {
                                protocol_err("Anthropic tool_use input must be a JSON object")
                            });
                        }
                        let id = parse_tool_call_id(&tool.id).ok_or_else(|| {
                            protocol_err("Anthropic tool_use block missing non-empty id")
                        })?;
                        let name = parse_tool_name(&tool.name).ok_or_else(|| {
                            protocol_err("Anthropic tool_use block missing non-empty name")
                        })?;
                        if !is_pause {
                            let mut tu = ToolUse::new(id, name, ToolInput::new(tool.input.clone()));
                            if !tool.partial_json.is_empty() {
                                tu = tu.with_raw_arguments(tool.partial_json.as_str());
                            }
                            unified.push(ContentBlock::ToolUse(tu));
                        }
                    }
                    _ => {}
                }
                native.push(convert_proto_block(proto));
            }
            ClosedBlock::RawServer(val) => {
                match serde_json::from_value::<MessagesContentBlock>(val) {
                    Ok(n) => native.push(n),
                    Err(err) => tracing::debug!(%err, "dropping unconvertible raw server block"),
                }
            }
        }
    }
    if matches!(stop_reason, ProtoStopReason::ToolUse) && !has_tool {
        return Err(protocol_err(
            "Anthropic tool_use stop_reason without any tool_use block",
        ));
    }

    let unified_stop = match stop_reason {
        ProtoStopReason::EndTurn
        | ProtoStopReason::StopSequence
        | ProtoStopReason::Compaction
        | ProtoStopReason::Unknown(_) => StopReason::EndTurn,
        ProtoStopReason::MaxTokens | ProtoStopReason::ModelContextWindowExceeded => {
            StopReason::MaxTokens
        }
        ProtoStopReason::Refusal => StopReason::Refusal,
        ProtoStopReason::ToolUse => StopReason::ToolUse,
        ProtoStopReason::PauseTurn => StopReason::PauseTurn,
    };
    let stop_message = stop_details.and_then(|d| {
        d.explanation.filter(|s| !s.is_empty()).or_else(|| {
            d.category
                .map(|c| c.as_str().to_owned())
                .filter(|s| !s.is_empty())
        })
    });
    let native_arc: Arc<[MessagesContentBlock]> = Arc::from(native);
    let raw_container = container_override
        .as_deref()
        .or_else(|| container.as_ref().map(|c| c.id.as_str()));
    let items = if is_pause {
        vec![ConversationItem::MessagesPause(MessagesPauseHistory::new(
            native_arc,
            parse_container_id(raw_container),
        ))]
    } else {
        let mut item = AssistantItem::new(
            response_id,
            received_at,
            parse_model_id(&model, &ctx.model_id),
            ctx.reasoning_effort,
            unified,
        )
        .with_messages_content(native_arc);
        if let Some(id) = parse_provider_message_id(&raw_id) {
            item = item.with_provider_id(id);
        }
        vec![ConversationItem::Assistant(item)]
    };
    Ok(CompletedParts {
        items,
        malformed_tool_calls: Vec::new(),
        usage: Some(messages_usage_to_usage(&raw_usage)),
        stop_reason: Some(unified_stop),
        stop_message,
        stop_sequence: stop_sequence.filter(|s| !s.is_empty()),
        cost_usd_ticks: None,
        message_chunks_emitted,
    })
}

fn is_narration_signature(signature: &str) -> bool {
    let (mut out, mut len, mut acc, mut bits) = ([0u8; 36], 0usize, 0u32, 0u8);
    for b in signature.trim().bytes().take(48) {
        if b == b'=' {
            break;
        }
        let val = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return false,
        };
        acc = (acc << 6) | u32::from(val);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            let Some(slot) = out.get_mut(len) else {
                return false;
            };
            *slot = (acc >> bits) as u8;
            len += 1;
        }
    }
    bits != 6
        && out
            .get(..len)
            .is_some_and(|s| s.windows(9).any(|w| w == b"narration"))
}
