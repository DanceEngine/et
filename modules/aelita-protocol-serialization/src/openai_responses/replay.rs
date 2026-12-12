//! `OpenAI` Responses 原生输出条目与托管工具调用的声明式零拷贝回放视图。

use std::collections::BTreeMap;

use aelita_json::Value;
use aelita_protocol::openai::responses::items::{
    AdditionalToolsItem, AdditionalToolsOutputRole, Annotation, ApplyPatchOperation,
    ApplyPatchToolCall, ApplyPatchToolCallOutput, AssistantPhase, AssistantRole,
    CodeInterpreterOutput, CodeInterpreterToolCall, CompactionOutputItem, ComputerAction,
    ComputerDragPoint, ComputerSafetyCheck, ComputerScreenshot, ComputerToolCall,
    ComputerToolCallOutput, CustomToolCall, CustomToolCallOutput, FileSearchResult,
    FileSearchToolCall, FunctionCallItem, FunctionCallOutputItem, ImageGenerationError,
    ImageGenerationSvgUsage, ImageGenerationToolCall, ItemCaller, ItemStatus, LocalShellAction,
    LocalShellToolCall, LogProb, McpCallError, McpCallStatus, McpToolCall, McpToolCallError,
    MouseButton, OutputContent, OutputItem, OutputMessageItem, ProgramOutput,
    ReasoningItem as ResponsesReasoningItem, ReasoningTextContent, ShellAction, ShellEnvironment,
    ShellOutcome, ShellOutputChunk, ShellToolCall, ShellToolCallOutput, SummaryTextContent,
    ToolCallOutputContent, ToolOutputContentPart, ToolSearchCall, ToolSearchExecution,
    ToolSearchOutput, WebSearchAction, WebSearchResult, WebSearchToolCall,
};
use aelita_protocol::openai::responses::tools::{
    ImageGenerationAction, ImageGenerationBackground, ImageOutputFormat, ImageQuality, ImageSize,
    ResponsesToolCall, Tool as ProtocolTool,
};
use aelita_types::context::{BackendToolCallItem, BackendToolKind};
use serde::{
    Serialize, Serializer,
    ser::{Error as SerializeError, SerializeSeq},
};

use super::validate::{
    is_unknown_annotation, validate_file_search_attribute_value, validate_patch_operation,
    validate_shell_environment, validate_shell_outcome, validate_tool, validate_tool_output_part,
};

macro_rules! status_or_completed {
    ($opt:expr) => {
        match $opt.as_ref() {
            Some(status) => status.as_str(),
            None => "completed",
        }
    };
}

pub(super) fn responses_wire_phase(phase: Option<&AssistantPhase>) -> Option<&'static str> {
    match phase {
        Some(AssistantPhase::Commentary) => Some("commentary"),
        Some(AssistantPhase::FinalAnswer) => Some("final_answer"),
        // Responses 输入 Schema 仅接受 `commentary` 与 `final_answer`，未知扩展值按协议忽略。
        Some(AssistantPhase::Unknown(_)) | None => None,
    }
}

