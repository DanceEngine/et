//! `OpenAI` Chat Completions 消息序列、多模态部分与工具结果媒体提取视图。

use aelita_protocol::openai::completions::input::ChatCompletionMessageParam;
use aelita_types::basic_types::{
    ContentBlock, File, Image, ImageDetail, ImageSource, ToolExecOutput,
};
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
    pub(super) body: ChatMessagesBody<'a>,
    pub(super) system: Option<&'a SystemPrompt>,
    pub(super) system_role: &'static str,
    pub(super) endpoint_url: Option<&'a EndpointUrl>,
}

pub(super) enum ChatMessagesBody<'a> {
    Projected(&'a [ConversationItem]),
    Override(&'a [ChatCompletionMessageParam]),
}

fn is_compaction_block(block: &ContentBlock) -> bool {
    match block {
        ContentBlock::Compaction(_) => true,
        ContentBlock::Text(_)
        | ContentBlock::Image(_)
        | ContentBlock::Audio(_)
        | ContentBlock::Video(_)
        | ContentBlock::File(_)
        | ContentBlock::Thinking(_)
        | ContentBlock::RedactedThinking(_)
        | ContentBlock::ToolUse(_)
        | ContentBlock::ToolResult(_)
        | ContentBlock::Refusal(_) => false,
    }
}

fn validate_image<E: SerializeError>(image: &Image) -> Result<(), E> {
    match &image.source {
        ImageSource::FileId(_) => Err(E::custom(
            "OpenAI Chat Completions image_url does not support bare file_id",
        )),
        ImageSource::Base64(_) | ImageSource::Url(_) => Ok(()),
    }
}

/// 检查已有消息能否投影到 Chat，工具调用与回执由上层会话维护。
pub(super) fn validate_and_check_chat_items<E: SerializeError>(
    items: &[ConversationItem],
    endpoint_url: Option<&EndpointUrl>,
) -> Result<bool, E> {
    let mut has_message = false;
    let mut iter = FlatItemIter::new(items);
    while let Some((start, item)) = iter.next_with_checkpoint() {
        match item {
            ConversationItem::System(sys) => has_message |= non_blank(&sys.content).is_some(),
            ConversationItem::Compaction(c) => {
                match resolve_compaction(c, ApiProtocol::OpenAiChatCompletions, endpoint_url) {
                    CompactionResolution::Summary(_) => has_message = true,
                    CompactionResolution::IncompatibleNative => {
                        return Err(E::custom(
                            "OpenAI Chat Completions cannot consume native compaction state without portable summary",
                        ));
                    }
                    CompactionResolution::NativeResponses(_)
                    | CompactionResolution::NativeAnthropic(_)
                    | CompactionResolution::Empty => {}
                }
            }
            ConversationItem::Assistant(a) if a.content.iter().any(is_compaction_block) => {
                return Err(E::custom(
                    "OpenAI Chat Completions cannot consume native compaction block",
                ));
            }
            ConversationItem::Assistant(_)
            | ConversationItem::MessagesPause(_)
            | ConversationItem::BackendToolCall(_) => {
                if !has_message {
                    has_message = TurnSummary::scan(&start, 1).is_sendable();
                }
            }
            ConversationItem::ToolResult(result) => {
                has_message = true;
                for part in &result.content {
                    match part {
                        ToolExecOutput::Image(image) => validate_image(image)?,
                        ToolExecOutput::Text(_) | ToolExecOutput::File(_) => {}
                    }
                }
            }
            ConversationItem::User(user) => {
                for part in &user.prompt.content {
                    match part {
                        PromptContent::Image(image) => validate_image(image)?,
                        PromptContent::Audio(audio)
                            if audio.format.as_ref() != "wav" && audio.format.as_ref() != "mp3" =>
                        {
                            return Err(E::custom(
                                "OpenAI Chat Completions input_audio.format must be \"wav\" or \"mp3\"",
                            ));
                        }
                        PromptContent::Text(_)
                        | PromptContent::Audio(_)
                        | PromptContent::Video(_)
                        | PromptContent::File(_) => {}
                    }
                    has_message |= chat_user_part_is_sendable(part);
                }
            }
            ConversationItem::Reasoning(_) | ConversationItem::ResponsesOutput(_) => {}
        }
    }
    Ok(has_message)
}

impl Serialize for OpenAIMessagesView<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut seq = serializer.serialize_seq(None)?;
        for text in self
            .system
            .into_iter()
            .flat_map(|sp| sp.segments.iter())
            .filter_map(|segment| non_blank(&segment.content))
        {
            seq.serialize_element(&RoleMessageView {
                role: self.system_role,
                content: [ChatPartView::Text(ChatTextPart { text })],
            })?;
        }
        let items = match &self.body {
            ChatMessagesBody::Override(messages) => {
                for message in *messages {
                    seq.serialize_element(message)?;
                }
                return seq.end();
            }
            ChatMessagesBody::Projected(items) => *items,
        };
        let mut iter = FlatItemIter::new(items);
        while let Some((start, item)) = iter.next_with_checkpoint() {
            match item {
                ConversationItem::System(sys) => {
                    let Some(text) = non_blank(&sys.content) else {
                        continue;
                    };
                    seq.serialize_element(&RoleMessageView {
                        role: self.system_role,
                        content: [ChatPartView::Text(ChatTextPart { text })],
                    })?;
                }
                ConversationItem::Compaction(c) => {
                    let CompactionResolution::Summary(summary) = resolve_compaction(
                        c,
                        ApiProtocol::OpenAiChatCompletions,
                        self.endpoint_url,
                    ) else {
                        continue;
                    };
                    seq.serialize_element(&RoleMessageView {
                        role: self.system_role,
                        content: [ChatPartView::Text(ChatTextPart {
                            text: summary.as_str(),
                        })],
                    })?;
                }
                ConversationItem::User(user) => {
                    if user.prompt.content.iter().any(chat_user_part_is_sendable) {
                        seq.serialize_element(&RoleMessageView {
                            role: "user",
                            content: UserContentSeqView(&user.prompt.content),
                        })?;
                    }
                }
                ConversationItem::ToolResult(_) => {
                    // 连续的工具回执先输出文本，媒体统一附在随后的用户消息中。
                    let len = collect_tool_result_run(&mut iter);
                    let mut has_media = false;
                    for result in start.clone().take(len).filter_map(tool_result) {
                        seq.serialize_element(&ToolMessageView {
                            role: "tool",
                            tool_call_id: result.tool_call_id.as_str(),
                            content: ToolTextContentView(&result.content),
                        })?;
                        has_media |= result.content.iter().any(tool_output_is_chat_media);
                    }
                    if has_media {
                        seq.serialize_element(&RoleMessageView {
                            role: "user",
                            content: ToolResultMediaSeqView(start, len),
                        })?;
                    }
                }
                ConversationItem::Reasoning(_) => {
                    let len = collect_reasoning_turn(&mut iter);
                    let summary = TurnSummary::scan(&start, len);
                    if summary.is_sendable() {
                        seq.serialize_element(&AssistantTurnView {
                            start,
                            len,
                            summary,
                        })?;
                    }
                }
                ConversationItem::Assistant(_)
                | ConversationItem::MessagesPause(_)
                | ConversationItem::BackendToolCall(_) => {
                    let summary = TurnSummary::scan(&start, 1);
                    if summary.is_sendable() {
                        seq.serialize_element(&AssistantTurnView {
                            start,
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

fn tool_result(item: &ConversationItem) -> Option<&ToolResultItem> {
    match item {
        ConversationItem::ToolResult(result) => Some(result),
        ConversationItem::System(_)
        | ConversationItem::User(_)
        | ConversationItem::Assistant(_)
        | ConversationItem::Reasoning(_)
        | ConversationItem::Compaction(_)
        | ConversationItem::MessagesPause(_)
        | ConversationItem::BackendToolCall(_)
        | ConversationItem::ResponsesOutput(_) => None,
    }
}

fn collect_tool_result_run(iter: &mut FlatItemIter<'_>) -> usize {
    let mut len = 1;
    while let Some((checkpoint, item)) = iter.next_with_checkpoint() {
        if tool_result(item).is_none() {
            *iter = checkpoint;
            break;
        }
        len += 1;
    }
    len
}

fn collect_reasoning_turn(iter: &mut FlatItemIter<'_>) -> usize {
    let mut len = 1;
    while let Some((checkpoint, item)) = iter.next_with_checkpoint() {
        match item {
            ConversationItem::Reasoning(_) => len += 1,
            ConversationItem::Assistant(_) | ConversationItem::MessagesPause(_) => {
                len += 1;
                break;
            }
            ConversationItem::System(_)
            | ConversationItem::User(_)
            | ConversationItem::ToolResult(_)
            | ConversationItem::Compaction(_)
            | ConversationItem::BackendToolCall(_)
            | ConversationItem::ResponsesOutput(_) => {
                *iter = checkpoint;
                break;
            }
        }
    }
    len
}

fn chat_file_is_sendable(file: &File) -> bool {
    file.file_id
        .as_ref()
        .is_some_and(|id| !id.as_str().is_empty())
        || file
            .file_data
            .as_deref()
            .is_some_and(|data| !data.is_empty())
}

fn chat_user_part_is_sendable(part: &PromptContent) -> bool {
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
                    seq.serialize_element(&ChatPartView::Text(ChatTextPart { text: &t.text }))?;
                }
                PromptContent::Image(img) => {
                    seq.serialize_element(&ChatPartView::ImageUrl(ChatImageUrlPart {
                        image_url: ImageUrlView(img),
                    }))?;
                }
                PromptContent::Audio(a) => {
                    seq.serialize_element(&ChatPartView::InputAudio(ChatInputAudioPart {
                        input_audio: AudioPayloadView {
                            data: a.data.as_ref(),
                            format: a.format.as_ref(),
                        },
                    }))?;
                }
                PromptContent::File(f) if chat_file_is_sendable(f) => {
                    seq.serialize_element(&ChatPartView::from_file(f))?;
                }
                PromptContent::File(_) | PromptContent::Video(_) => {
                    // 无有效 `file_id`/`file_data` 的文件及视频输入在 Chat Completions 中跳过。
                }
            }
        }
        seq.end()
    }
}

#[derive(Serialize)]
struct ChatTextPart<'a> {
    text: &'a str,
}

#[derive(Serialize)]
struct ChatImageUrlPart<'a> {
    image_url: ImageUrlView<'a>,
}

#[derive(Serialize)]
struct ChatInputAudioPart<'a> {
    input_audio: AudioPayloadView<'a>,
}

