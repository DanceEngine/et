//! `OpenAI` Responses `input` 序列、前置校验、消息与多模态内容块零拷贝视图。

use aelita_protocol::anthropic::types::content::ContentBlock as MessagesContentBlock;
use aelita_protocol::openai::responses::input::InputItem;
use aelita_protocol::openai::responses::items::{AssistantPhase, OutputItem};
use aelita_protocol::openai::responses::request::ResponseInput;
use aelita_types::basic_types::{
    ContentBlock, File, Image, ImageDetail, ImageSource, ToolExecOutput,
};
use aelita_types::context::{AssistantItem, CompactionPayload, ConversationItem, ReasoningItem};
use aelita_types::id::{EndpointUrl, FileId, MediaUrl, ResponseId};
use aelita_types::prompt::PromptContent;
use aelita_types::protocol::ApiProtocol;
use serde::{
    Serialize, Serializer,
    ser::{Error as SerializeError, SerializeSeq},
};

use crate::common::{
    Base64DataUrlView, CompactionResolution, JsonMapArgumentsView, ToolArgumentsView, join_text,
    native_compaction_matches_endpoint, non_blank, resolve_compaction,
};

use super::replay::{
    ReasoningReplay, responses_wire_phase, serialize_backend_tool_call,
    serialize_responses_output_item,
};

pub(super) struct ResponsesContextScan {
    pub(super) has_reasoning: bool,
    pub(super) system_range: Option<(usize, usize)>,
}

const fn is_reasoning_output_item(item: &OutputItem) -> bool {
    match item {
        OutputItem::Reasoning(_) => true,
        OutputItem::Compaction(_)
        | OutputItem::Message(_)
        | OutputItem::FunctionCall(_)
        | OutputItem::FunctionCallOutput(_)
        | OutputItem::WebSearchCall(_)
        | OutputItem::FileSearchCall(_)
        | OutputItem::ComputerCall(_)
        | OutputItem::ComputerCallOutput(_)
        | OutputItem::CodeInterpreterCall(_)
        | OutputItem::ImageGenerationCall(_)
        | OutputItem::LocalShellCall(_)
        | OutputItem::LocalShellCallOutput(_)
        | OutputItem::ShellCall(_)
        | OutputItem::ShellCallOutput(_)
        | OutputItem::ApplyPatchCall(_)
        | OutputItem::ApplyPatchCallOutput(_)
        | OutputItem::McpCall(_)
        | OutputItem::McpListTools(_)
        | OutputItem::McpApprovalRequest(_)
        | OutputItem::McpApprovalResponse(_)
        | OutputItem::CustomToolCall(_)
        | OutputItem::CustomToolCallOutput(_)
        | OutputItem::Program(_)
        | OutputItem::ProgramOutput(_)
        | OutputItem::ToolSearchCall(_)
        | OutputItem::ToolSearchOutput(_)
        | OutputItem::AdditionalTools(_)
        | OutputItem::AgentMessage(_)
        | OutputItem::MultiAgentCall(_)
        | OutputItem::MultiAgentCallOutput(_)
        | OutputItem::Unknown => false,
    }
}

fn validate_file_detail<E: SerializeError>(file: &File) -> Result<(), E> {
    if !responses_file_is_sendable(file) {
        return Ok(());
    }
    match file.detail.as_deref() {
        None | Some("auto" | "low" | "high") => Ok(()),
        Some(other) => Err(E::custom(format!(
            "OpenAI Responses input_file.detail must be \"auto\", \"low\", or \"high\", got \"{other}\""
        ))),
    }
}

pub(super) fn responses_file_is_sendable(file: &File) -> bool {
    file.file_id
        .as_ref()
        .is_some_and(|id| !id.as_str().is_empty())
        || file
            .file_data
            .as_deref()
            .is_some_and(|data| !data.is_empty())
        || file
            .file_url
            .as_ref()
            .is_some_and(|url| !url.as_str().is_empty())
}

