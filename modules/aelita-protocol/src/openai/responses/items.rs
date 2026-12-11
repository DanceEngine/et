use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::macros::{
    define_open_string_enum, deserialize_null_default, wire_structs, wire_tagged_enum,
};

use super::tools::{
    ImageGenerationAction, ImageGenerationBackground, ImageOutputFormat, ImageQuality, ImageSize,
    Tool, WireNumber,
};
use super::types::PromptCacheTtl;

define_open_string_enum! {
    pub enum AssistantPhase { Commentary => "commentary", FinalAnswer => "final_answer", }
    pub enum AssistantRole { Assistant => "assistant", }
    pub enum ImageDetail { Low => "low", High => "high", Auto => "auto", Original => "original", }
    pub enum FileInputDetail { Auto => "auto", Low => "low", High => "high", }
    pub enum ToolSearchExecution { Server => "server", Client => "client", }
    pub enum PromptCacheBreakpointMode { Explicit => "explicit", }
    pub enum SummaryTextType { SummaryText => "summary_text", }
    pub enum ReasoningTextType { ReasoningText => "reasoning_text", }
    pub enum WebSearchSourceType { Url => "url", }
    pub enum ComputerScreenshotType { ComputerScreenshot => "computer_screenshot", }
    pub enum OutputTextType { OutputText => "output_text", }
    pub enum LocalShellActionType { Exec => "exec", }

    pub enum ItemStatus {
        InProgress => "in_progress",
        Completed => "completed",
        Incomplete => "incomplete",
    }

    pub enum FileSearchCallStatus {
        InProgress => "in_progress",
        Searching => "searching",
        Completed => "completed",
        Incomplete => "incomplete",
        Failed => "failed",
    }

    pub enum WebSearchCallStatus {
        InProgress => "in_progress",
        Searching => "searching",
        Completed => "completed",
        Failed => "failed",
        Incomplete => "incomplete",
    }

    pub enum ComputerCallOutputStatus {
        Completed => "completed",
        Incomplete => "incomplete",
        Failed => "failed",
        InProgress => "in_progress",
    }

    pub enum CodeInterpreterCallStatus {
        InProgress => "in_progress",
        Completed => "completed",
        Incomplete => "incomplete",
        Interpreting => "interpreting",
        Failed => "failed",
    }

    pub enum ImageGenerationCallStatus {
        InProgress => "in_progress",
        Completed => "completed",
        Generating => "generating",
        Failed => "failed",
    }

    pub enum ImageModerationStage {
        Input => "input",
        Output => "output",
        Unspecified => "unknown",
    }

    pub enum ApplyPatchCallStatus {
        InProgress => "in_progress",
        Completed => "completed",
    }

    pub enum ApplyPatchCallOutputStatus {
        Completed => "completed",
        Failed => "failed",
    }

    pub enum McpCallStatus {
        InProgress => "in_progress",
        Completed => "completed",
        Incomplete => "incomplete",
        Calling => "calling",
        Failed => "failed",
    }

    pub enum ProgramOutputStatus {
        Completed => "completed",
        Incomplete => "incomplete",
    }

    pub enum AdditionalToolsOutputRole {
        Unspecified => "unknown",
        User => "user",
        Assistant => "assistant",
        System => "system",
        Critic => "critic",
        Discriminator => "discriminator",
        Developer => "developer",
        Tool => "tool",
    }

    pub enum MultiAgentAction {
        SpawnAgent => "spawn_agent", InterruptAgent => "interrupt_agent",
        ListAgents => "list_agents", SendMessage => "send_message",
        FollowupTask => "followup_task", WaitAgent => "wait_agent",
    }

    pub enum MouseButton {
        Left => "left", Right => "right", Wheel => "wheel", Back => "back", Forward => "forward",
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum FileSearchAttributeValue {
    String(String),
    Number(WireNumber),
    Bool(bool),
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(untagged)]
pub enum ToolCallOutputContent {
    Text(String),
    Items(Vec<ToolOutputContentPart>),
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(untagged)]
pub enum McpCallError {
    Structured(McpToolCallError),
    Message(String),
}

wire_structs! {
    pub struct SummaryTextContent { text: String, ? #[serde(rename = "type")] ty: SummaryTextType, }
    pub struct ReasoningTextContent { text: String, ? #[serde(rename = "type")] ty: ReasoningTextType, }
    pub struct PromptCacheBreakpoint { mode: PromptCacheBreakpointMode, ? ttl: PromptCacheTtl, }
    pub struct WebSearchSource { url: String, ? #[serde(rename = "type")] ty: WebSearchSourceType, }
    pub struct ComputerDragPoint { x: i64, y: i64, }
    pub struct ComputerSafetyCheck { id: String, ? code: String, ? message: String, }
    pub struct ComputerScreenshot { ? #[serde(rename = "type")] ty: ComputerScreenshotType, ? file_id: String, ? image_url: String, }
    pub struct ImageGenerationModerationDetails {
        #[serde(default)] categories: Vec<String>,
        moderation_stage: ImageModerationStage,
    }
    pub struct ImageGenerationError {
        message: String,
        #[serde(rename = "type")] error_type: String,
        #[serde(default)] code: Option<String>,
        #[serde(default)] param: Option<String>,
        ? moderation_details: ImageGenerationModerationDetails,
    }
    pub struct ImageGenerationSvgUsage {
        input_tokens: u64, model: String, output_tokens: u64, reasoning_tokens: u64, total_tokens: u64,
    }
    pub struct LocalShellAction {
        command: Vec<String>, #[serde(default)] env: BTreeMap<String, String>,
        ? #[serde(rename = "type")] ty: LocalShellActionType, ? timeout_ms: u64, ? user: String, ? working_directory: String,
    }
    pub struct ShellAction { commands: Vec<String>, ? max_output_length: u64, ? timeout_ms: u64, }
    pub struct ShellOutputChunk { outcome: ShellOutcome, stderr: String, stdout: String, ? created_by: String, }
    pub struct McpToolInfo { input_schema: Value, name: String, ? annotations: Value, ? description: String, }
    pub struct AgentInfo { agent_name: String, }
}

wire_structs! {
    @no_eq
    pub struct FileSearchResult {
        ? attributes: BTreeMap<String, FileSearchAttributeValue>,
        ? file_id: String,
        ? filename: String,
        ? score: f64,
        ? text: String,
    }
    pub struct ResponseTopLogProb {
        #[serde(default, deserialize_with = "deserialize_null_default", skip_serializing_if = "Vec::is_empty")]
        bytes: Vec<u8>,
        ? token: String, ? logprob: f64,
    }
    pub struct LogProb {
        token: String,
        #[serde(default, deserialize_with = "deserialize_null_default", skip_serializing_if = "Vec::is_empty")]
        bytes: Vec<u8>,
        logprob: f64,
        #[serde(default, deserialize_with = "deserialize_null_default", skip_serializing_if = "Vec::is_empty")]
        top_logprobs: Vec<ResponseTopLogProb>,
    }
    pub struct ResponseOutputText {
        text: String,
        #[serde(default, deserialize_with = "deserialize_null_default")] annotations: Vec<Annotation>,
        #[serde(default, deserialize_with = "deserialize_null_default")] logprobs: Vec<LogProb>,
        ? #[serde(rename = "type")] ty: OutputTextType,
    }
}

wire_tagged_enum! {
    #[serde(tag = "type", rename_all = "snake_case")]
    pub enum ItemCaller { Direct, Program { caller_id: String, }, }

    #[serde(tag = "type", rename_all = "snake_case")]
    pub enum ToolOutputContentPart {
        InputText { text: String, ? prompt_cache_breakpoint: PromptCacheBreakpoint, },
        InputImage {
            ? detail: ImageDetail,
            ? file_id: String, ? image_url: String, ? prompt_cache_breakpoint: PromptCacheBreakpoint,
        },
        InputFile {
            ? detail: FileInputDetail, ? file_data: String, ? file_id: String,
            ? file_url: String, ? filename: String, ? prompt_cache_breakpoint: PromptCacheBreakpoint,
        },
    }

    #[serde(tag = "type", rename_all = "snake_case")]
    pub enum WebSearchAction {
        Search {
            #[serde(default, deserialize_with = "deserialize_null_default", skip_serializing_if = "Vec::is_empty")]
            queries: Vec<String>,
            #[serde(default, deserialize_with = "deserialize_null_default", skip_serializing_if = "Vec::is_empty")]
            sources: Vec<WebSearchSource>,
            ? query: String,
        },
        OpenPage { ? url: String, },
        #[serde(alias = "find")]
        FindInPage { pattern: String, ? url: String, },
    }

    #[serde(tag = "type", rename_all = "snake_case")]
    pub enum WebSearchResult {
        TextResult { ? snippet: String, ? title: String, ? url: String, },
        ImageResult {
            #[serde(default)] caption: Option<String>,
            image_url: String,
            source_website_url: String,
            #[serde(default)] thumbnail_url: Option<String>,
            ? image_height: u64,
            ? image_width: u64,
            ? thumbnail_height: u64,
            ? thumbnail_width: u64,
        },
    }

    #[serde(tag = "type", rename_all = "snake_case")]
    pub enum ComputerAction {
        Click { button: MouseButton, x: i64, y: i64, ? keys: Vec<String>, },
        DoubleClick { #[serde(default)] keys: Option<Vec<String>>, x: i64, y: i64, },
        Drag { path: Vec<ComputerDragPoint>, ? keys: Vec<String>, },
        Keypress { keys: Vec<String>, },
        Move { x: i64, y: i64, ? keys: Vec<String>, },
        Screenshot,
        Scroll { scroll_x: i64, scroll_y: i64, x: i64, y: i64, ? keys: Vec<String>, },
        Type { text: String, },
        Wait,
    }

    #[serde(tag = "type", rename_all = "snake_case")]
    pub enum CodeInterpreterOutput { Logs { logs: String, }, Image { url: String, }, }

    #[serde(tag = "type", rename_all = "snake_case")]
    pub enum ShellEnvironment { Local, ContainerReference { container_id: String, }, }

    #[serde(tag = "type", rename_all = "snake_case")]
    pub enum ShellOutcome { Exit { exit_code: i32, }, Timeout, }

    #[serde(tag = "type", rename_all = "snake_case")]
    pub enum ApplyPatchOperation {
        CreateFile { diff: String, path: String, },
        DeleteFile { path: String, },
        UpdateFile { diff: String, path: String, },
    }

    #[serde(tag = "type", rename_all = "snake_case")]
    pub enum McpToolCallError {
        McpProtocolError { code: i64, message: String, },
        McpToolExecutionError { content: Value, },
        HttpError { code: i64, message: String, },
    }
}

wire_tagged_enum! {
    @no_eq
    #[serde(tag = "type", rename_all = "snake_case")]
    pub enum Annotation {
        FileCitation { file_id: String, index: u32, ? filename: String, },
        UrlCitation {
            url: String, #[serde(default)] start_index: u32, #[serde(default)] end_index: u32,
            ? title: String,
        },
        ContainerFileCitation {
            container_id: String, file_id: String, filename: String,
            #[serde(default)] start_index: u32, #[serde(default)] end_index: u32,
        },
        FilePath { file_id: String, index: u32, },
    }

    #[serde(tag = "type", rename_all = "snake_case")]
    pub enum OutputContent {
        OutputText {
            text: String,
            #[serde(default, deserialize_with = "deserialize_null_default")] annotations: Vec<Annotation>,
            #[serde(default, deserialize_with = "deserialize_null_default")] logprobs: Vec<LogProb>,
        },
        Refusal { refusal: String, },
        SummaryText { text: String, },
        ReasoningText { text: String, },
    }

    #[serde(tag = "type", rename_all = "snake_case")]
    pub enum AgentMessageContent {
        InputText { text: String, ? prompt_cache_breakpoint: PromptCacheBreakpoint, },
        OutputText {
            text: String, #[serde(default)] annotations: Vec<Annotation>, #[serde(default)] logprobs: Vec<LogProb>,
        },
        Text { text: String, },
        SummaryText { text: String, },
        ReasoningText { text: String, },
        Refusal { refusal: String, },
        InputImage {
            detail: ImageDetail,
            ? file_id: String, ? image_url: String, ? prompt_cache_breakpoint: PromptCacheBreakpoint,
        },
        ComputerScreenshot {
            detail: ImageDetail,
            ? file_id: String, ? image_url: String, ? prompt_cache_breakpoint: PromptCacheBreakpoint,
        },
        InputFile {
            ? detail: FileInputDetail, ? file_data: String, ? file_id: String,
            ? file_url: String, ? filename: String, ? prompt_cache_breakpoint: PromptCacheBreakpoint,
        },
        EncryptedContent { encrypted_content: String, },
    }

    #[serde(tag = "type", rename_all = "snake_case")]
    pub enum OutputItem {
        #[serde(alias = "compaction_summary")]
        Compaction { encrypted_content: String, ? id: String, ? created_by: String, },
        Message {
            id: String,
            #[serde(default, deserialize_with = "deserialize_null_default")] content: Vec<OutputContent>,
            ? phase: AssistantPhase, ? role: AssistantRole, ? status: ItemStatus,
        },
        FunctionCall {
            ? id: String, ? call_id: String, ? name: String, ? arguments: String,
            ? status: ItemStatus, ? #[serde(rename = "async")] is_async: bool,
            ? caller: ItemCaller, ? namespace: String,
        },
        FunctionCallOutput {
            ? id: String, ? call_id: String, ? output: ToolCallOutputContent,
            ? status: ItemStatus, ? caller: ItemCaller, ? created_by: String,
            ? name: String, ? namespace: String,
        },
        Reasoning {
            id: String,
            #[serde(default, deserialize_with = "deserialize_null_default")] summary: Vec<SummaryTextContent>,
            #[serde(default, deserialize_with = "deserialize_null_default")] content: Vec<ReasoningTextContent>,
            ? encrypted_content: String, ? status: ItemStatus,
        },
        WebSearchCall {
            id: String,
            ? status: WebSearchCallStatus,
            ? action: WebSearchAction,
            ? results: Vec<WebSearchResult>,
        },
        FileSearchCall {
            id: String, #[serde(default)] queries: Vec<String>,
            ? status: FileSearchCallStatus, ? results: Vec<FileSearchResult>,
        },
        ComputerCall {
            id: String, call_id: String, #[serde(default)] pending_safety_checks: Vec<ComputerSafetyCheck>,
            ? status: ItemStatus, ? action: ComputerAction, ? actions: Vec<ComputerAction>,
        },
        ComputerCallOutput {
            id: String, call_id: String, output: ComputerScreenshot,
            ? status: ComputerCallOutputStatus, ? acknowledged_safety_checks: Vec<ComputerSafetyCheck>, ? created_by: String,
        },
        CodeInterpreterCall {
            id: String, ? code: String, ? container_id: String,
            ? outputs: Vec<CodeInterpreterOutput>, ? status: CodeInterpreterCallStatus,
        },
        ImageGenerationCall {
            id: String,
            #[serde(default)] result: Option<String>,
            ? status: ImageGenerationCallStatus,
            ? action: ImageGenerationAction,
            ? background: ImageGenerationBackground,
            ? error: Box<ImageGenerationError>,
            ? output_format: ImageOutputFormat,
            ? quality: ImageQuality,
            ? revised_prompt: String,
            ? size: ImageSize,
            ? svg_usage: Box<ImageGenerationSvgUsage>,
        },
        LocalShellCall { id: String, action: LocalShellAction, call_id: String, ? status: ItemStatus, },
        LocalShellCallOutput { id: String, output: String, ? status: ItemStatus, },
        ShellCall {
            id: String, action: ShellAction, call_id: String,
            ? environment: ShellEnvironment, ? status: ItemStatus, ? caller: ItemCaller, ? created_by: String,
        },
        ShellCallOutput {
            id: String, call_id: String, #[serde(default)] output: Vec<ShellOutputChunk>,
            ? max_output_length: u64, ? status: ItemStatus, ? caller: ItemCaller, ? created_by: String,
        },
        ApplyPatchCall {
            id: String, call_id: String, operation: ApplyPatchOperation,
            ? status: ApplyPatchCallStatus, ? caller: ItemCaller, ? created_by: String,
        },
        ApplyPatchCallOutput {
            id: String, call_id: String, ? status: ApplyPatchCallOutputStatus, ? output: String,
            ? caller: ItemCaller, ? created_by: String,
        },
        McpCall {
            id: String, #[serde(default)] arguments: String, name: String, server_label: String,
            ? approval_request_id: String, ? error: McpCallError, ? output: String, ? status: McpCallStatus,
        },
        McpListTools {
            id: String, server_label: String, #[serde(default)] tools: Vec<McpToolInfo>, ? error: String,
        },
        McpApprovalRequest { id: String, arguments: String, name: String, server_label: String, },
        McpApprovalResponse { id: String, approval_request_id: String, approve: bool, ? reason: String, },
        CustomToolCall {
            call_id: String, input: String, name: String,
            ? id: String, ? #[serde(rename = "async")] is_async: bool,
            ? caller: ItemCaller, ? namespace: String,
        },
        CustomToolCallOutput {
            call_id: String, output: ToolCallOutputContent,
            ? id: String, ? status: ItemStatus, ? caller: ItemCaller, ? created_by: String,
        },
        Program { id: String, call_id: String, code: String, fingerprint: String, },
        ProgramOutput { id: String, call_id: String, result: String, ? status: ProgramOutputStatus, },
        ToolSearchCall {
            id: String, arguments: Value, execution: ToolSearchExecution,
            ? call_id: String, ? status: ItemStatus, ? created_by: String,
        },
        ToolSearchOutput {
            id: String, execution: ToolSearchExecution, #[serde(default)] tools: Vec<Tool>,
            ? call_id: String, ? status: ItemStatus, ? created_by: String,
        },
        AdditionalTools {
            id: String, role: AdditionalToolsOutputRole, #[serde(default)] tools: Vec<Tool>,
        },
        AgentMessage {
            id: String, author: String, #[serde(default)] content: Vec<AgentMessageContent>,
            recipient: String, ? agent: AgentInfo,
        },
        MultiAgentCall {
            id: String, action: MultiAgentAction, arguments: String, call_id: String, ? agent: AgentInfo,
        },
        MultiAgentCallOutput {
            id: String, action: MultiAgentAction, call_id: String,
            #[serde(default)] output: Vec<ResponseOutputText>, ? agent: AgentInfo,
        },
    }
}
