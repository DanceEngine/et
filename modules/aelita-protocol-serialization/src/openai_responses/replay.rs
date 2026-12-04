//! `OpenAI` Responses 原生输出条目与托管工具调用的声明式零拷贝回放视图。

use std::collections::BTreeMap;

use aelita_types::context::{BackendToolCallItem, BackendToolKind};
use aelita_types::openai::responses::{
    ApplyPatchOperation, ApplyPatchToolCall, ApplyPatchToolCallOutput, CodeInterpreterOutput,
    CodeInterpreterToolCall, CompactionOutputItem, ComputerAction, ComputerSafetyCheck,
    ComputerScreenshot, ComputerToolCall, ComputerToolCallOutput, CustomToolCall,
    CustomToolCallOutput, FileSearchResult, FileSearchToolCall, FunctionCallItem,
    FunctionCallOutputItem, ImageGenerationError, ImageGenerationSvgUsage, ImageGenerationToolCall,
    ItemCaller, LocalShellAction, LocalShellToolCall, OutputContent, OutputItem, OutputMessageItem,
    ProgramOutput, ReasoningItem as ResponsesReasoningItem, ReasoningTextContent,
    ResponsesToolCall, ShellAction, ShellEnvironment, ShellOutputChunk, ShellToolCall,
    ShellToolCallOutput, SummaryTextContent, ToolCallOutputContent, ToolSearchCall,
    ToolSearchExecution, ToolSearchOutput, WebSearchAction, WebSearchToolCall,
};
use aelita_types::protocol::AssistantPhase;
use serde::{Serialize, ser::SerializeSeq};
use serde_json::Value;

use crate::common::is_empty_slice;

const COMPLETED: &str = "completed";

fn or_completed(status: Option<&str>) -> &str {
    status.unwrap_or(COMPLETED)
}

pub(super) fn responses_wire_phase(phase: Option<AssistantPhase>) -> Option<&'static str> {
    match phase {
        Some(AssistantPhase::Commentary) => Some("commentary"),
        Some(AssistantPhase::FinalAnswer) => Some("final_answer"),
        Some(AssistantPhase::PartialAnswer) | None => None,
    }
}

macro_rules! replay_shared_tool_arm {
    ($enum_ty:ident, $val:expr, $seq:expr, $($rest:tt)*) => {
        match $val {
            $enum_ty::WebSearchCall(v) => $seq.serialize_element(&WebSearchReplay::new(v)),
            $enum_ty::FileSearchCall(v) => $seq.serialize_element(&FileSearchReplay::new(v)),
            $enum_ty::ComputerCall(v) => $seq.serialize_element(&ComputerCallReplay::new(v)),
            $enum_ty::ComputerCallOutput(v) => {
                $seq.serialize_element(&ComputerCallOutputReplay::new(v))
            }
            $enum_ty::CodeInterpreterCall(v) => {
                $seq.serialize_element(&CodeInterpreterReplay::new(v))
            }
            $enum_ty::ImageGenerationCall(v) => {
                $seq.serialize_element(&ImageGenerationReplay::new(v))
            }
            $enum_ty::LocalShellCall(v) => $seq.serialize_element(&LocalShellCallReplay::new(v)),
            $enum_ty::ShellCall(v) => $seq.serialize_element(&ShellCallReplay::new(v)),
            $enum_ty::ShellCallOutput(v) => $seq.serialize_element(&ShellCallOutputReplay::new(v)),
            $enum_ty::ApplyPatchCall(v) => $seq.serialize_element(&ApplyPatchCallReplay::new(v)),
            $enum_ty::ApplyPatchCallOutput(v) => {
                $seq.serialize_element(&ApplyPatchCallOutputReplay::new(v))
            }
            $enum_ty::CustomToolCall(v) => {
                $seq.serialize_element(&CustomToolCallTagged::CustomToolCall(v))
            }
            $enum_ty::CustomToolCallOutput(v) => {
                $seq.serialize_element(&CustomToolCallOutputReplay::new(v))
            }
            $enum_ty::ProgramOutput(v) => $seq.serialize_element(&ProgramOutputReplay::new(v)),
            $enum_ty::ToolSearchCall(v) => $seq.serialize_element(&ToolSearchCallReplay::new(v)),
            $enum_ty::ToolSearchOutput(v) => {
                $seq.serialize_element(&ToolSearchOutputReplay::new(v))
            }
            $($rest)*
        }
    };
}

