//! `OpenAI` Responses `input` 序列、前置校验、消息与多模态内容块零拷贝视图。

use aelita_types::anthropic::MessagesContentBlock;
use aelita_types::basic_types::{
    ContentBlock, File, Image, ImageDetail, ImageSource, ToolExecOutput,
};
use aelita_types::context::{AssistantItem, CompactionPayload, ConversationItem, ReasoningItem};
use aelita_types::id::{EndpointUrl, FileId, MediaUrl, ResponseId};
use aelita_types::openai::responses::{
    CompactContentBlock, CompactItem, CompactMessageContent, OutputItem,
};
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
    pub(super) system_range: Option<(usize, usize)>,
}

pub(super) fn scan_responses_items<E: SerializeError>(
    items: &[ConversationItem],
    endpoint_url: Option<&EndpointUrl>,
    detect_reasoning: bool,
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
            ConversationItem::Reasoning(ReasoningItem::Responses(_)) if detect_reasoning => {
                scan.has_reasoning = true
            }
            ConversationItem::ResponsesOutput(h) if detect_reasoning && !scan.has_reasoning => {
                if h.output
                    .iter()
                    .any(|o| matches!(o, OutputItem::Reasoning(_)))
                {
                    scan.has_reasoning = true;
                }
            }
            ConversationItem::Compaction(c) => {
                if matches!(
                    resolve_compaction(c, ApiProtocol::OpenAiResponses, endpoint_url),
                    CompactionResolution::IncompatibleNative
                ) {
                    return Err(E::custom(
                        "Responses cannot consume native compaction state from another protocol without fallback summary",
                    ));
                }
            }
            ConversationItem::Assistant(a) => {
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
                            scan.has_reasoning = true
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
                ConversationItem::User(u) => {
                    if u.prompt
                        .content
                        .iter()
                        .any(|p| !matches!(p, PromptContent::Audio(_) | PromptContent::Video(_)))
                    {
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
                    })?
                }
                ConversationItem::Reasoning(ReasoningItem::Responses(n))
                    if self.reasoning_replay =>
                {
                    seq.serialize_element(&ReasoningReplay::new(n))?
                }
                ConversationItem::System(_) | ConversationItem::Reasoning(_) => {}
                ConversationItem::Assistant(a) => {
                    serialize_assistant_item(&mut seq, a, self.reasoning_replay, self.endpoint_url)?
                }
                ConversationItem::BackendToolCall(btc) => {
                    serialize_backend_tool_call(&mut seq, btc)?
                }
                ConversationItem::ResponsesOutput(h) => {
                    for o in h.output.iter() {
                        serialize_responses_output_item(&mut seq, o, self.reasoning_replay)?;
                    }
                }
                ConversationItem::MessagesPause(p) => {
                    serialize_anthropic_blocks_as_responses(&mut seq, &p.content, None)?
                }
                ConversationItem::Compaction(c) => {
                    match resolve_compaction(c, ApiProtocol::OpenAiResponses, self.endpoint_url) {
                        CompactionResolution::NativeResponses(out) => {
                            for ci in out {
                                validate_compact_item::<S::Error>(ci)?;
                                seq.serialize_element(ci)?;
                            }
                        }
                        CompactionResolution::Summary(s) => {
                            seq.serialize_element(&RoleMessageItemView {
                                kind: "message",
                                role: "developer",
                                content: [InputPartView::InputText { text: s.as_str() }],
                                phase: None,
                            })?
                        }
                        _ => {}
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
    let (mut has_cmp, mut has_think, mut has_text, mut has_tool, mut refusal) =
        (false, false, false, false, None);
    for block in &a.content {
        match block {
            ContentBlock::Compaction(_) => has_cmp = true,
            ContentBlock::Thinking(t) if t.responses.is_some() => has_think = true,
            ContentBlock::Text(t) if non_blank(t.as_str()).is_some() => has_text = true,
            ContentBlock::Refusal(r) if !r.refusal.is_empty() => refusal = Some(r.as_str()),
            ContentBlock::ToolUse(_) => has_tool = true,
            _ => {}
        }
    }
    if !(has_cmp || (reasoning_replay && has_think) || has_text || refusal.is_some() || has_tool)
        && let Some(blocks) = a.messages_content.as_deref()
    {
        return serialize_anthropic_blocks_as_responses(seq, blocks, a.phase);
    }
    if has_cmp {
        for block in &a.content {
            if let ContentBlock::Compaction(s) = block
                && native_compaction_matches_endpoint(s, ApiProtocol::OpenAiResponses, endpoint_url)
                && let CompactionPayload::Responses { output } = &s.payload
            {
                for ci in output {
                    validate_compact_item::<S::Error>(ci)?;
                    seq.serialize_element(ci)?;
                }
            }
        }
    }
    if reasoning_replay && has_think {
        for block in &a.content {
            if let ContentBlock::Thinking(t) = block
                && let Some(n) = t.responses.as_ref()
            {
                seq.serialize_element(&ReasoningReplay::new(n))?;
            }
        }
    }
    if has_text || refusal.is_some() {
        let id =
            a.id.as_ref()
                .map_or(MsgIdView::Response(a.response_id), |pid| {
                    MsgIdView::Provider(pid.as_str())
                });
        if has_text {
            let joined = join_text(
                a.content.iter().filter_map(|b| match b {
                    ContentBlock::Text(t) => non_blank(t.as_str()),
                    _ => None,
                }),
                "\n",
            );
            serialize_assistant_message(seq, id, Some(&joined), refusal, a.phase)?;
        } else {
            serialize_assistant_message::<S, &str>(seq, id, None, refusal, a.phase)?;
        }
    }
    if has_tool {
        for block in &a.content {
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
        blocks.iter().filter_map(|b| match b {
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
        (Some(content), None) => seq.serialize_element(&RoleMessageItemView {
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
        let mut seq = serializer.serialize_seq(Some(
            usize::from(self.text.is_some()) + usize::from(self.refusal.is_some()),
        ))?;
        if let Some(text) = self.text {
            seq.serialize_element(&OutputPartView::OutputText {
                text,
                annotations: &[],
                logprobs: &[],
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
        logprobs: &'static [()],
    },
    Refusal {
        refusal: &'a str,
    },
}

fn validate_compact_content<E: SerializeError>(content: &CompactMessageContent) -> Result<(), E> {
    let CompactMessageContent::Blocks(blocks) = content else {
        return Ok(());
    };
    for block in blocks {
        if matches!(
            block,
            CompactContentBlock::InputAudio { .. } | CompactContentBlock::InputVideo { .. }
        ) {
            return Err(E::custom(
                "OpenAI Responses compaction replay does not support input_audio or input_video blocks",
            ));
        }
    }
    Ok(())
}

fn validate_compact_item<E: SerializeError>(item: &CompactItem) -> Result<(), E> {
    match item {
        CompactItem::Message { content, .. } | CompactItem::FunctionCallOutput { output: content, .. } => {
            validate_compact_content(content)
        }
        _ => Ok(()),
    }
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
        if let [ToolExecOutput::Text(t)] = self.0 {
            return serializer.serialize_str(t.as_str());
        }
        if self
            .0
            .iter()
            .any(|p| matches!(p, ToolExecOutput::Image(_) | ToolExecOutput::File(_)))
        {
            let mut seq = serializer.serialize_seq(Some(self.0.len()))?;
            for part in self.0 {
                match part {
                    ToolExecOutput::Text(t) => {
                        seq.serialize_element(&InputPartView::InputText { text: &t.text })?
                    }
                    ToolExecOutput::Image(img) => {
                        seq.serialize_element(&InputPartView::from_image(img))?
                    }
                    ToolExecOutput::File(f) => {
                        seq.serialize_element(&InputPartView::from_file(f))?
                    }
                }
            }
            seq.end()
        } else {
            join_text(
                self.0.iter().filter_map(|p| match p {
                    ToolExecOutput::Text(t) => Some(t.as_str()),
                    _ => None,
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
                    seq.serialize_element(&InputPartView::InputText { text: &t.text })?
                }
                PromptContent::Image(img) => {
                    seq.serialize_element(&InputPartView::from_image(img))?
                }
                PromptContent::File(f) => seq.serialize_element(&InputPartView::from_file(f))?,
                PromptContent::Audio(_) | PromptContent::Video(_) => {}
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
#[serde(tag = "type", rename_all = "snake_case")]
#[allow(clippy::enum_variant_names)]
enum InputPartView<'a> {
    InputText {
        text: &'a str,
    },
    InputImage {
        #[serde(skip_serializing_if = "Option::is_none")]
        image_url: Option<ImageUrlValue<'a>>,
        #[serde(skip_serializing_if = "Option::is_none")]
        file_id: Option<&'a str>,
        detail: ImageDetail,
    },
    InputFile {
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
    },
}

impl<'a> InputPartView<'a> {
    fn from_image(img: &'a Image) -> Self {
        let detail = img.detail.unwrap_or(ImageDetail::Auto);
        match &img.source {
            ImageSource::Base64(b) => Self::InputImage {
                image_url: Some(ImageUrlValue::Base64(Base64DataUrlView {
                    mime: b.media_type.as_mime(),
                    data: &b.data,
                })),
                file_id: None,
                detail,
            },
            ImageSource::Url(u) => Self::InputImage {
                image_url: Some(ImageUrlValue::Url(u.as_str())),
                file_id: None,
                detail,
            },
            ImageSource::FileId(f) => Self::InputImage {
                image_url: None,
                file_id: Some(f.as_str()),
                detail,
            },
        }
    }
    fn from_file(f: &'a File) -> Self {
        Self::InputFile {
            file_id: f.file_id.as_ref().map(FileId::as_str),
            filename: f.filename.as_deref(),
            file_data: f.file_data.as_deref(),
            file_url: f.file_url.as_ref().map(MediaUrl::as_str),
            detail: f.detail.as_deref(),
        }
    }
}
