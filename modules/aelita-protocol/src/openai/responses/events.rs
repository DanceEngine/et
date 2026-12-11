use serde::{Deserialize, Serialize};

use crate::macros::{ci_headers, deserialize_null_default, wire_structs};
use crate::openai::errors::RetryAfterHeaders;

use super::items::{
    Annotation, ItemStatus, LogProb, OutputContent, OutputItem, ShellOutputChunk,
    SummaryTextContent,
};
use super::tools::{ImageGenerationBackground, ImageOutputFormat, ImageQuality, ImageSize};
use super::types::{Response, ResponseErrorCode};

wire_structs! {
    #[derive(Default)]
    pub struct ShellCallOutputContentDelta { ? stderr: String, ? stdout: String, }
}

ci_headers! {
    pub struct RoutingHeaders("an object of response headers") {
        turn_state => "x-codex-turn-state",
    }
}

macro_rules! responses_events {
    (
        response: [ $( $r_var:ident => $r_wire:literal ),* $(,)? ],
        item_status: [ $( $s_var:ident => $s_wire:literal ),* $(,)? ],
        item_delta: [ $( $d_var:ident => $d_wire:literal ),* $(,)? ],
        item_extra: [
            $( $ie_var:ident => $ie_wire:literal {
                $( $(#[$ie_rm:meta])* $ie_rf:ident : $ie_rt:ty , )*
                $( ? $(#[$ie_om:meta])* $ie_of:ident : $ie_ot:ty , )*
            } ),* $(,)?
        ],
        seq_extra: [
            $( $(#[$se_vm:meta])* $se_var:ident => $se_wire:literal {
                $( $(#[$se_rm:meta])* $se_rf:ident : $se_rt:ty , )*
                $( ? $(#[$se_om:meta])* $se_of:ident : $se_ot:ty , )*
            } ),* $(,)?
        ],
    ) => {
        #[derive(Debug, Clone, Deserialize, Serialize, PartialEq)]
        #[serde(tag = "type")]
        pub enum ResponsesStreamEvent {
            #[serde(rename = "codex.response.metadata", alias = "response.metadata")]
            Metadata {
                #[serde(default, skip_serializing_if = "Option::is_none")]
                headers: Option<RoutingHeaders>,
            },
            $(
                #[serde(rename = $r_wire)]
                $r_var { response: Box<Response>, #[serde(default)] sequence_number: u32 },
            )*
            $(
                #[serde(rename = $s_wire)]
                $s_var { item_id: String, output_index: u32, #[serde(default)] sequence_number: u32 },
            )*
            $(
                #[serde(rename = $d_wire)]
                $d_var {
                    item_id: String,
                    output_index: u32,
                    delta: String,
                    #[serde(default, skip_serializing_if = "Option::is_none")]
                    obfuscation: Option<String>,
                    #[serde(default)] sequence_number: u32,
                },
            )*
            $(
                #[serde(rename = $ie_wire)]
                $ie_var {
                    item_id: String,
                    output_index: u32,
                    $( $(#[$ie_rm])* $ie_rf: $ie_rt, )*
                    $( $(#[$ie_om])* #[serde(default, skip_serializing_if = "Option::is_none")] $ie_of: Option<$ie_ot>, )*
                    #[serde(default)] sequence_number: u32,
                },
            )*
            $(
                $(#[$se_vm])*
                #[serde(rename = $se_wire)]
                $se_var {
                    $( $(#[$se_rm])* $se_rf: $se_rt, )*
                    $( $(#[$se_om])* #[serde(default, skip_serializing_if = "Option::is_none")] $se_of: Option<$se_ot>, )*
                    #[serde(default)] sequence_number: u32,
                },
            )*
            #[serde(other)]
            Unknown,
        }
    };
}

responses_events! {
    response: [
        Created => "response.created",
        InProgress => "response.in_progress",
        Completed => "response.completed",
        Incomplete => "response.incomplete",
        Failed => "response.failed",
        Cancelled => "response.cancelled",
        Queued => "response.queued",
    ],
    item_status: [
        WebSearchCallInProgress => "response.web_search_call.in_progress",
        WebSearchCallSearching => "response.web_search_call.searching",
        WebSearchCallCompleted => "response.web_search_call.completed",
        FileSearchCallInProgress => "response.file_search_call.in_progress",
        FileSearchCallSearching => "response.file_search_call.searching",
        FileSearchCallCompleted => "response.file_search_call.completed",
        CodeInterpreterCallInProgress => "response.code_interpreter_call.in_progress",
        CodeInterpreterCallInterpreting => "response.code_interpreter_call.interpreting",
        CodeInterpreterCallCompleted => "response.code_interpreter_call.completed",
        CompactionCompacting => "response.compaction.compacting",
        ImageGenerationCallInProgress => "response.image_generation_call.in_progress",
        ImageGenerationCallGenerating => "response.image_generation_call.generating",
        ImageGenerationCallCompleted => "response.image_generation_call.completed",
        McpCallInProgress => "response.mcp_call.in_progress",
        McpCallCompleted => "response.mcp_call.completed",
        McpCallFailed => "response.mcp_call.failed",
        McpListToolsInProgress => "response.mcp_list_tools.in_progress",
        McpListToolsCompleted => "response.mcp_list_tools.completed",
        McpListToolsFailed => "response.mcp_list_tools.failed",
    ],
    item_delta: [
        FunctionCallArgumentsDelta => "response.function_call_arguments.delta",
        CustomToolCallInputDelta => "response.custom_tool_call_input.delta",
        CodeInterpreterCallCodeDelta => "response.code_interpreter_call_code.delta",
        McpCallArgumentsDelta => "response.mcp_call_arguments.delta",
    ],
    item_extra: [
        ContentPartAdded => "response.content_part.added" { content_index: u32, part: OutputContent, },
        ContentPartDone => "response.content_part.done" { content_index: u32, part: OutputContent, },
        OutputTextDelta => "response.output_text.delta" {
            content_index: u32, delta: String,
            #[serde(default, deserialize_with = "deserialize_null_default")] logprobs: Vec<LogProb>,
            ? obfuscation: String,
        },
        OutputTextDone => "response.output_text.done" {
            content_index: u32, text: String,
            #[serde(default, deserialize_with = "deserialize_null_default")] logprobs: Vec<LogProb>,
        },
        OutputTextAnnotationAdded => "response.output_text.annotation.added" {
            content_index: u32, annotation_index: u32, ? annotation: Annotation,
        },
        RefusalDelta => "response.refusal.delta" { content_index: u32, delta: String, ? obfuscation: String, },
        RefusalDone => "response.refusal.done" { content_index: u32, refusal: String, },
        ReasoningSummaryPartAdded => "response.reasoning_summary_part.added" {
            summary_index: u32, part: SummaryTextContent,
        },
        ReasoningSummaryPartDone => "response.reasoning_summary_part.done" {
            summary_index: u32, part: SummaryTextContent, ? status: ItemStatus,
        },
        ReasoningSummaryTextDelta => "response.reasoning_summary_text.delta" {
            summary_index: u32, delta: String, ? obfuscation: String,
        },
        ReasoningSummaryTextDone => "response.reasoning_summary_text.done" { summary_index: u32, text: String, },
        ReasoningTextDelta => "response.reasoning_text.delta" {
            content_index: u32, delta: String, ? obfuscation: String,
        },
        ReasoningTextDone => "response.reasoning_text.done" { content_index: u32, text: String, },
        FunctionCallArgumentsDone => "response.function_call_arguments.done" { arguments: String, ? name: String, },
        CustomToolCallInputDone => "response.custom_tool_call_input.done" { input: String, },
        CodeInterpreterCallCodeDone => "response.code_interpreter_call_code.done" { code: String, },
        ImageGenerationCallPartialImage => "response.image_generation_call.partial_image" {
            partial_image_b64: String, partial_image_index: u32,
            ? background: ImageGenerationBackground, ? output_format: ImageOutputFormat,
            ? quality: ImageQuality, ? size: ImageSize,
        },
        McpCallArgumentsDone => "response.mcp_call_arguments.done" { arguments: String, },
        ShellCallOutputContentDelta => "response.shell_call_output_content.delta" {
            command_index: u32, delta: ShellCallOutputContentDelta, ? obfuscation: String,
        },
        ShellCallOutputContentDone => "response.shell_call_output_content.done" {
            command_index: u32, output: Vec<ShellOutputChunk>,
        },
    ],
    seq_extra: [
        OutputItemAdded => "response.output_item.added" { output_index: u32, item: Box<OutputItem>, },
        OutputItemDone => "response.output_item.done" { output_index: u32, item: Box<OutputItem>, },
        AudioDelta => "response.audio.delta" { delta: String, ? obfuscation: String, },
        AudioDone => "response.audio.done" {},
        AudioTranscriptDelta => "response.audio.transcript.delta" { delta: String, ? obfuscation: String, },
        AudioTranscriptDone => "response.audio.transcript.done" {},
        ShellCallCommandAdded => "response.shell_call_command.added" { command: String, command_index: u32, output_index: u32, },
        ShellCallCommandDelta => "response.shell_call_command.delta" {
            command_index: u32, delta: String, output_index: u32, ? obfuscation: String,
        },
        ShellCallCommandDone => "response.shell_call_command.done" { command: String, command_index: u32, output_index: u32, },
        #[serde(alias = "response.error")]
        ResponseError => "error" {
            message: String, ? code: ResponseErrorCode, ? headers: RetryAfterHeaders, ? param: String,
        },
    ],
}
