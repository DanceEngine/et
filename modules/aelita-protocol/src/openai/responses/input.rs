use std::collections::BTreeMap;

use serde::{
    Deserialize, Deserializer, Serialize, Serializer,
    de::Error as DeError,
    ser::Error as SerError,
};
use serde_json::{Map, Value, from_value};

use crate::macros::{define_open_string_enum, wire_structs, wire_tagged_enum, write_non_empty};

use super::items::{
    Annotation, ApplyPatchCallOutputStatus, ApplyPatchCallStatus, ApplyPatchOperation,
    AssistantPhase, AssistantRole, CodeInterpreterCallStatus, CodeInterpreterOutput,
    ComputerAction, ComputerSafetyCheck, ComputerScreenshot, FileInputDetail,
    FileSearchCallStatus, FileSearchResult, ImageDetail, ImageGenerationCallStatus,
    ImageGenerationError, ImageGenerationSvgUsage, ItemCaller, ItemStatus, LogProb,
    McpCallStatus, McpToolCallError, McpToolInfo, ProgramOutputStatus, PromptCacheBreakpoint,
    ReasoningTextContent, ShellAction, ShellOutcome, SummaryTextContent, ToolCallOutputContent,
    ToolSearchExecution, WebSearchAction, WebSearchCallStatus, WebSearchResult,
};
use super::tools::{
    ImageGenerationAction, ImageGenerationBackground, ImageOutputFormat, ImageQuality, ImageSize,
    LocalSkill, Tool,
};
use super::types::ReasoningEffort;