fn responses_user_part_is_sendable(part: &PromptContent) -> bool {
    match part {
        PromptContent::Text(_) | PromptContent::Image(_) => true,
        PromptContent::File(f) => responses_file_is_sendable(f),
        PromptContent::Audio(_) | PromptContent::Video(_) => false,
    }
}

fn tool_output_is_responses_media(part: &ToolExecOutput) -> bool {
    match part {
        ToolExecOutput::Image(_) => true,
        ToolExecOutput::File(f) => responses_file_is_sendable(f),
        ToolExecOutput::Text(_) => false,
    }
}

pub(super) fn scan_responses_items<E: SerializeError>(
    items: &[ConversationItem],
    endpoint_url: Option<&EndpointUrl>,
    detect_reasoning: bool,
    input_overridden: bool,
) -> Result<ResponsesContextScan, E> {
    let mut scan = ResponsesContextScan {
        has_reasoning: false,
        system_range: None,
    };
    for (idx, item) in items.iter().enumerate() {
        match item {
            ConversationItem::System(sys) if non_blank(sys.as_str()).is_some() => {
                scan.system_range = Some(match scan.system_range {
                    Some((lo, _)) => (lo, idx),
                    None => (idx, idx),
                });
            }
            ConversationItem::User(u) if !input_overridden => {
                for part in &u.prompt.content {
                    match part {
                        PromptContent::File(f) => validate_file_detail(f)?,
                        PromptContent::Text(_)
                        | PromptContent::Image(_)
                        | PromptContent::Audio(_)
                        | PromptContent::Video(_) => {
                            // 仅校验可发送文件的 `detail` 枚举值。
                        }
                    }
                }
            }
            ConversationItem::ToolResult(tr) if !input_overridden => {
                for part in &tr.content {
                    match part {
                        ToolExecOutput::File(f) => validate_file_detail(f)?,
                        ToolExecOutput::Text(_) | ToolExecOutput::Image(_) => {
                            // 仅校验可发送文件的 `detail` 枚举值。
                        }
                    }
                }
            }
            ConversationItem::Reasoning(ReasoningItem::Responses(_))
                if !input_overridden && detect_reasoning =>
            {
                scan.has_reasoning = true;
            }
            ConversationItem::ResponsesOutput(h)
                if !input_overridden && detect_reasoning && !scan.has_reasoning =>
            {
                if h.output.iter().any(is_reasoning_output_item) {
                    scan.has_reasoning = true;
                }
            }
            ConversationItem::Compaction(c) if !input_overridden => {
                match resolve_compaction(c, ApiProtocol::OpenAiResponses, endpoint_url) {
                    CompactionResolution::IncompatibleNative => {
                        return Err(E::custom(
                            "Responses cannot consume native compaction state from another protocol without fallback summary",
                        ));
                    }
                    CompactionResolution::NativeResponses(_)
                    | CompactionResolution::NativeAnthropic(_)
                    | CompactionResolution::Summary(_)
                    | CompactionResolution::Empty => {
                        // 兼容压缩状态、摘要或空条目均合法。
                    }
                }
            }
            ConversationItem::Assistant(a) if !input_overridden => {
                for block in &a.content {
                    match block {
                        ContentBlock::Compaction(s)
                            if !native_compaction_matches_endpoint(
                                s,
                                ApiProtocol::OpenAiResponses,
                                endpoint_url,
                            ) =>
                        {
                            return Err(E::custom(
                                "Responses cannot consume native compaction block from another protocol or endpoint",
                            ));
                        }
                        ContentBlock::Thinking(t)
                            if detect_reasoning && !scan.has_reasoning && t.responses.is_some() =>
                        {
                            scan.has_reasoning = true;
                        }
                        ContentBlock::Text(_)
                        | ContentBlock::Image(_)
                        | ContentBlock::Audio(_)
                        | ContentBlock::Video(_)
                        | ContentBlock::File(_)
                        | ContentBlock::Thinking(_)
                        | ContentBlock::RedactedThinking(_)
                        | ContentBlock::ToolUse(_)
                        | ContentBlock::ToolResult(_)
                        | ContentBlock::Refusal(_)
                        | ContentBlock::Compaction(_) => {
                            // 其余内容块无需前扫校验。
                        }
                    }
                }
            }
            ConversationItem::System(_)
            | ConversationItem::User(_)
            | ConversationItem::ToolResult(_)
            | ConversationItem::Reasoning(_)
            | ConversationItem::ResponsesOutput(_)
            | ConversationItem::Compaction(_)
            | ConversationItem::Assistant(_)
            | ConversationItem::MessagesPause(_)
            | ConversationItem::BackendToolCall(_) => {
                // `opts.input` 覆写时跳过未使用的输入校验；其余条目无需前扫。
            }
        }
    }
    Ok(scan)
}

