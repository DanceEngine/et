//! `OpenAI` Chat Completions 消息序列、多模态部分与工具结果媒体提取视图。

use aelita_protocol::openai::completions::input::ChatCompletionMessageParam;
use aelita_types::basic_types::{
    Audio, ContentBlock, File, Image, ImageDetail, ImageSource, ToolExecOutput,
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
use crate::openai_common::{OpenAiTextPart, PromptCacheBreakpoint};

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

// Chat 的 image_url 只接受 URL 或内联图片。其他附件不影响同条消息里的文本。
fn chat_image_is_sendable(image: &Image) -> bool {
    match &image.source {
        ImageSource::FileId(_) => false,
        ImageSource::Base64(_) | ImageSource::Url(_) => true,
    }
}

/// 按实际发送的消息检查 Chat 历史，连续工具回执与调用按 ID 配对。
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
                let summary = TurnSummary::scan(&start, 1);
                has_message |= summary.is_sendable();
                if summary.has_tool_calls {
                    let replies = iter.clone();
                    let len = collect_tool_result_run(&mut iter, endpoint_url);
                    let ids = replies
                        .take(len)
                        .filter_map(tool_result)
                        .map(|tr| tr.tool_call_id.as_str());
                    super::validate::validate_tool_exchange::<E>(
                        TurnSummary::tool_ids(start),
                        ids,
                    )?;
                }
            }
            ConversationItem::ToolResult(_) => {
                return Err(E::custom("Chat tool reply has no preceding assistant call"));
            }
            ConversationItem::User(user) => {
                has_message |= user.prompt.content.iter().any(chat_user_part_is_sendable);
            }
            ConversationItem::Reasoning(_) | ConversationItem::ResponsesOutput(_) => {}
        }
    }
    Ok(has_message)
}

