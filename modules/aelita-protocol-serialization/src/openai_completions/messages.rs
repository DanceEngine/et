//! `OpenAI` Chat Completions 消息序列、多模态部分与工具结果媒体提取视图。

use aelita_types::basic_types::{Audio, File, Image, ImageDetail, ImageSource, ToolExecOutput};
use aelita_types::context::{ConversationItem, ToolResultItem};
use aelita_types::id::{EndpointUrl, FileId};
use aelita_types::prompt::{PromptContent, SystemPrompt};
use aelita_types::protocol::ApiProtocol;
use serde::{
    Serialize, Serializer,
    ser::{Error as SerializeError, SerializeSeq},
};

use crate::common::{
    Base64DataUrlView, CompactionResolution, FlatItemIter, join_text, non_blank, resolve_compaction,
};

use super::assistant::{AssistantTurnView, TurnSummary};

pub(super) struct OpenAIMessagesView<'a> {
    pub(super) items: &'a [ConversationItem],
    pub(super) system: Option<&'a SystemPrompt>,
    pub(super) system_role: &'static str,
    pub(super) endpoint_url: Option<&'a EndpointUrl>,
}

impl Serialize for OpenAIMessagesView<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut seq = serializer.serialize_seq(None)?;

        if let Some(sp) = self.system {
            for seg in sp.segments.iter() {
                if let Some(text) = non_blank(&seg.content) {
                    seq.serialize_element(&SystemRoleMessageView::new(self.system_role, text))?;
                }
            }
        }

        let mut iter = FlatItemIter::new(self.items);
        while let Some((checkpoint, item)) = iter.next_with_checkpoint() {
            match item {
                ConversationItem::System(sys) => {
                    if let Some(text) = non_blank(&sys.content) {
                        seq.serialize_element(&SystemRoleMessageView::new(
                            self.system_role,
                            text,
                        ))?;
                    }
                }
                ConversationItem::Compaction(compaction) => {
                    if let CompactionResolution::Summary(summary) = resolve_compaction(
                        compaction,
                        ApiProtocol::OpenAiChatCompletions,
                        self.endpoint_url,
                    ) {
                        seq.serialize_element(&SystemRoleMessageView::new(
                            self.system_role,
                            summary.as_str(),
                        ))?;
                    }
                }
                ConversationItem::User(user) => {
                    if user.prompt.content.iter().any(chat_user_part_is_sendable) {
                        seq.serialize_element(&UserMessageView::new(&user.prompt.content))?;
                    }
                }
                ConversationItem::ToolResult(_) => {
                    let run_len = collect_tool_result_run(&mut iter);
                    let mut has_media = false;
                    for run_item in checkpoint.clone().take(run_len) {
                        if let ConversationItem::ToolResult(tr) = run_item {
                            seq.serialize_element(&ToolMessageView::new(tr))?;
                            has_media |= tr.content.iter().any(tool_output_is_chat_media);
                        }
                    }
                    if has_media {
                        seq.serialize_element(&ToolResultMediaUserMessageView::new(
                            checkpoint, run_len,
                        ))?;
                    }
                }
                ConversationItem::Reasoning(_) => {
                    let len = collect_reasoning_turn(&mut iter);
                    let summary = TurnSummary::scan(&checkpoint, len);
                    if summary.is_sendable() {
                        seq.serialize_element(&AssistantTurnView {
                            start: checkpoint,
                            len,
                            summary,
                        })?;
                    }
                }
                ConversationItem::Assistant(_)
                | ConversationItem::MessagesPause(_)
                | ConversationItem::BackendToolCall(_) => {
                    let summary = TurnSummary::scan(&checkpoint, 1);
                    if summary.is_sendable() {
                        seq.serialize_element(&AssistantTurnView {
                            start: checkpoint,
                            len: 1,
                            summary,
                        })?;
                    }
                }
                ConversationItem::ResponsesOutput(_) => {}
            }
        }

        seq.end()
    }
}