pub(super) struct ResponsesInputView<'a> {
    pub(super) items: &'a [ConversationItem],
    pub(super) reasoning_replay: bool,
    pub(super) compact_trigger: bool,
    pub(super) endpoint_url: Option<&'a EndpointUrl>,
}

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum CompactionTriggerItem {
    CompactionTrigger,
}

// 显式 input 覆写上下文，但不能覆盖调用方选择的压缩模式。
pub(super) struct TriggeredInput<'a>(pub(super) &'a ResponseInput);

impl Serialize for TriggeredInput<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut seq = serializer.serialize_seq(None)?;
        match self.0 {
            ResponseInput::Text(text) => {
                // 字符串输入等价于一条 user 消息。
                seq.serialize_element(&RoleMessageItemView {
                    kind: "message",
                    role: "user",
                    content: text,
                    phase: None,
                })?;
            }
            ResponseInput::Items(items) => {
                for item in items {
                    seq.serialize_element(item)?;
                }
                // 输入校验已保证已有触发项仅出现于末尾，保留其原有 id。
                let Some(InputItem::CompactionTrigger(_)) = items.last() else {
                    seq.serialize_element(&CompactionTriggerItem::CompactionTrigger)?;
                    return seq.end();
                };
                return seq.end();
            }
        }
        seq.serialize_element(&CompactionTriggerItem::CompactionTrigger)?;
        seq.end()
    }
}

impl Serialize for ResponsesInputView<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut seq = serializer.serialize_seq(None)?;
        for item in self.items {
            match item {
                ConversationItem::User(u) => {
                    if u.prompt.content.iter().any(responses_user_part_is_sendable) {
                        seq.serialize_element(&RoleMessageItemView {
                            kind: "message",
                            role: "user",
                            content: InputContentSeqView(&u.prompt.content),
                            phase: None,
                        })?;
                    }
                }
                ConversationItem::ToolResult(tr) => {
                    seq.serialize_element(&FunctionCallOutputItemView {
                        kind: "function_call_output",
                        call_id: tr.tool_call_id.as_str(),
                        output: FunctionCallOutputBody(&tr.content),
                    })?;
                }
                ConversationItem::Reasoning(ReasoningItem::Responses(n))
                    if self.reasoning_replay =>
                {
                    seq.serialize_element(&ReasoningReplay::new(n))?;
                }
                ConversationItem::System(_) | ConversationItem::Reasoning(_) => {
                    // `System` 写入顶层 `instructions`；禁用回放或非 Responses `Reasoning` 跳过。
                }
                ConversationItem::Assistant(a) => {
                    serialize_assistant_item(
                        &mut seq,
                        a,
                        self.reasoning_replay,
                        self.endpoint_url,
                    )?;
                }
                ConversationItem::BackendToolCall(btc) => {
                    serialize_backend_tool_call(&mut seq, btc)?;
                }
                ConversationItem::ResponsesOutput(h) => {
                    for output in h.output.iter() {
                        serialize_responses_output_item(&mut seq, output, self.reasoning_replay)?;
                    }
                }
                ConversationItem::MessagesPause(p) => {
                    serialize_anthropic_blocks_as_responses(&mut seq, &p.content, None)?;
                }
                ConversationItem::Compaction(c) => {
                    match resolve_compaction(c, ApiProtocol::OpenAiResponses, self.endpoint_url) {
                        CompactionResolution::NativeResponses(out) => {
                            for ci in out {
                                seq.serialize_element(ci)?;
                            }
                        }
                        CompactionResolution::Summary(s) => {
                            seq.serialize_element(&RoleMessageItemView {
                                kind: "message",
                                role: "developer",
                                content: [InputPartView::InputText(InputTextPart {
                                    text: s.as_str(),
                                })],
                                phase: None,
                            })?;
                        }
                        CompactionResolution::NativeAnthropic(_)
                        | CompactionResolution::IncompatibleNative
                        | CompactionResolution::Empty => {
                            // 空压缩条目忽略；不兼容原生压缩已在前扫阶段拒绝。
                        }
                    }
                }
            }
        }
        if self.compact_trigger {
            seq.serialize_element(&CompactionTriggerItem::CompactionTrigger)?;
        }
        seq.end()
    }
}

