//! `OpenAI` Responses `input` 序列、前置校验、消息与多模态内容块零拷贝视图。

use aelita_types::anthropic::MessagesContentBlock;
use aelita_types::basic_types::{
    ContentBlock, File, Image, ImageDetail, ImageSource, ToolExecOutput,
};
use aelita_types::context::{
    AssistantItem, CompactionPayload, ConversationItem, ReasoningItem, ToolResultItem,
};
use aelita_types::id::{EndpointUrl, FileId, MediaUrl, ResponseId};
use aelita_types::openai::responses::OutputItem;
use aelita_types::prompt::PromptContent;
use aelita_types::protocol::{ApiProtocol, AssistantPhase};
use serde::{
    Serialize, Serializer,
    ser::{Error as SerializeError, SerializeSeq},
};

use crate::common::{
    Base64DataUrlView, CompactionResolution, JsonArgumentsView, ToolArgumentsView, join_text,
    native_compaction_matches_endpoint, non_blank, resolve_compaction,
};

use super::replay::{
    ReasoningReplay, responses_wire_phase, serialize_backend_tool_call,
    serialize_responses_output_item,
};

pub(super) struct ResponsesContextScan {
    pub(super) has_reasoning: bool,
    pub(super) has_system_items: bool,
}

/// 单趟前置扫描：合并压缩归属校验、原生推理条目探测与系统指令条目探测。
pub(super) fn scan_responses_items<E: SerializeError>(
    items: &[ConversationItem],
    endpoint_url: Option<&EndpointUrl>,
    detect_reasoning: bool,
) -> Result<ResponsesContextScan, E> {
    let mut scan = ResponsesContextScan {
        has_reasoning: false,
        has_system_items: false,
    };
    for item in items {
        match item {
            ConversationItem::System(sys) => {
                if !scan.has_system_items && !sys.as_str().is_empty() {
                    scan.has_system_items = true;
                }
            }
            ConversationItem::Reasoning(ReasoningItem::Responses(_)) if detect_reasoning => {
                scan.has_reasoning = true;
            }
            ConversationItem::ResponsesOutput(history)
                if detect_reasoning && !scan.has_reasoning =>
            {
                if history
                    .output
                    .iter()
                    .any(|o| matches!(o, OutputItem::Reasoning(_)))
                {
                    scan.has_reasoning = true;
                }
            }
            ConversationItem::Compaction(compaction) => {
                if let CompactionResolution::IncompatibleNative =
                    resolve_compaction(compaction, ApiProtocol::OpenAiResponses, endpoint_url)
                {
                    return Err(E::custom(
                        "Responses cannot consume native compaction state from another protocol without fallback summary",
                    ));
                }
            }
            ConversationItem::Assistant(assistant) => {
                for block in &assistant.content {
                    match block {
                        ContentBlock::Compaction(state)
                            if !native_compaction_matches_endpoint(
                                state,
                                ApiProtocol::OpenAiResponses,
                                endpoint_url,
                            ) =>
                        {
                            return Err(E::custom(
                                "Responses cannot consume native compaction block from another protocol or endpoint",
                            ));
                        }
                        ContentBlock::Thinking(thinking)
                            if detect_reasoning
                                && !scan.has_reasoning
                                && thinking.responses.is_some() =>
                        {
                            scan.has_reasoning = true;
                        }
                        _ => {}
                    }
                }
            }
            _ => {}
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

impl Serialize for ResponsesInputView<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut seq = serializer.serialize_seq(None)?;

        for item in self.items {
            match item {
                ConversationItem::User(user) => {
                    if user.prompt.content.iter().any(responses_user_part_is_sendable) {
                        seq.serialize_element(&UserInputMessageView::new(&user.prompt.content))?;
                    }
                }
                ConversationItem::ToolResult(tr) => {
                    seq.serialize_element(&FunctionCallOutputItemView::new(tr))?;
                }
                ConversationItem::Reasoning(ReasoningItem::Responses(native))
                    if self.reasoning_replay =>
                {
                    seq.serialize_element(&ReasoningReplay::new(native))?;
                }
                ConversationItem::System(_) | ConversationItem::Reasoning(_) => {}
                ConversationItem::Assistant(assistant) => {
                    serialize_assistant_item(
                        &mut seq,
                        assistant,
                        self.reasoning_replay,
                        self.endpoint_url,
                    )?;
                }
                ConversationItem::BackendToolCall(btc) => {
                    serialize_backend_tool_call(&mut seq, btc)?;
                }
                ConversationItem::ResponsesOutput(history) => {
                    for output_item in history.output.iter() {
                        serialize_responses_output_item(
                            &mut seq,
                            output_item,
                            self.reasoning_replay,
                        )?;
                    }
                }
                ConversationItem::MessagesPause(pause) => {
                    serialize_anthropic_blocks_as_responses(&mut seq, &pause.content, None)?;
                }
                ConversationItem::Compaction(compaction) => {
                    match resolve_compaction(
                        compaction,
                        ApiProtocol::OpenAiResponses,
                        self.endpoint_url,
                    ) {
                        CompactionResolution::NativeResponses(output) => {
                            for compact_item in output {
                                seq.serialize_element(compact_item)?;
                            }
                        }
                        CompactionResolution::Summary(summary) => {
                            seq.serialize_element(&TextRoleMessageItemView::new(
                                "developer",
                                summary.as_str(),
                            ))?;
                        }
                        CompactionResolution::NativeAnthropic(_)
                        | CompactionResolution::IncompatibleNative
                        | CompactionResolution::Empty => {}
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
    assistant: &AssistantItem,
    reasoning_replay: bool,
    endpoint_url: Option<&EndpointUrl>,
) -> Result<(), S::Error> {
    if assistant.content.is_empty()
        && let Some(blocks) = assistant.messages_content.as_deref()
    {
        return serialize_anthropic_blocks_as_responses(seq, blocks, assistant.phase);
    }

    // 单趟汇总助手块构成，避免对空缺块类型重复遍历。
    let mut has_compaction = false;
    let mut has_thinking = false;
    let mut has_tool_use = false;
    let mut text_count = 0u32;
    let mut single_text: Option<&str> = None;
    let mut refusal: Option<&str> = None;

    for block in &assistant.content {
        match block {
            ContentBlock::Compaction(_) => has_compaction = true,
            ContentBlock::Thinking(t) if t.responses.is_some() => has_thinking = true,
            ContentBlock::Text(t) => {
                if let Some(s) = non_blank(t.as_str()) {
                    text_count += 1;
                    single_text = Some(s);
                }
            }
            ContentBlock::Refusal(r) if !r.refusal.is_empty() => {
                refusal = Some(r.as_str());
            }
            ContentBlock::ToolUse(_) => has_tool_use = true,
            _ => {}
        }
    }

    if has_compaction {
        for block in &assistant.content {
            if let ContentBlock::Compaction(state) = block
                && native_compaction_matches_endpoint(
                    state,
                    ApiProtocol::OpenAiResponses,
                    endpoint_url,
                )
                && let CompactionPayload::Responses { output } = &state.payload
            {
                for compact_item in output {
                    seq.serialize_element(compact_item)?;
                }
            }
        }
    }

    if reasoning_replay && has_thinking {
        for block in &assistant.content {
            if let ContentBlock::Thinking(thinking) = block
                && let Some(native) = thinking.responses.as_ref()
            {
                seq.serialize_element(&ReasoningReplay::new(native))?;
            }
        }
    }

    if text_count > 0 || refusal.is_some() {
        let id = match assistant.id.as_ref() {
            Some(provider_id) => MsgIdView::Provider(provider_id.as_str()),
            None => MsgIdView::Response(assistant.response_id),
        };
        if text_count == 1
            && let Some(one) = single_text
        {
            serialize_assistant_message(seq, id, Some(&one), refusal, assistant.phase)?;
        } else if text_count > 1 {
            let joined = join_text(
                assistant.content.iter().filter_map(|block| match block {
                    ContentBlock::Text(t) => non_blank(t.as_str()),
                    _ => None,
                }),
                "\n",
            );
            serialize_assistant_message(seq, id, Some(&joined), refusal, assistant.phase)?;
        } else {
            serialize_assistant_message::<S, &str>(seq, id, None, refusal, assistant.phase)?;
        }
    }

    if has_tool_use {
        for block in &assistant.content {
            if let ContentBlock::ToolUse(tu) = block {
                seq.serialize_element(&FunctionCallItemView {
                    kind: "function_call",
                    call_id: tu.id.as_str(),
                    name: tu.name.as_str(),
                    arguments: ToolArgumentsView(tu),
                })?;
            }
        }
    }

    Ok(())
}

fn serialize_anthropic_blocks_as_responses<S: SerializeSeq>(
    seq: &mut S,
    blocks: &[MessagesContentBlock],
    phase: Option<AssistantPhase>,
) -> Result<(), S::Error> {
    let text = join_text(
        blocks.iter().filter_map(|block| match block {
            MessagesContentBlock::Text(tb) => non_blank(tb.text.as_str()),
            _ => None,
        }),
        "\n",
    );
    if !text.is_empty() {
        serialize_assistant_message(
            seq,
            MsgIdView::Provider("msg_replay"),
            Some(&text),
            None,
            phase,
        )?;
    }
    for block in blocks {
        if let MessagesContentBlock::ToolUse(tu) = block {
            seq.serialize_element(&FunctionCallItemView {
                kind: "function_call",
                call_id: &tu.id,
                name: &tu.name,
                arguments: JsonArgumentsView(&tu.input),
            })?;
        }
    }
    Ok(())
}

// ── Message 条目视图 ──────────────────────────────────────────────────────

#[derive(Serialize)]
struct TextRoleMessageItemView<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    role: &'static str,
    content: [InputTextPartView<'a>; 1],
}

impl<'a> TextRoleMessageItemView<'a> {
    const fn new(role: &'static str, text: &'a str) -> Self {
        Self {
            kind: "message",
            role,
            content: [InputTextPartView::new(text)],
        }
    }
}

#[derive(Serialize)]
struct UserInputMessageView<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    role: &'static str,
    content: InputContentSeqView<'a>,
}

impl<'a> UserInputMessageView<'a> {
    const fn new(parts: &'a [PromptContent]) -> Self {
        Self {
            kind: "message",
            role: "user",
            content: InputContentSeqView(parts),
        }
    }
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
            Self::Response(resp_id) => serializer.collect_str(&format_args!("msg_{resp_id}")),
        }
    }
}

#[derive(Serialize)]
struct EasyAssistantMessageView<'a, T: Serialize> {
    #[serde(rename = "type")]
    kind: &'static str,
    role: &'static str,
    content: &'a T,
    #[serde(skip_serializing_if = "Option::is_none")]
    phase: Option<&'static str>,
}

#[derive(Serialize)]
struct OutputAssistantMessageView<'a, T: Serialize> {
    #[serde(rename = "type")]
    kind: &'static str,
    id: MsgIdView<'a>,
    role: &'static str,
    status: &'static str,
    content: OutputPartsView<'a, T>,
    #[serde(skip_serializing_if = "Option::is_none")]
    phase: Option<&'static str>,
}

fn serialize_assistant_message<S: SerializeSeq, T: Serialize>(
    seq: &mut S,
    id: MsgIdView<'_>,
    text: Option<&T>,
    refusal: Option<&str>,
    phase: Option<AssistantPhase>,
) -> Result<(), S::Error> {
    let phase = responses_wire_phase(phase);
    match (text, refusal) {
        (Some(content), None) => seq.serialize_element(&EasyAssistantMessageView {
            kind: "message",
            role: "assistant",
            content,
            phase,
        }),
        _ => seq.serialize_element(&OutputAssistantMessageView {
            kind: "message",
            id,
            role: "assistant",
            status: "completed",
            content: OutputPartsView { text, refusal },
            phase,
        }),
    }
}

struct OutputPartsView<'a, T> {
    text: Option<&'a T>,
    refusal: Option<&'a str>,
}

