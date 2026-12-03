use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::macros::define_open_string_enum;

use super::event::StopReason;
use super::usage::Usage;

pub type Message = RawMessage;

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct RawMessage {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub container: Option<ContainerInfo>,
    pub content: Vec<ContentBlock>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_management: Option<ContextManagementResponse>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diagnostics: Option<Diagnostics>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_transformations: Option<Vec<InputTransformation>>,
    pub model: String,
    pub role: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop_details: Option<RefusalStopDetails>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop_reason: Option<StopReason>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop_sequence: Option<String>,
    #[serde(rename = "type")]
    pub ty: String,
    pub usage: Usage,
}

define_open_string_enum! {
    pub enum ContainerSkillType {
        Anthropic => "anthropic",
        Custom => "custom",
    }
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct ContainerSkill {
    pub skill_id: String,
    #[serde(rename = "type")]
    pub ty: ContainerSkillType,
    pub version: String,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct ContainerInfo {
    pub id: String,
    pub expires_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skills: Option<Vec<ContainerSkill>>,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum CacheMissReason {
    ModelChanged {
        cache_missed_input_tokens: u64,
    },
    SystemChanged {
        cache_missed_input_tokens: u64,
    },
    ToolsChanged {
        cache_missed_input_tokens: u64,
    },
    MessagesChanged {
        cache_missed_input_tokens: u64,
    },
    PreviousMessageNotFound,
    Unavailable,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct Diagnostics {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_miss_reason: Option<CacheMissReason>,
}

define_open_string_enum! {
    pub enum RefusalCategory {
        Cyber => "cyber",
        Bio => "bio",
        FrontierLlm => "frontier_llm",
        ReasoningExtraction => "reasoning_extraction",
        GeneralHarms => "general_harms",
    }
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct RefusalStopDetails {
    #[serde(rename = "type")]
    pub ty: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub category: Option<RefusalCategory>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub explanation: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fallback_credit_token: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fallback_has_prefill_claim: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recommended_model: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(tag = "type")]
pub enum ContextManagementEditResponse {
    #[serde(rename = "clear_tool_uses_20250919")]
    ClearToolUses20250919 {
        cleared_input_tokens: u64,
        cleared_tool_uses: u64,
    },
    #[serde(rename = "clear_thinking_20251015")]
    ClearThinking20251015 {
        cleared_input_tokens: u64,
        cleared_thinking_turns: u64,
    },
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct ContextManagementResponse {
    pub applied_edits: Vec<ContextManagementEditResponse>,
}

define_open_string_enum! {
    pub enum InputTransformationReason {
        ModelBindingMismatch => "model_binding_mismatch",
        PrefixBindingMismatch => "prefix_binding_mismatch",
        OrganizationBindingMismatch => "organization_binding_mismatch",
        EndUserBindingMismatch => "end_user_binding_mismatch",
    }
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum InputTransformation {
    ThinkingDropped {
        path: String,
        reason: InputTransformationReason,
    },
    ThinkingMismatchAllowed {
        path: String,
        reason: InputTransformationReason,
    },
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct CitationCharLocation {
    pub cited_text: String,
    pub document_index: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub document_title: Option<String>,
    pub end_char_index: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_id: Option<String>,
    pub start_char_index: u32,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct CitationPageLocation {
    pub cited_text: String,
    pub document_index: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub document_title: Option<String>,
    pub end_page_number: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_id: Option<String>,
    pub start_page_number: u32,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct CitationContentBlockLocation {
    pub cited_text: String,
    pub document_index: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub document_title: Option<String>,
    pub end_block_index: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_id: Option<String>,
    pub start_block_index: u32,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct CitationWebSearchResultLocation {
    pub cited_text: String,
    pub encrypted_index: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    pub url: String,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct CitationSearchResultLocation {
    pub cited_text: String,
    pub end_block_index: u32,
    pub search_result_index: u32,
    pub source: String,
    pub start_block_index: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Citation {
    CharLocation(CitationCharLocation),
    PageLocation(CitationPageLocation),
    ContentBlockLocation(CitationContentBlockLocation),
    WebSearchResultLocation(CitationWebSearchResultLocation),
    SearchResultLocation(CitationSearchResultLocation),
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct TextBlock {
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub citations: Option<Vec<Citation>>,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct ThinkingBlock {
    pub thinking: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signature: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct RedactedThinkingBlock {
    pub data: String,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(tag = "type")]
pub enum ToolCaller {
    #[serde(rename = "direct")]
    Direct,
    #[serde(rename = "code_execution_20250825")]
    CodeExecution20250825 { tool_id: String },
    #[serde(rename = "code_execution_20260120")]
    CodeExecution20260120 { tool_id: String },
    #[serde(rename = "code_execution_20260521")]
    CodeExecution20260521 { tool_id: String },
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct ToolUseBlock {
    pub id: String,
    pub input: Value,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub caller: Option<ToolCaller>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub toolset_name: Option<String>,
    #[serde(skip)]
    pub partial_json: String,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct ServerToolUseBlock {
    pub id: String,
    pub input: Value,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub caller: Option<ToolCaller>,
    #[serde(skip)]
    pub partial_json: String,
}

define_open_string_enum! {
    pub enum WebSearchToolResultErrorCode {
        InvalidToolInput => "invalid_tool_input",
        Unavailable => "unavailable",
        MaxUsesExceeded => "max_uses_exceeded",
        TooManyRequests => "too_many_requests",
        QueryTooLong => "query_too_long",
        RequestTooLarge => "request_too_large",
    }
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct WebSearchToolResultError {
    #[serde(rename = "type", default, skip_serializing_if = "Option::is_none")]
    pub ty: Option<String>,
    pub error_code: WebSearchToolResultErrorCode,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct WebSearchResultBlock {
    #[serde(rename = "type", default, skip_serializing_if = "Option::is_none")]
    pub ty: Option<String>,
    pub encrypted_content: String,
    pub title: String,
    pub url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub page_age: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(untagged)]
pub enum WebSearchToolResultContent {
    Error(WebSearchToolResultError),
    Results(Vec<WebSearchResultBlock>),
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct WebSearchToolResultBlock {
    pub tool_use_id: String,
    pub content: WebSearchToolResultContent,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub caller: Option<ToolCaller>,
}

define_open_string_enum! {
    pub enum WebFetchToolResultErrorCode {
        InvalidToolInput => "invalid_tool_input",
        UrlTooLong => "url_too_long",
        UrlNotAllowed => "url_not_allowed",
        UrlNotInPriorContext => "url_not_in_prior_context",
        UrlNotAccessible => "url_not_accessible",
        UnsupportedContentType => "unsupported_content_type",
        TooManyRequests => "too_many_requests",
        MaxUsesExceeded => "max_uses_exceeded",
        Unavailable => "unavailable",
        ContentTooLarge => "content_too_large",
    }
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct WebFetchToolResultErrorBlock {
    pub error_code: WebFetchToolResultErrorCode,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct CitationsConfig {
    pub enabled: bool,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum DocumentSource {
    Base64 {
        data: String,
        media_type: String,
    },
    Text {
        data: String,
        media_type: String,
    },
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct DocumentBlock {
    #[serde(rename = "type", default, skip_serializing_if = "Option::is_none")]
    pub ty: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub citations: Option<CitationsConfig>,
    pub source: DocumentSource,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct WebFetchBlock {
    pub content: DocumentBlock,
    pub url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retrieved_at: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(tag = "type")]
pub enum WebFetchToolResultContent {
    #[serde(rename = "web_fetch_tool_result_error")]
    Error(WebFetchToolResultErrorBlock),
    #[serde(rename = "web_fetch_result")]
    Result(WebFetchBlock),
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct WebFetchToolResultBlock {
    pub tool_use_id: String,
    pub content: WebFetchToolResultContent,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub caller: Option<ToolCaller>,
}

define_open_string_enum! {
    pub enum CodeExecutionToolResultErrorCode {
        InvalidToolInput => "invalid_tool_input",
        Unavailable => "unavailable",
        TooManyRequests => "too_many_requests",
        ExecutionTimeExceeded => "execution_time_exceeded",
    }
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct CodeExecutionOutputBlock {
    #[serde(rename = "type", default, skip_serializing_if = "Option::is_none")]
    pub ty: Option<String>,
    pub file_id: String,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct CodeExecutionResultBlock {
    pub content: Vec<CodeExecutionOutputBlock>,
    pub return_code: i32,
    pub stderr: String,
    pub stdout: String,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct EncryptedCodeExecutionResultBlock {
    pub content: Vec<CodeExecutionOutputBlock>,
    pub encrypted_stdout: String,
    pub return_code: i32,
    pub stderr: String,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct CodeExecutionToolResultError {
    pub error_code: CodeExecutionToolResultErrorCode,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(tag = "type")]
pub enum CodeExecutionToolResultContent {
    #[serde(rename = "code_execution_tool_result_error")]
    Error(CodeExecutionToolResultError),
    #[serde(rename = "code_execution_result")]
    Result(CodeExecutionResultBlock),
    #[serde(rename = "encrypted_code_execution_result")]
    EncryptedResult(EncryptedCodeExecutionResultBlock),
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct CodeExecutionToolResultBlock {
    pub tool_use_id: String,
    pub content: CodeExecutionToolResultContent,
}

define_open_string_enum! {
    pub enum BashCodeExecutionToolResultErrorCode {
        InvalidToolInput => "invalid_tool_input",
        Unavailable => "unavailable",
        TooManyRequests => "too_many_requests",
        ExecutionTimeExceeded => "execution_time_exceeded",
        OutputFileTooLarge => "output_file_too_large",
    }
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct BashCodeExecutionOutputBlock {
    #[serde(rename = "type", default, skip_serializing_if = "Option::is_none")]
    pub ty: Option<String>,
    pub file_id: String,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct BashCodeExecutionResultBlock {
    pub content: Vec<BashCodeExecutionOutputBlock>,
    pub return_code: i32,
    pub stderr: String,
    pub stdout: String,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct BashCodeExecutionToolResultError {
    pub error_code: BashCodeExecutionToolResultErrorCode,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(tag = "type")]
pub enum BashCodeExecutionToolResultContent {
    #[serde(rename = "bash_code_execution_tool_result_error")]
    Error(BashCodeExecutionToolResultError),
    #[serde(rename = "bash_code_execution_result")]
    Result(BashCodeExecutionResultBlock),
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct BashCodeExecutionToolResultBlock {
    pub tool_use_id: String,
    pub content: BashCodeExecutionToolResultContent,
}

define_open_string_enum! {
    pub enum TextEditorCodeExecutionToolResultErrorCode {
        InvalidToolInput => "invalid_tool_input",
        Unavailable => "unavailable",
        TooManyRequests => "too_many_requests",
        ExecutionTimeExceeded => "execution_time_exceeded",
        FileNotFound => "file_not_found",
    }
}

define_open_string_enum! {
    pub enum TextEditorFileType {
        Text => "text",
        Image => "image",
        Pdf => "pdf",
    }
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct TextEditorCodeExecutionToolResultError {
    pub error_code: TextEditorCodeExecutionToolResultErrorCode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_message: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct TextEditorCodeExecutionViewResultBlock {
    pub content: String,
    pub file_type: TextEditorFileType,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub num_lines: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start_line: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_lines: Option<u32>,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct TextEditorCodeExecutionCreateResultBlock {
    pub is_file_update: bool,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct TextEditorCodeExecutionStrReplaceResultBlock {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lines: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub new_lines: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub new_start: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub old_lines: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub old_start: Option<u32>,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(tag = "type")]
pub enum TextEditorCodeExecutionToolResultContent {
    #[serde(rename = "text_editor_code_execution_tool_result_error")]
    Error(TextEditorCodeExecutionToolResultError),
    #[serde(rename = "text_editor_code_execution_view_result")]
    ViewResult(TextEditorCodeExecutionViewResultBlock),
    #[serde(rename = "text_editor_code_execution_create_result")]
    CreateResult(TextEditorCodeExecutionCreateResultBlock),
    #[serde(rename = "text_editor_code_execution_str_replace_result")]
    StrReplaceResult(TextEditorCodeExecutionStrReplaceResultBlock),
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct TextEditorCodeExecutionToolResultBlock {
    pub tool_use_id: String,
    pub content: TextEditorCodeExecutionToolResultContent,
}

define_open_string_enum! {
    pub enum ToolSearchToolResultErrorCode {
        InvalidToolInput => "invalid_tool_input",
        Unavailable => "unavailable",
        TooManyRequests => "too_many_requests",
        ExecutionTimeExceeded => "execution_time_exceeded",
    }
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct ToolReferenceBlock {
    #[serde(rename = "type", default, skip_serializing_if = "Option::is_none")]
    pub ty: Option<String>,
    pub tool_name: String,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct ToolSearchToolResultError {
    pub error_code: ToolSearchToolResultErrorCode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_message: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct ToolSearchToolSearchResultBlock {
    pub tool_references: Vec<ToolReferenceBlock>,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(tag = "type")]
pub enum ToolSearchToolResultContent {
    #[serde(rename = "tool_search_tool_result_error")]
    Error(ToolSearchToolResultError),
    #[serde(rename = "tool_search_tool_search_result")]
    Result(ToolSearchToolSearchResultBlock),
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct ToolSearchToolResultBlock {
    pub tool_use_id: String,
    pub content: ToolSearchToolResultContent,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct ContainerUploadBlock {
    pub file_id: String,
}

define_open_string_enum! {
    pub enum AdvisorToolResultErrorCode {
        MaxUsesExceeded => "max_uses_exceeded",
        PromptTooLong => "prompt_too_long",
        TooManyRequests => "too_many_requests",
        Overloaded => "overloaded",
        Unavailable => "unavailable",
        ExecutionTimeExceeded => "execution_time_exceeded",
        ModelNotFound => "model_not_found",
    }
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct AdvisorToolResultError {
    pub error_code: AdvisorToolResultErrorCode,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct AdvisorResultBlock {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop_reason: Option<String>,
    pub text: String,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct AdvisorRedactedResultBlock {
    pub encrypted_content: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop_reason: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(tag = "type")]
pub enum AdvisorToolResultContent {
    #[serde(rename = "advisor_tool_result_error")]
    Error(AdvisorToolResultError),
    #[serde(rename = "advisor_result")]
    Result(AdvisorResultBlock),
    #[serde(rename = "advisor_redacted_result")]
    RedactedResult(AdvisorRedactedResultBlock),
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct AdvisorToolResultBlock {
    pub tool_use_id: String,
    pub content: AdvisorToolResultContent,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct McpToolUseBlock {
    pub id: String,
    pub input: Value,
    pub name: String,
    pub server_name: String,
    #[serde(skip)]
    pub partial_json: String,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct McpToolResultTextBlock {
    #[serde(rename = "type", default, skip_serializing_if = "Option::is_none")]
    pub ty: Option<String>,
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub citations: Option<Vec<Citation>>,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(untagged)]
pub enum McpToolResultContent {
    Text(String),
    Blocks(Vec<McpToolResultTextBlock>),
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct McpToolResultBlock {
    pub content: McpToolResultContent,
    pub is_error: bool,
    pub tool_use_id: String,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct McpToolDefinition {
    pub input_schema: Value,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct McpToolListingBlock {
    pub mcp_server_name: String,
    pub tools: Vec<McpToolDefinition>,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct CompactionBlock {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub encrypted_content: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signature: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_changes: Option<Vec<Value>>,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct FallbackInfo {
    pub model: String,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct FallbackRefusalTrigger {
    #[serde(rename = "type")]
    pub ty: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub category: Option<RefusalCategory>,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct FallbackBlock {
    pub from: FallbackInfo,
    pub to: FallbackInfo,
    pub trigger: FallbackRefusalTrigger,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ContentBlock {
    Text(TextBlock),
    Thinking(ThinkingBlock),
    RedactedThinking(RedactedThinkingBlock),
    ToolUse(ToolUseBlock),
    ServerToolUse(ServerToolUseBlock),
    WebSearchToolResult(WebSearchToolResultBlock),
    WebFetchToolResult(WebFetchToolResultBlock),
    CodeExecutionToolResult(CodeExecutionToolResultBlock),
    BashCodeExecutionToolResult(BashCodeExecutionToolResultBlock),
    TextEditorCodeExecutionToolResult(TextEditorCodeExecutionToolResultBlock),
    ToolSearchToolResult(ToolSearchToolResultBlock),
    ContainerUpload(ContainerUploadBlock),
    AdvisorToolResult(AdvisorToolResultBlock),
    McpToolUse(McpToolUseBlock),
    McpToolResult(McpToolResultBlock),
    McpToolListing(McpToolListingBlock),
    Compaction(CompactionBlock),
    Fallback(FallbackBlock),
    #[serde(other)]
    Unknown,
}
