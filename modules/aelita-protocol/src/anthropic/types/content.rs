use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::macros::{define_open_string_enum, wire_structs, wire_tagged_enum};

use super::event::StopReason;
use super::tools::{CacheControlEphemeral, McpToolDefinition, ToolChangeBlock};
use super::usage::Usage;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ImageMediaType {
    #[serde(rename = "image/jpeg")]
    ImageJpeg,
    #[serde(rename = "image/png")]
    ImagePng,
    #[serde(rename = "image/gif")]
    ImageGif,
    #[serde(rename = "image/webp")]
    ImageWebp,
}

pub type Message = RawMessage;

macro_rules! define_literal_enum {
    ($( $vis:vis enum $name:ident { $variant:ident => $wire:literal } )+) => {
        $(
            #[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
            $vis enum $name {
                #[default]
                #[serde(rename = $wire)]
                $variant,
            }

            impl $name {
                #[must_use]
                pub const fn as_str(self) -> &'static str {
                    $wire
                }
            }
        )+
    };
}

define_literal_enum! {
    pub enum MessageObjectType { Message => "message" }
    pub enum AssistantRole { Assistant => "assistant" }
    pub enum RefusalType { Refusal => "refusal" }
    pub enum TextBlockType { Text => "text" }
    pub enum DocumentBlockType { Document => "document" }
    pub enum PdfMediaType { ApplicationPdf => "application/pdf" }
    pub enum PlainTextMediaType { TextPlain => "text/plain" }
    pub enum WebSearchToolResultErrorType { WebSearchToolResultError => "web_search_tool_result_error" }
    pub enum WebSearchResultType { WebSearchResult => "web_search_result" }
    pub enum CodeExecutionOutputType { CodeExecutionOutput => "code_execution_output" }
    pub enum BashCodeExecutionOutputType { BashCodeExecutionOutput => "bash_code_execution_output" }
    pub enum ToolReferenceType { ToolReference => "tool_reference" }
}