fn serialize_assistant_item<S: SerializeSeq>(
    seq: &mut S,
    a: &AssistantItem,
    reasoning_replay: bool,
    endpoint_url: Option<&EndpointUrl>,
) -> Result<(), S::Error> {
    // 在每个独立条目之前结算相邻文本和拒绝块，保持推理、调用和消息的原始顺序。
    let mut start = 0;
    let mut emitted = false;
    for (index, block) in a.content.iter().enumerate() {
        match block {
            ContentBlock::Compaction(state) => {
                if !native_compaction_matches_endpoint(
                    state,
                    ApiProtocol::OpenAiResponses,
                    endpoint_url,
                ) {
                    return Err(S::Error::custom(
                        "Responses cannot consume native compaction block from another protocol or endpoint",
                    ));
                }
                let CompactionPayload::Responses { output } = &state.payload else {
                    continue;
                };
                serialize_visible_message(seq, a, &a.content[start..index])?;
                for item in output {
                    seq.serialize_element(item)?;
                }
            }
            ContentBlock::Thinking(thinking) if reasoning_replay => {
                let Some(reasoning) = &thinking.responses else {
                    continue;
                };
                serialize_visible_message(seq, a, &a.content[start..index])?;
                seq.serialize_element(&ReasoningReplay::new(reasoning))?;
            }
            ContentBlock::ToolUse(tool) => {
                serialize_visible_message(seq, a, &a.content[start..index])?;
                seq.serialize_element(&FunctionCallItemView {
                    kind: "function_call",
                    call_id: tool.id.as_str(),
                    name: tool.name.as_str(),
                    arguments: ToolArgumentsView(tool),
                })?;
            }
            ContentBlock::Text(_)
            | ContentBlock::Refusal(_)
            | ContentBlock::Thinking(_)
            | ContentBlock::Image(_)
            | ContentBlock::Audio(_)
            | ContentBlock::Video(_)
            | ContentBlock::File(_)
            | ContentBlock::RedactedThinking(_)
            | ContentBlock::ToolResult(_) => continue,
        }
        emitted = true;
        start = index + 1;
    }
    emitted |= serialize_visible_message(seq, a, &a.content[start..])?;
    if !emitted {
        let Some(blocks) = a.messages_content.as_deref() else {
            return Ok(());
        };
        serialize_anthropic_blocks_as_responses(seq, blocks, a.phase.as_ref())?;
    }
    Ok(())
}

