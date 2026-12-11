//! `OpenAI` Chat Completions 消息序列、多模态部分与工具结果媒体提取视图。

use aelita_types::basic_types::{File, Image, ImageDetail, ImageSource, ToolExecOutput};
use aelita_types::context::ConversationItem;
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
                    seq.serialize_element(&RoleMessageView {
                        role: self.system_role,
                        content: [ChatPartView::Text { text }],
                    })?;
                }
            }
        }
        let mut iter = FlatItemIter::new(self.items);
        while let Some((cp, item)) = iter.next_with_checkpoint() {
            match item {
                ConversationItem::System(sys) => {
                    if let Some(text) = non_blank(&sys.content) {
                        seq.serialize_element(&RoleMessageView {
                            role: self.system_role,
                            content: [ChatPartView::Text { text }],
                        })?;
                    }
                }
                ConversationItem::Compaction(c) => {
                    if let CompactionResolution::Summary(s) =
                        resolve_compaction(c, ApiProtocol::OpenAiChatCompletions, self.endpoint_url)
                    {
                        seq.serialize_element(&RoleMessageView {
                            role: self.system_role,
                            content: [ChatPartView::Text { text: s.as_str() }],
                        })?;
                    }
                }
                ConversationItem::User(u) => {
                    if u.prompt.content.iter().any(chat_user_part_is_sendable) {
                        seq.serialize_element(&RoleMessageView {
                            role: "user",
                            content: UserContentSeqView(&u.prompt.content),
                        })?;
                    }
                }
                ConversationItem::ToolResult(_) => {
                    let (run_len, mut has_media) = (collect_tool_result_run(&mut iter), false);
                    for run_item in cp.clone().take(run_len) {
                        if let ConversationItem::ToolResult(tr) = run_item {
                            seq.serialize_element(&ToolMessageView {
                                role: "tool",
                                tool_call_id: tr.tool_call_id.as_str(),
                                content: ToolTextContentView(&tr.content),
                            })?;
                            has_media |= tr.content.iter().any(tool_output_is_chat_media);
                        }
                    }
                    if has_media {
                        seq.serialize_element(&RoleMessageView {
                            role: "user",
                            content: ToolResultMediaSeqView(cp, run_len),
                        })?;
                    }
                }
                ConversationItem::Reasoning(_) => {
                    let len = collect_reasoning_turn(&mut iter);
                    let summary = TurnSummary::scan(&cp, len);
                    if summary.is_sendable() {
                        seq.serialize_element(&AssistantTurnView {
                            start: cp,
                            len,
                            summary,
                        })?;
                    }
                }
                ConversationItem::Assistant(_)
                | ConversationItem::MessagesPause(_)
                | ConversationItem::BackendToolCall(_) => {
                    let summary = TurnSummary::scan(&cp, 1);
                    if summary.is_sendable() {
                        seq.serialize_element(&AssistantTurnView {
                            start: cp,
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
    while let Some((cp, item)) = iter.next_with_checkpoint() {
        if matches!(item, ConversationItem::ToolResult(_)) {
            len += 1;
        } else {
            *iter = cp;
            break;
        }
    }
    len
}

fn collect_reasoning_turn(iter: &mut FlatItemIter<'_>) -> usize {
    let mut len = 1usize;
    while let Some((cp, item)) = iter.next_with_checkpoint() {
        match item {
            ConversationItem::Reasoning(_) => len += 1,
            ConversationItem::Assistant(_) | ConversationItem::MessagesPause(_) => {
                len += 1;
                break;
            }
            _ => {
                *iter = cp;
                break;
            }
        }
    }
    len
}

fn chat_file_is_sendable(file: &File) -> bool {
    file.file_id.as_ref().is_some_and(|id| !id.as_str().is_empty())
        || file.file_data.as_deref().is_some_and(|data| !data.is_empty())
}

pub(super) fn chat_user_part_is_sendable(part: &PromptContent) -> bool {
    match part {
        PromptContent::Text(_) | PromptContent::Image(_) | PromptContent::Audio(_) => true,
        PromptContent::File(f) => chat_file_is_sendable(f),
        PromptContent::Video(_) => false,
    }
}

fn tool_output_is_chat_media(part: &ToolExecOutput) -> bool {
    match part {
        ToolExecOutput::Image(_) => true,
        ToolExecOutput::File(f) => chat_file_is_sendable(f),
        ToolExecOutput::Text(_) => false,
    }
}

#[derive(Serialize)]
struct RoleMessageView<C: Serialize> {
    role: &'static str,
    content: C,
}

struct UserContentSeqView<'a>(&'a [PromptContent]);

impl Serialize for UserContentSeqView<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut seq = serializer.serialize_seq(None)?;
        for part in self.0 {
            match part {
                PromptContent::Text(t) => {
                    seq.serialize_element(&ChatPartView::Text { text: &t.text })?
                }
                PromptContent::Image(img) => seq.serialize_element(&ChatPartView::ImageUrl {
                    image_url: ImageUrlView(img),
                })?,
                PromptContent::Audio(a) => seq.serialize_element(&ChatPartView::InputAudio {
                    input_audio: AudioPayloadView {
                        data: a.data.as_ref(),
                        format: a.format.as_ref(),
                    },
                })?,
                PromptContent::File(f) if chat_file_is_sendable(f) => {
                    seq.serialize_element(&ChatPartView::from_file(f))?
                }
                PromptContent::File(_) | PromptContent::Video(_) => {}
            }
        }
        seq.end()
    }
}

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum ChatPartView<'a> {
    Text { text: &'a str },
    ImageUrl { image_url: ImageUrlView<'a> },
    InputAudio { input_audio: AudioPayloadView<'a> },
    File { file: FilePayloadView<'a> },
}

impl<'a> ChatPartView<'a> {
    fn from_file(f: &'a File) -> Self {
        Self::File {
            file: FilePayloadView {
                file_id: f.file_id.as_ref().map(FileId::as_str),
                filename: f.filename.as_deref(),
                file_data: f.file_data.as_deref(),
            },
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
            ImageSource::Base64(b) => ImageUrlPayload {
                url: Base64DataUrlView {
                    mime: b.media_type.as_mime(),
                    data: &b.data,
                },
                detail: self.0.detail,
            }
            .serialize(serializer),
            ImageSource::Url(u) => ImageUrlPayload {
                url: u.as_str(),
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
struct AudioPayloadView<'a> {
    data: &'a str,
    format: &'a str,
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

#[derive(Serialize)]
struct ToolMessageView<'a> {
    role: &'static str,
    tool_call_id: &'a str,
    content: ToolTextContentView<'a>,
}

struct ToolTextContentView<'a>(&'a [ToolExecOutput]);

impl Serialize for ToolTextContentView<'_> {
    #[inline]
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        if let [ToolExecOutput::Text(t)] = self.0 {
            return serializer.serialize_str(t.as_str());
        }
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

struct ToolResultMediaSeqView<'a>(FlatItemIter<'a>, usize);

impl Serialize for ToolResultMediaSeqView<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut seq = serializer.serialize_seq(None)?;
        for item in self.0.clone().take(self.1) {
            if let ConversationItem::ToolResult(tr) = item {
                for part in &tr.content {
                    match part {
                        ToolExecOutput::Image(img) => {
                            seq.serialize_element(&ChatPartView::ImageUrl {
                                image_url: ImageUrlView(img),
                            })?
                        }
                        ToolExecOutput::File(f) if chat_file_is_sendable(f) => {
                            seq.serialize_element(&ChatPartView::from_file(f))?
                        }
                        ToolExecOutput::Text(_) | ToolExecOutput::File(_) => {}
                    }
                }
            }
        }
        seq.end()
    }
}
