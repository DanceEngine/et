use serde::{Deserialize, Serialize};

use crate::macros::define_open_string_enum;

use super::content::{
    Citation, ContainerInfo, ContentBlock, ContextManagementResponse, InputTransformation,
    RawMessage, RefusalStopDetails,
};
use super::error::ErrorObject;
pub use super::usage::MessageDeltaUsage;

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct TextDelta {
    pub text: String,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct InputJsonDelta {
    pub partial_json: String,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct CitationsDelta {
    pub citation: Citation,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct ThinkingDelta {
    pub thinking: String,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct SignatureDelta {
    pub signature: String,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct CompactionDelta {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub encrypted_content: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ContentBlockDelta {
    TextDelta(TextDelta),
    InputJsonDelta(InputJsonDelta),
    CitationsDelta(CitationsDelta),
    ThinkingDelta(ThinkingDelta),
    SignatureDelta(SignatureDelta),
    CompactionDelta(CompactionDelta),
    #[serde(other)]
    Unknown,
}

define_open_string_enum! {
    pub enum StopReason {
        EndTurn => "end_turn",
        MaxTokens => "max_tokens",
        StopSequence => "stop_sequence",
        ToolUse => "tool_use",
        PauseTurn => "pause_turn",
        Compaction => "compaction",
        Refusal => "refusal",
        ModelContextWindowExceeded => "model_context_window_exceeded",
    }
}

#[derive(Debug, Clone, Default, Deserialize, Serialize, PartialEq, Eq)]
pub struct MessageDelta {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub container: Option<ContainerInfo>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop_details: Option<RefusalStopDetails>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop_reason: Option<StopReason>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop_sequence: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct MessageStartEvent {
    pub message: RawMessage,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct MessageDeltaEvent {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_management: Option<ContextManagementResponse>,
    pub delta: MessageDelta,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_transformations: Option<Vec<InputTransformation>>,
    pub usage: MessageDeltaUsage,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct ContentBlockStartEvent {
    pub content_block: ContentBlock,
    pub index: u32,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct ContentBlockDeltaEvent {
    pub delta: ContentBlockDelta,
    pub index: u32,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct ContentBlockStopEvent {
    pub index: u32,
}

pub type StreamError = ErrorObject;

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct StreamErrorEvent {
    pub error: ErrorObject,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum StreamEvent {
    MessageStart(Box<MessageStartEvent>),
    MessageDelta(Box<MessageDeltaEvent>),
    MessageStop,
    ContentBlockStart(Box<ContentBlockStartEvent>),
    ContentBlockDelta(ContentBlockDeltaEvent),
    ContentBlockStop(ContentBlockStopEvent),
    Ping,
    Error(StreamErrorEvent),
    #[serde(other)]
    Unknown,
}