fn serialize_visible_message<S: SerializeSeq>(
    seq: &mut S,
    assistant: &AssistantItem,
    blocks: &[ContentBlock],
) -> Result<bool, S::Error> {
    if blocks.is_empty() {
        return Ok(false);
    }
    let phase = responses_wire_phase(assistant.phase.as_ref());
    if blocks.iter().any(|block| {
        let ContentBlock::Refusal(part) = block else {
            return false;
        };
        !part.refusal.is_empty()
    }) {
        let id = match assistant.id.as_ref() {
            Some(provider_id) => MsgIdView::Provider(provider_id.as_str()),
            None => MsgIdView::Response(assistant.response_id),
        };
        seq.serialize_element(&OutputAssistantMessageView {
            kind: "message",
            id,
            role: "assistant",
            status: "completed",
            content: OutputPartsView { blocks },
            phase,
        })?;
        return Ok(true);
    }
    let text = join_text(
        blocks
            .iter()
            .filter_map(ContentBlock::as_text)
            .filter_map(non_blank),
        "\n",
    );
    if !text.is_empty() {
        seq.serialize_element(&RoleMessageItemView {
            kind: "message",
            role: "assistant",
            content: text,
            phase,
        })?;
        return Ok(true);
    }
    Ok(false)
}

fn serialize_anthropic_blocks_as_responses<S: SerializeSeq>(
    seq: &mut S,
    blocks: &[MessagesContentBlock],
    phase: Option<&AssistantPhase>,
) -> Result<(), S::Error> {
    let text = join_text(
        blocks.iter().filter_map(|b| match b {
            MessagesContentBlock::Text(tb) => non_blank(tb.text.as_str()),
            MessagesContentBlock::Image(_)
            | MessagesContentBlock::Thinking(_)
            | MessagesContentBlock::RedactedThinking(_)
            | MessagesContentBlock::ToolUse(_)
            | MessagesContentBlock::ServerToolUse(_)
            | MessagesContentBlock::WebSearchToolResult(_)
            | MessagesContentBlock::WebFetchToolResult(_)
            | MessagesContentBlock::CodeExecutionToolResult(_)
            | MessagesContentBlock::BashCodeExecutionToolResult(_)
            | MessagesContentBlock::TextEditorCodeExecutionToolResult(_)
            | MessagesContentBlock::ToolSearchToolResult(_)
            | MessagesContentBlock::ContainerUpload(_)
            | MessagesContentBlock::AdvisorToolResult(_)
            | MessagesContentBlock::McpToolUse(_)
            | MessagesContentBlock::McpToolResult(_)
            | MessagesContentBlock::McpToolListing(_)
            | MessagesContentBlock::Compaction(_)
            | MessagesContentBlock::Fallback(_)
            | MessagesContentBlock::Unknown => None,
        }),
        "\n",
    );
    if !text.is_empty() {
        seq.serialize_element(&RoleMessageItemView {
            kind: "message",
            role: "assistant",
            content: text,
            phase: responses_wire_phase(phase),
        })?;
    }
    for block in blocks {
        match block {
            MessagesContentBlock::ToolUse(tu) => {
                seq.serialize_element(&FunctionCallItemView {
                    kind: "function_call",
                    call_id: &tu.id,
                    name: &tu.name,
                    arguments: JsonMapArgumentsView(&tu.input),
                })?;
            }
            MessagesContentBlock::Text(_)
            | MessagesContentBlock::Image(_)
            | MessagesContentBlock::Thinking(_)
            | MessagesContentBlock::RedactedThinking(_)
            | MessagesContentBlock::ServerToolUse(_)
            | MessagesContentBlock::WebSearchToolResult(_)
            | MessagesContentBlock::WebFetchToolResult(_)
            | MessagesContentBlock::CodeExecutionToolResult(_)
            | MessagesContentBlock::BashCodeExecutionToolResult(_)
            | MessagesContentBlock::TextEditorCodeExecutionToolResult(_)
            | MessagesContentBlock::ToolSearchToolResult(_)
            | MessagesContentBlock::ContainerUpload(_)
            | MessagesContentBlock::AdvisorToolResult(_)
            | MessagesContentBlock::McpToolUse(_)
            | MessagesContentBlock::McpToolResult(_)
            | MessagesContentBlock::McpToolListing(_)
            | MessagesContentBlock::Compaction(_)
            | MessagesContentBlock::Fallback(_)
            | MessagesContentBlock::Unknown => {
                // 跨协议仅投影文本与客户端工具调用块。
            }
        }
    }
    Ok(())
}