define_open_string_enum! {
    pub enum MessageItemType {
        Message => "message",
    }

    pub enum ItemReferenceType {
        ItemReference => "item_reference",
    }

    pub enum EasyInputMessageRole {
        User => "user",
        Assistant => "assistant",
        System => "system",
        Developer => "developer",
    }

    pub enum InputMessageRole {
        User => "user",
        System => "system",
        Developer => "developer",
    }

    pub enum AdditionalToolsInputRole {
        Developer => "developer",
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum EasyInputMessageContent {
    Text(String),
    Parts(Vec<ResponseInputContent>),
}

wire_tagged_enum! {
    #[serde(tag = "type", rename_all = "snake_case")]
    #[allow(clippy::enum_variant_names)]
    pub enum ResponseInputContent {
        InputText {
            text: String,
            ? prompt_cache_breakpoint: PromptCacheBreakpoint,
        },
        InputImage {
            ? detail: ImageDetail,
            ? file_id: String,
            ? image_url: String,
            ? prompt_cache_breakpoint: PromptCacheBreakpoint,
        },
        InputFile {
            ? detail: FileInputDetail,
            ? file_data: String,
            ? file_id: String,
            ? file_url: String,
            ? filename: String,
            ? prompt_cache_breakpoint: PromptCacheBreakpoint,
        },
    }

    #[serde(tag = "type", rename_all = "snake_case")]
    pub enum InputShellEnvironment {
        Local {
            ? skills: Vec<LocalSkill>,
        },
        ContainerReference {
            container_id: String,
        },
    }

    #[serde(tag = "type", rename_all = "snake_case")]
    pub enum ConfigurationUpdateTextFormat {
        Text,
        JsonSchema {
            name: String,
            schema: BTreeMap<String, Value>,
            ? description: String,
            ? strict: bool,
        },
    }
}

wire_tagged_enum! {
    @no_eq
    #[serde(tag = "type", rename_all = "snake_case")]
    pub enum ResponseOutputMessageContent {
        OutputText {
            text: String,
            #[serde(default)]
            annotations: Vec<Annotation>,
            #[serde(default)]
            logprobs: Vec<LogProb>,
        },
        Refusal {
            refusal: String,
        },
    }
}

wire_structs! {
    pub struct EasyInputMessage {
        content: EasyInputMessageContent,
        role: EasyInputMessageRole,
        ? phase: AssistantPhase,
        ? #[serde(rename = "type")] ty: MessageItemType,
    }

    pub struct InputMessage {
        content: Vec<ResponseInputContent>,
        role: InputMessageRole,
        ? status: ItemStatus,
        ? #[serde(rename = "type")] ty: MessageItemType,
    }

    pub struct InputComputerCall {
        id: String,
        call_id: String,
        pending_safety_checks: Vec<ComputerSafetyCheck>,
        status: ItemStatus,
        ? action: ComputerAction,
        ? actions: Vec<ComputerAction>,
    }

    pub struct InputComputerCallOutput {
        call_id: String,
        output: ComputerScreenshot,
        ? id: String,
        ? acknowledged_safety_checks: Vec<ComputerSafetyCheck>,
        ? status: ItemStatus,
    }

    pub struct InputWebSearchCall {
        id: String,
        status: WebSearchCallStatus,
        ? action: WebSearchAction,
        ? results: Vec<WebSearchResult>,
    }

    pub struct InputFunctionCall {
        arguments: String,
        call_id: String,
        name: String,
        ? id: String,
        ? #[serde(rename = "async")] is_async: bool,
        ? caller: ItemCaller,
        ? namespace: String,
        ? status: ItemStatus,
    }

    pub struct InputFunctionCallOutput {
        output: ToolCallOutputContent,
        ? id: String,
        ? call_id: String,
        ? caller: ItemCaller,
        ? name: String,
        ? namespace: String,
        ? status: ItemStatus,
    }

    pub struct InputToolSearchCall {
        arguments: Value,
        ? id: String,
        ? call_id: String,
        ? execution: ToolSearchExecution,
        ? status: ItemStatus,
    }

    #[derive(Default)]
    pub struct ConfigurationUpdateReasoning {
        ? effort: ReasoningEffort,
    }

    pub struct ConfigurationUpdateText {
        format: ConfigurationUpdateTextFormat,
    }

    #[derive(Default)]
    pub struct ConfigurationUpdateItem {
        ? id: String,
        ? reasoning: ConfigurationUpdateReasoning,
        ? text: ConfigurationUpdateText,
    }

    #[derive(Default)]
    pub struct InputReasoningItem {
        id: String,
        summary: Vec<SummaryTextContent>,
        ? content: Vec<ReasoningTextContent>,
        ? encrypted_content: String,
        ? status: ItemStatus,
    }

    pub struct InputCompactionItem {
        encrypted_content: String,
        ? id: String,
    }

    pub struct InputImageGenerationCall {
        id: String,
        #[serde(default)]
        result: Option<String>,
        status: ImageGenerationCallStatus,
        ? action: ImageGenerationAction,
        ? background: ImageGenerationBackground,
        ? error: Box<ImageGenerationError>,
        ? output_format: ImageOutputFormat,
        ? quality: ImageQuality,
        ? revised_prompt: String,
        ? size: ImageSize,
        ? svg_usage: Box<ImageGenerationSvgUsage>,
    }

    pub struct InputCodeInterpreterCall {
        id: String,
        #[serde(default)]
        code: Option<String>,
        container_id: String,
        #[serde(default)]
        outputs: Option<Vec<CodeInterpreterOutput>>,
        status: CodeInterpreterCallStatus,
    }

    pub struct InputShellCall {
        action: ShellAction,
        call_id: String,
        ? id: String,
        ? caller: ItemCaller,
        ? environment: InputShellEnvironment,
        ? status: ItemStatus,
    }

    pub struct InputShellOutputChunk {
        outcome: ShellOutcome,
        stderr: String,
        stdout: String,
    }

    pub struct InputShellCallOutput {
        call_id: String,
        output: Vec<InputShellOutputChunk>,
        ? id: String,
        ? caller: ItemCaller,
        ? max_output_length: u64,
        ? status: ItemStatus,
    }

    pub struct InputApplyPatchCall {
        call_id: String,
        operation: ApplyPatchOperation,
        status: ApplyPatchCallStatus,
        ? id: String,
        ? caller: ItemCaller,
    }

    pub struct InputApplyPatchCallOutput {
        call_id: String,
        status: ApplyPatchCallOutputStatus,
        ? id: String,
        ? caller: ItemCaller,
        ? output: String,
    }

    pub struct InputMcpListTools {
        id: String,
        server_label: String,
        tools: Vec<McpToolInfo>,
        ? error: String,
    }

    pub struct InputMcpApprovalRequest {
        id: String,
        arguments: String,
        name: String,
        server_label: String,
    }

    pub struct InputMcpApprovalResponse {
        approval_request_id: String,
        approve: bool,
        ? id: String,
        ? reason: String,
    }

    pub struct InputMcpCall {
        id: String,
        arguments: String,
        name: String,
        server_label: String,
        ? approval_request_id: String,
        ? error: McpToolCallError,
        ? output: String,
        ? status: McpCallStatus,
    }

    pub struct InputCustomToolCallOutput {
        call_id: String,
        output: ToolCallOutputContent,
        ? id: String,
        ? caller: ItemCaller,
    }

    pub struct InputCustomToolCall {
        call_id: String,
        input: String,
        name: String,
        ? id: String,
        ? #[serde(rename = "async")] is_async: bool,
        ? caller: ItemCaller,
        ? namespace: String,
    }

    #[derive(Default)]
    pub struct InputCompactionTrigger {
        ? id: String,
    }

    pub struct InputItemReference {
        id: String,
        ? #[serde(rename = "type")] ty: ItemReferenceType,
    }

    pub struct InputProgramCall {
        id: String,
        call_id: String,
        code: String,
        fingerprint: String,
    }

    pub struct InputProgramOutput {
        id: String,
        call_id: String,
        result: String,
        status: ProgramOutputStatus,
    }
}

wire_structs! {
    @no_eq
    pub struct ResponseOutputMessage {
        id: String,
        content: Vec<ResponseOutputMessageContent>,
        role: AssistantRole,
        status: ItemStatus,
        ? phase: AssistantPhase,
    }

    pub struct InputFileSearchCall {
        id: String,
        queries: Vec<String>,
        status: FileSearchCallStatus,
        ? results: Vec<FileSearchResult>,
    }

    pub struct InputToolSearchOutput {
        tools: Vec<Tool>,
        ? id: String,
        ? call_id: String,
        ? execution: ToolSearchExecution,
        ? status: ItemStatus,
    }

    pub struct InputAdditionalTools {
        role: AdditionalToolsInputRole,
        tools: Vec<Tool>,
        ? id: String,
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum InputItem {
    EasyInputMessage(EasyInputMessage),
    Message(InputMessage),
    OutputMessage(ResponseOutputMessage),
    FileSearchCall(InputFileSearchCall),
    ComputerCall(InputComputerCall),
    ComputerCallOutput(InputComputerCallOutput),
    WebSearchCall(InputWebSearchCall),
    FunctionCall(InputFunctionCall),
    FunctionCallOutput(InputFunctionCallOutput),
    ToolSearchCall(InputToolSearchCall),
    ToolSearchOutput(InputToolSearchOutput),
    AdditionalTools(InputAdditionalTools),
    ConfigurationUpdate(ConfigurationUpdateItem),
    Reasoning(InputReasoningItem),
    Compaction(InputCompactionItem),
    ImageGenerationCall(Box<InputImageGenerationCall>),
    CodeInterpreterCall(InputCodeInterpreterCall),
    ShellCall(InputShellCall),
    ShellCallOutput(InputShellCallOutput),
    ApplyPatchCall(InputApplyPatchCall),
    ApplyPatchCallOutput(InputApplyPatchCallOutput),
    McpListTools(InputMcpListTools),
    McpApprovalRequest(InputMcpApprovalRequest),
    McpApprovalResponse(InputMcpApprovalResponse),
    McpCall(InputMcpCall),
    CustomToolCallOutput(InputCustomToolCallOutput),
    CustomToolCall(InputCustomToolCall),
    CompactionTrigger(InputCompactionTrigger),
    ItemReference(InputItemReference),
    Program(InputProgramCall),
    ProgramOutput(InputProgramOutput),
    Unknown,
}

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum TaggedInputItemRef<'a> {
    Message(&'a ResponseOutputMessage),
    FileSearchCall(&'a InputFileSearchCall),
    ComputerCall(&'a InputComputerCall),
    ComputerCallOutput(&'a InputComputerCallOutput),
    WebSearchCall(&'a InputWebSearchCall),
    FunctionCall(&'a InputFunctionCall),
    FunctionCallOutput(&'a InputFunctionCallOutput),
    ToolSearchCall(&'a InputToolSearchCall),
    ToolSearchOutput(&'a InputToolSearchOutput),
    AdditionalTools(&'a InputAdditionalTools),
    ConfigurationUpdate(&'a ConfigurationUpdateItem),
    Reasoning(&'a InputReasoningItem),
    Compaction(&'a InputCompactionItem),
    ImageGenerationCall(&'a InputImageGenerationCall),
    CodeInterpreterCall(&'a InputCodeInterpreterCall),
    ShellCall(&'a InputShellCall),
    ShellCallOutput(&'a InputShellCallOutput),
    ApplyPatchCall(&'a InputApplyPatchCall),
    ApplyPatchCallOutput(&'a InputApplyPatchCallOutput),
    McpListTools(&'a InputMcpListTools),
    McpApprovalRequest(&'a InputMcpApprovalRequest),
    McpApprovalResponse(&'a InputMcpApprovalResponse),
    McpCall(&'a InputMcpCall),
    CustomToolCallOutput(&'a InputCustomToolCallOutput),
    CustomToolCall(&'a InputCustomToolCall),
    CompactionTrigger(&'a InputCompactionTrigger),
    Program(&'a InputProgramCall),
    ProgramOutput(&'a InputProgramOutput),
}

impl Serialize for InputItem {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let tagged = match self {
            Self::EasyInputMessage(v) => return v.serialize(serializer),
            Self::Message(v) => return v.serialize(serializer),
            Self::ItemReference(v) => return v.serialize(serializer),
            Self::OutputMessage(v) => TaggedInputItemRef::Message(v),
            Self::FileSearchCall(v) => TaggedInputItemRef::FileSearchCall(v),
            Self::ComputerCall(v) => TaggedInputItemRef::ComputerCall(v),
            Self::ComputerCallOutput(v) => TaggedInputItemRef::ComputerCallOutput(v),
            Self::WebSearchCall(v) => TaggedInputItemRef::WebSearchCall(v),
            Self::FunctionCall(v) => TaggedInputItemRef::FunctionCall(v),
            Self::FunctionCallOutput(v) => TaggedInputItemRef::FunctionCallOutput(v),
            Self::ToolSearchCall(v) => TaggedInputItemRef::ToolSearchCall(v),
            Self::ToolSearchOutput(v) => TaggedInputItemRef::ToolSearchOutput(v),
            Self::AdditionalTools(v) => TaggedInputItemRef::AdditionalTools(v),
            Self::ConfigurationUpdate(v) => TaggedInputItemRef::ConfigurationUpdate(v),
            Self::Reasoning(v) => TaggedInputItemRef::Reasoning(v),
            Self::Compaction(v) => TaggedInputItemRef::Compaction(v),
            Self::ImageGenerationCall(v) => TaggedInputItemRef::ImageGenerationCall(v),
            Self::CodeInterpreterCall(v) => TaggedInputItemRef::CodeInterpreterCall(v),
            Self::ShellCall(v) => TaggedInputItemRef::ShellCall(v),
            Self::ShellCallOutput(v) => TaggedInputItemRef::ShellCallOutput(v),
            Self::ApplyPatchCall(v) => TaggedInputItemRef::ApplyPatchCall(v),
            Self::ApplyPatchCallOutput(v) => TaggedInputItemRef::ApplyPatchCallOutput(v),
            Self::McpListTools(v) => TaggedInputItemRef::McpListTools(v),
            Self::McpApprovalRequest(v) => TaggedInputItemRef::McpApprovalRequest(v),
            Self::McpApprovalResponse(v) => TaggedInputItemRef::McpApprovalResponse(v),
            Self::McpCall(v) => TaggedInputItemRef::McpCall(v),
            Self::CustomToolCallOutput(v) => TaggedInputItemRef::CustomToolCallOutput(v),
            Self::CustomToolCall(v) => TaggedInputItemRef::CustomToolCall(v),
            Self::CompactionTrigger(v) => TaggedInputItemRef::CompactionTrigger(v),
            Self::Program(v) => TaggedInputItemRef::Program(v),
            Self::ProgramOutput(v) => TaggedInputItemRef::ProgramOutput(v),
            Self::Unknown => {
                return Err(S::Error::custom(
                    "cannot serialize unknown OpenAI Responses input item",
                ));
            }
        };
        tagged.serialize(serializer)
    }
}

fn decode_map<T: for<'de> Deserialize<'de>, E: DeError>(map: Map<String, Value>) -> Result<T, E> {
    from_value(Value::Object(map)).map_err(E::custom)
}

fn decode_message_item<E: DeError>(map: Map<String, Value>) -> Result<InputItem, E> {
    if map.get("id").is_some_and(|v| !v.is_null()) {
        decode_map(map).map(InputItem::OutputMessage)
    } else if map.get("status").is_some_and(|v| !v.is_null()) {
        decode_map(map).map(InputItem::Message)
    } else {
        decode_map(map).map(InputItem::EasyInputMessage)
    }
}

impl<'de> Deserialize<'de> for InputItem {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let map = Map::<String, Value>::deserialize(deserializer)?;
        let Some(raw_type) = map.get("type") else {
            return if map.contains_key("role") {
                decode_message_item(map)
            } else if map.contains_key("id") {
                decode_map(map).map(Self::ItemReference)
            } else {
                Err(D::Error::custom(
                    "OpenAI Responses input item must contain `type`, `role`, or `id`",
                ))
            };
        };
        if raw_type.is_null() {
            return if map.contains_key("role") {
                decode_message_item(map)
            } else if map.contains_key("id") {
                decode_map(map).map(Self::ItemReference)
            } else {
                Err(D::Error::custom(
                    "OpenAI Responses input item with null `type` must contain `role` or `id`",
                ))
            };
        }
        let Some(tag) = raw_type.as_str() else {
            return Err(D::Error::custom(
                "OpenAI Responses input item `type` must be a string",
            ));
        };
        match tag {
            "message" => decode_message_item(map),
            "file_search_call" => decode_map(map).map(Self::FileSearchCall),
            "computer_call" => decode_map(map).map(Self::ComputerCall),
            "computer_call_output" => decode_map(map).map(Self::ComputerCallOutput),
            "web_search_call" => decode_map(map).map(Self::WebSearchCall),
            "function_call" => decode_map(map).map(Self::FunctionCall),
            "function_call_output" => decode_map(map).map(Self::FunctionCallOutput),
            "tool_search_call" => decode_map(map).map(Self::ToolSearchCall),
            "tool_search_output" => decode_map(map).map(Self::ToolSearchOutput),
            "additional_tools" => decode_map(map).map(Self::AdditionalTools),
            "configuration_update" => decode_map(map).map(Self::ConfigurationUpdate),
            "reasoning" => decode_map(map).map(Self::Reasoning),
            "compaction" => decode_map(map).map(Self::Compaction),
            "image_generation_call" => decode_map(map).map(Box::new).map(Self::ImageGenerationCall),
            "code_interpreter_call" => decode_map(map).map(Self::CodeInterpreterCall),
            "shell_call" => decode_map(map).map(Self::ShellCall),
            "shell_call_output" => decode_map(map).map(Self::ShellCallOutput),
            "apply_patch_call" => decode_map(map).map(Self::ApplyPatchCall),
            "apply_patch_call_output" => decode_map(map).map(Self::ApplyPatchCallOutput),
            "mcp_list_tools" => decode_map(map).map(Self::McpListTools),
            "mcp_approval_request" => decode_map(map).map(Self::McpApprovalRequest),
            "mcp_approval_response" => decode_map(map).map(Self::McpApprovalResponse),
            "mcp_call" => decode_map(map).map(Self::McpCall),
            "custom_tool_call_output" => decode_map(map).map(Self::CustomToolCallOutput),
            "custom_tool_call" => decode_map(map).map(Self::CustomToolCall),
            "compaction_trigger" => decode_map(map).map(Self::CompactionTrigger),
            "item_reference" => decode_map(map).map(Self::ItemReference),
            "program" => decode_map(map).map(Self::Program),
            "program_output" => decode_map(map).map(Self::ProgramOutput),
            _ => Ok(Self::Unknown),
        }
    }
}

impl InputReasoningItem {
    #[must_use]
    pub fn synthesized(text: impl Into<String>) -> Self {
        Self {
            summary: vec![SummaryTextContent::new(text)],
            ..Self::default()
        }
    }

    pub fn write_plain_text(&self, output: &mut String) {
        write_non_empty(
            output,
            self.summary
                .iter()
                .map(|part| part.text.as_str())
                .chain(self.content.iter().flatten().map(|part| part.text.as_str())),
        );
    }

    #[must_use]
    pub fn plain_text(&self) -> String {
        let mut output = String::new();
        self.write_plain_text(&mut output);
        output
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.summary.iter().all(|part| part.text.is_empty())
            && self
                .content
                .iter()
                .flatten()
                .all(|part| part.text.is_empty())
            && self.encrypted_content.is_none()
    }

    #[must_use]
    pub fn for_input_replay(&self) -> Self {
        let mut cloned = self.clone();
        cloned.status = None;
        cloned
    }
}