pub(super) fn serialize_responses_output_item<S: SerializeSeq>(
    seq: &mut S,
    item: &OutputItem,
    reasoning_replay: bool,
) -> Result<(), S::Error> {
    replay_shared_tool_arm!(
        OutputItem,
        item,
        seq,
        OutputItem::Reasoning(native) => {
            if reasoning_replay {
                seq.serialize_element(&ReasoningReplay::new(native))?;
            }
            Ok(())
        }
        OutputItem::Message(msg) => seq.serialize_element(&OutputMessageReplay::new(msg)),
        OutputItem::Compaction(cmp) => seq.serialize_element(&CompactionReplay::new(cmp)),
        OutputItem::FunctionCall(fc) => seq.serialize_element(&FunctionCallReplay::new(fc)),
        OutputItem::FunctionCallOutput(fco) => {
            seq.serialize_element(&FunctionCallOutputReplay::new(fco))
        }
        OutputItem::LocalShellCallOutput(_)
        | OutputItem::McpCall(_)
        | OutputItem::McpListTools(_)
        | OutputItem::McpApprovalRequest(_)
        | OutputItem::McpApprovalResponse(_)
        | OutputItem::Program(_)
        | OutputItem::AdditionalTools(_) => seq.serialize_element(item),
        OutputItem::AgentMessage(_)
        | OutputItem::MultiAgentCall(_)
        | OutputItem::MultiAgentCallOutput(_)
        | OutputItem::Unknown => Ok(()),
    )
}

pub(super) fn serialize_backend_tool_call<S: SerializeSeq>(
    seq: &mut S,
    btc: &BackendToolCallItem,
) -> Result<(), S::Error> {
    match &btc.kind {
        BackendToolKind::WebSearch(v) => seq.serialize_element(&WebSearchReplay::new(v)),
        BackendToolKind::XSearch(v) => {
            seq.serialize_element(&CustomToolCallTagged::CustomToolCall(v))
        }
        BackendToolKind::CodeInterpreter(v) => {
            seq.serialize_element(&CodeInterpreterReplay::new(v))
        }
        BackendToolKind::Responses { call } => replay_shared_tool_arm!(
            ResponsesToolCall,
            call.as_ref(),
            seq,
            ResponsesToolCall::MultiAgentCall(_) | ResponsesToolCall::MultiAgentCallOutput(_) => {
                Ok(())
            }
            other => seq.serialize_element(other),
        ),
    }
}

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum CustomToolCallTagged<'a> {
    CustomToolCall(&'a CustomToolCall),
}

#[derive(Serialize)]
pub(super) struct ReasoningReplay<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    id: &'a str,
    summary: &'a [SummaryTextContent],
    #[serde(skip_serializing_if = "is_empty_slice")]
    content: &'a [ReasoningTextContent],
    #[serde(skip_serializing_if = "Option::is_none")]
    encrypted_content: Option<&'a str>,
}

impl<'a> ReasoningReplay<'a> {
    pub(super) fn new(v: &'a ResponsesReasoningItem) -> Self {
        Self {
            kind: "reasoning",
            id: &v.id,
            summary: &v.summary,
            content: &v.content,
            encrypted_content: v.encrypted_content.as_deref(),
        }
    }
}

#[derive(Serialize)]
struct OutputMessageReplay<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    id: &'a str,
    role: &'a str,
    status: &'a str,
    content: &'a [OutputContent],
    #[serde(skip_serializing_if = "Option::is_none")]
    phase: Option<&'static str>,
}

impl<'a> OutputMessageReplay<'a> {
    fn new(v: &'a OutputMessageItem) -> Self {
        Self {
            kind: "message",
            id: &v.id,
            role: v.role.as_deref().unwrap_or("assistant"),
            status: or_completed(v.status.as_deref()),
            content: &v.content,
            phase: responses_wire_phase(v.phase),
        }
    }
}

#[derive(Serialize)]
struct CompactionReplay<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    id: Option<&'a str>,
    encrypted_content: &'a str,
}

impl<'a> CompactionReplay<'a> {
    fn new(v: &'a CompactionOutputItem) -> Self {
        Self {
            kind: "compaction",
            id: v.id.as_deref(),
            encrypted_content: &v.encrypted_content,
        }
    }
}