macro_rules! replay_shared_tool_arm {
    ($e:ident, $val:expr, $seq:expr, $($rest:tt)*) => {
        match $val {
            $e::WebSearchCall(v) => $seq.serialize_element(&WebSearchReplay::new(v)),
            $e::FileSearchCall(v) => $seq.serialize_element(&FileSearchReplay::new(v)),
            $e::ComputerCall(v) => $seq.serialize_element(&ComputerCallReplay::new(v)),
            $e::ComputerCallOutput(v) => $seq.serialize_element(&ComputerCallOutputReplay::new(v)),
            $e::CodeInterpreterCall(v) => $seq.serialize_element(&CodeInterpreterReplay(v)),
            $e::ImageGenerationCall(v) => $seq.serialize_element(&ImageGenerationReplay::new(v)),
            $e::LocalShellCall(v) => $seq.serialize_element(&LocalShellCallReplay::new(v)),
            $e::ShellCall(v) => $seq.serialize_element(&ShellCallReplay::new(v)),
            $e::ShellCallOutput(v) => $seq.serialize_element(&ShellCallOutputReplay::new(v)),
            $e::ApplyPatchCall(v) => $seq.serialize_element(&ApplyPatchCallReplay::new(v)),
            $e::ApplyPatchCallOutput(v) => $seq.serialize_element(&ApplyPatchCallOutputReplay::new(v)),
            $e::CustomToolCall(v) => $seq.serialize_element(&CustomToolCallReplay::new(v)),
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
) -> Result<(), S::Error> {
    replay_shared_tool_arm!(
        OutputItem, item, seq,
        OutputItem::Reasoning(n) => seq.serialize_element(&ReasoningReplay::new(n)),
        OutputItem::Message(m) => seq.serialize_element(&OutputMessageReplay::new(m)),
        OutputItem::Compaction(c) => seq.serialize_element(&CompactionReplay::new(c)),
        OutputItem::FunctionCall(fc) => seq.serialize_element(&FunctionCallReplay(fc)),
        OutputItem::FunctionCallOutput(fco) => seq.serialize_element(&FunctionCallOutputReplay::new(fco)),
        OutputItem::McpCall(mc) => seq.serialize_element(&McpCallReplay::new(mc)),
        OutputItem::AdditionalTools(at) if at.role == AdditionalToolsOutputRole::Developer => {
            seq.serialize_element(&AdditionalToolsReplay::new(at))
        }
        // 下行允许其他角色，只有 developer 能作为 additional_tools 回传。
        OutputItem::AdditionalTools(_) => Ok(()),
        OutputItem::LocalShellCallOutput(_)
            | OutputItem::McpListTools(_)
            | OutputItem::McpApprovalRequest(_)
            | OutputItem::McpApprovalResponse(_)
            | OutputItem::Program(_) => seq.serialize_element(item),
        OutputItem::AgentMessage(_)
            | OutputItem::MultiAgentCall(_)
            | OutputItem::MultiAgentCallOutput(_)
            | OutputItem::Unknown => {
            // 仅下行观测项或无标签 Unknown 项不可回放进 `input`，按协议忽略。
            Ok(())
        }
    )
}

pub(super) fn serialize_backend_tool_call<S: SerializeSeq>(
    seq: &mut S,
    btc: &BackendToolCallItem,
) -> Result<(), S::Error> {
    match &btc.kind {
        BackendToolKind::WebSearch(v) => seq.serialize_element(&WebSearchReplay::new(v)),
        BackendToolKind::XSearch(v) => seq.serialize_element(&CustomToolCallReplay::new(v)),
        BackendToolKind::CodeInterpreter(v) => seq.serialize_element(&CodeInterpreterReplay(v)),
        BackendToolKind::Responses { call } => replay_shared_tool_arm!(
            ResponsesToolCall, call.as_ref(), seq,
            ResponsesToolCall::McpCall(mc) => seq.serialize_element(&McpCallReplay::new(mc)),
            ResponsesToolCall::LocalShellCallOutput(_)
                | ResponsesToolCall::McpListTools(_)
                | ResponsesToolCall::McpApprovalRequest(_)
                | ResponsesToolCall::McpApprovalResponse(_)
                | ResponsesToolCall::Program(_) => seq.serialize_element(call.as_ref()),
            ResponsesToolCall::MultiAgentCall(_) | ResponsesToolCall::MultiAgentCallOutput(_) => {
                // 多智能体内部调用项不可回放进 Responses `input`。
                Ok(())
            }
        ),
    }
}

#[derive(Serialize)]
struct SummaryTextItemReplay<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    text: &'a str,
}

struct SummaryTextSeqReplay<'a>(&'a [SummaryTextContent]);

impl Serialize for SummaryTextSeqReplay<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut seq = serializer.serialize_seq(Some(self.0.len()))?;
        for item in self.0 {
            // 官方 Schema 要求 `summary[].type` 恒为 `"summary_text"`，即使源字段为 `None` 也显式补齐固定字面量标签。
            seq.serialize_element(&SummaryTextItemReplay {
                kind: "summary_text",
                text: &item.text,
            })?;
        }
        seq.end()
    }
}

