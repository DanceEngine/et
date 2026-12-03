use std::fmt::{self, Formatter};

use serde::{
    Deserialize, Deserializer, Serialize,
    de::{IgnoredAny, MapAccess, Visitor},
};

use crate::macros::deserialize_null_default;
use crate::openai::errors::RetryAfterHeaders;

use super::items::{
    Annotation, LogProb, OutputContent, OutputItem, ShellOutputChunk, SummaryTextContent,
};
use super::types::Response;

#[derive(Debug, Clone, Default, Deserialize, Serialize, PartialEq, Eq)]
pub struct ShellCallOutputContentDelta {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stderr: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stdout: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq)]
#[serde(tag = "type")]
pub enum ResponsesStreamEvent {
    #[serde(rename = "codex.response.metadata", alias = "response.metadata")]
    Metadata {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        headers: Option<RoutingHeaders>,
    },
    #[serde(rename = "response.created")]
    Created {
        response: Box<Response>,
        #[serde(default)]
        sequence_number: u32,
    },
    #[serde(rename = "response.in_progress")]
    InProgress {
        response: Box<Response>,
        #[serde(default)]
        sequence_number: u32,
    },
    #[serde(rename = "response.completed")]
    Completed {
        response: Box<Response>,
        #[serde(default)]
        sequence_number: u32,
    },
    #[serde(rename = "response.incomplete")]
    Incomplete {
        response: Box<Response>,
        #[serde(default)]
        sequence_number: u32,
    },
    #[serde(rename = "response.failed")]
    Failed {
        response: Box<Response>,
        #[serde(default)]
        sequence_number: u32,
    },
    #[serde(rename = "response.queued")]
    Queued {
        response: Box<Response>,
        #[serde(default)]
        sequence_number: u32,
    },
    #[serde(rename = "response.output_item.added")]
    OutputItemAdded {
        output_index: u32,
        item: Box<OutputItem>,
        #[serde(default)]
        sequence_number: u32,
    },
    #[serde(rename = "response.output_item.done")]
    OutputItemDone {
        output_index: u32,
        item: Box<OutputItem>,
        #[serde(default)]
        sequence_number: u32,
    },
    #[serde(rename = "response.content_part.added")]
    ContentPartAdded {
        item_id: String,
        output_index: u32,
        content_index: u32,
        part: OutputContent,
        #[serde(default)]
        sequence_number: u32,
    },
    #[serde(rename = "response.content_part.done")]
    ContentPartDone {
        item_id: String,
        output_index: u32,
        content_index: u32,
        part: OutputContent,
        #[serde(default)]
        sequence_number: u32,
    },
    #[serde(rename = "response.output_text.delta")]
    OutputTextDelta {
        item_id: String,
        output_index: u32,
        content_index: u32,
        delta: String,
        #[serde(default, deserialize_with = "deserialize_null_default")]
        logprobs: Vec<LogProb>,
        #[serde(default)]
        sequence_number: u32,
    },
    #[serde(rename = "response.output_text.done")]
    OutputTextDone {
        item_id: String,
        output_index: u32,
        content_index: u32,
        text: String,
        #[serde(default, deserialize_with = "deserialize_null_default")]
        logprobs: Vec<LogProb>,
        #[serde(default)]
        sequence_number: u32,
    },
    #[serde(rename = "response.output_text.annotation.added")]
    OutputTextAnnotationAdded {
        item_id: String,
        output_index: u32,
        content_index: u32,
        annotation_index: u32,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        annotation: Option<Annotation>,
        #[serde(default)]
        sequence_number: u32,
    },
    #[serde(rename = "response.refusal.delta")]
    RefusalDelta {
        item_id: String,
        output_index: u32,
        content_index: u32,
        delta: String,
        #[serde(default)]
        sequence_number: u32,
    },
    #[serde(rename = "response.refusal.done")]
    RefusalDone {
        item_id: String,
        output_index: u32,
        content_index: u32,
        refusal: String,
        #[serde(default)]
        sequence_number: u32,
    },
    #[serde(rename = "response.reasoning_summary_part.added")]
    ReasoningSummaryPartAdded {
        item_id: String,
        output_index: u32,
        summary_index: u32,
        part: SummaryTextContent,
        #[serde(default)]
        sequence_number: u32,
    },
    #[serde(rename = "response.reasoning_summary_part.done")]
    ReasoningSummaryPartDone {
        item_id: String,
        output_index: u32,
        summary_index: u32,
        part: SummaryTextContent,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        status: Option<String>,
        #[serde(default)]
        sequence_number: u32,
    },
    #[serde(rename = "response.reasoning_summary_text.delta")]
    ReasoningSummaryTextDelta {
        item_id: String,
        output_index: u32,
        summary_index: u32,
        delta: String,
        #[serde(default)]
        sequence_number: u32,
    },
    #[serde(rename = "response.reasoning_summary_text.done")]
    ReasoningSummaryTextDone {
        item_id: String,
        output_index: u32,
        summary_index: u32,
        text: String,
        #[serde(default)]
        sequence_number: u32,
    },
    #[serde(rename = "response.reasoning_text.delta")]
    ReasoningTextDelta {
        item_id: String,
        output_index: u32,
        content_index: u32,
        delta: String,
        #[serde(default)]
        sequence_number: u32,
    },
    #[serde(rename = "response.reasoning_text.done")]
    ReasoningTextDone {
        item_id: String,
        output_index: u32,
        content_index: u32,
        text: String,
        #[serde(default)]
        sequence_number: u32,
    },
    #[serde(rename = "response.function_call_arguments.delta")]
    FunctionCallArgumentsDelta {
        item_id: String,
        output_index: u32,
        delta: String,
        #[serde(default)]
        sequence_number: u32,
    },
    #[serde(rename = "response.function_call_arguments.done")]
    FunctionCallArgumentsDone {
        item_id: String,
        output_index: u32,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<String>,
        arguments: String,
        #[serde(default)]
        sequence_number: u32,
    },
    #[serde(rename = "response.custom_tool_call_input.delta")]
    CustomToolCallInputDelta {
        item_id: String,
        output_index: u32,
        delta: String,
        #[serde(default)]
        sequence_number: u32,
    },
    #[serde(rename = "response.custom_tool_call_input.done")]
    CustomToolCallInputDone {
        item_id: String,
        output_index: u32,
        input: String,
        #[serde(default)]
        sequence_number: u32,
    },
    #[serde(rename = "response.audio.delta")]
    AudioDelta {
        delta: String,
        #[serde(default)]
        sequence_number: u32,
    },
    #[serde(rename = "response.audio.done")]
    AudioDone {
        #[serde(default)]
        sequence_number: u32,
    },
    #[serde(rename = "response.audio.transcript.delta")]
    AudioTranscriptDelta {
        delta: String,
        #[serde(default)]
        sequence_number: u32,
    },
    #[serde(rename = "response.audio.transcript.done")]
    AudioTranscriptDone {
        #[serde(default)]
        sequence_number: u32,
    },
    #[serde(rename = "response.web_search_call.in_progress")]
    WebSearchCallInProgress {
        item_id: String,
        output_index: u32,
        #[serde(default)]
        sequence_number: u32,
    },
    #[serde(rename = "response.web_search_call.searching")]
    WebSearchCallSearching {
        item_id: String,
        output_index: u32,
        #[serde(default)]
        sequence_number: u32,
    },
    #[serde(rename = "response.web_search_call.completed")]
    WebSearchCallCompleted {
        item_id: String,
        output_index: u32,
        #[serde(default)]
        sequence_number: u32,
    },
    #[serde(rename = "response.file_search_call.in_progress")]
    FileSearchCallInProgress {
        item_id: String,
        output_index: u32,
        #[serde(default)]
        sequence_number: u32,
    },
    #[serde(rename = "response.file_search_call.searching")]
    FileSearchCallSearching {
        item_id: String,
        output_index: u32,
        #[serde(default)]
        sequence_number: u32,
    },
    #[serde(rename = "response.file_search_call.completed")]
    FileSearchCallCompleted {
        item_id: String,
        output_index: u32,
        #[serde(default)]
        sequence_number: u32,
    },
    #[serde(rename = "response.code_interpreter_call.in_progress")]
    CodeInterpreterCallInProgress {
        item_id: String,
        output_index: u32,
        #[serde(default)]
        sequence_number: u32,
    },
    #[serde(rename = "response.code_interpreter_call.interpreting")]
    CodeInterpreterCallInterpreting {
        item_id: String,
        output_index: u32,
        #[serde(default)]
        sequence_number: u32,
    },
    #[serde(rename = "response.code_interpreter_call.completed")]
    CodeInterpreterCallCompleted {
        item_id: String,
        output_index: u32,
        #[serde(default)]
        sequence_number: u32,
    },
    #[serde(rename = "response.code_interpreter_call_code.delta")]
    CodeInterpreterCallCodeDelta {
        item_id: String,
        output_index: u32,
        delta: String,
        #[serde(default)]
        sequence_number: u32,
    },
    #[serde(rename = "response.code_interpreter_call_code.done")]
    CodeInterpreterCallCodeDone {
        item_id: String,
        output_index: u32,
        code: String,
        #[serde(default)]
        sequence_number: u32,
    },
    #[serde(rename = "response.compaction.compacting")]
    CompactionCompacting {
        item_id: String,
        output_index: u32,
        #[serde(default)]
        sequence_number: u32,
    },
    #[serde(rename = "response.image_generation_call.in_progress")]
    ImageGenerationCallInProgress {
        item_id: String,
        output_index: u32,
        #[serde(default)]
        sequence_number: u32,
    },
    #[serde(rename = "response.image_generation_call.generating")]
    ImageGenerationCallGenerating {
        item_id: String,
        output_index: u32,
        #[serde(default)]
        sequence_number: u32,
    },
    #[serde(rename = "response.image_generation_call.completed")]
    ImageGenerationCallCompleted {
        item_id: String,
        output_index: u32,
        #[serde(default)]
        sequence_number: u32,
    },
    #[serde(rename = "response.image_generation_call.partial_image")]
    ImageGenerationCallPartialImage {
        item_id: String,
        output_index: u32,
        partial_image_b64: String,
        partial_image_index: u32,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        background: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        output_format: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        quality: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        size: Option<String>,
        #[serde(default)]
        sequence_number: u32,
    },
    #[serde(rename = "response.mcp_call.in_progress")]
    McpCallInProgress {
        item_id: String,
        output_index: u32,
        #[serde(default)]
        sequence_number: u32,
    },
    #[serde(rename = "response.mcp_call.completed")]
    McpCallCompleted {
        item_id: String,
        output_index: u32,
        #[serde(default)]
        sequence_number: u32,
    },
    #[serde(rename = "response.mcp_call.failed")]
    McpCallFailed {
        item_id: String,
        output_index: u32,
        #[serde(default)]
        sequence_number: u32,
    },
    #[serde(rename = "response.mcp_call_arguments.delta")]
    McpCallArgumentsDelta {
        item_id: String,
        output_index: u32,
        delta: String,
        #[serde(default)]
        sequence_number: u32,
    },
    #[serde(rename = "response.mcp_call_arguments.done")]
    McpCallArgumentsDone {
        item_id: String,
        output_index: u32,
        arguments: String,
        #[serde(default)]
        sequence_number: u32,
    },
    #[serde(rename = "response.mcp_list_tools.in_progress")]
    McpListToolsInProgress {
        item_id: String,
        output_index: u32,
        #[serde(default)]
        sequence_number: u32,
    },
    #[serde(rename = "response.mcp_list_tools.completed")]
    McpListToolsCompleted {
        item_id: String,
        output_index: u32,
        #[serde(default)]
        sequence_number: u32,
    },
    #[serde(rename = "response.mcp_list_tools.failed")]
    McpListToolsFailed {
        item_id: String,
        output_index: u32,
        #[serde(default)]
        sequence_number: u32,
    },
    #[serde(rename = "response.shell_call_command.added")]
    ShellCallCommandAdded {
        command: String,
        command_index: u32,
        output_index: u32,
        #[serde(default)]
        sequence_number: u32,
    },
    #[serde(rename = "response.shell_call_command.delta")]
    ShellCallCommandDelta {
        command_index: u32,
        delta: String,
        output_index: u32,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        obfuscation: Option<String>,
        #[serde(default)]
        sequence_number: u32,
    },
    #[serde(rename = "response.shell_call_command.done")]
    ShellCallCommandDone {
        command: String,
        command_index: u32,
        output_index: u32,
        #[serde(default)]
        sequence_number: u32,
    },
    #[serde(rename = "response.shell_call_output_content.delta")]
    ShellCallOutputContentDelta {
        command_index: u32,
        delta: ShellCallOutputContentDelta,
        item_id: String,
        output_index: u32,
        #[serde(default)]
        sequence_number: u32,
    },
    #[serde(rename = "response.shell_call_output_content.done")]
    ShellCallOutputContentDone {
        command_index: u32,
        item_id: String,
        output: Vec<ShellOutputChunk>,
        output_index: u32,
        #[serde(default)]
        sequence_number: u32,
    },
    #[serde(rename = "error", alias = "response.error")]
    ResponseError {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        code: Option<String>,
        message: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        headers: Option<RetryAfterHeaders>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        param: Option<String>,
        #[serde(default)]
        sequence_number: u32,
    },
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Default, Serialize, PartialEq, Eq)]
pub struct RoutingHeaders {
    #[serde(
        rename = "x-codex-turn-state",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub turn_state: Option<String>,
}

impl<'de> Deserialize<'de> for RoutingHeaders {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct HeadersVisitor;

        impl<'de> Visitor<'de> for HeadersVisitor {
            type Value = RoutingHeaders;

            fn expecting(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
                formatter.write_str("an object of response headers")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut headers = RoutingHeaders::default();
                while let Some(name) = map.next_key::<String>()? {
                    if name.eq_ignore_ascii_case("x-codex-turn-state") {
                        headers.turn_state = map.next_value()?;
                    } else {
                        let _: IgnoredAny = map.next_value()?;
                    }
                }
                Ok(headers)
            }
        }

        deserializer.deserialize_map(HeadersVisitor)
    }
}
