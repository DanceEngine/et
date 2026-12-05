//! OpenAI Responses API 服务端托管工具与原生工具调用条目。

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::macros::{define_open_string_enum, deserialize_null_default, wire_enum, wire_structs};

use super::output::ResponseOutputText;

define_open_string_enum! { pub enum ImageDetail { Low => "low", High => "high", Auto => "auto", Original => "original" } }
define_open_string_enum! { pub enum ToolSearchExecution { Server => "server", Client => "client" } }
define_open_string_enum! { pub enum MultiAgentAction { SpawnAgent => "spawn_agent", InterruptAgent => "interrupt_agent", ListAgents => "list_agents", SendMessage => "send_message", FollowupTask => "followup_task", WaitAgent => "wait_agent" } }
define_open_string_enum! { pub enum MouseButton { Left => "left", Right => "right", Wheel => "wheel", Back => "back", Forward => "forward" } }

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ItemCaller {
    Direct,
    Program {
        caller_id: String,
    },
    #[serde(other)]
    Unknown,
}

wire_enum! {
    #[serde(tag = "type", rename_all = "snake_case")]
    pub enum ToolOutputContentPart {
        InputText { text: String, prompt_cache_breakpoint?: PromptCacheBreakpoint },
        InputImage { detail: ImageDetail, file_id?: String, image_url?: String, prompt_cache_breakpoint?: PromptCacheBreakpoint },
        InputFile { detail?: String, file_data?: String, file_id?: String, file_url?: String, filename?: String, prompt_cache_breakpoint?: PromptCacheBreakpoint },
        #[serde(other)] Unknown,
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ToolCallOutputContent {
    Text(String),
    Items(Vec<ToolOutputContentPart>),
    Other(Value),
}

wire_enum! {
    #[serde(tag = "type", rename_all = "snake_case")]
    pub enum WebSearchAction {
        Search {
            query?: String,
            #[serde(default, deserialize_with = "deserialize_null_default", skip_serializing_if = "Vec::is_empty")] queries: Vec<String>,
            #[serde(default, deserialize_with = "deserialize_null_default", skip_serializing_if = "Vec::is_empty")] sources: Vec<WebSearchSource>,
        },
        OpenPage { url?: String },
        #[serde(alias = "find")] FindInPage { pattern: String, url: String },
        #[serde(other)] Unknown,
    }
}

wire_enum! {
    #[serde(tag = "type", rename_all = "snake_case")]
    pub enum ComputerAction {
        Click { button: MouseButton, x: i64, y: i64, keys?: Vec<String> },
        DoubleClick { x: i64, y: i64, keys?: Vec<String> },
        Drag { path: Vec<ComputerDragPoint>, keys?: Vec<String> },
        Keypress { keys: Vec<String> },
        Move { x: i64, y: i64, keys?: Vec<String> },
        Screenshot,
        Scroll { scroll_x: i64, scroll_y: i64, x: i64, y: i64, keys?: Vec<String> },
        Type { text: String },
        Wait,
        #[serde(other)] Unknown,
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum CodeInterpreterOutput {
    Logs {
        logs: String,
    },
    Image {
        url: String,
    },
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ShellEnvironment {
    Local,
    ContainerReference {
        container_id: String,
    },
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ShellOutcome {
    Exit {
        exit_code: i32,
    },
    Timeout,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ApplyPatchOperation {
    CreateFile {
        diff: String,
        path: String,
    },
    DeleteFile {
        path: String,
    },
    UpdateFile {
        diff: String,
        path: String,
    },
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum McpToolCallError {
    McpProtocolError {
        code: i64,
        message: String,
    },
    McpToolExecutionError {
        content: Value,
    },
    HttpError {
        code: i64,
        message: String,
    },
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum McpCallError {
    Structured(McpToolCallError),
    Message(String),
}

wire_structs! {
    pub struct PromptCacheBreakpoint { pub mode: String, pub ttl?: String }
    pub struct WebSearchSource { #[serde(rename = "type")] pub ty?: String, pub url: String }
    pub struct WebSearchToolCall { pub id: String, pub status?: String, pub action?: WebSearchAction }
    no_eq pub struct FileSearchResult { pub attributes?: BTreeMap<String, Value>, pub file_id?: String, pub filename?: String, pub score?: f64, pub text?: String }
    no_eq pub struct FileSearchToolCall { pub id: String, #[serde(default)] pub queries: Vec<String>, pub status?: String, pub results?: Vec<FileSearchResult> }
    pub struct ComputerDragPoint { pub x: i64, pub y: i64 }
    pub struct ComputerSafetyCheck { pub id: String, pub code?: String, pub message?: String }
    pub struct ComputerScreenshot { #[serde(rename = "type")] pub ty?: String, pub file_id?: String, pub image_url?: String }
    pub struct ComputerToolCall { pub id: String, pub call_id: String, #[serde(default)] pub pending_safety_checks: Vec<ComputerSafetyCheck>, pub status?: String, pub action?: ComputerAction, pub actions?: Vec<ComputerAction> }
    pub struct ComputerToolCallOutput { pub id: String, pub call_id: String, pub output: ComputerScreenshot, pub status?: String, pub acknowledged_safety_checks?: Vec<ComputerSafetyCheck>, pub created_by?: String }
    pub struct CodeInterpreterToolCall { pub id: String, pub code?: String, pub container_id?: String, pub outputs?: Vec<CodeInterpreterOutput>, pub status?: String }
    pub struct ImageGenerationModerationDetails { #[serde(default)] pub categories: Vec<String>, pub moderation_stage: String }
    pub struct ImageGenerationError { pub code?: String, pub message: String, pub param?: String, #[serde(rename = "type")] pub error_type: String, pub moderation_details?: ImageGenerationModerationDetails }
    pub struct ImageGenerationSvgUsage { pub input_tokens: u64, pub model: String, pub output_tokens: u64, pub reasoning_tokens: u64, pub total_tokens: u64 }
    pub struct ImageGenerationToolCall {
        pub id: String, pub result?: String, pub status?: String, pub action?: String,
        pub background?: String, pub error?: Box<ImageGenerationError>, pub output_format?: String,
        pub quality?: String, pub revised_prompt?: String, pub size?: String, pub svg_usage?: Box<ImageGenerationSvgUsage>,
    }
}

wire_structs! {
    pub struct LocalShellAction { #[serde(rename = "type")] pub ty?: String, pub command: Vec<String>, #[serde(default)] pub env: BTreeMap<String, String>, pub timeout_ms?: u64, pub user?: String, pub working_directory?: String }
    pub struct LocalShellToolCall { pub id: String, pub action: LocalShellAction, pub call_id: String, pub status?: String }
    pub struct LocalShellToolCallOutput { pub id: String, pub output: String, pub status?: String }
    pub struct ShellAction { pub commands: Vec<String>, pub max_output_length?: u64, pub timeout_ms?: u64 }
    pub struct ShellOutputChunk { pub outcome: ShellOutcome, pub stderr: String, pub stdout: String, pub created_by?: String }
    pub struct ShellToolCall { pub id: String, pub action: ShellAction, pub call_id: String, pub environment?: ShellEnvironment, pub status?: String, pub caller?: ItemCaller, pub created_by?: String }
    pub struct ShellToolCallOutput { pub id: String, pub call_id: String, pub max_output_length?: u64, #[serde(default)] pub output: Vec<ShellOutputChunk>, pub status?: String, pub caller?: ItemCaller, pub created_by?: String }
    pub struct ApplyPatchToolCall { pub id: String, pub call_id: String, pub operation: ApplyPatchOperation, pub status?: String, pub caller?: ItemCaller, pub created_by?: String }
    pub struct ApplyPatchToolCallOutput { pub id: String, pub call_id: String, pub status?: String, pub output?: String, pub caller?: ItemCaller, pub created_by?: String }
    pub struct McpToolInfo { pub input_schema: Value, pub name: String, pub annotations?: Value, pub description?: String }
    pub struct McpToolCall { pub id: String, #[serde(default)] pub arguments: String, pub name: String, pub server_label: String, pub approval_request_id?: String, pub error?: McpCallError, pub output?: String, pub status?: String }
    pub struct McpListTools { pub id: String, pub server_label: String, #[serde(default)] pub tools: Vec<McpToolInfo>, pub error?: String }
    pub struct McpApprovalRequest { pub id: String, pub arguments: String, pub name: String, pub server_label: String }
    pub struct McpApprovalResponse { pub id: String, pub approval_request_id: String, pub approve: bool, pub reason?: String }
}

wire_structs! {
    pub struct CustomToolCall { pub id?: String, pub call_id: String, pub input: String, pub name: String, #[serde(rename = "async")] pub is_async?: bool, pub caller?: ItemCaller, pub namespace?: String }
    pub struct CustomToolCallOutput { pub id?: String, pub call_id: String, pub output: ToolCallOutputContent, pub status?: String, pub caller?: ItemCaller, pub created_by?: String }
    pub struct ProgramCall { pub id: String, pub call_id: String, pub code: String, pub fingerprint: String }
    pub struct ProgramOutput { pub id: String, pub call_id: String, pub result: String, pub status?: String }
    pub struct ToolSearchCall { pub id: String, pub arguments: Value, pub call_id?: String, pub execution: ToolSearchExecution, pub status?: String, pub created_by?: String }
    pub struct ToolSearchOutput { pub id: String, pub call_id?: String, pub execution: ToolSearchExecution, pub status?: String, #[serde(default)] pub tools: Vec<Value>, pub created_by?: String }
    pub struct AgentInfo { pub agent_name: String }
    pub struct MultiAgentCall { pub id: String, pub action: MultiAgentAction, pub arguments: String, pub call_id: String, pub agent?: AgentInfo }
    no_eq pub struct MultiAgentCallOutput { pub id: String, pub action: MultiAgentAction, pub call_id: String, #[serde(default)] pub output: Vec<ResponseOutputText>, pub agent?: AgentInfo }
}

macro_rules! responses_tool_calls {
    ($( $v:ident($t:ty) => $tag:literal $(@ $fb:ident)?; )+) => {
        #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
        #[serde(tag = "type", rename_all = "snake_case")]
        pub enum ResponsesToolCall { $( $v($t), )+ }
        impl ResponsesToolCall {
            #[must_use]
            pub fn identity(&self) -> (Option<&str>, &'static str) {
                match self { $( Self::$v(item) => (responses_tool_calls!(@id item $(, $fb)?), $tag), )+ }
            }
        }
    };
    (@id $item:ident) => { Some($item.id.as_str()) };
    (@id $item:ident, $fb:ident) => { $item.id.as_deref().or(Some($item.$fb.as_str())) };
}

responses_tool_calls! {
    WebSearchCall(WebSearchToolCall) => "web_search_call";
    FileSearchCall(FileSearchToolCall) => "file_search_call";
    ComputerCall(ComputerToolCall) => "computer_call";
    ComputerCallOutput(ComputerToolCallOutput) => "computer_call_output";
    CodeInterpreterCall(CodeInterpreterToolCall) => "code_interpreter_call";
    ImageGenerationCall(ImageGenerationToolCall) => "image_generation_call";
    LocalShellCall(LocalShellToolCall) => "local_shell_call";
    LocalShellCallOutput(LocalShellToolCallOutput) => "local_shell_call_output";
    ShellCall(ShellToolCall) => "shell_call";
    ShellCallOutput(ShellToolCallOutput) => "shell_call_output";
    ApplyPatchCall(ApplyPatchToolCall) => "apply_patch_call";
    ApplyPatchCallOutput(ApplyPatchToolCallOutput) => "apply_patch_call_output";
    McpCall(McpToolCall) => "mcp_call";
    McpListTools(McpListTools) => "mcp_list_tools";
    McpApprovalRequest(McpApprovalRequest) => "mcp_approval_request";
    McpApprovalResponse(McpApprovalResponse) => "mcp_approval_response";
    CustomToolCall(CustomToolCall) => "custom_tool_call" @ call_id;
    CustomToolCallOutput(CustomToolCallOutput) => "custom_tool_call_output" @ call_id;
    Program(ProgramCall) => "program";
    ProgramOutput(ProgramOutput) => "program_output";
    ToolSearchCall(ToolSearchCall) => "tool_search_call";
    ToolSearchOutput(ToolSearchOutput) => "tool_search_output";
    MultiAgentCall(MultiAgentCall) => "multi_agent_call";
    MultiAgentCallOutput(MultiAgentCallOutput) => "multi_agent_call_output";
}