#[derive(Serialize)]
struct FunctionCallReplay<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    id: Option<&'a str>,
    call_id: &'a str,
    name: &'a str,
    arguments: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    status: Option<&'a str>,
    #[serde(rename = "async", skip_serializing_if = "Option::is_none")]
    is_async: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    caller: Option<&'a ItemCaller>,
    #[serde(skip_serializing_if = "Option::is_none")]
    namespace: Option<&'a str>,
}

impl<'a> FunctionCallReplay<'a> {
    fn new(v: &'a FunctionCallItem) -> Self {
        Self {
            kind: "function_call",
            id: v.id.as_deref(),
            call_id: v.call_id.as_deref().unwrap_or(""),
            name: v.name.as_deref().unwrap_or(""),
            arguments: v.arguments.as_deref().unwrap_or("{}"),
            status: v.status.as_deref(),
            is_async: v.is_async,
            caller: v.caller.as_ref(),
            namespace: v.namespace.as_deref(),
        }
    }
}

#[derive(Serialize)]
#[serde(untagged)]
enum ToolCallOutputOrEmpty<'a> {
    Some(&'a ToolCallOutputContent),
    Empty(&'static str),
}

#[derive(Serialize)]
struct FunctionCallOutputReplay<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    id: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    call_id: Option<&'a str>,
    output: ToolCallOutputOrEmpty<'a>,
    #[serde(skip_serializing_if = "Option::is_none")]
    status: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    caller: Option<&'a ItemCaller>,
    #[serde(skip_serializing_if = "Option::is_none")]
    name: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    namespace: Option<&'a str>,
}

impl<'a> FunctionCallOutputReplay<'a> {
    fn new(v: &'a FunctionCallOutputItem) -> Self {
        Self {
            kind: "function_call_output",
            id: v.id.as_deref(),
            call_id: v.call_id.as_deref(),
            output: v
                .output
                .as_ref()
                .map_or(ToolCallOutputOrEmpty::Empty(""), ToolCallOutputOrEmpty::Some),
            status: v.status.as_deref(),
            caller: v.caller.as_ref(),
            name: v.name.as_deref(),
            namespace: v.namespace.as_deref(),
        }
    }
}

#[derive(Serialize)]
#[serde(untagged)]
enum WebSearchActionOrDefault<'a> {
    Action(&'a WebSearchAction),
    Default {
        #[serde(rename = "type")]
        kind: &'static str,
    },
}

#[derive(Serialize)]
struct WebSearchReplay<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    id: &'a str,
    status: &'a str,
    action: WebSearchActionOrDefault<'a>,
}

impl<'a> WebSearchReplay<'a> {
    fn new(v: &'a WebSearchToolCall) -> Self {
        Self {
            kind: "web_search_call",
            id: &v.id,
            status: or_completed(v.status.as_deref()),
            action: v.action.as_ref().map_or(
                WebSearchActionOrDefault::Default { kind: "search" },
                WebSearchActionOrDefault::Action,
            ),
        }
    }
}

#[derive(Serialize)]
struct FileSearchReplay<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    id: &'a str,
    queries: &'a [String],
    status: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    results: Option<&'a [FileSearchResult]>,
}

impl<'a> FileSearchReplay<'a> {
    fn new(v: &'a FileSearchToolCall) -> Self {
        Self {
            kind: "file_search_call",
            id: &v.id,
            queries: &v.queries,
            status: or_completed(v.status.as_deref()),
            results: v.results.as_deref(),
        }
    }
}

#[derive(Serialize)]
struct ComputerCallReplay<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    id: &'a str,
    call_id: &'a str,
    pending_safety_checks: &'a [ComputerSafetyCheck],
    status: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    action: Option<&'a ComputerAction>,
    #[serde(skip_serializing_if = "Option::is_none")]
    actions: Option<&'a [ComputerAction]>,
}

impl<'a> ComputerCallReplay<'a> {
    fn new(v: &'a ComputerToolCall) -> Self {
        Self {
            kind: "computer_call",
            id: &v.id,
            call_id: &v.call_id,
            pending_safety_checks: &v.pending_safety_checks,
            status: or_completed(v.status.as_deref()),
            action: v.action.as_ref(),
            actions: v.actions.as_deref(),
        }
    }
}

#[derive(Serialize)]
struct ComputerScreenshotReplay<'a> {
    #[serde(rename = "type")]
    kind: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    file_id: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    image_url: Option<&'a str>,
}