struct ReasoningTextSeqReplay<'a>(&'a [ReasoningTextContent]);

impl ReasoningTextSeqReplay<'_> {
    fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl Serialize for ReasoningTextSeqReplay<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut seq = serializer.serialize_seq(Some(self.0.len()))?;
        for item in self.0 {
            // 官方 Schema 要求 `content[].type` 恒为 `"reasoning_text"`。
            seq.serialize_element(&SummaryTextItemReplay {
                kind: "reasoning_text",
                text: &item.text,
            })?;
        }
        seq.end()
    }
}

struct FilteredAnnotationsReplay<'a>(&'a [Annotation]);

impl Serialize for FilteredAnnotationsReplay<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut seq = serializer.serialize_seq(None)?;
        for ann in self.0 {
            if !is_unknown_annotation(ann) {
                seq.serialize_element(ann)?;
            }
        }
        seq.end()
    }
}

#[derive(Serialize)]
struct FilteredOutputTextReplay<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    text: &'a str,
    annotations: FilteredAnnotationsReplay<'a>,
    logprobs: &'a [LogProb],
}

struct OutputMessageContentSeqReplay<'a>(&'a [OutputContent]);

impl Serialize for OutputMessageContentSeqReplay<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut seq = serializer.serialize_seq(None)?;
        for part in self.0 {
            match part {
                OutputContent::OutputText {
                    text,
                    annotations,
                    logprobs,
                } => {
                    if annotations.iter().any(is_unknown_annotation) {
                        // 过滤未来新增的未知标注类型，保留历史文本回放而不向线协议写入 `{"type":"unknown"}`。
                        seq.serialize_element(&FilteredOutputTextReplay {
                            kind: "output_text",
                            text: text.as_str(),
                            annotations: FilteredAnnotationsReplay(annotations),
                            logprobs: logprobs.as_slice(),
                        })?;
                    } else {
                        seq.serialize_element(part)?;
                    }
                }
                OutputContent::Refusal { .. } => {
                    seq.serialize_element(part)?;
                }
                OutputContent::SummaryText { .. }
                | OutputContent::ReasoningText { .. }
                | OutputContent::Unknown => {
                    // `ResponseOutputMessage.content` 仅允许 `output_text` 与 `refusal`，其余项按协议跳过。
                }
            }
        }
        seq.end()
    }
}

// 下行未知的可选调用者没有可回传的标签，保留调用本身。
fn replay_caller(caller: Option<&ItemCaller>) -> Option<&ItemCaller> {
    match caller {
        Some(ItemCaller::Direct | ItemCaller::Program { .. }) => caller,
        Some(ItemCaller::Unknown) | None => None,
    }
}

struct ValidatedShellEnv<'a>(&'a ShellEnvironment);

impl Serialize for ValidatedShellEnv<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        validate_shell_environment::<S::Error>(self.0)?;
        self.0.serialize(serializer)
    }
}

struct ValidatedPatchOp<'a>(&'a ApplyPatchOperation);

impl Serialize for ValidatedPatchOp<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        validate_patch_operation::<S::Error>(self.0)?;
        self.0.serialize(serializer)
    }
}

struct FunctionCallReplay<'a>(&'a FunctionCallItem);

#[derive(Serialize)]
struct FunctionCallReplayPayload<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    id: Option<&'a str>,
    call_id: &'a str,
    name: &'a str,
    arguments: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    status: Option<&'a ItemStatus>,
    #[serde(rename = "async", skip_serializing_if = "Option::is_none")]
    is_async: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    caller: Option<&'a ItemCaller>,
    #[serde(skip_serializing_if = "Option::is_none")]
    namespace: Option<&'a str>,
}