impl Serialize for OpenAIMessagesView<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut seq = serializer.serialize_seq(None)?;
        for segment in self.system.into_iter().flat_map(|sp| sp.segments.iter()) {
            let Some(text) = non_blank(&segment.content) else {
                continue;
            };
            seq.serialize_element(&RoleMessageView {
                role: self.system_role,
                content: [OpenAiTextPart::chat(text, segment.cache_control.is_some())],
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
                        content: [OpenAiTextPart::chat(text, sys.cache_control.is_some())],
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
                        content: [OpenAiTextPart::chat(summary.as_str(), false)],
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
                    let len = 1 + collect_tool_result_run(&mut iter, self.endpoint_url);
                    let mut has_media = false;
                    for result in start.clone().take(len).filter_map(tool_result) {
                        let media = result.content.iter().any(tool_output_is_chat_media);
                        seq.serialize_element(&ToolMessageView {
                            role: "tool",
                            tool_call_id: result.tool_call_id.as_str(),
                            content: ToolTextContentView {
                                parts: &result.content,
                                mark_end: !media && result.cache_control.is_some(),
                            },
                        })?;
                        has_media |= media;
                    }
                    if has_media {
                        seq.serialize_element(&RoleMessageView {
                            role: "user",
                            content: ToolResultMediaSeqView(start, len),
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
                ConversationItem::Reasoning(_) | ConversationItem::ResponsesOutput(_) => {
                    // Chat 不发送独立推理项，原生历史已由 FlatItemIter 展开。
                }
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

fn collect_tool_result_run(
    iter: &mut FlatItemIter<'_>,
    endpoint_url: Option<&EndpointUrl>,
) -> usize {
    let mut len = 0;
    while let Some((checkpoint, item)) = iter.next_with_checkpoint() {
        // 两条工具回执间不可见的推理项不能让附图提前插入并行工具结果之间。
        match item {
            ConversationItem::ToolResult(_) | ConversationItem::Reasoning(_) => len += 1,
            ConversationItem::System(sys) if non_blank(&sys.content).is_none() => len += 1,
            ConversationItem::User(user)
                if !user.prompt.content.iter().any(chat_user_part_is_sendable) =>
            {
                len += 1
            }
            ConversationItem::Assistant(a)
                if !a.content.iter().any(is_compaction_block)
                    && !TurnSummary::scan(&checkpoint, 1).is_sendable() =>
            {
                len += 1
            }
            ConversationItem::MessagesPause(_)
                if !TurnSummary::scan(&checkpoint, 1).is_sendable() =>
            {
                len += 1
            }
            ConversationItem::Compaction(c) => {
                match resolve_compaction(c, ApiProtocol::OpenAiChatCompletions, endpoint_url) {
                    CompactionResolution::Empty => len += 1,
                    CompactionResolution::Summary(_)
                    | CompactionResolution::NativeAnthropic(_)
                    | CompactionResolution::NativeResponses(_)
                    | CompactionResolution::IncompatibleNative => {
                        *iter = checkpoint;
                        break;
                    }
                }
            }
            ConversationItem::System(_)
            | ConversationItem::User(_)
            | ConversationItem::Assistant(_)
            | ConversationItem::MessagesPause(_)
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

// 通用输入还可能带有其他编码。Chat 只接收 WAV 和 MP3，跳过其余附件并保留同轮正文。
fn chat_audio_is_sendable(audio: &Audio) -> bool {
    !audio.data.is_empty() && (audio.format.as_ref() == "wav" || audio.format.as_ref() == "mp3")
}

fn chat_user_part_is_sendable(part: &PromptContent) -> bool {
    match part {
        PromptContent::Text(_) => true,
        PromptContent::Audio(audio) => chat_audio_is_sendable(audio),
        PromptContent::Image(image) => chat_image_is_sendable(image),
        PromptContent::File(f) => chat_file_is_sendable(f),
        PromptContent::Video(_) => false,
    }
}

fn tool_output_is_chat_media(part: &ToolExecOutput) -> bool {
    match part {
        ToolExecOutput::Image(image) => chat_image_is_sendable(image),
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
                    seq.serialize_element(&OpenAiTextPart::chat(
                        &t.text,
                        t.cache_control.is_some(),
                    ))?;
                }
                PromptContent::Image(img) if chat_image_is_sendable(img) => {
                    seq.serialize_element(&ChatPartView::from_image(img, false))?;
                }
                PromptContent::Audio(a) if chat_audio_is_sendable(a) => {
                    seq.serialize_element(&ChatPartView::InputAudio(ChatInputAudioPart {
                        input_audio: AudioPayloadView {
                            data: a.data.as_ref(),
                            format: a.format.as_ref(),
                        },
                    }))?;
                }
                PromptContent::File(f) if chat_file_is_sendable(f) => {
                    seq.serialize_element(&ChatPartView::from_file(f, false))?;
                }
                PromptContent::Image(_)
                | PromptContent::File(_)
                | PromptContent::Audio(_)
                | PromptContent::Video(_) => {
                    // 不可发送的附件不占内容块。
                }
            }
        }
        seq.end()
    }
}

#[derive(Serialize)]
struct ChatImageUrlPart<'a> {
    image_url: ImageUrlView<'a>,
    #[serde(skip_serializing_if = "Option::is_none")]
    prompt_cache_breakpoint: Option<PromptCacheBreakpoint>,
}

#[derive(Serialize)]
struct ChatInputAudioPart<'a> {
    input_audio: AudioPayloadView<'a>,
}

#[derive(Serialize)]
struct ChatFilePart<'a> {
    file: FilePayloadView<'a>,
    #[serde(skip_serializing_if = "Option::is_none")]
    prompt_cache_breakpoint: Option<PromptCacheBreakpoint>,
}

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum ChatPartView<'a> {
    ImageUrl(ChatImageUrlPart<'a>),
    InputAudio(ChatInputAudioPart<'a>),
    File(ChatFilePart<'a>),
}

impl<'a> ChatPartView<'a> {
    fn from_image(image: &'a Image, mark_end: bool) -> Self {
        Self::ImageUrl(ChatImageUrlPart {
            image_url: ImageUrlView(image),
            prompt_cache_breakpoint: (image.cache_control.is_some() || mark_end)
                .then_some(PromptCacheBreakpoint::Explicit),
        })
    }

    fn from_file(f: &'a File, mark_end: bool) -> Self {
        Self::File(ChatFilePart {
            prompt_cache_breakpoint: mark_end.then_some(PromptCacheBreakpoint::Explicit),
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

struct ToolTextContentView<'a> {
    parts: &'a [ToolExecOutput],
    mark_end: bool,
}

impl Serialize for ToolTextContentView<'_> {
    #[inline]
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let texts = self.parts.iter().filter_map(|p| match p {
            ToolExecOutput::Text(t) => Some(t),
            ToolExecOutput::Image(_) | ToolExecOutput::File(_) => None,
        });
        // 无标记时沿用字符串回执。断点只能写入数组里的文本块。
        if !self.mark_end && !texts.clone().any(|t| t.cache_control.is_some()) {
            return join_text(texts.map(|t| t.as_str()), "\n").serialize(serializer);
        }
        let mut texts = texts.peekable();
        if texts.peek().is_none() {
            return serializer.serialize_str("");
        }
        let mut seq = serializer.serialize_seq(None)?;
        while let Some(text) = texts.next() {
            let marked = text.cache_control.is_some() || self.mark_end && texts.peek().is_none();
            seq.serialize_element(&OpenAiTextPart::chat(text.as_str(), marked))?;
        }
        seq.end()
    }
}

struct ToolResultMediaSeqView<'a>(FlatItemIter<'a>, usize);

impl Serialize for ToolResultMediaSeqView<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut seq = serializer.serialize_seq(None)?;
        for tr in self.0.clone().take(self.1).filter_map(tool_result) {
            // 媒体在工具文本之后发送，回执级断点落在最后一个可用附件上。
            let mut parts = tr
                .content
                .iter()
                .filter(|part| tool_output_is_chat_media(part))
                .peekable();
            while let Some(part) = parts.next() {
                let mark_end = tr.cache_control.is_some() && parts.peek().is_none();
                match part {
                    ToolExecOutput::Image(img) => {
                        seq.serialize_element(&ChatPartView::from_image(img, mark_end))?;
                    }
                    ToolExecOutput::File(f) => {
                        seq.serialize_element(&ChatPartView::from_file(f, mark_end))?;
                    }
                    ToolExecOutput::Text(_) => {
                        // 文本已随工具结果发送。
                    }
                }
            }
        }
        seq.end()
    }
}