#[derive(Serialize)]
struct RoleMessageItemView<C: Serialize> {
    #[serde(rename = "type")]
    kind: &'static str,
    role: &'static str,
    content: C,
    #[serde(skip_serializing_if = "Option::is_none")]
    phase: Option<&'static str>,
}

#[derive(Clone, Copy)]
enum MsgIdView<'a> {
    Provider(&'a str),
    Response(ResponseId),
}

impl Serialize for MsgIdView<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match *self {
            Self::Provider(id) if id.starts_with("msg_") => serializer.serialize_str(id),
            Self::Provider(id) => serializer.collect_str(&format_args!("msg_{id}")),
            Self::Response(rid) => serializer.collect_str(&format_args!("msg_{rid}")),
        }
    }
}

#[derive(Serialize)]
struct OutputAssistantMessageView<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    id: MsgIdView<'a>,
    role: &'static str,
    status: &'static str,
    content: OutputPartsView<'a>,
    #[serde(skip_serializing_if = "Option::is_none")]
    phase: Option<&'static str>,
}

struct OutputPartsView<'a> {
    blocks: &'a [ContentBlock],
}

impl Serialize for OutputPartsView<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut seq = serializer.serialize_seq(None)?;
        for block in self.blocks {
            match block {
                ContentBlock::Text(text) if !text.is_empty() => {
                    seq.serialize_element(&OutputPartView::OutputText(OutputTextPart {
                        text: text.as_str(),
                        annotations: &[],
                        logprobs: &[],
                    }))?;
                }
                ContentBlock::Refusal(part) if !part.refusal.is_empty() => {
                    seq.serialize_element(&OutputPartView::Refusal(OutputRefusalPart {
                        refusal: part.refusal.as_str(),
                    }))?;
                }
                ContentBlock::Refusal(_)
                | ContentBlock::Text(_)
                | ContentBlock::Image(_)
                | ContentBlock::Audio(_)
                | ContentBlock::Video(_)
                | ContentBlock::File(_)
                | ContentBlock::Thinking(_)
                | ContentBlock::RedactedThinking(_)
                | ContentBlock::ToolUse(_)
                | ContentBlock::ToolResult(_)
                | ContentBlock::Compaction(_) => {
                    // 仅投影前面选中的非空文本与拒绝内容。
                }
            }
        }
        seq.end()
    }
}

#[derive(Serialize)]
struct OutputTextPart<'a> {
    text: &'a str,
    annotations: &'static [()],
    logprobs: &'static [()],
}

#[derive(Serialize)]
struct OutputRefusalPart<'a> {
    refusal: &'a str,
}

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum OutputPartView<'a> {
    OutputText(OutputTextPart<'a>),
    Refusal(OutputRefusalPart<'a>),
}

#[derive(Serialize)]
struct FunctionCallItemView<'a, A: Serialize> {
    #[serde(rename = "type")]
    kind: &'static str,
    call_id: &'a str,
    name: &'a str,
    arguments: A,
}

#[derive(Serialize)]
struct FunctionCallOutputItemView<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    call_id: &'a str,
    output: FunctionCallOutputBody<'a>,
}

struct FunctionCallOutputBody<'a>(&'a [ToolExecOutput]);