define_open_string_enum! {
    pub enum ContainerSkillType { Anthropic => "anthropic", Custom => "custom", }
    pub enum ServerToolName {
        Advisor => "advisor",
        BashCodeExecution => "bash_code_execution",
        CodeExecution => "code_execution",
        TextEditorCodeExecution => "text_editor_code_execution",
        ToolSearchToolBm25 => "tool_search_tool_bm25",
        ToolSearchToolRegex => "tool_search_tool_regex",
        WebFetch => "web_fetch",
        WebSearch => "web_search",
    }
    pub enum RefusalCategory {
        Cyber => "cyber", Bio => "bio", FrontierLlm => "frontier_llm",
        ReasoningExtraction => "reasoning_extraction", GeneralHarms => "general_harms",
    }
    pub enum InputTransformationReason {
        ModelBindingMismatch => "model_binding_mismatch", PrefixBindingMismatch => "prefix_binding_mismatch",
        OrganizationBindingMismatch => "organization_binding_mismatch", EndUserBindingMismatch => "end_user_binding_mismatch",
    }
    pub enum WebSearchToolResultErrorCode {
        InvalidToolInput => "invalid_tool_input", Unavailable => "unavailable",
        MaxUsesExceeded => "max_uses_exceeded", TooManyRequests => "too_many_requests",
        QueryTooLong => "query_too_long", RequestTooLarge => "request_too_large",
    }
    pub enum WebFetchToolResultErrorCode {
        InvalidToolInput => "invalid_tool_input", UrlTooLong => "url_too_long",
        UrlNotAllowed => "url_not_allowed", UrlNotInPriorContext => "url_not_in_prior_context",
        UrlNotAccessible => "url_not_accessible", UnsupportedContentType => "unsupported_content_type",
        TooManyRequests => "too_many_requests", MaxUsesExceeded => "max_uses_exceeded",
        Unavailable => "unavailable", ContentTooLarge => "content_too_large",
    }
    pub enum CodeExecutionToolResultErrorCode {
        InvalidToolInput => "invalid_tool_input", Unavailable => "unavailable",
        TooManyRequests => "too_many_requests", ExecutionTimeExceeded => "execution_time_exceeded",
    }
    pub enum BashCodeExecutionToolResultErrorCode {
        InvalidToolInput => "invalid_tool_input", Unavailable => "unavailable",
        TooManyRequests => "too_many_requests", ExecutionTimeExceeded => "execution_time_exceeded",
        OutputFileTooLarge => "output_file_too_large",
    }
    pub enum TextEditorCodeExecutionToolResultErrorCode {
        InvalidToolInput => "invalid_tool_input", Unavailable => "unavailable",
        TooManyRequests => "too_many_requests", ExecutionTimeExceeded => "execution_time_exceeded",
        FileNotFound => "file_not_found",
    }
    pub enum TextEditorFileType { Text => "text", Image => "image", Pdf => "pdf", }
    pub enum ToolSearchToolResultErrorCode {
        InvalidToolInput => "invalid_tool_input", Unavailable => "unavailable",
        TooManyRequests => "too_many_requests", ExecutionTimeExceeded => "execution_time_exceeded",
    }
    pub enum AdvisorToolResultErrorCode {
        MaxUsesExceeded => "max_uses_exceeded", PromptTooLong => "prompt_too_long",
        TooManyRequests => "too_many_requests", Overloaded => "overloaded", Unavailable => "unavailable",
        ExecutionTimeExceeded => "execution_time_exceeded", ModelNotFound => "model_not_found",
    }
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(untagged)]
pub enum WebSearchToolResultContent {
    Error(WebSearchToolResultError),
    Results(Vec<WebSearchResultBlock>),
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(untagged)]
pub enum McpToolResultContent {
    Text(String),
    Blocks(Vec<McpToolResultTextBlock>),
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct RawMessage {
    pub id: String,
    pub content: Vec<ContentBlock>,
    pub model: String,
    pub role: AssistantRole,
    #[serde(rename = "type")]
    pub ty: MessageObjectType,
    pub usage: Usage,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub container: Option<ContainerInfo>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_management: Option<ContextManagementResponse>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diagnostics: Option<Diagnostics>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_transformations: Option<Vec<InputTransformation>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop_details: Option<RefusalStopDetails>,
    #[serde(default)]
    pub stop_reason: Option<StopReason>,
    #[serde(default)]
    pub stop_sequence: Option<String>,
}

wire_structs! {
    pub struct ContainerSkill { skill_id: String, #[serde(rename = "type")] ty: ContainerSkillType, version: String, }
    pub struct ContainerInfo { id: String, expires_at: String, ? skills: Vec<ContainerSkill>, }
    pub struct Diagnostics { ? cache_miss_reason: CacheMissReason, }
    pub struct RefusalStopDetails {
        #[serde(rename = "type")] ty: RefusalType, ? category: RefusalCategory, ? explanation: String,
        ? fallback_credit_token: String, ? fallback_has_prefill_claim: bool, ? recommended_model: String,
    }
    pub struct ContextManagementResponse { applied_edits: Vec<ContextManagementEditResponse>, }
    pub struct CitationCharLocation {
        cited_text: String, document_index: u32, end_char_index: u32, start_char_index: u32,
        ? document_title: String, ? file_id: String,
    }
    pub struct CitationPageLocation {
        cited_text: String, document_index: u32, end_page_number: u32, start_page_number: u32,
        ? document_title: String, ? file_id: String,
    }
    pub struct CitationContentBlockLocation {
        cited_text: String, document_index: u32, end_block_index: u32, start_block_index: u32,
        ? document_title: String, ? file_id: String,
    }
    pub struct CitationWebSearchResultLocation {
        cited_text: String, encrypted_index: String, url: String, ? title: String,
    }
    pub struct CitationSearchResultLocation {
        cited_text: String, end_block_index: u32, search_result_index: u32,
        source: String, start_block_index: u32, ? title: String,
    }
    pub struct TextBlock { text: String, ? citations: Vec<Citation>, ? cache_control: CacheControlEphemeral, }
    pub struct ImageBlock { source: ImageSource, ? cache_control: CacheControlEphemeral, }
    pub struct ThinkingBlock { thinking: String, ? signature: String, }
    pub struct RedactedThinkingBlock { data: String, }
    pub struct ToolUseBlock {
        id: String, input: BTreeMap<String, Value>, name: String, #[serde(skip)] partial_json: String,
        ? caller: ToolCaller, ? toolset_name: String, ? cache_control: CacheControlEphemeral,
    }
    pub struct ServerToolUseBlock {
        id: String, input: BTreeMap<String, Value>, name: ServerToolName, #[serde(skip)] partial_json: String,
        ? caller: ToolCaller, ? cache_control: CacheControlEphemeral,
    }
    pub struct WebSearchToolResultError {
        #[serde(rename = "type")] ty: WebSearchToolResultErrorType,
        error_code: WebSearchToolResultErrorCode,
    }
    pub struct WebSearchResultBlock {
        #[serde(rename = "type")] ty: WebSearchResultType,
        encrypted_content: String, title: String, url: String,
        ? page_age: String,
    }
    pub struct WebSearchToolResultBlock { tool_use_id: String, content: WebSearchToolResultContent, ? caller: ToolCaller, ? cache_control: CacheControlEphemeral, }
    pub struct WebFetchToolResultErrorBlock { error_code: WebFetchToolResultErrorCode, }
    pub struct CitationsConfig { enabled: bool, }
    pub struct DocumentBlock {
        #[serde(rename = "type")] ty: DocumentBlockType,
        source: DocumentSource, ? citations: CitationsConfig, ? title: String,
    }
    pub struct WebFetchBlock { content: DocumentBlock, url: String, ? retrieved_at: String, }
    pub struct WebFetchToolResultBlock { tool_use_id: String, content: WebFetchToolResultContent, ? caller: ToolCaller, ? cache_control: CacheControlEphemeral, }
    pub struct CodeExecutionOutputBlock { #[serde(rename = "type")] ty: CodeExecutionOutputType, file_id: String, }
    pub struct CodeExecutionResultBlock { content: Vec<CodeExecutionOutputBlock>, return_code: i32, stderr: String, stdout: String, }
    pub struct EncryptedCodeExecutionResultBlock { content: Vec<CodeExecutionOutputBlock>, encrypted_stdout: String, return_code: i32, stderr: String, }
    pub struct CodeExecutionToolResultError { error_code: CodeExecutionToolResultErrorCode, }
    pub struct CodeExecutionToolResultBlock { tool_use_id: String, content: CodeExecutionToolResultContent, ? cache_control: CacheControlEphemeral, }
    pub struct BashCodeExecutionOutputBlock { #[serde(rename = "type")] ty: BashCodeExecutionOutputType, file_id: String, }
    pub struct BashCodeExecutionResultBlock { content: Vec<BashCodeExecutionOutputBlock>, return_code: i32, stderr: String, stdout: String, }
    pub struct BashCodeExecutionToolResultError { error_code: BashCodeExecutionToolResultErrorCode, }
    pub struct BashCodeExecutionToolResultBlock { tool_use_id: String, content: BashCodeExecutionToolResultContent, ? cache_control: CacheControlEphemeral, }
    pub struct TextEditorCodeExecutionToolResultError { error_code: TextEditorCodeExecutionToolResultErrorCode, ? error_message: String, }
    pub struct TextEditorCodeExecutionViewResultBlock {
        content: String, file_type: TextEditorFileType,
        ? num_lines: u32, ? start_line: u32, ? total_lines: u32,
    }
    pub struct TextEditorCodeExecutionCreateResultBlock { is_file_update: bool, }
    pub struct TextEditorCodeExecutionStrReplaceResultBlock {
        ? lines: Vec<String>, ? new_lines: u32, ? new_start: u32, ? old_lines: u32, ? old_start: u32,
    }
    pub struct TextEditorCodeExecutionToolResultBlock { tool_use_id: String, content: TextEditorCodeExecutionToolResultContent, ? cache_control: CacheControlEphemeral, }
    pub struct ToolReferenceBlock { #[serde(rename = "type")] ty: ToolReferenceType, tool_name: String, }
    pub struct ToolSearchToolResultError { error_code: ToolSearchToolResultErrorCode, ? error_message: String, }
    pub struct ToolSearchToolSearchResultBlock { tool_references: Vec<ToolReferenceBlock>, }
    pub struct ToolSearchToolResultBlock { tool_use_id: String, content: ToolSearchToolResultContent, ? cache_control: CacheControlEphemeral, }
    pub struct ContainerUploadBlock { file_id: String, ? cache_control: CacheControlEphemeral, }
    pub struct AdvisorToolResultError { error_code: AdvisorToolResultErrorCode, }
    pub struct AdvisorResultBlock { text: String, ? stop_reason: StopReason, }
    pub struct AdvisorRedactedResultBlock { encrypted_content: String, ? stop_reason: StopReason, }
    pub struct AdvisorToolResultBlock { tool_use_id: String, content: AdvisorToolResultContent, ? cache_control: CacheControlEphemeral, }
    pub struct McpToolUseBlock {
        id: String, input: BTreeMap<String, Value>, name: String, server_name: String, #[serde(skip)] partial_json: String,
        ? cache_control: CacheControlEphemeral,
    }
    pub struct McpToolResultTextBlock { #[serde(rename = "type")] ty: TextBlockType, text: String, ? citations: Vec<Citation>, }
    pub struct McpToolResultBlock { content: McpToolResultContent, is_error: bool, tool_use_id: String, ? cache_control: CacheControlEphemeral, }
    pub struct McpToolListingBlock { mcp_server_name: String, tools: Vec<McpToolDefinition>, }
    pub struct CompactionBlock {
        ? content: String, ? encrypted_content: String, ? signature: String, ? tool_changes: Vec<ToolChangeBlock>,
    }
    pub struct FallbackInfo { model: String, }
    pub struct FallbackRefusalTrigger { #[serde(rename = "type")] ty: RefusalType, ? category: RefusalCategory, }
    pub struct FallbackBlock { from: FallbackInfo, to: FallbackInfo, trigger: FallbackRefusalTrigger, }
}

wire_tagged_enum! {
    #[serde(tag = "type", rename_all = "snake_case")]
    pub enum CacheMissReason {
        ModelChanged { cache_missed_input_tokens: u64, },
        SystemChanged { cache_missed_input_tokens: u64, },
        ToolsChanged { cache_missed_input_tokens: u64, },
        MessagesChanged { cache_missed_input_tokens: u64, },
        PreviousMessageNotFound, Unavailable,
    }

    #[serde(tag = "type")]
    pub enum ContextManagementEditResponse {
        #[serde(rename = "clear_tool_uses_20250919")]
        ClearToolUses20250919 { cleared_input_tokens: u64, cleared_tool_uses: u64, },
        #[serde(rename = "clear_thinking_20251015")]
        ClearThinking20251015 { cleared_input_tokens: u64, cleared_thinking_turns: u64, },
    }

    #[serde(tag = "type", rename_all = "snake_case")]
    pub enum InputTransformation {
        ThinkingDropped { path: String, reason: InputTransformationReason, },
        ThinkingMismatchAllowed { path: String, reason: InputTransformationReason, },
    }

    #[serde(tag = "type", rename_all = "snake_case")]
    pub enum Citation {
        CharLocation(CitationCharLocation), PageLocation(CitationPageLocation),
        ContentBlockLocation(CitationContentBlockLocation),
        WebSearchResultLocation(CitationWebSearchResultLocation),
        SearchResultLocation(CitationSearchResultLocation),
    }

    #[serde(tag = "type")]
    pub enum ToolCaller {
        #[serde(rename = "direct")] Direct,
        #[serde(rename = "code_execution_20250825")] CodeExecution20250825 { tool_id: String, },
        #[serde(rename = "code_execution_20260120")] CodeExecution20260120 { tool_id: String, },
        #[serde(rename = "code_execution_20260521")] CodeExecution20260521 { tool_id: String, },
    }

    #[serde(tag = "type", rename_all = "snake_case")]
    pub enum ImageSource {
        Base64 { data: String, media_type: ImageMediaType, },
        Url { url: String, },
        File { file_id: String, },
    }

    #[serde(tag = "type", rename_all = "snake_case")]
    pub enum DocumentSource {
        Base64 { data: String, media_type: PdfMediaType, },
        Text { data: String, media_type: PlainTextMediaType, },
    }

    #[serde(tag = "type")]
    pub enum WebFetchToolResultContent {
        #[serde(rename = "web_fetch_tool_result_error")] Error(WebFetchToolResultErrorBlock),
        #[serde(rename = "web_fetch_result")] Result(WebFetchBlock),
    }

    #[serde(tag = "type")]
    pub enum CodeExecutionToolResultContent {
        #[serde(rename = "code_execution_tool_result_error")] Error(CodeExecutionToolResultError),
        #[serde(rename = "code_execution_result")] Result(CodeExecutionResultBlock),
        #[serde(rename = "encrypted_code_execution_result")] EncryptedResult(EncryptedCodeExecutionResultBlock),
    }

    #[serde(tag = "type")]
    pub enum BashCodeExecutionToolResultContent {
        #[serde(rename = "bash_code_execution_tool_result_error")] Error(BashCodeExecutionToolResultError),
        #[serde(rename = "bash_code_execution_result")] Result(BashCodeExecutionResultBlock),
    }

    #[serde(tag = "type")]
    pub enum TextEditorCodeExecutionToolResultContent {
        #[serde(rename = "text_editor_code_execution_tool_result_error")] Error(TextEditorCodeExecutionToolResultError),
        #[serde(rename = "text_editor_code_execution_view_result")] ViewResult(TextEditorCodeExecutionViewResultBlock),
        #[serde(rename = "text_editor_code_execution_create_result")] CreateResult(TextEditorCodeExecutionCreateResultBlock),
        #[serde(rename = "text_editor_code_execution_str_replace_result")] StrReplaceResult(TextEditorCodeExecutionStrReplaceResultBlock),
    }

    #[serde(tag = "type")]
    pub enum ToolSearchToolResultContent {
        #[serde(rename = "tool_search_tool_result_error")] Error(ToolSearchToolResultError),
        #[serde(rename = "tool_search_tool_search_result")] Result(ToolSearchToolSearchResultBlock),
    }

    #[serde(tag = "type")]
    pub enum AdvisorToolResultContent {
        #[serde(rename = "advisor_tool_result_error")] Error(AdvisorToolResultError),
        #[serde(rename = "advisor_result")] Result(AdvisorResultBlock),
        #[serde(rename = "advisor_redacted_result")] RedactedResult(AdvisorRedactedResultBlock),
    }

    #[serde(tag = "type", rename_all = "snake_case")]
    pub enum ContentBlock {
        Text(TextBlock), Image(ImageBlock), Thinking(ThinkingBlock), RedactedThinking(RedactedThinkingBlock),
        ToolUse(ToolUseBlock), ServerToolUse(ServerToolUseBlock),
        WebSearchToolResult(WebSearchToolResultBlock), WebFetchToolResult(WebFetchToolResultBlock),
        CodeExecutionToolResult(CodeExecutionToolResultBlock),
        BashCodeExecutionToolResult(BashCodeExecutionToolResultBlock),
        TextEditorCodeExecutionToolResult(TextEditorCodeExecutionToolResultBlock),
        ToolSearchToolResult(ToolSearchToolResultBlock), ContainerUpload(ContainerUploadBlock),
        AdvisorToolResult(AdvisorToolResultBlock), McpToolUse(McpToolUseBlock),
        McpToolResult(McpToolResultBlock), McpToolListing(McpToolListingBlock),
        Compaction(CompactionBlock), Fallback(FallbackBlock),
    }
}

impl CompactionBlock {
    #[must_use]
    pub fn signed(content: impl Into<String>, signature: impl Into<String>) -> Self {
        Self {
            content: Some(content.into()),
            encrypted_content: None,
            signature: Some(signature.into()),
            tool_changes: None,
        }
    }
}

impl ThinkingBlock {
    #[must_use]
    pub fn new(thinking: impl Into<String>, signature: Option<String>) -> Self {
        Self {
            thinking: thinking.into(),
            signature,
        }
    }
}

impl RedactedThinkingBlock {
    #[must_use]
    pub fn new(data: impl Into<String>) -> Self {
        Self { data: data.into() }
    }
}

impl ContentBlock {
    #[must_use]
    pub fn plain_text(&self) -> Option<&str> {
        match self {
            Self::Text(block) => Some(block.text.as_str()),
            _ => None,
        }
    }

    #[must_use]
    pub fn cache_control_mut(&mut self) -> Option<&mut Option<CacheControlEphemeral>> {
        match self {
            Self::Text(block) => Some(&mut block.cache_control),
            Self::Image(block) => Some(&mut block.cache_control),
            Self::ToolUse(block) => Some(&mut block.cache_control),
            Self::ServerToolUse(block) => Some(&mut block.cache_control),
            Self::WebSearchToolResult(block) => Some(&mut block.cache_control),
            Self::WebFetchToolResult(block) => Some(&mut block.cache_control),
            Self::CodeExecutionToolResult(block) => Some(&mut block.cache_control),
            Self::BashCodeExecutionToolResult(block) => Some(&mut block.cache_control),
            Self::TextEditorCodeExecutionToolResult(block) => Some(&mut block.cache_control),
            Self::ToolSearchToolResult(block) => Some(&mut block.cache_control),
            Self::ContainerUpload(block) => Some(&mut block.cache_control),
            Self::AdvisorToolResult(block) => Some(&mut block.cache_control),
            Self::McpToolUse(block) => Some(&mut block.cache_control),
            Self::McpToolResult(block) => Some(&mut block.cache_control),
            Self::Thinking(_)
            | Self::RedactedThinking(_)
            | Self::McpToolListing(_)
            | Self::Compaction(_)
            | Self::Fallback(_)
            | Self::Unknown => None,
        }
    }
}
