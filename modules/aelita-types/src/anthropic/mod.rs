//! Anthropic Messages API 协议专属上下文与请求回传数据结构（独立于 `aelita-protocol` 定义）。

mod cache;
mod compaction;
mod content;
mod thinking;

pub use cache::{CacheControl, CacheScope, CacheTtl, CacheType};
pub use compaction::CompactionBlock;
pub use content::{
    AdvisorRedactedResultBlock, AdvisorResultBlock, AdvisorToolResultBlock,
    AdvisorToolResultContent, AdvisorToolResultError, AdvisorToolResultErrorCode,
    BashCodeExecutionOutputBlock, BashCodeExecutionResultBlock, BashCodeExecutionToolResultBlock,
    BashCodeExecutionToolResultContent, BashCodeExecutionToolResultError,
    BashCodeExecutionToolResultErrorCode, Citation, CitationCharLocation,
    CitationContentBlockLocation, CitationPageLocation, CitationSearchResultLocation,
    CitationWebSearchResultLocation, CitationsConfig, CodeExecutionOutputBlock,
    CodeExecutionResultBlock, CodeExecutionToolResultBlock, CodeExecutionToolResultContent,
    CodeExecutionToolResultError, CodeExecutionToolResultErrorCode, ContainerUploadBlock,
    DocumentBlock, DocumentSource, EncryptedCodeExecutionResultBlock, FallbackBlock, FallbackInfo,
    FallbackRefusalTrigger, ImageBlock, ImageSource, McpToolDefinition, McpToolListingBlock,
    McpToolResultBlock, McpToolResultContent, McpToolResultTextBlock, McpToolUseBlock,
    MessagesContentBlock, RefusalCategory, ServerToolUseBlock, TextBlock,
    TextEditorCodeExecutionCreateResultBlock, TextEditorCodeExecutionStrReplaceResultBlock,
    TextEditorCodeExecutionToolResultBlock, TextEditorCodeExecutionToolResultContent,
    TextEditorCodeExecutionToolResultError, TextEditorCodeExecutionToolResultErrorCode,
    TextEditorCodeExecutionViewResultBlock, TextEditorFileType, ToolCaller, ToolReferenceBlock,
    ToolSearchToolResultBlock, ToolSearchToolResultContent, ToolSearchToolResultError,
    ToolSearchToolResultErrorCode, ToolSearchToolSearchResultBlock, ToolUseBlock, WebFetchBlock,
    WebFetchToolResultBlock, WebFetchToolResultContent, WebFetchToolResultErrorBlock,
    WebFetchToolResultErrorCode, WebSearchResultBlock, WebSearchToolResultBlock,
    WebSearchToolResultContent, WebSearchToolResultError, WebSearchToolResultErrorCode,
};
pub use thinking::{RedactedThinkingBlock, ThinkingBlock};