impl Serialize for FunctionCallReplay<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let call_id = self
            .0
            .call_id
            .as_deref()
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                S::Error::custom(
                    "OpenAI Responses replayed function_call requires non-empty call_id",
                )
            })?;
        let name = self
            .0
            .name
            .as_deref()
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                S::Error::custom("OpenAI Responses replayed function_call requires non-empty name")
            })?;
        let arguments = self.0.arguments.as_deref().ok_or_else(|| {
            S::Error::custom("OpenAI Responses replayed function_call requires arguments")
        })?;
        FunctionCallReplayPayload {
            kind: "function_call",
            id: self.0.id.as_deref(),
            call_id,
            name,
            arguments,
            status: self.0.status.as_ref(),
            is_async: self.0.is_async,
            caller: replay_caller(self.0.caller.as_ref()),
            namespace: self.0.namespace.as_deref(),
        }
        .serialize(serializer)
    }
}

// 工具的附加结果可能含新类型，逐项投影，避免一项未知导致其余结果丢失。
struct WebSearchResultsReplay<'a>(&'a [WebSearchResult]);

impl Serialize for WebSearchResultsReplay<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut seq = serializer.serialize_seq(None)?;
        for result in self.0 {
            match result {
                WebSearchResult::TextResult { .. } | WebSearchResult::ImageResult { .. } => {
                    seq.serialize_element(result)?
                }
                WebSearchResult::Unknown => continue,
            }
        }
        seq.end()
    }
}

struct CodeInterpreterOutputsReplay<'a>(&'a [CodeInterpreterOutput]);

impl Serialize for CodeInterpreterOutputsReplay<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut seq = serializer.serialize_seq(None)?;
        for output in self.0 {
            match output {
                CodeInterpreterOutput::Logs { .. } | CodeInterpreterOutput::Image { .. } => {
                    seq.serialize_element(output)?
                }
                CodeInterpreterOutput::Unknown => continue,
            }
        }
        seq.end()
    }
}

struct CodeInterpreterReplay<'a>(&'a CodeInterpreterToolCall);

#[derive(Serialize)]
struct CodeInterpreterReplayPayload<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    id: &'a str,
    container_id: &'a str,
    code: Option<&'a str>,
    outputs: Option<CodeInterpreterOutputsReplay<'a>>,
    status: &'a str,
}

impl Serialize for CodeInterpreterReplay<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let container_id = self
            .0
            .container_id
            .as_deref()
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                S::Error::custom(
                    "OpenAI Responses replayed code_interpreter_call requires non-empty container_id",
                )
            })?;
        CodeInterpreterReplayPayload {
            kind: "code_interpreter_call",
            id: &self.0.id,
            container_id,
            code: self.0.code.as_deref(),
            outputs: self.0.outputs.as_deref().map(CodeInterpreterOutputsReplay),
            status: status_or_completed!(self.0.status),
        }
        .serialize(serializer)
    }
}

struct ToolCallOutputReplay<'a>(Option<&'a ToolCallOutputContent>);

impl Serialize for ToolCallOutputReplay<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let parts = match self.0 {
            Some(ToolCallOutputContent::Text(text)) => return serializer.serialize_str(text),
            Some(ToolCallOutputContent::Items(parts)) => parts,
            None => {
                return Err(S::Error::custom(
                    "Responses function_call_output requires output",
                ));
            }
        };
        // 回放可忽略新版本的附加块。整个结果不可识别时不能伪造一次空输出。
        let mut seq = serializer.serialize_seq(None)?;
        let mut written = false;
        for part in parts {
            if *part == ToolOutputContentPart::Unknown {
                continue;
            }
            validate_tool_output_part::<S::Error>(part)?;
            seq.serialize_element(part)?;
            written = true;
        }
        if !written && !parts.is_empty() {
            return Err(S::Error::custom(
                "Responses tool output has no replayable content",
            ));
        }
        seq.end()
    }
}

struct ValidatedToolSliceReplay<'a>(&'a [ProtocolTool]);

