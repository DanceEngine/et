//! `OpenAI` Responses `input` 序列、前置校验、消息与多模态内容块零拷贝视图。

use aelita_protocol::anthropic::types::content::ContentBlock as MessagesContentBlock;
use aelita_protocol::openai::responses::input::InputItem;
use aelita_protocol::openai::responses::items::{
    AdditionalToolsOutputRole, AssistantPhase, OutputItem,
};
use aelita_protocol::openai::responses::request::ResponseInput;
use aelita_protocol::openai::responses::tools::ResponsesToolCall;
use aelita_types::basic_types::{
    ContentBlock, File, Image, ImageDetail, ImageSource, ToolExecOutput,
};
use aelita_types::context::{
    AssistantItem, BackendToolKind, CompactionPayload, ConversationItem, ReasoningItem,
    ToolResultItem,
};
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
use crate::openai_common::{OpenAiTextPart, PromptCacheBreakpoint};

use super::replay::{
    ReasoningReplay, responses_wire_phase, serialize_backend_tool_call,
    serialize_responses_output_item,
};

pub(super) struct ResponsesContextScan {
    pub(super) has_reasoning: bool,
    pub(super) has_input_tools: bool,
    pub(super) system_range: Option<(usize, usize)>,
}

// 只统计能回放到 input 的条目。服务端观测到的非 developer 工具列表不会发送。
fn scan_output_item(item: &OutputItem, scan: &mut ResponsesContextScan) {
    match item {
        OutputItem::Reasoning(_) => scan.has_reasoning = true,
        OutputItem::ToolSearchOutput(output) => scan.has_input_tools |= !output.tools.is_empty(),
        OutputItem::AdditionalTools(extra) => {
            scan.has_input_tools |=
                extra.role == AdditionalToolsOutputRole::Developer && !extra.tools.is_empty();
        }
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
        | OutputItem::AgentMessage(_)
        | OutputItem::MultiAgentCall(_)
        | OutputItem::MultiAgentCallOutput(_)
        | OutputItem::Unknown => {
            // 其他输出不改变推理和可用工具的判断。
        }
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

fn tool_output_is_sendable(part: &ToolExecOutput) -> bool {
    match part {
        ToolExecOutput::Text(_) | ToolExecOutput::Image(_) => true,
        ToolExecOutput::File(f) => responses_file_is_sendable(f),
    }
}

pub(super) fn scan_responses_items<E: SerializeError>(
    items: &[ConversationItem],
    endpoint_url: Option<&EndpointUrl>,
    inspect_history: bool,
    override_input: Option<&ResponseInput>,
) -> Result<ResponsesContextScan, E> {
    let input_overridden = override_input.is_some();
    let mut scan = super::validate::validate_input::<E>(override_input)?;
    for (idx, item) in items.iter().enumerate() {
        match item {
            ConversationItem::System(sys) if non_blank(sys.as_str()).is_some() => {
                scan.system_range = Some(match scan.system_range {
                    Some((lo, _)) => (lo, idx),
                    None => (idx, idx),
                });
            }
            ConversationItem::Reasoning(ReasoningItem::Responses(_))
                if !input_overridden && inspect_history =>
            {
                scan.has_reasoning = true;
            }
            ConversationItem::ResponsesOutput(history) if !input_overridden && inspect_history => {
                for output in history.output.iter() {
                    scan_output_item(output, &mut scan);
                }
            }
            ConversationItem::BackendToolCall(item) if !input_overridden && inspect_history => {
                let BackendToolKind::Responses { call } = &item.kind else {
                    continue;
                };
                let ResponsesToolCall::ToolSearchOutput(output) = call.as_ref() else {
                    continue;
                };
                scan.has_input_tools |= !output.tools.is_empty();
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
                            if inspect_history && !scan.has_reasoning && t.responses.is_some() =>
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
    pub(super) developer: Option<TextParts<super::InstructionsIter<'a>>>,
    pub(super) override_input: Option<&'a ResponseInput>,
    pub(super) compact_trigger: bool,
    pub(super) endpoint_url: Option<&'a EndpointUrl>,
}

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum CompactionTriggerItem {
    CompactionTrigger,
}

// 消息内容按原始顺序写入，各块的断点分别保留。
pub(super) struct TextParts<I>(pub(super) I);

impl<'a, I: Iterator<Item = OpenAiTextPart<'a>> + Clone> Serialize for TextParts<I> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_seq(self.0.clone())
    }
}

impl Serialize for ResponsesInputView<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        // 没有附加内容时保留原始 input 的字符串或数组形态。
        match self.override_input {
            Some(input) if !self.compact_trigger && self.developer.is_none() => {
                return input.serialize(serializer);
            }
            Some(_) | None => {
                // 投影普通历史，或在原生输入的前后追加指定条目。
            }
        }
        let mut seq = serializer.serialize_seq(None)?;
        for parts in self.developer.iter() {
            seq.serialize_element(&RoleMessageItemView {
                kind: "message",
                role: "developer",
                content: parts,
                phase: None,
            })?;
        }
        // 显式 input 只覆写普通历史，系统段和末尾压缩触发项仍按请求写出。
        match self.override_input {
            Some(ResponseInput::Text(text)) => {
                // 字符串输入等价于一条 user 消息。
                seq.serialize_element(&RoleMessageItemView {
                    kind: "message",
                    role: "user",
                    content: text,
                    phase: None,
                })?;
            }
            Some(ResponseInput::Items(items)) => {
                for item in items {
                    seq.serialize_element(item)?;
                }
                // 输入校验已保证已有触发项仅出现于末尾，保留其原有 id。
                match items.last() {
                    Some(InputItem::CompactionTrigger(_)) => return seq.end(),
                    _ => {
                        // 尚未附加触发项，沿用下方统一写入路径。
                    }
                }
            }
            None => self.serialize_history(&mut seq)?,
        }
        if self.compact_trigger {
            seq.serialize_element(&CompactionTriggerItem::CompactionTrigger)?;
        }
        seq.end()
    }
}

impl ResponsesInputView<'_> {
    fn serialize_history<S: SerializeSeq>(&self, seq: &mut S) -> Result<(), S::Error> {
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
                        output: FunctionCallOutputBody(tr),
                    })?;
                }
                ConversationItem::Reasoning(ReasoningItem::Responses(n)) => {
                    seq.serialize_element(&ReasoningReplay::new(n))?;
                }
                ConversationItem::System(_) | ConversationItem::Reasoning(_) => {
                    // 系统段已统一写入 instructions 或 developer，跳过其他协议的推理项。
                }
                ConversationItem::Assistant(a) => {
                    serialize_assistant_item(seq, a, self.endpoint_url)?;
                }
                ConversationItem::BackendToolCall(btc) => {
                    serialize_backend_tool_call(seq, btc)?;
                }
                ConversationItem::ResponsesOutput(h) => {
                    for output in h.output.iter() {
                        serialize_responses_output_item(seq, output)?;
                    }
                }
                ConversationItem::MessagesPause(p) => {
                    serialize_anthropic_blocks_as_responses(seq, &p.content, None)?;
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
                                content: [OpenAiTextPart::input(s.as_str(), false)],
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
        Ok(())
    }
}

