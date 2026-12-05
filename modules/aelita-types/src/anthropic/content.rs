//! Anthropic Messages 原生助手内容块（用于多轮原样回传与 `pause_turn` 容器续传）。

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::macros::{define_open_string_enum, wire_structs};

use super::cache::CacheControl;
use super::compaction::CompactionBlock;
use super::thinking::{RedactedThinkingBlock, ThinkingBlock};

macro_rules! doc_citations {
    ($( $n:ident($e:ident, $s:ident); )+) => { wire_structs! { $(
        pub struct $n {
            pub cited_text: String, pub document_index: u32, pub document_title?: String,
            pub $e: u32, pub file_id?: String, pub $s: u32,
        }
    )+ } };
}

macro_rules! tool_result_envelopes {
    () => {};
    ($n:ident($c:ty) + caller; $($r:tt)*) => {
        wire_structs! { pub struct $n { pub tool_use_id: String, pub content: $c, pub caller?: ToolCaller, pub cache_control?: CacheControl } }
        tool_result_envelopes!($($r)*);
    };
    ($n:ident($c:ty); $($r:tt)*) => {
        wire_structs! { pub struct $n { pub tool_use_id: String, pub content: $c, pub cache_control?: CacheControl } }
        tool_result_envelopes!($($r)*);
    };
}