#[derive(Serialize)]
struct ChatFilePart<'a> {
    file: FilePayloadView<'a>,
}

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum ChatPartView<'a> {
    Text(ChatTextPart<'a>),
    ImageUrl(ChatImageUrlPart<'a>),
    InputAudio(ChatInputAudioPart<'a>),
    File(ChatFilePart<'a>),
}

impl<'a> ChatPartView<'a> {
    fn from_file(f: &'a File) -> Self {
        Self::File(ChatFilePart {
            file: FilePayloadView {
                file_id: f
                    .file_id
                    .as_ref()
                    .map(FileId::as_str)
                    .filter(|s| !s.is_empty()),
                filename: f.filename.as_deref().filter(|s| !s.is_empty()),
                file_data: f.file_data.as_deref().filter(|s| !s.is_empty()),
            },
        })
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
        match self.0 {
            [ToolExecOutput::Text(t)] => serializer.serialize_str(t.as_str()),
            _ => join_text(
                self.0.iter().filter_map(|p| match p {
                    ToolExecOutput::Text(t) => Some(t.as_str()),
                    ToolExecOutput::Image(_) | ToolExecOutput::File(_) => None,
                }),
                "\n",
            )
            .serialize(serializer),
        }
    }
}

struct ToolResultMediaSeqView<'a>(FlatItemIter<'a>, usize);

impl Serialize for ToolResultMediaSeqView<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut seq = serializer.serialize_seq(None)?;
        for tr in self.0.clone().take(self.1).filter_map(tool_result) {
            for part in &tr.content {
                match part {
                    ToolExecOutput::Image(img) => {
                        seq.serialize_element(&ChatPartView::ImageUrl(ChatImageUrlPart {
                            image_url: ImageUrlView(img),
                        }))?;
                    }
                    ToolExecOutput::File(f) if chat_file_is_sendable(f) => {
                        seq.serialize_element(&ChatPartView::from_file(f))?;
                    }
                    ToolExecOutput::Text(_) | ToolExecOutput::File(_) => {
                        // 文本已在 `tool` 消息发出；空来源文件跳过。
                    }
                }
            }
        }
        seq.end()
    }
}
