//! `OpenAI` Responses 原生输出条目与托管工具调用的声明式零拷贝回放视图。

use std::collections::BTreeMap;

use aelita_protocol::openai::responses::items::FileSearchAttributeValue;
use aelita_protocol::openai::responses::tools::Tool as ProtocolTool;
use aelita_types::context::{BackendToolCallItem, BackendToolKind};
use aelita_types::openai::responses::{
    AdditionalToolsItem, ApplyPatchOperation, ApplyPatchToolCall, ApplyPatchToolCallOutput,
    CodeInterpreterOutput, CodeInterpreterToolCall, CompactionOutputItem, ComputerAction,
    ComputerDragPoint, ComputerSafetyCheck, ComputerScreenshot, ComputerToolCall,
    ComputerToolCallOutput, CustomToolCall, CustomToolCallOutput, FileSearchResult,
    FileSearchToolCall, FunctionCallItem, FunctionCallOutputItem, ImageGenerationError,
    ImageGenerationSvgUsage, ImageGenerationToolCall, ItemCaller, LocalShellAction,
    LocalShellToolCall, McpCallError, McpToolCall, MouseButton, OutputContent, OutputItem,
    OutputMessageItem, ProgramOutput, ReasoningItem as ResponsesReasoningItem,
    ReasoningTextContent, ResponsesToolCall, ShellAction, ShellEnvironment, ShellOutcome,
    ShellOutputChunk, ShellToolCall, ShellToolCallOutput, SummaryTextContent,
    ToolCallOutputContent, ToolSearchCall, ToolSearchExecution, ToolSearchOutput, WebSearchAction,
    WebSearchToolCall,
};
use aelita_types::protocol::AssistantPhase;
use serde::{
    Deserialize, Serialize, Serializer,
    ser::{Error as SerializeError, SerializeSeq},
};
use serde_json::Value;

use crate::common::is_empty_slice;

use super::validate::{validate_file_search_attribute_value, validate_tool};

fn or_completed(status: Option<&str>) -> &str {
    status.unwrap_or("completed")
}

pub(super) fn responses_wire_phase(phase: Option<AssistantPhase>) -> Option<&'static str> {
    match phase {
        Some(AssistantPhase::Commentary) => Some("commentary"),
        Some(AssistantPhase::FinalAnswer) => Some("final_answer"),
        _ => None,
    }
}