impl<T: Serialize> Serialize for OutputPartsView<'_, T> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let len = usize::from(self.text.is_some()) + usize::from(self.refusal.is_some());
        let mut seq = serializer.serialize_seq(Some(len))?;
        if let Some(text) = self.text {
            seq.serialize_element(&OutputPartView::OutputText {
                text,
                annotations: &[],
            })?;
        }
        if let Some(refusal) = self.refusal {
            seq.serialize_element(&OutputPartView::<T>::Refusal { refusal })?;
        }
        seq.end()
    }
}

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum OutputPartView<'a, T: Serialize> {
    OutputText {
        text: &'a T,
        annotations: &'static [()],
    },
    Refusal {
        refusal: &'a str,
    },
}

// ── FunctionCall & FunctionCallOutput 条目 ────────────────────────────────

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

impl<'a> FunctionCallOutputItemView<'a> {
    fn new(item: &'a ToolResultItem) -> Self {
        Self {
            kind: "function_call_output",
            call_id: item.tool_call_id.as_str(),
            output: FunctionCallOutputBody(&item.content),
        }
    }
}

struct FunctionCallOutputBody<'a>(&'a [ToolExecOutput]);

impl Serialize for FunctionCallOutputBody<'_> {
    #[inline]
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        if let [ToolExecOutput::Text(t)] = self.0 {
            return serializer.serialize_str(t.as_str());
        }
        let has_rich = self
            .0
            .iter()
            .any(|part| matches!(part, ToolExecOutput::Image(_) | ToolExecOutput::File(_)));
        if has_rich {
            let mut seq = serializer.serialize_seq(Some(self.0.len()))?;
            for part in self.0 {
                match part {
                    ToolExecOutput::Text(t) => {
                        seq.serialize_element(&InputTextPartView::new(&t.text))?;
                    }
                    ToolExecOutput::Image(img) => {
                        seq.serialize_element(&InputImagePartView::new(img))?;
                    }
                    ToolExecOutput::File(file) => {
                        seq.serialize_element(&InputFilePartView::new(file))?;
                    }
                }
            }
            seq.end()
        } else {
            join_text(
                self.0.iter().filter_map(|part| match part {
                    ToolExecOutput::Text(t) => Some(t.as_str()),
                    ToolExecOutput::Image(_) | ToolExecOutput::File(_) => None,
                }),
                "\n",
            )
            .serialize(serializer)
        }
    }
}

