use crate::macros::{define_open_string_enum, wire_structs, wire_tagged_enum};

use super::content::{
    Citation, ContainerInfo, ContentBlock, ContextManagementResponse, InputTransformation,
    RawMessage, RefusalStopDetails,
};
use super::error::ErrorObject;
pub use super::usage::MessageDeltaUsage;

pub type StreamError = ErrorObject;

define_open_string_enum! {
    pub enum StopReason {
        EndTurn => "end_turn", MaxTokens => "max_tokens", StopSequence => "stop_sequence",
        ToolUse => "tool_use", PauseTurn => "pause_turn", Compaction => "compaction",
        Refusal => "refusal", ModelContextWindowExceeded => "model_context_window_exceeded",
    }
}

wire_structs! {
    pub struct TextDelta { text: String, }
    pub struct InputJsonDelta { partial_json: String, }
    pub struct CitationsDelta { citation: Citation, }
    pub struct ThinkingDelta { thinking: String, }
    pub struct SignatureDelta { signature: String, }
    pub struct CompactionDelta { ? content: String, ? encrypted_content: String, }

    #[derive(Default)]
    pub struct MessageDelta {
        ? container: ContainerInfo, ? stop_details: RefusalStopDetails,
        ? stop_reason: StopReason, ? stop_sequence: String,
    }

    pub struct MessageStartEvent { message: RawMessage, }

    pub struct MessageDeltaEvent {
        delta: MessageDelta, usage: MessageDeltaUsage,
        ? context_management: ContextManagementResponse, ? input_transformations: Vec<InputTransformation>,
    }

    pub struct ContentBlockStartEvent { content_block: ContentBlock, index: u32, }
    pub struct ContentBlockDeltaEvent { delta: ContentBlockDelta, index: u32, }
    pub struct ContentBlockStopEvent { index: u32, }
    pub struct StreamErrorEvent { error: ErrorObject, ? request_id: String, }
}

wire_tagged_enum! {
    #[serde(tag = "type", rename_all = "snake_case")]
    pub enum ContentBlockDelta {
        TextDelta(TextDelta), InputJsonDelta(InputJsonDelta), CitationsDelta(CitationsDelta),
        ThinkingDelta(ThinkingDelta), SignatureDelta(SignatureDelta), CompactionDelta(CompactionDelta),
    }

    #[serde(tag = "type", rename_all = "snake_case")]
    pub enum StreamEvent {
        MessageStart(Box<MessageStartEvent>), MessageDelta(Box<MessageDeltaEvent>), MessageStop,
        ContentBlockStart(Box<ContentBlockStartEvent>), ContentBlockDelta(ContentBlockDeltaEvent),
        ContentBlockStop(ContentBlockStopEvent), Ping, Error(StreamErrorEvent),
    }
}