impl Serialize for ValidatedToolSliceReplay<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut seq = serializer.serialize_seq(Some(self.0.len()))?;
        for tool in self.0 {
            validate_tool::<S::Error>(tool)?;
            seq.serialize_element(tool)?;
        }
        seq.end()
    }
}

struct ValidatedFileSearchResults<'a>(&'a [FileSearchResult]);

impl Serialize for ValidatedFileSearchResults<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut seq = serializer.serialize_seq(Some(self.0.len()))?;
        for result in self.0 {
            match result.attributes.as_ref() {
                Some(attrs) => {
                    for val in attrs.values() {
                        validate_file_search_attribute_value::<S::Error>(val)?;
                    }
                }
                None => {
                    // 无属性映射需要校验。
                }
            }
            seq.serialize_element(result)?;
        }
        seq.end()
    }
}

#[derive(Serialize)]
struct ComputerClickReplay<'a> {
    button: &'a MouseButton,
    x: i64,
    y: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    keys: Option<&'a [String]>,
}

#[derive(Serialize)]
struct ComputerDoubleClickReplay<'a> {
    keys: Option<&'a [String]>,
    x: i64,
    y: i64,
}

#[derive(Serialize)]
struct ComputerDragReplay<'a> {
    path: &'a [ComputerDragPoint],
    #[serde(skip_serializing_if = "Option::is_none")]
    keys: Option<&'a [String]>,
}

#[derive(Serialize)]
struct ComputerKeypressReplay<'a> {
    keys: &'a [String],
}

#[derive(Serialize)]
struct ComputerMoveReplay<'a> {
    x: i64,
    y: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    keys: Option<&'a [String]>,
}

#[derive(Serialize)]
struct ComputerScrollReplay<'a> {
    scroll_x: i64,
    scroll_y: i64,
    x: i64,
    y: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    keys: Option<&'a [String]>,
}

