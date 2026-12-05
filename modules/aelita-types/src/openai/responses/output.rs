//! OpenAI Responses API 有序输出条目（用于上下文高保真保存与后续 `input` 原样回放）。

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::macros::{deserialize_null_default, wire_enum, wire_structs};
use crate::protocol::AssistantPhase;

use super::compaction::{Annotation, LogProb};
use super::reasoning::ReasoningItem;
use super::tools::{
    AgentInfo, ApplyPatchToolCall, ApplyPatchToolCallOutput, CodeInterpreterToolCall,
    ComputerToolCall, ComputerToolCallOutput, CustomToolCall, CustomToolCallOutput,
    FileSearchToolCall, ImageDetail, ImageGenerationToolCall, ItemCaller, LocalShellToolCall,
    LocalShellToolCallOutput, McpApprovalRequest, McpApprovalResponse, McpListTools, McpToolCall,
    MultiAgentCall, MultiAgentCallOutput, ProgramCall, ProgramOutput, PromptCacheBreakpoint,
    ShellToolCall, ShellToolCallOutput, ToolCallOutputContent, ToolSearchCall, ToolSearchOutput,
    WebSearchToolCall,
};

wire_structs! {
    no_eq pub struct ResponseOutputText {
        #[serde(rename = "type")] pub ty?: String, pub text: String,
        #[serde(default, deserialize_with = "deserialize_null_default")] pub annotations: Vec<Annotation>,
        #[serde(default, deserialize_with = "deserialize_null_default")] pub logprobs: Vec<LogProb>,
    }
    pub struct CompactionOutputItem { pub id?: String, pub encrypted_content: String, pub created_by?: String }
    no_eq pub struct OutputMessageItem {
        pub id: String, pub phase?: AssistantPhase, pub role?: String,
        #[serde(default, deserialize_with = "deserialize_null_default")] pub content: Vec<OutputContent>,
        pub status?: String,
    }
    pub struct FunctionCallItem {
        pub id?: String, pub call_id?: String, pub name?: String, pub arguments?: String,
        pub status?: String, #[serde(rename = "async")] pub is_async?: bool,
        pub caller?: ItemCaller, pub namespace?: String,
    }
    pub struct FunctionCallOutputItem {
        pub id?: String, pub call_id?: String, pub output?: ToolCallOutputContent, pub status?: String,
        pub caller?: ItemCaller, pub created_by?: String, pub name?: String, pub namespace?: String,
    }
    pub struct AdditionalToolsItem { pub id: String, pub role: String, #[serde(default)] pub tools: Vec<Value> }
    no_eq pub struct AgentMessageItem {
        pub id: String, pub author: String, #[serde(default)] pub content: Vec<AgentMessageContent>,
        pub recipient: String, pub agent?: AgentInfo,
    }
}

wire_enum! {
    #[serde(tag = "type", rename_all = "snake_case")]
    no_eq pub enum OutputContent {
        OutputText {
            text: String,
            #[serde(default, deserialize_with = "deserialize_null_default")] annotations: Vec<Annotation>,
            #[serde(default, deserialize_with = "deserialize_null_default")] logprobs: Vec<LogProb>,
        },
        Refusal { refusal: String }, SummaryText { text: String }, ReasoningText { text: String },
        #[serde(other)] Unknown,
    }
}

wire_enum! {
    #[serde(tag = "type", rename_all = "snake_case")]
    no_eq pub enum AgentMessageContent {
        InputText { text: String, prompt_cache_breakpoint?: PromptCacheBreakpoint },
        OutputText { text: String, #[serde(default)] annotations: Vec<Annotation>, #[serde(default)] logprobs: Vec<LogProb> },
        Text { text: String }, SummaryText { text: String }, ReasoningText { text: String }, Refusal { refusal: String },
        InputImage { detail: ImageDetail, file_id?: String, image_url?: String, prompt_cache_breakpoint?: PromptCacheBreakpoint },
        ComputerScreenshot { detail: ImageDetail, file_id?: String, image_url?: String, prompt_cache_breakpoint?: PromptCacheBreakpoint },
        InputFile { detail?: String, file_data?: String, file_id?: String, file_url?: String, filename?: String, prompt_cache_breakpoint?: PromptCacheBreakpoint },
        EncryptedContent { encrypted_content: String },
        #[serde(other)] Unknown,
    }
}

/// Responses API 有序输出条目集合（序列化与 wire JSON 一致，可直接作为下轮 `input` 回放）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum OutputItem {
    #[serde(alias = "compaction_summary")]
    Compaction(CompactionOutputItem),
    Message(OutputMessageItem),
    FunctionCall(FunctionCallItem),
    FunctionCallOutput(FunctionCallOutputItem),
    Reasoning(ReasoningItem),
    WebSearchCall(WebSearchToolCall),
    FileSearchCall(FileSearchToolCall),
    ComputerCall(ComputerToolCall),
    ComputerCallOutput(ComputerToolCallOutput),
    CodeInterpreterCall(CodeInterpreterToolCall),
    ImageGenerationCall(ImageGenerationToolCall),
    LocalShellCall(LocalShellToolCall),
    LocalShellCallOutput(LocalShellToolCallOutput),
    ShellCall(ShellToolCall),
    ShellCallOutput(ShellToolCallOutput),
    ApplyPatchCall(ApplyPatchToolCall),
    ApplyPatchCallOutput(ApplyPatchToolCallOutput),
    McpCall(McpToolCall),
    McpListTools(McpListTools),
    McpApprovalRequest(McpApprovalRequest),
    McpApprovalResponse(McpApprovalResponse),
    CustomToolCall(CustomToolCall),
    CustomToolCallOutput(CustomToolCallOutput),
    Program(ProgramCall),
    ProgramOutput(ProgramOutput),
    ToolSearchCall(ToolSearchCall),
    ToolSearchOutput(ToolSearchOutput),
    AdditionalTools(AdditionalToolsItem),
    AgentMessage(AgentMessageItem),
    MultiAgentCall(MultiAgentCall),
    MultiAgentCallOutput(MultiAgentCallOutput),
    #[serde(other)]
    Unknown,
}

impl OutputItem {
    #[must_use]
    pub fn for_input_replay(&self) -> Self {
        match self {
            Self::Reasoning(reasoning) => Self::Reasoning(reasoning.for_input_replay()),
            other => other.clone(),
        }
    }
}