impl<'a> ComputerScreenshotReplay<'a> {
    fn new(v: &'a ComputerScreenshot) -> Self {
        Self {
            kind: v.ty.as_deref().unwrap_or("computer_screenshot"),
            file_id: v.file_id.as_deref(),
            image_url: v.image_url.as_deref(),
        }
    }
}

#[derive(Serialize)]
struct ComputerCallOutputReplay<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    id: &'a str,
    call_id: &'a str,
    output: ComputerScreenshotReplay<'a>,
    #[serde(skip_serializing_if = "Option::is_none")]
    status: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    acknowledged_safety_checks: Option<&'a [ComputerSafetyCheck]>,
}

impl<'a> ComputerCallOutputReplay<'a> {
    fn new(v: &'a ComputerToolCallOutput) -> Self {
        Self {
            kind: "computer_call_output",
            id: &v.id,
            call_id: &v.call_id,
            output: ComputerScreenshotReplay::new(&v.output),
            status: v.status.as_deref(),
            acknowledged_safety_checks: v.acknowledged_safety_checks.as_deref(),
        }
    }
}

#[derive(Serialize)]
struct CodeInterpreterReplay<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    id: &'a str,
    container_id: &'a str,
    code: Option<&'a str>,
    outputs: Option<&'a [CodeInterpreterOutput]>,
    status: &'a str,
}

impl<'a> CodeInterpreterReplay<'a> {
    fn new(v: &'a CodeInterpreterToolCall) -> Self {
        Self {
            kind: "code_interpreter_call",
            id: &v.id,
            container_id: v.container_id.as_deref().unwrap_or(""),
            code: v.code.as_deref(),
            outputs: v.outputs.as_deref(),
            status: or_completed(v.status.as_deref()),
        }
    }
}

#[derive(Serialize)]
struct ImageGenerationReplay<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    id: &'a str,
    result: Option<&'a str>,
    status: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    action: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    background: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<&'a ImageGenerationError>,
    #[serde(skip_serializing_if = "Option::is_none")]
    output_format: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    quality: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    revised_prompt: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    size: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    svg_usage: Option<&'a ImageGenerationSvgUsage>,
}

impl<'a> ImageGenerationReplay<'a> {
    fn new(v: &'a ImageGenerationToolCall) -> Self {
        Self {
            kind: "image_generation_call",
            id: &v.id,
            result: v.result.as_deref(),
            status: or_completed(v.status.as_deref()),
            action: v.action.as_deref(),
            background: v.background.as_deref(),
            error: v.error.as_deref(),
            output_format: v.output_format.as_deref(),
            quality: v.quality.as_deref(),
            revised_prompt: v.revised_prompt.as_deref(),
            size: v.size.as_deref(),
            svg_usage: v.svg_usage.as_deref(),
        }
    }
}

#[derive(Serialize)]
struct LocalShellActionReplay<'a> {
    #[serde(rename = "type")]
    kind: &'a str,
    command: &'a [String],
    env: &'a BTreeMap<String, String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    timeout_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    user: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    working_directory: Option<&'a str>,
}

impl<'a> LocalShellActionReplay<'a> {
    fn new(v: &'a LocalShellAction) -> Self {
        Self {
            kind: v.ty.as_deref().unwrap_or("exec"),
            command: &v.command,
            env: &v.env,
            timeout_ms: v.timeout_ms,
            user: v.user.as_deref(),
            working_directory: v.working_directory.as_deref(),
        }
    }
}

#[derive(Serialize)]
struct LocalShellCallReplay<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    id: &'a str,
    call_id: &'a str,
    action: LocalShellActionReplay<'a>,
    status: &'a str,
}

impl<'a> LocalShellCallReplay<'a> {
    fn new(v: &'a LocalShellToolCall) -> Self {
        Self {
            kind: "local_shell_call",
            id: &v.id,
            call_id: &v.call_id,
            action: LocalShellActionReplay::new(&v.action),
            status: or_completed(v.status.as_deref()),
        }
    }
}

#[derive(Serialize)]
struct ShellCallReplay<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    id: &'a str,
    call_id: &'a str,
    action: &'a ShellAction,
    #[serde(skip_serializing_if = "Option::is_none")]
    environment: Option<&'a ShellEnvironment>,
    #[serde(skip_serializing_if = "Option::is_none")]
    status: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    caller: Option<&'a ItemCaller>,
}

impl<'a> ShellCallReplay<'a> {
    fn new(v: &'a ShellToolCall) -> Self {
        Self {
            kind: "shell_call",
            id: &v.id,
            call_id: &v.call_id,
            action: &v.action,
            environment: v.environment.as_ref(),
            status: v.status.as_deref(),
            caller: v.caller.as_ref(),
        }
    }
}