#[derive(Serialize)]
struct ComputerTypeReplay<'a> {
    text: &'a str,
}

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum ComputerActionReplay<'a> {
    Click(ComputerClickReplay<'a>),
    DoubleClick(ComputerDoubleClickReplay<'a>),
    Drag(ComputerDragReplay<'a>),
    Keypress(ComputerKeypressReplay<'a>),
    Move(ComputerMoveReplay<'a>),
    Screenshot,
    Scroll(ComputerScrollReplay<'a>),
    Type(ComputerTypeReplay<'a>),
    Wait,
}

impl<'a> ComputerActionReplay<'a> {
    fn from_action(action: &'a ComputerAction) -> Option<Self> {
        Some(match action {
            ComputerAction::Click { button, x, y, keys } => Self::Click(ComputerClickReplay {
                button,
                x: *x,
                y: *y,
                keys: keys.as_deref(),
            }),
            ComputerAction::DoubleClick { x, y, keys } => {
                Self::DoubleClick(ComputerDoubleClickReplay {
                    keys: keys.as_deref(),
                    x: *x,
                    y: *y,
                })
            }
            ComputerAction::Drag { path, keys } => Self::Drag(ComputerDragReplay {
                path,
                keys: keys.as_deref(),
            }),
            ComputerAction::Keypress { keys } => Self::Keypress(ComputerKeypressReplay { keys }),
            ComputerAction::Move { x, y, keys } => Self::Move(ComputerMoveReplay {
                x: *x,
                y: *y,
                keys: keys.as_deref(),
            }),
            ComputerAction::Screenshot => Self::Screenshot,
            ComputerAction::Scroll {
                scroll_x,
                scroll_y,
                x,
                y,
                keys,
            } => Self::Scroll(ComputerScrollReplay {
                scroll_x: *scroll_x,
                scroll_y: *scroll_y,
                x: *x,
                y: *y,
                keys: keys.as_deref(),
            }),
            ComputerAction::Type { text } => Self::Type(ComputerTypeReplay { text }),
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
            validate_shell_outcome::<S::Error>(&c.outcome)?;
            seq.serialize_element(&ShellOutputChunkReplay {
                outcome: &c.outcome,
                stderr: &c.stderr,
                stdout: &c.stdout,
            })?;
        }
        seq.end()
    }
}

fn assistant_role_wire(role: Option<&AssistantRole>) -> &'static str {
    match role {
        // Responses `ResponseOutputMessage.role` 固定为 `"assistant"`。
        Some(AssistantRole::Assistant | AssistantRole::Unknown(_)) | None => "assistant",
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
    id: &'a str = &v.id,
    summary: SummaryTextSeqReplay<'a> = SummaryTextSeqReplay(&v.summary),
    #[serde(skip_serializing_if = "ReasoningTextSeqReplay::is_empty")]
    content: ReasoningTextSeqReplay<'a> = ReasoningTextSeqReplay(&v.content)
    ; opt encrypted_content: Option<&'a str> = v.encrypted_content.as_deref(),
    status: Option<&'a ItemStatus> = v.status.as_ref()
});
replay_view!(OutputMessageReplay(v: OutputMessageItem, kind: &'static str = "message") {
    id: &'a str = &v.id,
    role: &'static str = assistant_role_wire(v.role.as_ref()),
    status: &'a str = status_or_completed!(v.status),
    content: OutputMessageContentSeqReplay<'a> = OutputMessageContentSeqReplay(&v.content)
    ; opt phase: Option<&'static str> = responses_wire_phase(v.phase.as_ref())
});
replay_view!(CompactionReplay(v: CompactionOutputItem, kind: &'static str = "compaction") {
    #[serde(skip_serializing_if = "Option::is_none")] id: Option<&'a str> = v.id.as_deref(),
    encrypted_content: &'a str = &v.encrypted_content
});
replay_view!(FunctionCallOutputReplay(v: FunctionCallOutputItem, kind: &'static str = "function_call_output") {
    #[serde(skip_serializing_if = "Option::is_none")] id: Option<&'a str> = v.id.as_deref(),
    #[serde(skip_serializing_if = "Option::is_none")] call_id: Option<&'a str> = v.call_id.as_deref(),
    output: ToolCallOutputReplay<'a> = ToolCallOutputReplay(v.output.as_ref())
    ; opt status: Option<&'a str> = v.status.as_ref().map(ItemStatus::as_str),
    caller: Option<&'a ItemCaller> = replay_caller(v.caller.as_ref()),
    name: Option<&'a str> = v.name.as_deref(),
    namespace: Option<&'a str> = v.namespace.as_deref()
});
replay_view!(AdditionalToolsReplay(v: AdditionalToolsItem, kind: &'static str = "additional_tools") {
    id: &'a str = &v.id,
    role: &'a str = v.role.as_str(),
    tools: ValidatedToolSliceReplay<'a> = ValidatedToolSliceReplay(&v.tools)
});
replay_view!(McpCallReplay(v: McpToolCall, kind: &'static str = "mcp_call") {
    id: &'a str = &v.id,
    arguments: &'a str = &v.arguments,
    name: &'a str = &v.name,
    server_label: &'a str = &v.server_label
    ; opt approval_request_id: Option<&'a str> = v.approval_request_id.as_deref(),
    // 旧响应中的字符串错误无法作为结构化错误回传，失败状态仍须保留。
    error: Option<&'a McpToolCallError> = match v.error.as_ref() {
        Some(McpCallError::Structured(McpToolCallError::Unknown) | McpCallError::Message(_)) | None => None,
        Some(McpCallError::Structured(error)) => Some(error),
    },
    output: Option<&'a str> = v.output.as_deref(),
    status: Option<&'a McpCallStatus> = v.status.as_ref()
});
replay_view!(CustomToolCallReplay(v: CustomToolCall, kind: &'static str = "custom_tool_call") {
    call_id: &'a str = &v.call_id,
    input: &'a str = &v.input,
    name: &'a str = &v.name
    ; opt id: Option<&'a str> = v.id.as_deref(),
    #[serde(rename = "async")] is_async: Option<bool> = v.is_async,
    caller: Option<&'a ItemCaller> = replay_caller(v.caller.as_ref()),
    namespace: Option<&'a str> = v.namespace.as_deref()
});
replay_view!(WebSearchReplay(v: WebSearchToolCall, kind: &'static str = "web_search_call") {
    id: &'a str = &v.id,
    status: &'a str = status_or_completed!(v.status)
    ; opt action: Option<&'a WebSearchAction> = match v.action.as_ref() {
        Some(WebSearchAction::Unknown) | None => None,
        Some(WebSearchAction::Search { .. } | WebSearchAction::OpenPage { .. } | WebSearchAction::FindInPage { .. }) => v.action.as_ref(),
    },
    results: Option<WebSearchResultsReplay<'a>> = v.results.as_deref().map(WebSearchResultsReplay)
});
replay_view!(FileSearchReplay(v: FileSearchToolCall, kind: &'static str = "file_search_call") {
    id: &'a str = &v.id,
    queries: &'a [String] = &v.queries,
    status: &'a str = status_or_completed!(v.status)
    ; opt results: Option<ValidatedFileSearchResults<'a>> = v.results.as_deref().map(ValidatedFileSearchResults)
});
replay_view!(ComputerCallReplay(v: ComputerToolCall, kind: &'static str = "computer_call") {
    id: &'a str = &v.id,
    call_id: &'a str = &v.call_id,
    pending_safety_checks: &'a [ComputerSafetyCheck] = &v.pending_safety_checks,
    status: &'a str = status_or_completed!(v.status)
    ; opt action: Option<CheckedComputerActionReplay<'a>> = v.action.as_ref().map(CheckedComputerActionReplay),
    actions: Option<ComputerActionSeqReplay<'a>> = v.actions.as_deref().map(ComputerActionSeqReplay)
});
replay_view!(ComputerScreenshotReplay(v: ComputerScreenshot, kind: &'static str = "computer_screenshot") {
    ; opt file_id: Option<&'a str> = v.file_id.as_deref(),
    image_url: Option<&'a str> = v.image_url.as_deref()
});
replay_view!(ComputerCallOutputReplay(v: ComputerToolCallOutput, kind: &'static str = "computer_call_output") {
    id: &'a str = &v.id,
    call_id: &'a str = &v.call_id,
    output: ComputerScreenshotReplay<'a> = ComputerScreenshotReplay::new(&v.output)
    ; opt status: Option<&'a str> = v.status.as_ref().map(|s| s.as_str()),
    acknowledged_safety_checks: Option<&'a [ComputerSafetyCheck]> = v.acknowledged_safety_checks.as_deref()
});
replay_view!(ImageGenerationReplay(v: ImageGenerationToolCall, kind: &'static str = "image_generation_call") {
    id: &'a str = &v.id,
    result: Option<&'a str> = v.result.as_deref(),
    status: &'a str = status_or_completed!(v.status)
    ; opt action: Option<&'a ImageGenerationAction> = v.action.as_ref(),
    background: Option<&'a ImageGenerationBackground> = v.background.as_ref(),
    error: Option<&'a ImageGenerationError> = v.error.as_deref(),
    output_format: Option<&'a ImageOutputFormat> = v.output_format.as_ref(),
    quality: Option<&'a ImageQuality> = v.quality.as_ref(),
    revised_prompt: Option<&'a str> = v.revised_prompt.as_deref(),
    size: Option<&'a ImageSize> = v.size.as_ref(),
    svg_usage: Option<&'a ImageGenerationSvgUsage> = v.svg_usage.as_deref()
});
replay_view!(LocalShellActionReplay(v: LocalShellAction, kind: &'static str = "exec") {
    command: &'a [String] = &v.command,
    env: &'a BTreeMap<String, String> = &v.env
    ; opt timeout_ms: Option<u64> = v.timeout_ms,
    user: Option<&'a str> = v.user.as_deref(),
    working_directory: Option<&'a str> = v.working_directory.as_deref()
});
replay_view!(LocalShellCallReplay(v: LocalShellToolCall, kind: &'static str = "local_shell_call") {
    id: &'a str = &v.id,
    call_id: &'a str = &v.call_id,
    action: LocalShellActionReplay<'a> = LocalShellActionReplay::new(&v.action),
    status: &'a str = status_or_completed!(v.status)
});
replay_view!(ShellCallReplay(v: ShellToolCall, kind: &'static str = "shell_call") {
    id: &'a str = &v.id,
    call_id: &'a str = &v.call_id,
    action: &'a ShellAction = &v.action
    ; opt environment: Option<ValidatedShellEnv<'a>> = v.environment.as_ref().map(ValidatedShellEnv),
    status: Option<&'a str> = v.status.as_ref().map(ItemStatus::as_str),
    caller: Option<&'a ItemCaller> = replay_caller(v.caller.as_ref())
});
replay_view!(ShellCallOutputReplay(v: ShellToolCallOutput, kind: &'static str = "shell_call_output") {
    id: &'a str = &v.id,
    call_id: &'a str = &v.call_id,
    output: ShellOutputSeqReplay<'a> = ShellOutputSeqReplay(&v.output)
    ; opt max_output_length: Option<u64> = v.max_output_length,
    status: Option<&'a str> = v.status.as_ref().map(ItemStatus::as_str),
    caller: Option<&'a ItemCaller> = replay_caller(v.caller.as_ref())
});
replay_view!(ApplyPatchCallReplay(v: ApplyPatchToolCall, kind: &'static str = "apply_patch_call") {
    id: &'a str = &v.id,
    call_id: &'a str = &v.call_id,
    operation: ValidatedPatchOp<'a> = ValidatedPatchOp(&v.operation),
    status: &'a str = status_or_completed!(v.status)
    ; opt caller: Option<&'a ItemCaller> = replay_caller(v.caller.as_ref())
});
replay_view!(ApplyPatchCallOutputReplay(v: ApplyPatchToolCallOutput, kind: &'static str = "apply_patch_call_output") {
    id: &'a str = &v.id,
    call_id: &'a str = &v.call_id,
    status: &'a str = status_or_completed!(v.status)
    ; opt output: Option<&'a str> = v.output.as_deref(),
    caller: Option<&'a ItemCaller> = replay_caller(v.caller.as_ref())
});
replay_view!(CustomToolCallOutputReplay(v: CustomToolCallOutput, kind: &'static str = "custom_tool_call_output") {
    #[serde(skip_serializing_if = "Option::is_none")] id: Option<&'a str> = v.id.as_deref(),
    call_id: &'a str = &v.call_id,
    output: ToolCallOutputReplay<'a> = ToolCallOutputReplay(Some(&v.output))
    ; opt caller: Option<&'a ItemCaller> = replay_caller(v.caller.as_ref())
});
replay_view!(ProgramOutputReplay(v: ProgramOutput, kind: &'static str = "program_output") {
    id: &'a str = &v.id,
    call_id: &'a str = &v.call_id,
    result: &'a str = &v.result,
    status: &'a str = status_or_completed!(v.status)
});
replay_view!(ToolSearchCallReplay(v: ToolSearchCall, kind: &'static str = "tool_search_call") {
    id: &'a str = &v.id,
    arguments: &'a Value = &v.arguments,
    execution: &'a ToolSearchExecution = &v.execution
    ; opt call_id: Option<&'a str> = v.call_id.as_deref(),
    status: Option<&'a str> = v.status.as_ref().map(ItemStatus::as_str)
});
replay_view!(ToolSearchOutputReplay(v: ToolSearchOutput, kind: &'static str = "tool_search_output") {
    id: &'a str = &v.id,
    execution: &'a ToolSearchExecution = &v.execution,
    tools: ValidatedToolSliceReplay<'a> = ValidatedToolSliceReplay(&v.tools)
    ; opt call_id: Option<&'a str> = v.call_id.as_deref(),
    status: Option<&'a str> = v.status.as_ref().map(ItemStatus::as_str)
});