macro_rules! tagged_enums {
    ($( pub enum $n:ident { $( $w:literal => $v:ident($t:ty) ),+ $(,)? } )+) => { $(
        #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
        #[serde(tag = "type")]
        pub enum $n { $( #[serde(rename = $w)] $v($t), )+ #[serde(other)] Unknown }
    )+ };
}

define_open_string_enum! { pub enum RefusalCategory { Cyber => "cyber", Bio => "bio", FrontierLlm => "frontier_llm", ReasoningExtraction => "reasoning_extraction", GeneralHarms => "general_harms" } }
define_open_string_enum! { pub enum WebSearchToolResultErrorCode { InvalidToolInput => "invalid_tool_input", Unavailable => "unavailable", MaxUsesExceeded => "max_uses_exceeded", TooManyRequests => "too_many_requests", QueryTooLong => "query_too_long", RequestTooLarge => "request_too_large" } }
define_open_string_enum! { pub enum WebFetchToolResultErrorCode { InvalidToolInput => "invalid_tool_input", UrlTooLong => "url_too_long", UrlNotAllowed => "url_not_allowed", UrlNotInPriorContext => "url_not_in_prior_context", UrlNotAccessible => "url_not_accessible", UnsupportedContentType => "unsupported_content_type", TooManyRequests => "too_many_requests", MaxUsesExceeded => "max_uses_exceeded", Unavailable => "unavailable", ContentTooLarge => "content_too_large" } }
define_open_string_enum! { pub enum CodeExecutionToolResultErrorCode { InvalidToolInput => "invalid_tool_input", Unavailable => "unavailable", TooManyRequests => "too_many_requests", ExecutionTimeExceeded => "execution_time_exceeded" } }
define_open_string_enum! { pub enum BashCodeExecutionToolResultErrorCode { InvalidToolInput => "invalid_tool_input", Unavailable => "unavailable", TooManyRequests => "too_many_requests", ExecutionTimeExceeded => "execution_time_exceeded", OutputFileTooLarge => "output_file_too_large" } }
define_open_string_enum! { pub enum TextEditorCodeExecutionToolResultErrorCode { InvalidToolInput => "invalid_tool_input", Unavailable => "unavailable", TooManyRequests => "too_many_requests", ExecutionTimeExceeded => "execution_time_exceeded", FileNotFound => "file_not_found" } }
define_open_string_enum! { pub enum TextEditorFileType { Text => "text", Image => "image", Pdf => "pdf" } }
define_open_string_enum! { pub enum ToolSearchToolResultErrorCode { InvalidToolInput => "invalid_tool_input", Unavailable => "unavailable", TooManyRequests => "too_many_requests", ExecutionTimeExceeded => "execution_time_exceeded" } }
define_open_string_enum! { pub enum AdvisorToolResultErrorCode { MaxUsesExceeded => "max_uses_exceeded", PromptTooLong => "prompt_too_long", TooManyRequests => "too_many_requests", Overloaded => "overloaded", Unavailable => "unavailable", ExecutionTimeExceeded => "execution_time_exceeded", ModelNotFound => "model_not_found" } }

doc_citations! {
    CitationCharLocation(end_char_index, start_char_index);
    CitationPageLocation(end_page_number, start_page_number);
    CitationContentBlockLocation(end_block_index, start_block_index);
}

wire_structs! {
    pub struct CitationWebSearchResultLocation { pub cited_text: String, pub encrypted_index: String, pub title?: String, pub url: String }
    pub struct CitationSearchResultLocation { pub cited_text: String, pub end_block_index: u32, pub search_result_index: u32, pub source: String, pub start_block_index: u32, pub title?: String }
    pub struct TextBlock { pub text: String, pub citations?: Vec<Citation>, pub cache_control?: CacheControl }
    pub struct ImageBlock { pub source: ImageSource, pub cache_control?: CacheControl }
    pub struct ToolUseBlock { pub id: String, pub input: Value, pub name: String, pub caller?: ToolCaller, pub toolset_name?: String, pub cache_control?: CacheControl }
    pub struct ServerToolUseBlock { pub id: String, pub input: Value, pub name: String, pub caller?: ToolCaller, pub cache_control?: CacheControl }
    pub struct WebSearchToolResultError { #[serde(rename = "type")] pub ty?: String, pub error_code: WebSearchToolResultErrorCode }
    pub struct WebSearchResultBlock { #[serde(rename = "type")] pub ty?: String, pub encrypted_content: String, pub title: String, pub url: String, pub page_age?: String }
    pub struct WebFetchToolResultErrorBlock { pub error_code: WebFetchToolResultErrorCode }
    pub struct CitationsConfig { pub enabled: bool }
    pub struct DocumentBlock { #[serde(rename = "type")] pub ty?: String, pub citations?: CitationsConfig, pub source: DocumentSource, pub title?: String }
    pub struct WebFetchBlock { pub content: DocumentBlock, pub url: String, pub retrieved_at?: String }
}

wire_structs! {
    pub struct CodeExecutionOutputBlock { #[serde(rename = "type")] pub ty?: String, pub file_id: String }
    pub struct CodeExecutionResultBlock { pub content: Vec<CodeExecutionOutputBlock>, pub return_code: i32, pub stderr: String, pub stdout: String }
    pub struct EncryptedCodeExecutionResultBlock { pub content: Vec<CodeExecutionOutputBlock>, pub encrypted_stdout: String, pub return_code: i32, pub stderr: String }
    pub struct CodeExecutionToolResultError { pub error_code: CodeExecutionToolResultErrorCode }
    pub struct BashCodeExecutionOutputBlock { #[serde(rename = "type")] pub ty?: String, pub file_id: String }
    pub struct BashCodeExecutionResultBlock { pub content: Vec<BashCodeExecutionOutputBlock>, pub return_code: i32, pub stderr: String, pub stdout: String }
    pub struct BashCodeExecutionToolResultError { pub error_code: BashCodeExecutionToolResultErrorCode }
    pub struct TextEditorCodeExecutionToolResultError { pub error_code: TextEditorCodeExecutionToolResultErrorCode, pub error_message?: String }
    pub struct TextEditorCodeExecutionViewResultBlock { pub content: String, pub file_type: TextEditorFileType, pub num_lines?: u32, pub start_line?: u32, pub total_lines?: u32 }
    pub struct TextEditorCodeExecutionCreateResultBlock { pub is_file_update: bool }
    pub struct TextEditorCodeExecutionStrReplaceResultBlock { pub lines?: Vec<String>, pub new_lines?: u32, pub new_start?: u32, pub old_lines?: u32, pub old_start?: u32 }
}

wire_structs! {
    pub struct ToolReferenceBlock { #[serde(rename = "type")] pub ty?: String, pub tool_name: String }
    pub struct ToolSearchToolResultError { pub error_code: ToolSearchToolResultErrorCode, pub error_message?: String }
    pub struct ToolSearchToolSearchResultBlock { pub tool_references: Vec<ToolReferenceBlock> }
    pub struct ContainerUploadBlock { pub file_id: String, pub cache_control?: CacheControl }
    pub struct AdvisorToolResultError { pub error_code: AdvisorToolResultErrorCode }
    pub struct AdvisorResultBlock { pub stop_reason?: String, pub text: String }
    pub struct AdvisorRedactedResultBlock { pub encrypted_content: String, pub stop_reason?: String }
    pub struct McpToolUseBlock { pub id: String, pub input: Value, pub name: String, pub server_name: String, pub cache_control?: CacheControl }
    pub struct McpToolResultTextBlock { #[serde(rename = "type")] pub ty?: String, pub text: String, pub citations?: Vec<Citation> }
    pub struct McpToolResultBlock { pub content: McpToolResultContent, pub is_error: bool, pub tool_use_id: String, pub cache_control?: CacheControl }
    pub struct McpToolDefinition { pub input_schema: Value, pub name: String, pub description?: String }
    pub struct McpToolListingBlock { pub mcp_server_name: String, pub tools: Vec<McpToolDefinition> }
    pub struct FallbackInfo { pub model: String }
    pub struct FallbackRefusalTrigger { #[serde(rename = "type")] pub ty: String, pub category?: RefusalCategory }
    pub struct FallbackBlock { pub from: FallbackInfo, pub to: FallbackInfo, pub trigger: FallbackRefusalTrigger }
}

tool_result_envelopes! {
    WebSearchToolResultBlock(WebSearchToolResultContent) + caller;
    WebFetchToolResultBlock(WebFetchToolResultContent) + caller;
    CodeExecutionToolResultBlock(CodeExecutionToolResultContent);
    BashCodeExecutionToolResultBlock(BashCodeExecutionToolResultContent);
    TextEditorCodeExecutionToolResultBlock(TextEditorCodeExecutionToolResultContent);
    ToolSearchToolResultBlock(ToolSearchToolResultContent);
    AdvisorToolResultBlock(AdvisorToolResultContent);
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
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

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ImageSource {
    Base64 { media_type: String, data: String },
    Url { url: String },
    File { file_id: String },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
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

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum WebSearchToolResultContent {
    Error(WebSearchToolResultError),
    Results(Vec<WebSearchResultBlock>),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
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

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum McpToolResultContent {
    Text(String),
    Blocks(Vec<McpToolResultTextBlock>),
}

tagged_enums! {
    pub enum WebFetchToolResultContent {
        "web_fetch_tool_result_error" => Error(WebFetchToolResultErrorBlock),
        "web_fetch_result" => Result(WebFetchBlock),
    }
    pub enum CodeExecutionToolResultContent {
        "code_execution_tool_result_error" => Error(CodeExecutionToolResultError),
        "code_execution_result" => Result(CodeExecutionResultBlock),
        "encrypted_code_execution_result" => EncryptedResult(EncryptedCodeExecutionResultBlock),
    }
    pub enum BashCodeExecutionToolResultContent {
        "bash_code_execution_tool_result_error" => Error(BashCodeExecutionToolResultError),
        "bash_code_execution_result" => Result(BashCodeExecutionResultBlock),
    }
    pub enum TextEditorCodeExecutionToolResultContent {
        "text_editor_code_execution_tool_result_error" => Error(TextEditorCodeExecutionToolResultError),
        "text_editor_code_execution_view_result" => ViewResult(TextEditorCodeExecutionViewResultBlock),
        "text_editor_code_execution_create_result" => CreateResult(TextEditorCodeExecutionCreateResultBlock),
        "text_editor_code_execution_str_replace_result" => StrReplaceResult(TextEditorCodeExecutionStrReplaceResultBlock),
    }
    pub enum ToolSearchToolResultContent {
        "tool_search_tool_result_error" => Error(ToolSearchToolResultError),
        "tool_search_tool_search_result" => Result(ToolSearchToolSearchResultBlock),
    }
    pub enum AdvisorToolResultContent {
        "advisor_tool_result_error" => Error(AdvisorToolResultError),
        "advisor_result" => Result(AdvisorResultBlock),
        "advisor_redacted_result" => RedactedResult(AdvisorRedactedResultBlock),
    }
}

/// Anthropic Messages 有序内容块（支持原样回传及 `pause_turn` 续传）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum MessagesContentBlock {
    Text(TextBlock),
    Image(ImageBlock),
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

macro_rules! match_cache_control {
    ($this:expr; some: [$($s:ident),+], none: [$($n:ident),+]) => {
        match $this { $(Self::$s(b) => Some(&mut b.cache_control),)+ $(Self::$n(_) => None,)+ Self::Unknown => None }
    };
}

impl MessagesContentBlock {
    #[must_use]
    pub fn plain_text(&self) -> Option<&str> {
        match self {
            Self::Text(b) => Some(b.text.as_str()),
            _ => None,
        }
    }

    #[must_use]
    pub fn cache_control_mut(&mut self) -> Option<&mut Option<CacheControl>> {
        match_cache_control!(
            self;
            some: [
                Text, Image, ToolUse, ServerToolUse, WebSearchToolResult, WebFetchToolResult,
                CodeExecutionToolResult, BashCodeExecutionToolResult, TextEditorCodeExecutionToolResult,
                ToolSearchToolResult, ContainerUpload, AdvisorToolResult, McpToolUse, McpToolResult
            ],
            none: [Thinking, RedactedThinking, McpToolListing, Compaction, Fallback]
        )
    }
}