macro_rules! replay_shared_tool_arm {
    ($e:ident, $val:expr, $seq:expr, $($rest:tt)*) => {
        match $val {
            $e::WebSearchCall(v) => $seq.serialize_element(&WebSearchReplay::new(v)),
            $e::FileSearchCall(v) => $seq.serialize_element(&FileSearchReplay::new(v)),
            $e::ComputerCall(v) => $seq.serialize_element(&ComputerCallReplay::new(v)),
            $e::ComputerCallOutput(v) => $seq.serialize_element(&ComputerCallOutputReplay::new(v)),
            $e::CodeInterpreterCall(v) => $seq.serialize_element(&CodeInterpreterReplay::new(v)),
            $e::ImageGenerationCall(v) => $seq.serialize_element(&ImageGenerationReplay::new(v)),
            $e::LocalShellCall(v) => $seq.serialize_element(&LocalShellCallReplay::new(v)),
            $e::ShellCall(v) => $seq.serialize_element(&ShellCallReplay::new(v)),
            $e::ShellCallOutput(v) => $seq.serialize_element(&ShellCallOutputReplay::new(v)),
            $e::ApplyPatchCall(v) => $seq.serialize_element(&ApplyPatchCallReplay::new(v)),
            $e::ApplyPatchCallOutput(v) => $seq.serialize_element(&ApplyPatchCallOutputReplay::new(v)),
            $e::CustomToolCall(v) => $seq.serialize_element(&CustomToolCallTagged::CustomToolCall(v)),
            $e::CustomToolCallOutput(v) => $seq.serialize_element(&CustomToolCallOutputReplay::new(v)),
            $e::ProgramOutput(v) => $seq.serialize_element(&ProgramOutputReplay::new(v)),
            $e::ToolSearchCall(v) => $seq.serialize_element(&ToolSearchCallReplay::new(v)),
            $e::ToolSearchOutput(v) => $seq.serialize_element(&ToolSearchOutputReplay::new(v)),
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
        OutputItem, item, seq,
        OutputItem::Reasoning(n) => { if reasoning_replay { seq.serialize_element(&ReasoningReplay::new(n))?; } Ok(()) }
        OutputItem::Message(m) => seq.serialize_element(&OutputMessageReplay::new(m)),
        OutputItem::Compaction(c) => seq.serialize_element(&CompactionReplay::new(c)),
        OutputItem::FunctionCall(fc) => seq.serialize_element(&FunctionCallReplay::new(fc)),
        OutputItem::FunctionCallOutput(fco) => seq.serialize_element(&FunctionCallOutputReplay::new(fco)),
        OutputItem::McpCall(mc) => seq.serialize_element(&ValidatedMcpCallReplay(mc)),
        OutputItem::AdditionalTools(at) => seq.serialize_element(&AdditionalToolsReplay(at)),
        OutputItem::LocalShellCallOutput(_) | OutputItem::McpListTools(_)
            | OutputItem::McpApprovalRequest(_) | OutputItem::McpApprovalResponse(_)
            | OutputItem::Program(_) => seq.serialize_element(item),
        OutputItem::AgentMessage(_) | OutputItem::MultiAgentCall(_) | OutputItem::MultiAgentCallOutput(_) | OutputItem::Unknown => Ok(()),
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
            ResponsesToolCall, call.as_ref(), seq,
            ResponsesToolCall::McpCall(mc) => seq.serialize_element(&ValidatedMcpCallReplay(mc)),
            ResponsesToolCall::MultiAgentCall(_) | ResponsesToolCall::MultiAgentCallOutput(_) => Ok(()),
            other => seq.serialize_element(other),
        ),
    }
}

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum CustomToolCallTagged<'a> {
    CustomToolCall(&'a CustomToolCall),
}

struct ValidatedToolCallOutput<'a>(&'a ToolCallOutputContent);

impl Serialize for ValidatedToolCallOutput<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        if matches!(self.0, ToolCallOutputContent::Other(_)) {
            return Err(S::Error::custom(
                "OpenAI Responses tool call output must be text or input content parts",
            ));
        }
        self.0.serialize(serializer)
    }
}

#[derive(Serialize)]
#[serde(untagged)]
enum ToolCallOutputOrEmpty<'a> {
    Some(ValidatedToolCallOutput<'a>),
    Empty(&'static str),
}

struct ValidatedToolSliceReplay<'a>(&'a [Value]);

impl Serialize for ValidatedToolSliceReplay<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut seq = serializer.serialize_seq(Some(self.0.len()))?;
        for raw in self.0 {
            let parsed = ProtocolTool::deserialize(raw).map_err(S::Error::custom)?;
            validate_tool::<S::Error>(&parsed)?;
            seq.serialize_element(&parsed)?;
        }
        seq.end()
    }
}

struct AdditionalToolsReplay<'a>(&'a AdditionalToolsItem);

#[derive(Serialize)]
struct AdditionalToolsPayload<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    id: &'a str,
    role: &'a str,
    tools: ValidatedToolSliceReplay<'a>,
}

impl Serialize for AdditionalToolsReplay<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        if self.0.role != "developer" {
            return Err(S::Error::custom(
                "OpenAI Responses input additional_tools.role must be \"developer\"",
            ));
        }
        AdditionalToolsPayload {
            kind: "additional_tools",
            id: &self.0.id,
            role: &self.0.role,
            tools: ValidatedToolSliceReplay(&self.0.tools),
        }
        .serialize(serializer)
    }
}

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum McpCallTagged<'a> {
    McpCall(&'a McpToolCall),
}