fn serialize_assistant_item<S: SerializeSeq>(
    seq: &mut S,
    a: &AssistantItem,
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
            ContentBlock::Thinking(thinking) => {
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
    let parts = blocks.iter().filter_map(|block| {
        let ContentBlock::Text(t) = block else {
            return None;
        };
        Some(OpenAiTextPart::input(
            non_blank(&t.text)?,
            t.cache_control.is_some(),
        ))
    });
    serialize_assistant_text(seq, parts, phase)
}

// 普通助手正文沿用字符串。只有 input_text 能携带显式断点，不能写进 output_text 或 refusal。
fn serialize_assistant_text<'a, S: SerializeSeq>(
    seq: &mut S,
    parts: impl Iterator<Item = OpenAiTextPart<'a>> + Clone,
    phase: Option<&'static str>,
) -> Result<bool, S::Error> {
    if parts
        .clone()
        .any(|part| part.prompt_cache_breakpoint.is_some())
    {
        seq.serialize_element(&RoleMessageItemView {
            kind: "message",
            role: "assistant",
            content: TextParts(parts),
            phase,
        })?;
        return Ok(true);
    }
    let text = join_text(parts.map(|part| part.text), "\n");
    if text.is_empty() {
        return Ok(false);
    }
    seq.serialize_element(&RoleMessageItemView {
        kind: "message",
        role: "assistant",
        content: text,
        phase,
    })?;
    Ok(true)
}

fn serialize_anthropic_blocks_as_responses<S: SerializeSeq>(
    seq: &mut S,
    blocks: &[MessagesContentBlock],
    phase: Option<&AssistantPhase>,
) -> Result<(), S::Error> {
    // 工具调用是消息边界，只合并同一侧的文本，保留原始交错顺序。
    let mut start = 0;
    for (index, block) in blocks.iter().enumerate() {
        let MessagesContentBlock::ToolUse(tool) = block else {
            continue;
        };
        serialize_anthropic_text(seq, &blocks[start..index], phase)?;
        if tool.id.is_empty() || tool.name.is_empty() {
            return Err(S::Error::custom(
                "Responses function_call requires call_id and name",
            ));
        }
        seq.serialize_element(&FunctionCallItemView {
            kind: "function_call",
            call_id: &tool.id,
            name: &tool.name,
            arguments: JsonMapArgumentsView(&tool.input),
        })?;
        start = index + 1;
    }
    serialize_anthropic_text(seq, &blocks[start..], phase)
}