// ── 多模态 Input 内容块 ───────────────────────────────────────────────────

fn responses_user_part_is_sendable(part: &PromptContent) -> bool {
    !matches!(part, PromptContent::Audio(_) | PromptContent::Video(_))
}

struct InputContentSeqView<'a>(&'a [PromptContent]);

impl Serialize for InputContentSeqView<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut seq = serializer.serialize_seq(None)?;
        for part in self.0 {
            match part {
                PromptContent::Text(t) => seq.serialize_element(&InputTextPartView::new(&t.text))?,
                PromptContent::Image(img) => seq.serialize_element(&InputImagePartView::new(img))?,
                PromptContent::File(file) => seq.serialize_element(&InputFilePartView::new(file))?,
                PromptContent::Audio(_) | PromptContent::Video(_) => {}
            }
        }
        seq.end()
    }
}

#[derive(Serialize)]
struct InputTextPartView<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    text: &'a str,
}

impl<'a> InputTextPartView<'a> {
    const fn new(text: &'a str) -> Self {
        Self {
            kind: "input_text",
            text,
        }
    }
}

#[derive(Serialize)]
struct InputImageUrlPart<U: Serialize> {
    #[serde(rename = "type")]
    kind: &'static str,
    image_url: U,
    detail: ImageDetail,
}

