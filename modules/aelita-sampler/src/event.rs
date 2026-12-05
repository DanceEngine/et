//! 采样器流式事件与终态结果定义。

use std::slice;
use std::sync::Arc;

use aelita_types::anthropic::MessagesContentBlock;
use aelita_types::basic_types::{ContentBlock, ToolUse};
use aelita_types::context::{AssistantItem, ConversationItem, ReasoningItem};
use aelita_types::id::{ModelId, ProviderMessageId, Timestamp, ToolCallId, ToolName};
pub use aelita_types::protocol::{ModelStreamDelta, StopReason, Usage};
use bytes::Bytes;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::doom_loop::DoomLoopSignal;
pub use crate::error::ResponseModelMetadata;
use crate::error::{RetryReason, TransportError};
use crate::metrics::InferenceLatencyStats;
use crate::types::{AttemptNumber, DurationMs, HttpStatusCode, MaxAttempts, RequestId};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SamplingChannel {
    Text,
    Reasoning,
    Narration,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MalformedToolCall {
    pub tool_call_id: ToolCallId,
    pub tool_name: ToolName,
    pub detail: Arc<str>,
}

#[derive(Debug)]
pub struct CompletedResponse {
    pub items: Vec<ConversationItem>,
    pub malformed_tool_calls: Vec<MalformedToolCall>,
    pub usage: Option<Usage>,
    pub stop_reason: Option<StopReason>,
    pub stop_message: Option<String>,
    pub stop_sequence: Option<String>,
    pub cost_usd_ticks: Option<u64>,
    pub message_chunks_emitted: u64,
    pub metrics: InferenceLatencyStats,
    pub doom_loop_signals: Vec<DoomLoopSignal>,
}

fn push_joined_line(dst: &mut String, part: &str) {
    if !part.is_empty() {
        if !dst.is_empty() {
            dst.push('\n');
        }
        dst.push_str(part);
    }
}

fn projected_slice(item: &ConversationItem) -> &[ConversationItem] {
    match item {
        ConversationItem::ResponsesOutput(history) => &history.items,
        other => slice::from_ref(other),
    }
}

impl CompletedResponse {
    #[must_use]
    pub fn into_items(self) -> Vec<ConversationItem> {
        self.items
    }

    pub fn assistants(&self) -> impl Iterator<Item = &AssistantItem> {
        self.items.iter().flat_map(|item| {
            projected_slice(item)
                .iter()
                .filter_map(|inner| match inner {
                    ConversationItem::Assistant(assistant) => Some(assistant),
                    _ => None,
                })
        })
    }

    #[must_use]
    pub fn assistant(&self) -> Option<&AssistantItem> {
        self.assistants().next()
    }

    #[must_use]
    pub fn text_content(&self) -> String {
        let mut out = String::new();
        for item in &self.items {
            match item {
                ConversationItem::MessagesPause(pause) => {
                    push_joined_line(&mut out, &pause.text_content())
                }
                _ => {
                    for inner in projected_slice(item) {
                        if let ConversationItem::Assistant(a) = inner {
                            push_joined_line(&mut out, &a.text_content());
                        }
                    }
                }
            }
        }
        out
    }

    #[must_use]
    pub fn thinking_content(&self) -> String {
        let mut out = String::new();
        for item in &self.items {
            for inner in projected_slice(item) {
                match inner {
                    ConversationItem::Reasoning(r) => push_joined_line(&mut out, &r.text_content()),
                    ConversationItem::Assistant(a) => {
                        for block in &a.content {
                            if let ContentBlock::Thinking(t) = block {
                                push_joined_line(&mut out, t.as_str());
                            }
                        }
                    }
                    ConversationItem::MessagesPause(p) => {
                        for block in p.content.iter() {
                            if let MessagesContentBlock::Thinking(tb) = block {
                                push_joined_line(&mut out, &tb.thinking);
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
        out
    }

    pub fn tool_uses(&self) -> impl Iterator<Item = &ToolUse> {
        self.assistants().flat_map(AssistantItem::tool_uses)
    }

    #[must_use]
    pub fn has_tool_uses(&self) -> bool {
        self.tool_uses().next().is_some()
    }

    pub fn refusals(&self) -> impl Iterator<Item = &str> {
        self.assistants().flat_map(AssistantItem::refusals)
    }
}

#[derive(Debug)]
pub enum SamplerEvent {
    StreamStarted {
        request_id: RequestId,
        status: HttpStatusCode,
        headers: Vec<(String, String)>,
        queue_wait_ms: DurationMs,
        response_headers_ms: DurationMs,
        attempt: AttemptNumber,
        timestamp_ms: Timestamp,
    },
    ModelMetadata {
        request_id: RequestId,
        metadata: ResponseModelMetadata,
    },
    ResponseStarted {
        request_id: RequestId,
        message_id: Option<ProviderMessageId>,
        model: ModelId,
        input_tokens: u64,
        cache_read_input_tokens: u64,
        cache_creation_input_tokens: u64,
    },
    FirstToken {
        request_id: RequestId,
    },
    ChannelToken {
        request_id: RequestId,
        channel: SamplingChannel,
        text: String,
        chunk_index: u64,
    },
    ToolCallDelta {
        request_id: RequestId,
        tool_index: u32,
        id: Option<ToolCallId>,
        name: Option<ToolName>,
        arguments_delta: Option<String>,
    },
    ToolCallCompleted {
        request_id: RequestId,
        tool_index: u32,
        tool_use: ToolUse,
    },
    BackendToolCallStarted {
        request_id: RequestId,
        call_id: ToolCallId,
        name: ToolName,
    },
    BackendToolCallCompleted {
        request_id: RequestId,
        call_id: ToolCallId,
        name: ToolName,
        result: Option<Value>,
    },
    ReasoningCompleted {
        request_id: RequestId,
        reasoning: ReasoningItem,
    },
    UsageReported {
        request_id: RequestId,
        usage: Usage,
    },
    Retrying {
        request_id: RequestId,
        attempt: AttemptNumber,
        max_attempts: MaxAttempts,
        delay_ms: DurationMs,
        reason: RetryReason,
    },
    DoomLoopSignals {
        request_id: RequestId,
        signals: Vec<DoomLoopSignal>,
    },
    Completed {
        request_id: RequestId,
        response: Box<CompletedResponse>,
    },
    RawSse {
        request_id: RequestId,
        event: Option<String>,
        data: Bytes,
        frame_index: u64,
    },
    RawBody {
        request_id: RequestId,
        data: Bytes,
    },
    RawEnded {
        request_id: RequestId,
        metrics: Box<InferenceLatencyStats>,
        doom_loop_signals: Vec<DoomLoopSignal>,
    },
    Failed {
        request_id: RequestId,
        error: Box<TransportError>,
        received_usage: Option<Usage>,
        metrics: Option<Box<InferenceLatencyStats>>,
        doom_loop_signals: Vec<DoomLoopSignal>,
    },
}

impl SamplerEvent {
    #[must_use]
    pub fn request_id(&self) -> RequestId {
        match self {
            Self::StreamStarted { request_id, .. }
            | Self::ModelMetadata { request_id, .. }
            | Self::ResponseStarted { request_id, .. }
            | Self::FirstToken { request_id }
            | Self::ChannelToken { request_id, .. }
            | Self::ToolCallDelta { request_id, .. }
            | Self::ToolCallCompleted { request_id, .. }
            | Self::BackendToolCallStarted { request_id, .. }
            | Self::BackendToolCallCompleted { request_id, .. }
            | Self::ReasoningCompleted { request_id, .. }
            | Self::UsageReported { request_id, .. }
            | Self::Retrying { request_id, .. }
            | Self::DoomLoopSignals { request_id, .. }
            | Self::Completed { request_id, .. }
            | Self::RawSse { request_id, .. }
            | Self::RawBody { request_id, .. }
            | Self::RawEnded { request_id, .. }
            | Self::Failed { request_id, .. } => *request_id,
        }
    }

    #[must_use]
    pub fn to_model_stream_delta(&self) -> Option<ModelStreamDelta> {
        match self {
            Self::ChannelToken { channel, text, .. } => {
                let text = Arc::<str>::from(text.as_str());
                Some(match channel {
                    SamplingChannel::Text => ModelStreamDelta::Text { text },
                    SamplingChannel::Narration => ModelStreamDelta::Narration { text },
                    SamplingChannel::Reasoning => ModelStreamDelta::Reasoning { text },
                })
            }
            Self::ToolCallDelta {
                tool_index,
                id,
                name,
                arguments_delta,
                ..
            } => Some(ModelStreamDelta::ToolCall {
                index: *tool_index,
                id: id.clone(),
                name: name.clone(),
                arguments_delta: Arc::<str>::from(arguments_delta.as_deref().unwrap_or("")),
            }),
            Self::BackendToolCallStarted { call_id, name, .. } => {
                Some(ModelStreamDelta::HostedTool {
                    call_id: call_id.clone(),
                    name: name.clone(),
                    payload: None,
                })
            }
            Self::BackendToolCallCompleted {
                call_id,
                name,
                result,
                ..
            } => Some(ModelStreamDelta::HostedTool {
                call_id: call_id.clone(),
                name: name.clone(),
                payload: result.as_ref().map(|v| Arc::<str>::from(v.to_string())),
            }),
            _ => None,
        }
    }
}