fn serialize_anthropic_text<S: SerializeSeq>(
    seq: &mut S,
    blocks: &[MessagesContentBlock],
    phase: Option<&AssistantPhase>,
) -> Result<(), S::Error> {
    let parts = blocks.iter().filter_map(|block| {
        let MessagesContentBlock::Text(text) = block else {
            return None;
        };
        Some(OpenAiTextPart::input(
            non_blank(&text.text)?,
            text.cache_control.is_some(),
        ))
    });
    serialize_assistant_text(seq, parts, responses_wire_phase(phase))?;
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

struct FunctionCallOutputBody<'a>(&'a ToolResultItem);

impl Serialize for FunctionCallOutputBody<'_> {
    #[inline]
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mark_end = self.0.cache_control.is_some();
        let parts = self
            .0
            .content
            .iter()
            .filter(|part| tool_output_is_sendable(part));
        // 字符串回执无法保存断点，带标记时保留各个原始内容块。
        let as_parts = parts.clone().any(|part| match part {
            ToolExecOutput::Text(t) => mark_end || t.cache_control.is_some(),
            ToolExecOutput::Image(_) | ToolExecOutput::File(_) => true,
        });
        if as_parts {
            let mut seq = serializer.serialize_seq(None)?;
            let mut parts = parts.peekable();
            while let Some(part) = parts.next() {
                let marked = mark_end && parts.peek().is_none();
                match part {
                    ToolExecOutput::Text(t) => {
                        seq.serialize_element(&OpenAiTextPart::input(
                            &t.text,
                            marked || t.cache_control.is_some(),
                        ))?;
                    }
                    ToolExecOutput::Image(img) => {
                        seq.serialize_element(&InputPartView::from_image(img, marked))?;
                    }
                    ToolExecOutput::File(f) => {
                        seq.serialize_element(&InputPartView::from_file(f, marked))?;
                    }
                }
            }
            seq.end()
        } else {
            join_text(
                parts.filter_map(|p| match p {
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
                    seq.serialize_element(&OpenAiTextPart::input(
                        &t.text,
                        t.cache_control.is_some(),
                    ))?;
                }
                PromptContent::Image(img) => {
                    seq.serialize_element(&InputPartView::from_image(img, false))?;
                }
                PromptContent::File(f) if responses_file_is_sendable(f) => {
                    seq.serialize_element(&InputPartView::from_file(f, false))?;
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
struct InputImagePart<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    prompt_cache_breakpoint: Option<PromptCacheBreakpoint>,
    #[serde(skip_serializing_if = "Option::is_none")]
    image_url: Option<ImageUrlValue<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    file_id: Option<&'a str>,
    detail: ImageDetail,
}

#[derive(Serialize)]
struct InputFilePart<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    prompt_cache_breakpoint: Option<PromptCacheBreakpoint>,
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
enum InputPartView<'a> {
    InputImage(InputImagePart<'a>),
    InputFile(InputFilePart<'a>),
}

impl<'a> InputPartView<'a> {
    fn from_image(img: &'a Image, mark_end: bool) -> Self {
        let detail = match img.detail {
            Some(d) => d,
            None => ImageDetail::Auto,
        };
        let (image_url, file_id) = match &img.source {
            ImageSource::Base64(b) => (
                Some(ImageUrlValue::Base64(Base64DataUrlView {
                    mime: b.media_type.as_mime(),
                    data: &b.data,
                })),
                None,
            ),
            ImageSource::Url(u) => (Some(ImageUrlValue::Url(u.as_str())), None),
            ImageSource::FileId(f) => (None, Some(f.as_str())),
        };
        Self::InputImage(InputImagePart {
            image_url,
            file_id,
            detail,
            prompt_cache_breakpoint: (img.cache_control.is_some() || mark_end)
                .then_some(PromptCacheBreakpoint::Explicit),
        })
    }

    fn from_file(f: &'a File, mark_end: bool) -> Self {
        Self::InputFile(InputFilePart {
            prompt_cache_breakpoint: mark_end.then_some(PromptCacheBreakpoint::Explicit),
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
            // 用户附件和工具回执共用此投影。文件不支持图片专用的 original，仍须发送文件本身。
            detail: f
                .detail
                .as_deref()
                .filter(|d| ["auto", "low", "high"].contains(d)),
        })
    }
}