impl Serialize for FunctionCallOutputBody<'_> {
    #[inline]
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self.0 {
            [ToolExecOutput::Text(t)] => return serializer.serialize_str(t.as_str()),
            _ => {
                // 多块或媒体输出按是否含可发送附件分流。
            }
        }
        if self.0.iter().any(tool_output_is_responses_media) {
            let mut seq = serializer.serialize_seq(None)?;
            for part in self.0 {
                match part {
                    ToolExecOutput::Text(t) => {
                        seq.serialize_element(&InputPartView::InputText(InputTextPart {
                            text: &t.text,
                        }))?;
                    }
                    ToolExecOutput::Image(img) => {
                        seq.serialize_element(&InputPartView::from_image(img))?;
                    }
                    ToolExecOutput::File(f) if responses_file_is_sendable(f) => {
                        seq.serialize_element(&InputPartView::from_file(f))?;
                    }
                    ToolExecOutput::File(_) => {
                        // 缺少 `file_id`/`file_data`/`file_url` 的空文件附件跳过。
                    }
                }
            }
            seq.end()
        } else {
            join_text(
                self.0.iter().filter_map(|p| match p {
                    ToolExecOutput::Text(t) => Some(t.as_str()),
                    ToolExecOutput::Image(_) | ToolExecOutput::File(_) => None,
                }),
                "\n",
            )
            .serialize(serializer)
        }
    }
}

struct InputContentSeqView<'a>(&'a [PromptContent]);

impl Serialize for InputContentSeqView<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut seq = serializer.serialize_seq(None)?;
        for part in self.0 {
            match part {
                PromptContent::Text(t) => {
                    seq.serialize_element(&InputPartView::InputText(InputTextPart {
                        text: &t.text,
                    }))?;
                }
                PromptContent::Image(img) => {
                    seq.serialize_element(&InputPartView::from_image(img))?;
                }
                PromptContent::File(f) if responses_file_is_sendable(f) => {
                    seq.serialize_element(&InputPartView::from_file(f))?;
                }
                PromptContent::File(_) | PromptContent::Audio(_) | PromptContent::Video(_) => {
                    // 空来源文件以及 Responses `input_message` 不支持的音视频输入跳过。
                }
            }
        }
        seq.end()
    }
}

#[derive(Serialize)]
#[serde(untagged)]
enum ImageUrlValue<'a> {
    Base64(Base64DataUrlView<'a>),
    Url(&'a str),
}

#[derive(Serialize)]
struct InputTextPart<'a> {
    text: &'a str,
}

#[derive(Serialize)]
struct InputImagePart<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    image_url: Option<ImageUrlValue<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    file_id: Option<&'a str>,
    detail: ImageDetail,
}

#[derive(Serialize)]
struct InputFilePart<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    file_id: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    filename: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    file_data: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    file_url: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    detail: Option<&'a str>,
}

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
#[allow(clippy::enum_variant_names)]
enum InputPartView<'a> {
    InputText(InputTextPart<'a>),
    InputImage(InputImagePart<'a>),
    InputFile(InputFilePart<'a>),
}

impl<'a> InputPartView<'a> {
    fn from_image(img: &'a Image) -> Self {
        let detail = match img.detail {
            Some(d) => d,
            None => ImageDetail::Auto,
        };
        match &img.source {
            ImageSource::Base64(b) => Self::InputImage(InputImagePart {
                image_url: Some(ImageUrlValue::Base64(Base64DataUrlView {
                    mime: b.media_type.as_mime(),
                    data: &b.data,
                })),
                file_id: None,
                detail,
            }),
            ImageSource::Url(u) => Self::InputImage(InputImagePart {
                image_url: Some(ImageUrlValue::Url(u.as_str())),
                file_id: None,
                detail,
            }),
            ImageSource::FileId(f) => Self::InputImage(InputImagePart {
                image_url: None,
                file_id: Some(f.as_str()),
                detail,
            }),
        }
    }

    fn from_file(f: &'a File) -> Self {
        Self::InputFile(InputFilePart {
            file_id: f
                .file_id
                .as_ref()
                .map(FileId::as_str)
                .filter(|s| !s.is_empty()),
            filename: f.filename.as_deref().filter(|s| !s.is_empty()),
            file_data: f.file_data.as_deref().filter(|s| !s.is_empty()),
            file_url: f
                .file_url
                .as_ref()
                .map(MediaUrl::as_str)
                .filter(|s| !s.is_empty()),
            detail: f.detail.as_deref(),
        })
    }
}
