use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::macros::wire_structs;

use super::content::{
    AdvisorToolResultContent, BashCodeExecutionToolResultContent, CodeExecutionToolResultContent,
    DocumentBlockType, FallbackInfo, FallbackRefusalTrigger, PdfMediaType, PlainTextMediaType,
    ServerToolName, TextBlockType, TextEditorCodeExecutionToolResultContent, ToolReferenceType,
    ToolSearchToolResultError, WebFetchToolResultErrorBlock, WebSearchToolResultContent,
};
use super::request::EffortLevel;
use super::tools::{
    CacheControlEphemeral, CitationsConfigParam, McpToolDefinition, ToolAdditionBlock,
    ToolChangeBlock, ToolRemovalBlock,
};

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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OversizedImagePolicy {
    Downsize,
    Error,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SystemMessageClearAt {
    Never,
    NextUserMessage,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", deny_unknown_fields)]
pub enum RequestToolCaller {
    #[serde(rename = "direct")]
    Direct,
    #[serde(rename = "code_execution_20250825")]
    CodeExecution20250825 { tool_id: String },
    #[serde(rename = "code_execution_20260120")]
    CodeExecution20260120 { tool_id: String },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum ImageSourceParam {
    Base64 {
        data: String,
        media_type: ImageMediaType,
    },
    Url {
        url: String,
    },
    File {
        file_id: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ContentBlockSourceItem {
    Text(TextBlockBody),
    Image(ImageBlockBody),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ContentBlockSourceContent {
    Text(String),
    Blocks(Vec<ContentBlockSourceItem>),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum DocumentSourceParam {
    Base64 { data: String, media_type: PdfMediaType },
    Text { data: String, media_type: PlainTextMediaType },
    Url { url: String },
    File { file_id: String },
    Content { content: ContentBlockSourceContent },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CitationCharLocationParam {
    pub cited_text: String,
    pub document_index: u32,
    pub document_title: Option<String>,
    pub end_char_index: u32,
    pub start_char_index: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CitationPageLocationParam {
    pub cited_text: String,
    pub document_index: u32,
    pub document_title: Option<String>,
    pub end_page_number: u32,
    pub start_page_number: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CitationContentBlockLocationParam {
    pub cited_text: String,
    pub document_index: u32,
    pub document_title: Option<String>,
    pub end_block_index: u32,
    pub start_block_index: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CitationWebSearchResultLocationParam {
    pub cited_text: String,
    pub encrypted_index: String,
    pub title: Option<String>,
    pub url: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CitationSearchResultLocationParam {
    pub cited_text: String,
    pub end_block_index: u32,
    pub search_result_index: u32,
    pub source: String,
    pub start_block_index: u32,
    pub title: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum RequestCitation {
    CharLocation(CitationCharLocationParam),
    PageLocation(CitationPageLocationParam),
    ContentBlockLocation(CitationContentBlockLocationParam),
    WebSearchResultLocation(CitationWebSearchResultLocationParam),
    SearchResultLocation(CitationSearchResultLocationParam),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum BrowserStateChange {
    DownloadStarted {
        download_id: String,
        url: String,
    },
    DownloadCompleted {
        download_id: String,
        url: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        path: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        size_bytes: Option<u64>,
    },
    DownloadFailed {
        download_id: String,
        url: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
    TabOpened {
        tab_id: String,
    },
}

wire_structs! {
    #[derive(Default, Copy)]
    #[serde(deny_unknown_fields)]
    pub struct ImageTransformations {
        ? oversized_image: OversizedImagePolicy,
    }

    #[serde(deny_unknown_fields)]
    pub struct TextBlockBody {
        text: String,
        ? cache_control: CacheControlEphemeral,
        ? citations: Vec<RequestCitation>,
    }

    #[serde(deny_unknown_fields)]
    pub struct TextBlockParam {
        #[serde(rename = "type")] ty: TextBlockType,
        text: String,
        ? cache_control: CacheControlEphemeral,
        ? citations: Vec<RequestCitation>,
    }

    #[serde(deny_unknown_fields)]
    pub struct ImageBlockBody {
        source: ImageSourceParam,
        ? cache_control: CacheControlEphemeral,
        ? transformations: ImageTransformations,
    }

    #[serde(deny_unknown_fields)]
    pub struct DocumentBlockBody {
        source: DocumentSourceParam,
        ? cache_control: CacheControlEphemeral,
        ? citations: CitationsConfigParam,
        ? context: String,
        ? title: String,
    }

    #[serde(deny_unknown_fields)]
    pub struct DocumentBlockParam {
        #[serde(rename = "type")] ty: DocumentBlockType,
        source: DocumentSourceParam,
        ? cache_control: CacheControlEphemeral,
        ? citations: CitationsConfigParam,
        ? context: String,
        ? title: String,
    }

    #[serde(deny_unknown_fields)]
    pub struct SearchResultBlockBody {
        content: Vec<TextBlockParam>,
        source: String,
        title: String,
        ? cache_control: CacheControlEphemeral,
        ? citations: CitationsConfigParam,
    }

    #[serde(deny_unknown_fields)]
    pub struct BrowserStateTabEntry {
        tab_id: String,
        title: String,
        url: String,
        ? active: bool,
    }

    #[serde(deny_unknown_fields)]
    pub struct BrowserStateBlockBody {
        tabs: Vec<BrowserStateTabEntry>,
        ? cache_control: CacheControlEphemeral,
        ? state_changes: Vec<BrowserStateChange>,
    }

    #[serde(deny_unknown_fields)]
    pub struct ToolReferenceBlockBody {
        tool_name: String,
        ? cache_control: CacheControlEphemeral,
    }

    #[serde(deny_unknown_fields)]
    pub struct ToolReferenceBlockParam {
        #[serde(rename = "type")] ty: ToolReferenceType,
        tool_name: String,
        ? cache_control: CacheControlEphemeral,
    }

    #[serde(deny_unknown_fields)]
    pub struct ThinkingBlockParam {
        signature: String,
        thinking: String,
    }

    #[serde(deny_unknown_fields)]
    pub struct RedactedThinkingBlockParam {
        data: String,
    }

    #[serde(deny_unknown_fields)]
    pub struct ToolUseBlockParam {
        id: String,
        input: BTreeMap<String, Value>,
        name: String,
        ? cache_control: CacheControlEphemeral,
        ? caller: RequestToolCaller,
        ? toolset_name: String,
    }

    #[serde(deny_unknown_fields)]
    pub struct ToolResultBlockParam {
        tool_use_id: String,
        ? cache_control: CacheControlEphemeral,
        ? content: ToolResultContent,
        ? is_error: bool,
        ? toolset_name: String,
    }

    #[serde(deny_unknown_fields)]
    pub struct ServerToolUseBlockParam {
        id: String,
        input: BTreeMap<String, Value>,
        name: ServerToolName,
        ? cache_control: CacheControlEphemeral,
        ? caller: RequestToolCaller,
    }

    #[serde(deny_unknown_fields)]
    pub struct WebSearchToolResultBlockParam {
        content: WebSearchToolResultContent,
        tool_use_id: String,
        ? cache_control: CacheControlEphemeral,
        ? caller: RequestToolCaller,
    }

    #[serde(deny_unknown_fields)]
    pub struct WebFetchBlockParam {
        content: DocumentBlockParam,
        url: String,
        ? retrieved_at: String,
    }

    #[serde(deny_unknown_fields)]
    pub struct WebFetchToolResultBlockParam {
        content: WebFetchToolResultContentParam,
        tool_use_id: String,
        ? cache_control: CacheControlEphemeral,
        ? caller: RequestToolCaller,
    }

    #[serde(deny_unknown_fields)]
    pub struct CodeExecutionToolResultBlockParam {
        content: CodeExecutionToolResultContent,
        tool_use_id: String,
        ? cache_control: CacheControlEphemeral,
    }

    #[serde(deny_unknown_fields)]
    pub struct BashCodeExecutionToolResultBlockParam {
        content: BashCodeExecutionToolResultContent,
        tool_use_id: String,
        ? cache_control: CacheControlEphemeral,
    }

    #[serde(deny_unknown_fields)]
    pub struct TextEditorCodeExecutionToolResultBlockParam {
        content: TextEditorCodeExecutionToolResultContent,
        tool_use_id: String,
        ? cache_control: CacheControlEphemeral,
    }

    #[serde(deny_unknown_fields)]
    pub struct ToolSearchToolSearchResultBlockParam {
        tool_references: Vec<ToolReferenceBlockParam>,
    }

    #[serde(deny_unknown_fields)]
    pub struct ToolSearchToolResultBlockParam {
        content: ToolSearchToolResultContentParam,
        tool_use_id: String,
        ? cache_control: CacheControlEphemeral,
    }

    #[serde(deny_unknown_fields)]
    pub struct ContainerUploadBlockParam {
        file_id: String,
        ? cache_control: CacheControlEphemeral,
    }

    #[serde(deny_unknown_fields)]
    pub struct AdvisorToolResultBlockParam {
        content: AdvisorToolResultContent,
        tool_use_id: String,
        ? cache_control: CacheControlEphemeral,
    }

    #[serde(deny_unknown_fields)]
    pub struct McpToolUseBlockParam {
        id: String,
        input: BTreeMap<String, Value>,
        name: String,
        server_name: String,
        ? cache_control: CacheControlEphemeral,
    }

    #[serde(deny_unknown_fields)]
    pub struct McpToolResultBlockParam {
        tool_use_id: String,
        ? cache_control: CacheControlEphemeral,
        ? content: McpToolResultContentParam,
        ? is_error: bool,
    }

    #[serde(deny_unknown_fields)]
    pub struct McpToolListingBlockParam {
        mcp_server_name: String,
        tools: Vec<McpToolDefinition>,
    }

    #[derive(Default)]
    #[serde(deny_unknown_fields)]
    pub struct CompactionBlockParam {
        ? cache_control: CacheControlEphemeral,
        ? content: String,
        ? encrypted_content: String,
        ? signature: String,
        ? tool_changes: Vec<ToolChangeBlock>,
    }

    #[serde(deny_unknown_fields)]
    pub struct FallbackBlockParam {
        from: FallbackInfo,
        to: FallbackInfo,
        ? trigger: FallbackRefusalTrigger,
    }

    #[derive(Default, Copy)]
    #[serde(deny_unknown_fields)]
    pub struct SystemMessageOutputConfig {
        ? effort: EffortLevel,
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum WebFetchToolResultContentParam {
    #[serde(rename = "web_fetch_tool_result_error")]
    Error(WebFetchToolResultErrorBlock),
    #[serde(rename = "web_fetch_result")]
    Result(Box<WebFetchBlockParam>),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum ToolSearchToolResultContentParam {
    #[serde(rename = "tool_search_tool_result_error")]
    Error(ToolSearchToolResultError),
    #[serde(rename = "tool_search_tool_search_result")]
    Result(ToolSearchToolSearchResultBlockParam),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum McpToolResultContentParam {
    Text(String),
    Blocks(Vec<TextBlockParam>),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ToolResultContentBlock {
    Text(TextBlockBody),
    Image(ImageBlockBody),
    Document(DocumentBlockBody),
    SearchResult(SearchResultBlockBody),
    ToolReference(ToolReferenceBlockBody),
    BrowserState(BrowserStateBlockBody),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ToolResultContent {
    Text(String),
    Blocks(Vec<ToolResultContentBlock>),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum InputContentBlock {
    Text(TextBlockBody),
    Image(ImageBlockBody),
    Document(DocumentBlockBody),
    SearchResult(SearchResultBlockBody),
    Thinking(ThinkingBlockParam),
    RedactedThinking(RedactedThinkingBlockParam),
    ToolUse(Box<ToolUseBlockParam>),
    ToolResult(ToolResultBlockParam),
    ServerToolUse(Box<ServerToolUseBlockParam>),
    WebSearchToolResult(WebSearchToolResultBlockParam),
    WebFetchToolResult(WebFetchToolResultBlockParam),
    CodeExecutionToolResult(CodeExecutionToolResultBlockParam),
    BashCodeExecutionToolResult(BashCodeExecutionToolResultBlockParam),
    TextEditorCodeExecutionToolResult(TextEditorCodeExecutionToolResultBlockParam),
    ToolSearchToolResult(ToolSearchToolResultBlockParam),
    ContainerUpload(ContainerUploadBlockParam),
    AdvisorToolResult(AdvisorToolResultBlockParam),
    McpToolUse(Box<McpToolUseBlockParam>),
    McpToolResult(McpToolResultBlockParam),
    McpToolListing(McpToolListingBlockParam),
    Compaction(Box<CompactionBlockParam>),
    Fallback(FallbackBlockParam),
    ToolAddition(ToolAdditionBlock),
    ToolRemoval(ToolRemovalBlock),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum SystemContentBlock {
    Text(TextBlockBody),
    ToolAddition(ToolAdditionBlock),
    ToolRemoval(ToolRemovalBlock),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum SystemMessageContent {
    Text(String),
    Blocks(Vec<SystemContentBlock>),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum MessageContent {
    Text(String),
    Blocks(Vec<InputContentBlock>),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "role", rename_all = "snake_case", deny_unknown_fields)]
pub enum MessageParam {
    User {
        content: MessageContent,
    },
    Assistant {
        content: MessageContent,
    },
    System {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        content: Option<SystemMessageContent>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        clear_at: Option<SystemMessageClearAt>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        output_config: Option<SystemMessageOutputConfig>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum SystemPromptParam {
    Text(String),
    Blocks(Vec<TextBlockParam>),
}