#[derive(Serialize)]
struct InputImageFilePart<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    file_id: &'a str,
    detail: ImageDetail,
}

struct InputImagePartView<'a>(&'a Image);

impl<'a> InputImagePartView<'a> {
    const fn new(image: &'a Image) -> Self {
        Self(image)
    }
}

impl Serialize for InputImagePartView<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let detail = self.0.detail.unwrap_or(ImageDetail::Auto);
        match &self.0.source {
            ImageSource::Base64(img) => InputImageUrlPart {
                kind: "input_image",
                image_url: Base64DataUrlView {
                    mime: img.media_type.as_mime(),
                    data: &img.data,
                },
                detail,
            }
            .serialize(serializer),
            ImageSource::Url(url) => InputImageUrlPart {
                kind: "input_image",
                image_url: url.as_str(),
                detail,
            }
            .serialize(serializer),
            ImageSource::FileId(fid) => InputImageFilePart {
                kind: "input_image",
                file_id: fid.as_str(),
                detail,
            }
            .serialize(serializer),
        }
    }
}

#[derive(Serialize)]
struct InputFilePartView<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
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

impl<'a> InputFilePartView<'a> {
    fn new(file: &'a File) -> Self {
        Self {
            kind: "input_file",
            file_id: file.file_id.as_ref().map(FileId::as_str),
            filename: file.filename.as_deref(),
            file_data: file.file_data.as_deref(),
            file_url: file.file_url.as_ref().map(MediaUrl::as_str),
            detail: file.detail.as_deref(),
        }
    }
}