fn collect_tool_result_run(iter: &mut FlatItemIter<'_>) -> usize {
    let mut len = 1usize;
    while let Some((next_cp, next_item)) = iter.next_with_checkpoint() {
        if matches!(next_item, ConversationItem::ToolResult(_)) {
            len += 1;
        } else {
            *iter = next_cp;
            break;
        }
    }
    len
}

fn collect_reasoning_turn(iter: &mut FlatItemIter<'_>) -> usize {
    let mut len = 1usize;
    while let Some((next_cp, next_item)) = iter.next_with_checkpoint() {
        match next_item {
            ConversationItem::Reasoning(_) => len += 1,
            ConversationItem::Assistant(_) | ConversationItem::MessagesPause(_) => {
                len += 1;
                break;
            }
            _ => {
                *iter = next_cp;
                break;
            }
        }
    }
    len
}

// ── System / Developer 消息 ───────────────────────────────────────────────

#[derive(Serialize)]
struct SystemRoleMessageView<'a> {
    role: &'static str,
    content: [TextPartView<'a>; 1],
}

impl<'a> SystemRoleMessageView<'a> {
    const fn new(role: &'static str, text: &'a str) -> Self {
        Self {
            role,
            content: [TextPartView::new(text)],
        }
    }
}

#[derive(Serialize)]
struct TextPartView<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    text: &'a str,
}

impl<'a> TextPartView<'a> {
    const fn new(text: &'a str) -> Self {
        Self { kind: "text", text }
    }
}

// ── User 消息与多模态内容块 ───────────────────────────────────────────────

fn chat_file_is_sendable(file: &File) -> bool {
    file.file_id.is_some() || file.file_data.is_some()
}

pub(super) fn chat_user_part_is_sendable(part: &PromptContent) -> bool {
    match part {
        PromptContent::Text(_) | PromptContent::Image(_) | PromptContent::Audio(_) => true,
        PromptContent::File(file) => chat_file_is_sendable(file),
        PromptContent::Video(_) => false,
    }
}

#[derive(Serialize)]
struct UserMessageView<'a> {
    role: &'static str,
    content: UserContentSeqView<'a>,
}

impl<'a> UserMessageView<'a> {
    const fn new(content: &'a [PromptContent]) -> Self {
        Self {
            role: "user",
            content: UserContentSeqView(content),
        }
    }
}

struct UserContentSeqView<'a>(&'a [PromptContent]);

impl Serialize for UserContentSeqView<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut seq = serializer.serialize_seq(None)?;
        for part in self.0 {
            match part {
                PromptContent::Text(t) => seq.serialize_element(&TextPartView::new(&t.text))?,
                PromptContent::Image(img) => seq.serialize_element(&ImagePartView::new(img))?,
                PromptContent::Audio(audio) => seq.serialize_element(&AudioPartView::new(audio))?,
                PromptContent::File(file) if chat_file_is_sendable(file) => {
                    seq.serialize_element(&FilePartView::new(file))?;
                }
                PromptContent::File(_) | PromptContent::Video(_) => {}
            }
        }
        seq.end()
    }
}

#[derive(Serialize)]
struct ImagePartView<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    image_url: ImageUrlView<'a>,
}

impl<'a> ImagePartView<'a> {
    const fn new(image: &'a Image) -> Self {
        Self {
            kind: "image_url",
            image_url: ImageUrlView(image),
        }
    }
}

struct ImageUrlView<'a>(&'a Image);

#[derive(Serialize)]
struct ImageUrlPayload<U: Serialize> {
    url: U,
    #[serde(skip_serializing_if = "Option::is_none")]
    detail: Option<ImageDetail>,
}

