//! Anthropic Messages API 流式与整包解码状态机。

use std::collections::BTreeMap;
use std::mem;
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
use serde::Deserialize;
use serde_json::{Map, Value};

use crate::error::{ApiErrorCode, TransportError, is_recoverable_stream_error};
use crate::event::{SamplerEvent, SamplingChannel, StopReason, Usage};
use crate::request::ProtocolDecodeContext;
use crate::stream::convert_messages::convert_proto_block;
use crate::stream::metadata::{
    parse_container_id, parse_model_id, parse_provider_message_id, parse_tool_call_id,
    parse_tool_name, probe_openai_in_stream_error, trim_ascii_bytes,
};
use crate::stream::{CompletedParts, StreamStep, StreamTerminal, TerminalStep, UnaryDecodeFailure};
use crate::types::RequestId;

struct NonTerminalUpdate {
    events: Vec<SamplerEvent>,
    meaningful_progress: bool,
    content_frame: bool,
}

impl NonTerminalUpdate {
    fn idle() -> Self {
        Self {
            events: Vec::new(),
            meaningful_progress: false,
            content_frame: false,
        }
    }
}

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

enum BlockState {
    Text {
        block: ProtoTextBlock,
    },
    ToolUse {
        tool_index: u32,
        block: ProtoToolUseBlock,
    },
    Thinking {
        thinking: String,
        signature: String,
        signature_replaced: bool,
    },
    RedactedThinking {
        data: String,
    },
    ServerToolUse {
        block: ServerToolUseBlock,
    },
    McpToolUse {
        block: McpToolUseBlock,
    },
    Compaction {
        block: ProtoCompactionBlock,
    },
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

/// 将 Anthropic Messages 原始用量转换为跨协议归一化 [`Usage`]。
#[must_use]
pub(crate) fn messages_usage_to_usage(usage: &ProtoMessagesUsage) -> Usage {
    let cache_read = usage.cache_read_input_tokens.unwrap_or(0);
    let cache_creation = usage.cache_creation_input_tokens.unwrap_or(0);
    let prompt_tokens = usage
        .input_tokens
        .saturating_add(cache_read)
        .saturating_add(cache_creation);
    let completion_tokens = usage.output_tokens;
    let reasoning_tokens = usage
        .output_tokens_details
        .as_ref()
        .map_or(0, |details| details.thinking_tokens);
    let server_tool_calls = usage.server_tool_use.as_ref().map_or(0, |srv| {
        srv.web_search_requests
            .saturating_add(srv.web_fetch_requests)
    });
    Usage {
        prompt_tokens,
        completion_tokens,
        total_tokens: prompt_tokens.saturating_add(completion_tokens),
        reasoning_tokens,
        cached_prompt_tokens: cache_read,
        cache_creation_prompt_tokens: cache_creation,
        server_tool_calls,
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
    if let Some(err) = probe_openai_in_stream_error(trimmed) {
        return err;
    }
    TransportError::StreamError {
        error_type: "error".to_owned(),
        message: String::from_utf8_lossy(trimmed).into_owned(),
        code: None,
        retryable: false,
    }
}

fn has_visible_text_block(blocks: &[ClosedBlock]) -> bool {
    blocks.iter().any(|block| {
        matches!(
            block,
            ClosedBlock::Proto(ProtoContentBlock::Text(text)) if !text.text.is_empty()
        )
    })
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

/// 单请求独占的 Anthropic Messages 流式解码状态机。
pub(crate) struct MessagesDecoder {
    request_id: RequestId,
    ctx: ProtocolDecodeContext,
    response_id: ResponseId,
    received_at: Timestamp,
    first_token_emitted: bool,
    chunk_index: u64,
    message_chunks_emitted: u64,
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
            request_id,
            ctx,
            response_id: ResponseId::now_v7(),
            received_at,
            first_token_emitted: false,
            chunk_index: 0,
            message_chunks_emitted: 0,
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
                if let Some(stream_err) = probe_openai_in_stream_error(trimmed) {
                    return StreamStep::failed(stream_err, self.received_usage());
                }
                return StreamStep::failed(
                    TransportError::ProtocolDecode {
                        detail: format!("failed to decode Anthropic StreamEvent: {err}"),
                    },
                    self.received_usage(),
                );
            }
        };

        self.frames_seen = self.frames_seen.saturating_add(1);
        let outcome: Result<NonTerminalUpdate, TransportError> = match event {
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
                    Ok(NonTerminalUpdate {
                        events: Vec::new(),
                        meaningful_progress: true,
                        content_frame: false,
                    })
                }
                Ok(MessagesExtensionEvent::ServerContentBlockStart {
                    index,
                    content_block,
                }) => self.on_server_block_start(index, content_block),
                Ok(MessagesExtensionEvent::Other) | Err(_) => return StreamStep::idle(self),
            },
        };

        match outcome {
            Ok(update) => StreamStep::progress(
                self,
                update.events,
                update.meaningful_progress,
                update.content_frame,
            ),
            Err(err) => StreamStep::failed(err, self.received_usage()),
        }
    }

    fn on_message_start(&mut self, mut start: RawMessage) -> NonTerminalUpdate {
        if start.model.is_empty() {
            self.ctx.model_id.as_str().clone_into(&mut start.model);
        }
        if let Some(ref c) = start.container
            && !c.id.is_empty()
        {
            self.container_id = Some(c.id.clone());
        }
        let model = parse_model_id(&start.model, &self.ctx.model_id);
        let message_id = parse_provider_message_id(&start.id);
        let usage = messages_usage_to_usage(&start.usage);
        let events = vec![
            SamplerEvent::ResponseStarted {
                request_id: self.request_id,
                message_id,
                model,
                input_tokens: start.usage.input_tokens,
                cache_read_input_tokens: start.usage.cache_read_input_tokens.unwrap_or(0),
                cache_creation_input_tokens: start.usage.cache_creation_input_tokens.unwrap_or(0),
            },
            SamplerEvent::UsageReported {
                request_id: self.request_id,
                usage,
            },
        ];
        self.message = Some(start);
        NonTerminalUpdate {
            events,
            meaningful_progress: true,
            content_frame: false,
        }
    }

    fn on_server_block_start(
        &mut self,
        index: u32,
        content: Value,
    ) -> Result<NonTerminalUpdate, TransportError> {
        if self.active_blocks.contains_key(&index) || self.closed_blocks.contains_key(&index) {
            return Err(TransportError::ProtocolDecode {
                detail: format!("Anthropic repeated server block start at index {index}"),
            });
        }
        if let Ok(parsed) = ProtoContentBlock::deserialize(&content)
            && !matches!(parsed, ProtoContentBlock::Unknown)
        {
            return self.on_known_block_start(index, parsed);
        }
        let mut events = Vec::new();
        if let Some((call_id, name)) = extract_server_block_identity(&content) {
            events.push(SamplerEvent::BackendToolCallStarted {
                request_id: self.request_id,
                call_id,
                name,
            });
        }
        self.active_blocks.insert(
            index,
            BlockState::RawServer {
                content,
                input_delta: String::new(),
            },
        );
        Ok(NonTerminalUpdate {
            events,
            meaningful_progress: true,
            content_frame: false,
        })
    }

    fn on_known_block_start(
        &mut self,
        index: u32,
        block: ProtoContentBlock,
    ) -> Result<NonTerminalUpdate, TransportError> {
        if self.active_blocks.contains_key(&index) || self.closed_blocks.contains_key(&index) {
            return Err(TransportError::ProtocolDecode {
                detail: format!("Anthropic repeated content block start at index {index}"),
            });
        }

        let mut events = Vec::new();
        let mut content_frame = false;

        match block {
            ProtoContentBlock::Text(text_block) => {
                if !text_block.text.is_empty() {
                    content_frame = true;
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
                        text: text_block.text.clone(),
                        chunk_index: self.chunk_index,
                    });
                }
                self.active_blocks
                    .insert(index, BlockState::Text { block: text_block });
            }
            ProtoContentBlock::ToolUse(tool_block) => {
                let Some(id) = parse_tool_call_id(&tool_block.id) else {
                    return Err(TransportError::ProtocolDecode {
                        detail: format!(
                            "Anthropic tool_use block at index {index} missing non-empty id"
                        ),
                    });
                };
                let Some(name) = parse_tool_name(&tool_block.name) else {
                    return Err(TransportError::ProtocolDecode {
                        detail: format!(
                            "Anthropic tool_use block at index {index} missing non-empty name"
                        ),
                    });
                };
                let tool_index = self.next_tool_index;
                self.next_tool_index = self.next_tool_index.saturating_add(1);
                content_frame = true;
                if !self.first_token_emitted {
                    self.first_token_emitted = true;
                    events.push(SamplerEvent::FirstToken {
                        request_id: self.request_id,
                    });
                }
                events.push(SamplerEvent::ToolCallDelta {
                    request_id: self.request_id,
                    tool_index,
                    id: Some(id),
                    name: Some(name),
                    arguments_delta: None,
                });
                self.active_blocks.insert(
                    index,
                    BlockState::ToolUse {
                        tool_index,
                        block: tool_block,
                    },
                );
            }
            ProtoContentBlock::Thinking(thinking_block) => {
                if !thinking_block.thinking.is_empty() {
                    content_frame = true;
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
                        text: thinking_block.thinking.clone(),
                        chunk_index: self.chunk_index,
                    });
                }
                self.active_blocks.insert(
                    index,
                    BlockState::Thinking {
                        thinking: thinking_block.thinking,
                        signature: thinking_block.signature.unwrap_or_default(),
                        signature_replaced: false,
                    },
                );
            }
            ProtoContentBlock::RedactedThinking(redacted) => {
                self.active_blocks.insert(
                    index,
                    BlockState::RedactedThinking {
                        data: redacted.data,
                    },
                );
            }
            ProtoContentBlock::ServerToolUse(server_block) => {
                if let (Some(call_id), Some(name)) = (
                    parse_tool_call_id(&server_block.id),
                    parse_tool_name(&server_block.name),
                ) {
                    events.push(SamplerEvent::BackendToolCallStarted {
                        request_id: self.request_id,
                        call_id,
                        name,
                    });
                }
                self.active_blocks.insert(
                    index,
                    BlockState::ServerToolUse {
                        block: server_block,
                    },
                );
            }
            ProtoContentBlock::McpToolUse(mcp_block) => {
                if let (Some(call_id), Some(name)) = (
                    parse_tool_call_id(&mcp_block.id),
                    parse_tool_name(&mcp_block.name),
                ) {
                    events.push(SamplerEvent::BackendToolCallStarted {
                        request_id: self.request_id,
                        call_id,
                        name,
                    });
                }
                self.active_blocks
                    .insert(index, BlockState::McpToolUse { block: mcp_block });
            }
            ProtoContentBlock::Compaction(compaction) => {
                self.active_blocks
                    .insert(index, BlockState::Compaction { block: compaction });
            }
            other => {
                self.active_blocks.insert(index, BlockState::Whole(other));
            }
        }

        Ok(NonTerminalUpdate {
            events,
            meaningful_progress: true,
            content_frame,
        })
    }

    fn on_content_block_delta(
        &mut self,
        index: u32,
        delta: ContentBlockDelta,
    ) -> Result<NonTerminalUpdate, TransportError> {
        let mut events = Vec::new();
        let mut content_frame = false;

        match delta {
            ContentBlockDelta::TextDelta(td) => {
                let Some(BlockState::Text { block }) = self.active_blocks.get_mut(&index) else {
                    return Err(TransportError::ProtocolDecode {
                        detail: format!(
                            "Anthropic text delta without an open text block at index {index}"
                        ),
                    });
                };
                if td.text.is_empty() {
                    return Ok(NonTerminalUpdate::idle());
                }
                block.text.push_str(&td.text);
                content_frame = true;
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
                    text: td.text,
                    chunk_index: self.chunk_index,
                });
            }
            ContentBlockDelta::ThinkingDelta(td) => {
                let Some(BlockState::Thinking {
                    thinking: buffer, ..
                }) = self.active_blocks.get_mut(&index)
                else {
                    return Err(TransportError::ProtocolDecode {
                        detail: format!(
                            "Anthropic thinking delta without an open thinking block at index {index}"
                        ),
                    });
                };
                if td.thinking.is_empty() {
                    return Ok(NonTerminalUpdate::idle());
                }
                buffer.push_str(&td.thinking);
                content_frame = true;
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
                    text: td.thinking,
                    chunk_index: self.chunk_index,
                });
            }
            ContentBlockDelta::SignatureDelta(sd) => {
                let Some(BlockState::Thinking {
                    signature: stored,
                    signature_replaced,
                    ..
                }) = self.active_blocks.get_mut(&index)
                else {
                    return Err(TransportError::ProtocolDecode {
                        detail: format!(
                            "Anthropic signature delta without an open thinking block at index {index}"
                        ),
                    });
                };
                if !*signature_replaced {
                    *stored = sd.signature;
                    *signature_replaced = true;
                } else {
                    stored.push_str(&sd.signature);
                }
            }
            ContentBlockDelta::InputJsonDelta(jd) => match self.active_blocks.get_mut(&index) {
                Some(BlockState::ServerToolUse { block }) => {
                    block.partial_json.push_str(&jd.partial_json);
                    return Ok(NonTerminalUpdate {
                        events: Vec::new(),
                        meaningful_progress: true,
                        content_frame: false,
                    });
                }
                Some(BlockState::McpToolUse { block }) => {
                    block.partial_json.push_str(&jd.partial_json);
                    return Ok(NonTerminalUpdate {
                        events: Vec::new(),
                        meaningful_progress: true,
                        content_frame: false,
                    });
                }
                Some(BlockState::RawServer {
                    content,
                    input_delta,
                }) if content.get("input").is_some() => {
                    input_delta.push_str(&jd.partial_json);
                    return Ok(NonTerminalUpdate {
                        events: Vec::new(),
                        meaningful_progress: true,
                        content_frame: false,
                    });
                }
                Some(BlockState::ToolUse {
                    tool_index, block, ..
                }) => {
                    if jd.partial_json.is_empty() {
                        return Ok(NonTerminalUpdate::idle());
                    }
                    block.partial_json.push_str(&jd.partial_json);
                    let tool_index = *tool_index;
                    content_frame = true;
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
                        arguments_delta: Some(jd.partial_json),
                    });
                }
                _ => {
                    return Err(TransportError::ProtocolDecode {
                        detail: format!(
                            "Anthropic input JSON delta without an open tool use block at index {index}"
                        ),
                    });
                }
            },
            ContentBlockDelta::CitationsDelta(cd) => {
                if let Some(BlockState::Text { block }) = self.active_blocks.get_mut(&index) {
                    block
                        .citations
                        .get_or_insert_with(Vec::new)
                        .push(cd.citation);
                }
            }
            ContentBlockDelta::CompactionDelta(cd) => {
                if let Some(BlockState::Compaction { block }) = self.active_blocks.get_mut(&index) {
                    if let Some(content) = cd.content {
                        block
                            .content
                            .get_or_insert_with(String::new)
                            .push_str(&content);
                    }
                    if let Some(encrypted) = cd.encrypted_content {
                        block
                            .encrypted_content
                            .get_or_insert_with(String::new)
                            .push_str(&encrypted);
                    }
                }
            }
            ContentBlockDelta::Unknown => return Ok(NonTerminalUpdate::idle()),
        }

        Ok(NonTerminalUpdate {
            events,
            meaningful_progress: true,
            content_frame,
        })
    }

    fn on_content_block_stop(&mut self, index: u32) -> Result<NonTerminalUpdate, TransportError> {
        let Some(block) = self.active_blocks.remove(&index) else {
            return Err(TransportError::ProtocolDecode {
                detail: format!(
                    "Anthropic content block stop without an open block at index {index}"
                ),
            });
        };

        let mut events = Vec::new();
        match block {
            BlockState::Text { block } => {
                self.closed_blocks
                    .insert(index, ClosedBlock::Proto(ProtoContentBlock::Text(block)));
            }
            BlockState::ToolUse {
                tool_index,
                mut block,
            } => {
                let had_delta = !block.partial_json.is_empty();
                if had_delta {
                    match serde_json::from_str::<Value>(&block.partial_json) {
                        Ok(parsed) => {
                            block.input = parsed;
                        }
                        Err(err) => {
                            self.invalid_tool_input = Some(err);
                            return Ok(NonTerminalUpdate {
                                events,
                                meaningful_progress: true,
                                content_frame: false,
                            });
                        }
                    }
                }
                if block.input.is_object()
                    && let (Some(id), Some(name)) =
                        (parse_tool_call_id(&block.id), parse_tool_name(&block.name))
                {
                    let mut tool_use = ToolUse::new(id, name, ToolInput::new(block.input.clone()));
                    if had_delta {
                        tool_use = tool_use.with_raw_arguments(block.partial_json.as_str());
                    }
                    events.push(SamplerEvent::ToolCallCompleted {
                        request_id: self.request_id,
                        tool_index,
                        tool_use,
                    });
                }
                self.last_tool_had_json_delta = had_delta;
                self.closed_blocks
                    .insert(index, ClosedBlock::Proto(ProtoContentBlock::ToolUse(block)));
            }
            BlockState::Thinking {
                thinking,
                signature,
                ..
            } => {
                let has_signature = !signature.is_empty();
                if !thinking.is_empty() || has_signature {
                    events.push(SamplerEvent::ReasoningCompleted {
                        request_id: self.request_id,
                        reasoning: ReasoningItem::from_anthropic(TypesThinkingBlock::new(
                            thinking.clone(),
                            has_signature.then(|| signature.clone()),
                        )),
                    });
                }
                if !thinking.is_empty() && is_narration_signature(&signature) {
                    self.chunk_index = self.chunk_index.saturating_add(1);
                    events.push(SamplerEvent::ChannelToken {
                        request_id: self.request_id,
                        channel: SamplingChannel::Narration,
                        text: thinking.clone(),
                        chunk_index: self.chunk_index,
                    });
                }
                self.closed_blocks.insert(
                    index,
                    ClosedBlock::Proto(ProtoContentBlock::Thinking(ProtoThinkingBlock {
                        thinking,
                        signature: has_signature.then_some(signature),
                    })),
                );
            }
            BlockState::RedactedThinking { data } => {
                if !data.is_empty() {
                    events.push(SamplerEvent::ReasoningCompleted {
                        request_id: self.request_id,
                        reasoning: ReasoningItem::from_anthropic_redacted(
                            TypesRedactedThinkingBlock::new(data.clone()),
                        ),
                    });
                }
                self.closed_blocks.insert(
                    index,
                    ClosedBlock::Proto(ProtoContentBlock::RedactedThinking(
                        ProtoRedactedThinkingBlock { data },
                    )),
                );
            }
            BlockState::ServerToolUse { mut block } => {
                if !block.partial_json.is_empty() {
                    match serde_json::from_str::<Map<String, Value>>(&block.partial_json) {
                        Ok(parsed) => {
                            block.input = Value::Object(parsed);
                        }
                        Err(err) => {
                            self.invalid_tool_input = Some(err);
                            return Ok(NonTerminalUpdate {
                                events,
                                meaningful_progress: true,
                                content_frame: false,
                            });
                        }
                    }
                }
                if let (Some(call_id), Some(name)) =
                    (parse_tool_call_id(&block.id), parse_tool_name(&block.name))
                {
                    events.push(SamplerEvent::BackendToolCallCompleted {
                        request_id: self.request_id,
                        call_id,
                        name,
                        result: serde_json::to_value(&block).ok(),
                    });
                }
                self.closed_blocks.insert(
                    index,
                    ClosedBlock::Proto(ProtoContentBlock::ServerToolUse(block)),
                );
            }
            BlockState::McpToolUse { mut block } => {
                if !block.partial_json.is_empty() {
                    match serde_json::from_str::<Map<String, Value>>(&block.partial_json) {
                        Ok(parsed) => {
                            block.input = Value::Object(parsed);
                        }
                        Err(err) => {
                            self.invalid_tool_input = Some(err);
                            return Ok(NonTerminalUpdate {
                                events,
                                meaningful_progress: true,
                                content_frame: false,
                            });
                        }
                    }
                }
                if let (Some(call_id), Some(name)) =
                    (parse_tool_call_id(&block.id), parse_tool_name(&block.name))
                {
                    events.push(SamplerEvent::BackendToolCallCompleted {
                        request_id: self.request_id,
                        call_id,
                        name,
                        result: serde_json::to_value(&block).ok(),
                    });
                }
                self.closed_blocks.insert(
                    index,
                    ClosedBlock::Proto(ProtoContentBlock::McpToolUse(block)),
                );
            }
            BlockState::Compaction { block } => {
                self.closed_blocks.insert(
                    index,
                    ClosedBlock::Proto(ProtoContentBlock::Compaction(block)),
                );
            }
            BlockState::Whole(known) => {
                self.closed_blocks.insert(index, ClosedBlock::Proto(known));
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
                            return Ok(NonTerminalUpdate {
                                events,
                                meaningful_progress: true,
                                content_frame: false,
                            });
                        }
                    }
                }
                if let Some((call_id, name)) = extract_server_block_identity(&content) {
                    events.push(SamplerEvent::BackendToolCallCompleted {
                        request_id: self.request_id,
                        call_id,
                        name,
                        result: Some(content.clone()),
                    });
                }
                self.closed_blocks
                    .insert(index, ClosedBlock::RawServer(content));
            }
        }

        Ok(NonTerminalUpdate {
            events,
            meaningful_progress: true,
            content_frame: false,
        })
    }

    fn on_message_delta(
        &mut self,
        delta: MessageDelta,
        usage: MessageDeltaUsage,
    ) -> Result<NonTerminalUpdate, TransportError> {
        let Some(message) = self.message.as_mut() else {
            return Err(TransportError::ProtocolDecode {
                detail: "Anthropic message_delta before message_start".to_owned(),
            });
        };
        if delta.stop_reason.is_some() {
            message.stop_reason = delta.stop_reason;
        }
        if delta.stop_sequence.is_some() {
            message.stop_sequence = delta.stop_sequence;
        }
        if delta.stop_details.is_some() {
            message.stop_details = delta.stop_details;
        }
        if let Some(container) = delta.container {
            if !container.id.is_empty() {
                self.container_id = Some(container.id.clone());
            }
            message.container = Some(container);
        }
        message.usage.output_tokens = usage.output_tokens;
        if let Some(v) = usage.input_tokens {
            message.usage.input_tokens = v;
        }
        if usage.cache_read_input_tokens.is_some() {
            message.usage.cache_read_input_tokens = usage.cache_read_input_tokens;
        }
        if usage.cache_creation_input_tokens.is_some() {
            message.usage.cache_creation_input_tokens = usage.cache_creation_input_tokens;
        }
        if usage.output_tokens_details.is_some() {
            message.usage.output_tokens_details = usage.output_tokens_details;
        }
        if usage.server_tool_use.is_some() {
            message.usage.server_tool_use = usage.server_tool_use;
        }
        let normalized = messages_usage_to_usage(&message.usage);
        Ok(NonTerminalUpdate {
            events: vec![SamplerEvent::UsageReported {
                request_id: self.request_id,
                usage: normalized,
            }],
            meaningful_progress: true,
            content_frame: false,
        })
    }

    fn on_message_stop(self: Box<Self>) -> StreamStep<Box<Self>> {
        let received_usage = self.received_usage();
        let Self {
            ctx,
            response_id,
            received_at,
            frames_seen,
            message_chunks_emitted,
            message,
            active_blocks,
            mut closed_blocks,
            invalid_tool_input,
            last_tool_had_json_delta,
            container_id,
            ..
        } = *self;

        let Some(mut response) = message else {
            return StreamStep::failed(
                TransportError::ProtocolDecode {
                    detail: "Anthropic message_stop before message_start".to_owned(),
                },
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
                TransportError::ProtocolDecode {
                    detail: format!("invalid Anthropic tool_use JSON input: {err}"),
                },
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
            // 输出截断时保留未闭合的非空文本块与完整签名思考块，仅丢弃残缺工具调用。
            for (idx, block) in active_blocks {
                match block {
                    BlockState::Text { block } if !block.text.is_empty() => {
                        closed_blocks
                            .insert(idx, ClosedBlock::Proto(ProtoContentBlock::Text(block)));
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
                    BlockState::ToolUse { .. } => {
                        dropped_incomplete_tool = true;
                    }
                    BlockState::Text { .. }
                    | BlockState::Thinking { .. }
                    | BlockState::RedactedThinking { .. }
                    | BlockState::ServerToolUse { .. }
                    | BlockState::McpToolUse { .. }
                    | BlockState::Compaction { .. }
                    | BlockState::Whole(_)
                    | BlockState::RawServer { .. } => {}
                }
            }
        }

        let mut all_blocks: Vec<ClosedBlock> = mem::take(&mut response.content)
            .into_iter()
            .map(ClosedBlock::Proto)
            .collect();
        all_blocks.extend(closed_blocks.into_values());

        if dropped_incomplete_tool && !has_visible_text_block(&all_blocks) {
            return StreamStep::failed(TransportError::MaxTokensTruncation, received_usage);
        }

        let terminal = match finalize_messages_response(
            response,
            all_blocks,
            container_id.as_deref(),
            &ctx,
            response_id,
            received_at,
            message_chunks_emitted,
            last_tool_had_json_delta,
        ) {
            Ok(parts) => StreamTerminal::Completed(Box::new(parts)),
            Err(err) => StreamTerminal::Failed {
                error: err,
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

/// 解码非流式 `UnaryBytes` 的 [`RawMessage`]。
pub(crate) fn decode_unary(
    ctx: &ProtocolDecodeContext,
    received_at: Timestamp,
    body: &[u8],
) -> Result<CompletedParts, Box<UnaryDecodeFailure>> {
    let mut response: RawMessage = serde_json::from_slice(body).map_err(|err| {
        if let Ok(err_resp) = serde_json::from_slice::<ErrorResponse>(body) {
            return Box::new(UnaryDecodeFailure {
                error: messages_stream_error(err_resp.error),
                received_usage: None,
            });
        }
        Box::new(UnaryDecodeFailure {
            error: TransportError::ProtocolDecode {
                detail: format!("failed to decode Anthropic RawMessage: {err}"),
            },
            received_usage: None,
        })
    })?;
    let usage = Some(messages_usage_to_usage(&response.usage));
    let blocks: Vec<ClosedBlock> = mem::take(&mut response.content)
        .into_iter()
        .map(ClosedBlock::Proto)
        .collect();
    finalize_messages_response(
        response,
        blocks,
        None,
        ctx,
        ResponseId::now_v7(),
        received_at,
        0,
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
    mut response: RawMessage,
    mut blocks: Vec<ClosedBlock>,
    container_override: Option<&str>,
    ctx: &ProtocolDecodeContext,
    response_id: ResponseId,
    received_at: Timestamp,
    message_chunks_emitted: u64,
    last_tool_had_json_delta: bool,
) -> Result<CompletedParts, TransportError> {
    let Some(stop_reason) = response.stop_reason.take() else {
        return Err(TransportError::IncompleteStream {
            frames_delivered: 0,
            detail: "Anthropic Messages response has no stop_reason".to_owned(),
        });
    };

    let is_length = matches!(
        stop_reason,
        ProtoStopReason::MaxTokens | ProtoStopReason::ModelContextWindowExceeded
    );

    if is_length
        && !last_tool_had_json_delta
        && matches!(
            blocks.last(),
            Some(ClosedBlock::Proto(ProtoContentBlock::ToolUse(tu)))
                if tu.input.as_object().is_some_and(Map::is_empty)
        )
    {
        if has_visible_text_block(&blocks) {
            // 保留前置有效正文，仅剔除末尾零增量空入参残缺工具调用。
            let _ = blocks.pop();
        } else {
            return Err(TransportError::MaxTokensTruncation);
        }
    }

    let is_pause_turn = matches!(stop_reason, ProtoStopReason::PauseTurn);
    let mut has_tool = false;
    let mut unified_content: Vec<ContentBlock> =
        Vec::with_capacity(if is_pause_turn { 0 } else { blocks.len() });
    let mut native_blocks: Vec<MessagesContentBlock> = Vec::with_capacity(blocks.len());

    for closed in blocks {
        match closed {
            ClosedBlock::Proto(proto) => {
                match &proto {
                    ProtoContentBlock::Text(text) => {
                        if !is_pause_turn && !text.text.is_empty() {
                            unified_content
                                .push(ContentBlock::Text(Text::plain(text.text.as_str())));
                        }
                    }
                    ProtoContentBlock::Thinking(thinking) => {
                        if !is_pause_turn {
                            unified_content.push(ContentBlock::Thinking(Thinking::from_anthropic(
                                thinking.thinking.as_str(),
                                thinking.signature.as_deref(),
                            )));
                        }
                    }
                    ProtoContentBlock::RedactedThinking(redacted) => {
                        if !is_pause_turn {
                            unified_content.push(ContentBlock::RedactedThinking(
                                TypesRedactedThinkingBlock::new(redacted.data.as_str()),
                            ));
                        }
                    }
                    ProtoContentBlock::ToolUse(tool) => {
                        has_tool = true;
                        if !tool.input.is_object() {
                            return Err(if is_length {
                                TransportError::MaxTokensTruncation
                            } else {
                                TransportError::ProtocolDecode {
                                    detail: "Anthropic tool_use input must be a JSON object"
                                        .to_owned(),
                                }
                            });
                        }
                        let Some(call_id) = parse_tool_call_id(&tool.id) else {
                            return Err(TransportError::ProtocolDecode {
                                detail: "Anthropic tool_use block missing non-empty id".to_owned(),
                            });
                        };
                        let Some(name) = parse_tool_name(&tool.name) else {
                            return Err(TransportError::ProtocolDecode {
                                detail: "Anthropic tool_use block missing non-empty name"
                                    .to_owned(),
                            });
                        };
                        if !is_pause_turn {
                            let mut tool_use =
                                ToolUse::new(call_id, name, ToolInput::new(tool.input.clone()));
                            if !tool.partial_json.is_empty() {
                                tool_use = tool_use.with_raw_arguments(tool.partial_json.as_str());
                            }
                            unified_content.push(ContentBlock::ToolUse(tool_use));
                        }
                    }
                    _ => {}
                }
                native_blocks.push(convert_proto_block(proto));
            }
            ClosedBlock::RawServer(val) => {
                if let Ok(native) = serde_json::from_value::<MessagesContentBlock>(val) {
                    native_blocks.push(native);
                }
            }
        }
    }

    if matches!(stop_reason, ProtoStopReason::ToolUse) && !has_tool {
        return Err(TransportError::ProtocolDecode {
            detail: "Anthropic tool_use stop_reason without any tool_use block".to_owned(),
        });
    }

    let unified_stop_reason = match stop_reason {
        ProtoStopReason::EndTurn
        | ProtoStopReason::StopSequence
        | ProtoStopReason::Compaction
        | ProtoStopReason::Unknown(_) => Some(StopReason::EndTurn),
        ProtoStopReason::MaxTokens | ProtoStopReason::ModelContextWindowExceeded => {
            Some(StopReason::MaxTokens)
        }
        ProtoStopReason::Refusal => Some(StopReason::Refusal),
        ProtoStopReason::ToolUse => Some(StopReason::ToolUse),
        ProtoStopReason::PauseTurn => Some(StopReason::PauseTurn),
    };

    let stop_message = response.stop_details.take().and_then(|details| {
        details.explanation.filter(|s| !s.is_empty()).or_else(|| {
            details
                .category
                .map(|cat| cat.as_str().to_owned())
                .filter(|s| !s.is_empty())
        })
    });
    let stop_sequence = response.stop_sequence.take().filter(|s| !s.is_empty());
    let usage = Some(messages_usage_to_usage(&response.usage));
    let id = parse_provider_message_id(&response.id);
    let model_id = parse_model_id(&response.model, &ctx.model_id);
    let raw_container = container_override.or_else(|| {
        response
            .container
            .as_ref()
            .map(|container| container.id.as_str())
    });
    let container = parse_container_id(raw_container);
    let native_arc: Arc<[MessagesContentBlock]> = Arc::from(native_blocks);

    let items = if matches!(stop_reason, ProtoStopReason::PauseTurn) {
        vec![ConversationItem::MessagesPause(MessagesPauseHistory::new(
            native_arc, container,
        ))]
    } else {
        let mut item = AssistantItem::new(
            response_id,
            received_at,
            model_id,
            ctx.reasoning_effort,
            unified_content,
        )
        .with_messages_content(native_arc);
        if let Some(id) = id {
            item = item.with_provider_id(id);
        }
        vec![ConversationItem::Assistant(item)]
    };

    Ok(CompletedParts {
        items,
        malformed_tool_calls: Vec::new(),
        usage,
        stop_reason: unified_stop_reason,
        stop_message,
        stop_sequence,
        cost_usd_ticks: None,
        message_chunks_emitted,
    })
}

fn is_narration_signature(signature: &str) -> bool {
    let mut prefix = [0u8; 48];
    let mut prefix_len = 0usize;
    for byte in signature.trim().bytes().take(48) {
        if byte == b'=' {
            break;
        }
        if let Some(slot) = prefix.get_mut(prefix_len) {
            *slot = byte;
            prefix_len += 1;
        }
    }
    let Some(input) = prefix.get(..prefix_len) else {
        return false;
    };
    let mut decoded = [0u8; 36];
    let Some(decoded_len) = decode_base64_prefix(input, &mut decoded) else {
        return false;
    };
    let Some(slice) = decoded.get(..decoded_len) else {
        return false;
    };
    slice
        .windows(b"narration".len())
        .any(|window| window == b"narration")
}

fn base64_val(byte: u8) -> Option<u8> {
    match byte {
        b'A'..=b'Z' => Some(byte - b'A'),
        b'a'..=b'z' => Some(byte - b'a' + 26),
        b'0'..=b'9' => Some(byte - b'0' + 52),
        b'+' => Some(62),
        b'/' => Some(63),
        _ => None,
    }
}

fn decode_base64_prefix(input: &[u8], out: &mut [u8; 36]) -> Option<usize> {
    if input.len() % 4 == 1 {
        return None;
    }
    let mut written = 0usize;
    let mut push = |byte: u8| -> Option<()> {
        *out.get_mut(written)? = byte;
        written += 1;
        Some(())
    };
    let (chunks, remainder) = input.as_chunks::<4>();
    for &[c0, c1, c2, c3] in chunks {
        let v0 = base64_val(c0)?;
        let v1 = base64_val(c1)?;
        let v2 = base64_val(c2)?;
        let v3 = base64_val(c3)?;
        push((v0 << 2) | (v1 >> 4))?;
        push((v1 << 4) | (v2 >> 2))?;
        push((v2 << 6) | v3)?;
    }
    match remainder {
        [] => {}
        [c0, c1] => {
            let v0 = base64_val(*c0)?;
            let v1 = base64_val(*c1)?;
            push((v0 << 2) | (v1 >> 4))?;
        }
        [c0, c1, c2] => {
            let v0 = base64_val(*c0)?;
            let v1 = base64_val(*c1)?;
            let v2 = base64_val(*c2)?;
            push((v0 << 2) | (v1 >> 4))?;
            push((v1 << 4) | (v2 >> 2))?;
        }
        _ => return None,
    }
    Some(written)
}