struct ValidatedMcpCallReplay<'a>(&'a McpToolCall);

impl Serialize for ValidatedMcpCallReplay<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        if matches!(self.0.error, Some(McpCallError::Message(_))) {
            return Err(S::Error::custom(
                "OpenAI Responses input mcp_call.error must be a structured McpToolCallError object",
            ));
        }
        McpCallTagged::McpCall(self.0).serialize(serializer)
    }
}

struct ValidatedFileSearchResults<'a>(&'a [FileSearchResult]);

impl Serialize for ValidatedFileSearchResults<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut seq = serializer.serialize_seq(Some(self.0.len()))?;
        for result in self.0 {
            if let Some(attrs) = result.attributes.as_ref() {
                for val in attrs.values() {
                    let parsed =
                        FileSearchAttributeValue::deserialize(val).map_err(S::Error::custom)?;
                    validate_file_search_attribute_value::<S::Error>(&parsed)?;
                }
            }
            seq.serialize_element(result)?;
        }
        seq.end()
    }
}

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum ComputerActionReplay<'a> {
    Click {
        button: &'a MouseButton,
        x: i64,
        y: i64,
        #[serde(skip_serializing_if = "Option::is_none")]
        keys: Option<&'a [String]>,
    },
    DoubleClick {
        keys: Option<&'a [String]>,
        x: i64,
        y: i64,
    },
    Drag {
        path: &'a [ComputerDragPoint],
        #[serde(skip_serializing_if = "Option::is_none")]
        keys: Option<&'a [String]>,
    },
    Keypress {
        keys: &'a [String],
    },
    Move {
        x: i64,
        y: i64,
        #[serde(skip_serializing_if = "Option::is_none")]
        keys: Option<&'a [String]>,
    },
    Screenshot,
    Scroll {
        scroll_x: i64,
        scroll_y: i64,
        x: i64,
        y: i64,
        #[serde(skip_serializing_if = "Option::is_none")]
        keys: Option<&'a [String]>,
    },
    Type {
        text: &'a str,
    },
    Wait,
}

impl<'a> ComputerActionReplay<'a> {
    fn from_action(action: &'a ComputerAction) -> Option<Self> {
        Some(match action {
            ComputerAction::Click { button, x, y, keys } => Self::Click {
                button,
                x: *x,
                y: *y,
                keys: keys.as_deref(),
            },
            ComputerAction::DoubleClick { x, y, keys } => Self::DoubleClick {
                keys: keys.as_deref(),
                x: *x,
                y: *y,
            },
            ComputerAction::Drag { path, keys } => Self::Drag {
                path,
                keys: keys.as_deref(),
            },
            ComputerAction::Keypress { keys } => Self::Keypress { keys },
            ComputerAction::Move { x, y, keys } => Self::Move {
                x: *x,
                y: *y,
                keys: keys.as_deref(),
            },
            ComputerAction::Screenshot => Self::Screenshot,
            ComputerAction::Scroll {
                scroll_x,
                scroll_y,
                x,
                y,
                keys,
            } => Self::Scroll {
                scroll_x: *scroll_x,
                scroll_y: *scroll_y,
                x: *x,
                y: *y,
                keys: keys.as_deref(),
            },
            ComputerAction::Type { text } => Self::Type { text },
            ComputerAction::Wait => Self::Wait,
            ComputerAction::Unknown => return None,
        })
    }
}

struct ComputerActionSeqReplay<'a>(&'a [ComputerAction]);

impl Serialize for ComputerActionSeqReplay<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut seq = serializer.serialize_seq(Some(self.0.len()))?;
        for action in self.0 {
            let replay = ComputerActionReplay::from_action(action).ok_or_else(|| {
                S::Error::custom("cannot serialize unknown OpenAI Responses computer action")
            })?;
            seq.serialize_element(&replay)?;
        }
        seq.end()
    }
}

struct CheckedComputerActionReplay<'a>(&'a ComputerAction);