impl Serialize for ImageUrlView<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match &self.0.source {
            ImageSource::Base64(b64) => ImageUrlPayload {
                url: Base64DataUrlView {
                    mime: b64.media_type.as_mime(),
                    data: &b64.data,
                },
                detail: self.0.detail,
            }
            .serialize(serializer),
            ImageSource::Url(url) => ImageUrlPayload {
                url: url.as_str(),
                detail: self.0.detail,
            }
            .serialize(serializer),
            ImageSource::FileId(_) => Err(S::Error::custom(
                "OpenAI Chat Completions image_url does not support bare file_id",
            )),
        }
    }
}

#[derive(Serialize)]
struct AudioPartView<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    input_audio: AudioPayloadView<'a>,
}

impl<'a> AudioPartView<'a> {
    fn new(audio: &'a Audio) -> Self {
        Self {
            kind: "input_audio",
            input_audio: AudioPayloadView {
                data: audio.data.as_ref(),
                format: audio.format.as_ref(),
            },
        }
    }
}

#[derive(Serialize)]
struct AudioPayloadView<'a> {
    data: &'a str,
    format: &'a str,
}

#[derive(Serialize)]
struct FilePartView<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    file: FilePayloadView<'a>,
}

impl<'a> FilePartView<'a> {
    fn new(file: &'a File) -> Self {
        Self {
            kind: "file",
            file: FilePayloadView {
                file_id: file.file_id.as_ref().map(FileId::as_str),
                filename: file.filename.as_deref(),
                file_data: file.file_data.as_deref(),
            },
        }
    }
}

#[derive(Serialize)]
struct FilePayloadView<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    file_id: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    filename: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    file_data: Option<&'a str>,
}

// ── Tool 消息与附带媒体提取 ───────────────────────────────────────────────

fn tool_output_is_chat_media(part: &ToolExecOutput) -> bool {
    match part {
        ToolExecOutput::Image(_) => true,
        ToolExecOutput::File(file) => chat_file_is_sendable(file),
        ToolExecOutput::Text(_) => false,
    }
}

#[derive(Serialize)]
struct ToolMessageView<'a> {
    role: &'static str,
    tool_call_id: &'a str,
    content: ToolTextContentView<'a>,
}

impl<'a> ToolMessageView<'a> {
    fn new(item: &'a ToolResultItem) -> Self {
        Self {
            role: "tool",
            tool_call_id: item.tool_call_id.as_str(),
            content: ToolTextContentView(&item.content),
        }
    }
}

struct ToolTextContentView<'a>(&'a [ToolExecOutput]);

impl Serialize for ToolTextContentView<'_> {
    #[inline]
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        if let [ToolExecOutput::Text(text)] = self.0 {
            return serializer.serialize_str(text.as_str());
        }
        join_text(
            self.0.iter().filter_map(|part| match part {
                ToolExecOutput::Text(text) => Some(text.as_str()),
                ToolExecOutput::Image(_) | ToolExecOutput::File(_) => None,
            }),
            "\n",
        )
        .serialize(serializer)
    }
}

#[derive(Serialize)]
struct ToolResultMediaUserMessageView<'a> {
    role: &'static str,
    content: ToolResultMediaSeqView<'a>,
}

impl<'a> ToolResultMediaUserMessageView<'a> {
    const fn new(start: FlatItemIter<'a>, len: usize) -> Self {
        Self {
            role: "user",
            content: ToolResultMediaSeqView(start, len),
        }
    }
}

struct ToolResultMediaSeqView<'a>(FlatItemIter<'a>, usize);

impl Serialize for ToolResultMediaSeqView<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut seq = serializer.serialize_seq(None)?;
        for item in self.0.clone().take(self.1) {
            if let ConversationItem::ToolResult(tr) = item {
                for part in &tr.content {
                    match part {
                        ToolExecOutput::Image(img) => {
                            seq.serialize_element(&ImagePartView::new(img))?;
                        }
                        ToolExecOutput::File(file) if chat_file_is_sendable(file) => {
                            seq.serialize_element(&FilePartView::new(file))?;
                        }
                        ToolExecOutput::Text(_) | ToolExecOutput::File(_) => {}
                    }
                }
            }
        }
        seq.end()
    }
}
