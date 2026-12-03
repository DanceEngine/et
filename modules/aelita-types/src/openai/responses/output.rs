//! OpenAI Responses API 有序输出条目（用于上下文高保真保存与后续 `input` 原样回放）。

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::macros::deserialize_null_default;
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

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ResponseOutputText {
    #[serde(rename = "type", default, skip_serializing_if = "Option::is_none")]
    pub ty: Option<String>,
    pub text: String,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub annotations: Vec<Annotation>,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub logprobs: Vec<LogProb>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum OutputContent {
    OutputText {
        text: String,
        #[serde(default, deserialize_with = "deserialize_null_default")]
        annotations: Vec<Annotation>,
        #[serde(default, deserialize_with = "deserialize_null_default")]
        logprobs: Vec<LogProb>,
    },
    Refusal {
        refusal: String,
    },
    SummaryText {
        text: String,
    },
    ReasoningText {
        text: String,
    },
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AgentMessageContent {
    InputText {
        text: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        prompt_cache_breakpoint: Option<PromptCacheBreakpoint>,
    },
    OutputText {
        text: String,
        #[serde(default)]
        annotations: Vec<Annotation>,
        #[serde(default)]
        logprobs: Vec<LogProb>,
    },
    Text {
        text: String,
    },
    SummaryText {
        text: String,
    },
    ReasoningText {
        text: String,
    },
    Refusal {
        refusal: String,
    },
    InputImage {
        detail: ImageDetail,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        file_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        image_url: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        prompt_cache_breakpoint: Option<PromptCacheBreakpoint>,
    },
    ComputerScreenshot {
        detail: ImageDetail,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        file_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        image_url: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        prompt_cache_breakpoint: Option<PromptCacheBreakpoint>,
    },
    InputFile {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        detail: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        file_data: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        file_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        file_url: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        filename: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        prompt_cache_breakpoint: Option<PromptCacheBreakpoint>,
    },
    EncryptedContent {
        encrypted_content: String,
    },
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompactionOutputItem {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    pub encrypted_content: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_by: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OutputMessageItem {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub phase: Option<AssistantPhase>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub content: Vec<OutputContent>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FunctionCallItem {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub call_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub arguments: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    #[serde(default, rename = "async", skip_serializing_if = "Option::is_none")]
    pub is_async: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub caller: Option<ItemCaller>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub namespace: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FunctionCallOutputItem {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub call_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output: Option<ToolCallOutputContent>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub caller: Option<ItemCaller>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_by: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub namespace: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdditionalToolsItem {
    pub id: String,
    pub role: String,
    #[serde(default)]
    pub tools: Vec<Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AgentMessageItem {
    pub id: String,
    pub author: String,
    #[serde(default)]
    pub content: Vec<AgentMessageContent>,
    pub recipient: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<AgentInfo>,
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
    /// 构造用于下轮 Responses 请求 `input` 回放的条目副本（剥离 `Reasoning` 的输出专用 `status`）。
    #[must_use]
    pub fn for_input_replay(&self) -> Self {
        match self {
            Self::Reasoning(reasoning) => Self::Reasoning(reasoning.for_input_replay()),
            other => other.clone(),
        }
    }
}