impl Serialize for CheckedComputerActionReplay<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let replay = ComputerActionReplay::from_action(self.0).ok_or_else(|| {
            S::Error::custom("cannot serialize unknown OpenAI Responses computer action")
        })?;
        replay.serialize(serializer)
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
struct ShellOutputChunkReplay<'a> {
    outcome: &'a ShellOutcome,
    stderr: &'a str,
    stdout: &'a str,
}

struct ShellOutputSeqReplay<'a>(&'a [ShellOutputChunk]);

impl Serialize for ShellOutputSeqReplay<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut seq = serializer.serialize_seq(Some(self.0.len()))?;
        for c in self.0 {
            seq.serialize_element(&ShellOutputChunkReplay {
                outcome: &c.outcome,
                stderr: &c.stderr,
                stdout: &c.stdout,
            })?;
        }
        seq.end()
    }
}

macro_rules! replay_view {
    ($vis:vis $name:ident ($v:ident : $src:ty, kind: $kty:ty = $kexpr:expr) {
        $($(#[$m:meta])* $f:ident : $ty:ty = $e:expr),* $(,)?
        $(; opt $($(#[$om:meta])* $of:ident : $oty:ty = $oe:expr),* $(,)?)?
    }) => {
        #[derive(Serialize)]
        $vis struct $name<'a> {
            #[serde(rename = "type")] kind: $kty,
            $($(#[$m])* $f: $ty,)*
            $($($(#[$om])* #[serde(skip_serializing_if = "Option::is_none")] $of: $oty,)*)?
        }
        impl<'a> $name<'a> { $vis fn new($v: &'a $src) -> Self { Self { kind: $kexpr, $($f: $e,)* $($($of: $oe,)*)? } } }
    };
}

replay_view!(pub(super) ReasoningReplay(v: ResponsesReasoningItem, kind: &'static str = "reasoning") {
    id: &'a str = &v.id, summary: &'a [SummaryTextContent] = &v.summary, #[serde(skip_serializing_if = "is_empty_slice")] content: &'a [ReasoningTextContent] = &v.content
    ; opt encrypted_content: Option<&'a str> = v.encrypted_content.as_deref()
});
replay_view!(OutputMessageReplay(v: OutputMessageItem, kind: &'static str = "message") {
    id: &'a str = &v.id, role: &'a str = v.role.as_deref().unwrap_or("assistant"), status: &'a str = or_completed(v.status.as_deref()), content: &'a [OutputContent] = &v.content
    ; opt phase: Option<&'static str> = responses_wire_phase(v.phase)
});
replay_view!(CompactionReplay(v: CompactionOutputItem, kind: &'static str = "compaction") {
    #[serde(skip_serializing_if = "Option::is_none")] id: Option<&'a str> = v.id.as_deref(), encrypted_content: &'a str = &v.encrypted_content
});
replay_view!(FunctionCallReplay(v: FunctionCallItem, kind: &'static str = "function_call") {
    #[serde(skip_serializing_if = "Option::is_none")] id: Option<&'a str> = v.id.as_deref(),
    call_id: &'a str = v.call_id.as_deref().unwrap_or(""), name: &'a str = v.name.as_deref().unwrap_or(""), arguments: &'a str = v.arguments.as_deref().unwrap_or("{}")
    ; opt status: Option<&'a str> = v.status.as_deref(), #[serde(rename = "async")] is_async: Option<bool> = v.is_async, caller: Option<&'a ItemCaller> = v.caller.as_ref(), namespace: Option<&'a str> = v.namespace.as_deref()
});
replay_view!(FunctionCallOutputReplay(v: FunctionCallOutputItem, kind: &'static str = "function_call_output") {
    #[serde(skip_serializing_if = "Option::is_none")] id: Option<&'a str> = v.id.as_deref(), #[serde(skip_serializing_if = "Option::is_none")] call_id: Option<&'a str> = v.call_id.as_deref(),
    output: ToolCallOutputOrEmpty<'a> = v.output.as_ref().map_or(ToolCallOutputOrEmpty::Empty(""), |out| ToolCallOutputOrEmpty::Some(ValidatedToolCallOutput(out)))
    ; opt status: Option<&'a str> = v.status.as_deref(), caller: Option<&'a ItemCaller> = v.caller.as_ref(), name: Option<&'a str> = v.name.as_deref(), namespace: Option<&'a str> = v.namespace.as_deref()
});
replay_view!(WebSearchReplay(v: WebSearchToolCall, kind: &'static str = "web_search_call") {
    id: &'a str = &v.id, status: &'a str = or_completed(v.status.as_deref()),
    action: WebSearchActionOrDefault<'a> = v.action.as_ref().map_or(WebSearchActionOrDefault::Default { kind: "search" }, WebSearchActionOrDefault::Action)
});
replay_view!(FileSearchReplay(v: FileSearchToolCall, kind: &'static str = "file_search_call") {
    id: &'a str = &v.id, queries: &'a [String] = &v.queries, status: &'a str = or_completed(v.status.as_deref()) ; opt results: Option<ValidatedFileSearchResults<'a>> = v.results.as_deref().map(ValidatedFileSearchResults)
});
replay_view!(ComputerCallReplay(v: ComputerToolCall, kind: &'static str = "computer_call") {
    id: &'a str = &v.id, call_id: &'a str = &v.call_id, pending_safety_checks: &'a [ComputerSafetyCheck] = &v.pending_safety_checks, status: &'a str = or_completed(v.status.as_deref())
    ; opt action: Option<CheckedComputerActionReplay<'a>> = v.action.as_ref().map(CheckedComputerActionReplay), actions: Option<ComputerActionSeqReplay<'a>> = v.actions.as_deref().map(ComputerActionSeqReplay)
});
replay_view!(ComputerScreenshotReplay(v: ComputerScreenshot, kind: &'a str = v.ty.as_deref().unwrap_or("computer_screenshot")) {
    ; opt file_id: Option<&'a str> = v.file_id.as_deref(), image_url: Option<&'a str> = v.image_url.as_deref()
});
replay_view!(ComputerCallOutputReplay(v: ComputerToolCallOutput, kind: &'static str = "computer_call_output") {
    id: &'a str = &v.id, call_id: &'a str = &v.call_id, output: ComputerScreenshotReplay<'a> = ComputerScreenshotReplay::new(&v.output)
    ; opt status: Option<&'a str> = v.status.as_deref(), acknowledged_safety_checks: Option<&'a [ComputerSafetyCheck]> = v.acknowledged_safety_checks.as_deref()
});
replay_view!(CodeInterpreterReplay(v: CodeInterpreterToolCall, kind: &'static str = "code_interpreter_call") {
    id: &'a str = &v.id, container_id: &'a str = v.container_id.as_deref().unwrap_or(""),
    code: Option<&'a str> = v.code.as_deref(), outputs: Option<&'a [CodeInterpreterOutput]> = v.outputs.as_deref(), status: &'a str = or_completed(v.status.as_deref())
});
replay_view!(ImageGenerationReplay(v: ImageGenerationToolCall, kind: &'static str = "image_generation_call") {
    id: &'a str = &v.id, result: Option<&'a str> = v.result.as_deref(), status: &'a str = or_completed(v.status.as_deref())
    ; opt action: Option<&'a str> = v.action.as_deref(), background: Option<&'a str> = v.background.as_deref(), error: Option<&'a ImageGenerationError> = v.error.as_deref(),
    output_format: Option<&'a str> = v.output_format.as_deref(), quality: Option<&'a str> = v.quality.as_deref(), revised_prompt: Option<&'a str> = v.revised_prompt.as_deref(),
    size: Option<&'a str> = v.size.as_deref(), svg_usage: Option<&'a ImageGenerationSvgUsage> = v.svg_usage.as_deref()
});
replay_view!(LocalShellActionReplay(v: LocalShellAction, kind: &'a str = v.ty.as_deref().unwrap_or("exec")) {
    command: &'a [String] = &v.command, env: &'a BTreeMap<String, String> = &v.env ; opt timeout_ms: Option<u64> = v.timeout_ms, user: Option<&'a str> = v.user.as_deref(), working_directory: Option<&'a str> = v.working_directory.as_deref()
});
replay_view!(LocalShellCallReplay(v: LocalShellToolCall, kind: &'static str = "local_shell_call") {
    id: &'a str = &v.id, call_id: &'a str = &v.call_id, action: LocalShellActionReplay<'a> = LocalShellActionReplay::new(&v.action), status: &'a str = or_completed(v.status.as_deref())
});
replay_view!(ShellCallReplay(v: ShellToolCall, kind: &'static str = "shell_call") {
    id: &'a str = &v.id, call_id: &'a str = &v.call_id, action: &'a ShellAction = &v.action ; opt environment: Option<&'a ShellEnvironment> = v.environment.as_ref(), status: Option<&'a str> = v.status.as_deref(), caller: Option<&'a ItemCaller> = v.caller.as_ref()
});
replay_view!(ShellCallOutputReplay(v: ShellToolCallOutput, kind: &'static str = "shell_call_output") {
    id: &'a str = &v.id, call_id: &'a str = &v.call_id, output: ShellOutputSeqReplay<'a> = ShellOutputSeqReplay(&v.output) ; opt max_output_length: Option<u64> = v.max_output_length, status: Option<&'a str> = v.status.as_deref(), caller: Option<&'a ItemCaller> = v.caller.as_ref()
});
replay_view!(ApplyPatchCallReplay(v: ApplyPatchToolCall, kind: &'static str = "apply_patch_call") {
    id: &'a str = &v.id, call_id: &'a str = &v.call_id, operation: &'a ApplyPatchOperation = &v.operation, status: &'a str = or_completed(v.status.as_deref()) ; opt caller: Option<&'a ItemCaller> = v.caller.as_ref()
});
replay_view!(ApplyPatchCallOutputReplay(v: ApplyPatchToolCallOutput, kind: &'static str = "apply_patch_call_output") {
    id: &'a str = &v.id, call_id: &'a str = &v.call_id, status: &'a str = or_completed(v.status.as_deref()) ; opt output: Option<&'a str> = v.output.as_deref(), caller: Option<&'a ItemCaller> = v.caller.as_ref()
});
replay_view!(CustomToolCallOutputReplay(v: CustomToolCallOutput, kind: &'static str = "custom_tool_call_output") {
    #[serde(skip_serializing_if = "Option::is_none")] id: Option<&'a str> = v.id.as_deref(), call_id: &'a str = &v.call_id, output: ValidatedToolCallOutput<'a> = ValidatedToolCallOutput(&v.output) ; opt caller: Option<&'a ItemCaller> = v.caller.as_ref()
});
replay_view!(ProgramOutputReplay(v: ProgramOutput, kind: &'static str = "program_output") {
    id: &'a str = &v.id, call_id: &'a str = &v.call_id, result: &'a str = &v.result, status: &'a str = or_completed(v.status.as_deref())
});
replay_view!(ToolSearchCallReplay(v: ToolSearchCall, kind: &'static str = "tool_search_call") {
    id: &'a str = &v.id, arguments: &'a Value = &v.arguments, execution: &'a ToolSearchExecution = &v.execution ; opt call_id: Option<&'a str> = v.call_id.as_deref(), status: Option<&'a str> = v.status.as_deref()
});
replay_view!(ToolSearchOutputReplay(v: ToolSearchOutput, kind: &'static str = "tool_search_output") {
    id: &'a str = &v.id, execution: &'a ToolSearchExecution = &v.execution, tools: ValidatedToolSliceReplay<'a> = ValidatedToolSliceReplay(&v.tools) ; opt call_id: Option<&'a str> = v.call_id.as_deref(), status: Option<&'a str> = v.status.as_deref()
});