#[derive(Serialize)]
struct ShellCallOutputReplay<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    id: &'a str,
    call_id: &'a str,
    output: &'a [ShellOutputChunk],
    #[serde(skip_serializing_if = "Option::is_none")]
    max_output_length: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    status: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    caller: Option<&'a ItemCaller>,
}

impl<'a> ShellCallOutputReplay<'a> {
    fn new(v: &'a ShellToolCallOutput) -> Self {
        Self {
            kind: "shell_call_output",
            id: &v.id,
            call_id: &v.call_id,
            output: &v.output,
            max_output_length: v.max_output_length,
            status: v.status.as_deref(),
            caller: v.caller.as_ref(),
        }
    }
}

#[derive(Serialize)]
struct ApplyPatchCallReplay<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    id: &'a str,
    call_id: &'a str,
    operation: &'a ApplyPatchOperation,
    status: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    caller: Option<&'a ItemCaller>,
}

impl<'a> ApplyPatchCallReplay<'a> {
    fn new(v: &'a ApplyPatchToolCall) -> Self {
        Self {
            kind: "apply_patch_call",
            id: &v.id,
            call_id: &v.call_id,
            operation: &v.operation,
            status: or_completed(v.status.as_deref()),
            caller: v.caller.as_ref(),
        }
    }
}

#[derive(Serialize)]
struct ApplyPatchCallOutputReplay<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    id: &'a str,
    call_id: &'a str,
    status: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    output: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    caller: Option<&'a ItemCaller>,
}

impl<'a> ApplyPatchCallOutputReplay<'a> {
    fn new(v: &'a ApplyPatchToolCallOutput) -> Self {
        Self {
            kind: "apply_patch_call_output",
            id: &v.id,
            call_id: &v.call_id,
            status: or_completed(v.status.as_deref()),
            output: v.output.as_deref(),
            caller: v.caller.as_ref(),
        }
    }
}

#[derive(Serialize)]
struct CustomToolCallOutputReplay<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    id: Option<&'a str>,
    call_id: &'a str,
    output: &'a ToolCallOutputContent,
    #[serde(skip_serializing_if = "Option::is_none")]
    caller: Option<&'a ItemCaller>,
}

impl<'a> CustomToolCallOutputReplay<'a> {
    fn new(v: &'a CustomToolCallOutput) -> Self {
        Self {
            kind: "custom_tool_call_output",
            id: v.id.as_deref(),
            call_id: &v.call_id,
            output: &v.output,
            caller: v.caller.as_ref(),
        }
    }
}

#[derive(Serialize)]
struct ProgramOutputReplay<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    id: &'a str,
    call_id: &'a str,
    result: &'a str,
    status: &'a str,
}

impl<'a> ProgramOutputReplay<'a> {
    fn new(v: &'a ProgramOutput) -> Self {
        Self {
            kind: "program_output",
            id: &v.id,
            call_id: &v.call_id,
            result: &v.result,
            status: or_completed(v.status.as_deref()),
        }
    }
}

#[derive(Serialize)]
struct ToolSearchCallReplay<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    id: &'a str,
    arguments: &'a Value,
    execution: &'a ToolSearchExecution,
    #[serde(skip_serializing_if = "Option::is_none")]
    call_id: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    status: Option<&'a str>,
}

impl<'a> ToolSearchCallReplay<'a> {
    fn new(v: &'a ToolSearchCall) -> Self {
        Self {
            kind: "tool_search_call",
            id: &v.id,
            arguments: &v.arguments,
            execution: &v.execution,
            call_id: v.call_id.as_deref(),
            status: v.status.as_deref(),
        }
    }
}

#[derive(Serialize)]
struct ToolSearchOutputReplay<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    id: &'a str,
    execution: &'a ToolSearchExecution,
    tools: &'a [Value],
    #[serde(skip_serializing_if = "Option::is_none")]
    call_id: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    status: Option<&'a str>,
}

impl<'a> ToolSearchOutputReplay<'a> {
    fn new(v: &'a ToolSearchOutput) -> Self {
        Self {
            kind: "tool_search_output",
            id: &v.id,
            execution: &v.execution,
            tools: &v.tools,
            call_id: v.call_id.as_deref(),
            status: v.status.as_deref(),
        }
    }
}
