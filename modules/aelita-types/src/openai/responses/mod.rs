//! OpenAI Responses API 协议专属上下文与请求回传数据结构。

mod compaction;
mod output;
mod reasoning;
mod tools;

pub use compaction::{
    Annotation, CompactAudio, CompactContentBlock, CompactItem, CompactMessageContent, LogProb,
    ResponseTopLogProb,
};
pub use output::{
    AdditionalToolsItem, AgentMessageContent, AgentMessageItem, CompactionOutputItem,
    FunctionCallItem, FunctionCallOutputItem, OutputContent, OutputItem, OutputMessageItem,
    ResponseOutputText,
};
pub use reasoning::{ReasoningItem, ReasoningTextContent, SummaryTextContent};
pub use tools::{
    AgentInfo, ApplyPatchOperation, ApplyPatchToolCall, ApplyPatchToolCallOutput,
    CodeInterpreterOutput, CodeInterpreterToolCall, ComputerAction, ComputerDragPoint,
    ComputerSafetyCheck, ComputerScreenshot, ComputerToolCall, ComputerToolCallOutput,
    CustomToolCall, CustomToolCallOutput, FileSearchResult, FileSearchToolCall, ImageDetail,
    ImageGenerationError, ImageGenerationModerationDetails, ImageGenerationSvgUsage,
    ImageGenerationToolCall, ItemCaller, LocalShellAction, LocalShellToolCall,
    LocalShellToolCallOutput, McpApprovalRequest, McpApprovalResponse, McpCallError, McpListTools,
    McpToolCall, McpToolCallError, McpToolInfo, MouseButton, MultiAgentAction, MultiAgentCall,
    MultiAgentCallOutput, ProgramCall, ProgramOutput, PromptCacheBreakpoint, ResponsesToolCall,
    ShellAction, ShellEnvironment, ShellOutcome, ShellOutputChunk, ShellToolCall,
    ShellToolCallOutput, ToolCallOutputContent, ToolOutputContentPart, ToolSearchCall,
    ToolSearchExecution, ToolSearchOutput, WebSearchAction, WebSearchSource, WebSearchToolCall,
};
