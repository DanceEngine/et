//! Anthropic Messages 内容块与媒体源零拷贝视图。

use aelita_protocol::anthropic::types::content::CompactionBlock as AnthropicCompactionBlock;
use aelita_protocol::anthropic::types::tools::CacheControlEphemeral;
use aelita_types::basic_types::{ContentBlock, File, ImageMediaType, ImageSource, ToolExecOutput};
use aelita_types::context::{CompactionPayload, ToolResultItem};
use aelita_types::id::EndpointUrl;
use aelita_types::protocol::ApiProtocol;
use serde::{Serialize, Serializer, ser::SerializeSeq};
use serde_json::Value;

use crate::common::{BackendToolSummaryView, native_compaction_matches_endpoint, non_blank};

#[derive(Serialize)]
pub(super) struct TextBlockView<'a> {
    pub(super) text: TextWire<'a>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) cache_control: Option<&'a CacheControlEphemeral>,
}

#[derive(Serialize)]
pub(super) struct ImageBlockView<'a> {
    pub(super) source: ImageSourceView<'a>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) cache_control: Option<&'a CacheControlEphemeral>,
}

#[derive(Serialize)]
pub(super) struct DocumentBlockView<'a> {
    pub(super) source: DocumentSourceView<'a>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) title: Option<&'a str>,
}

#[derive(Serialize)]
pub(super) struct ThinkingBlockView<'a> {
    pub(super) thinking: &'a str,
    pub(super) signature: &'a str,
}

#[derive(Serialize)]
pub(super) struct RedactedThinkingBlockView<'a> {
    pub(super) data: &'a str,
}

#[derive(Serialize)]
pub(super) struct ToolUseBlockView<'a> {
    pub(super) id: &'a str,
    pub(super) name: &'a str,
    pub(super) input: &'a Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) cache_control: Option<&'a CacheControlEphemeral>,
}

#[derive(Serialize)]
pub(super) struct ToolResultBlockView<'a> {
    pub(super) tool_use_id: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    content: Option<ToolOutputContent<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) is_error: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) cache_control: Option<&'a CacheControlEphemeral>,
}

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(super) enum ContentBlockView<'a> {
    Text(TextBlockView<'a>),
    Image(ImageBlockView<'a>),
    Document(DocumentBlockView<'a>),
    Thinking(ThinkingBlockView<'a>),
    RedactedThinking(RedactedThinkingBlockView<'a>),
    ToolUse(ToolUseBlockView<'a>),
    ToolResult(ToolResultBlockView<'a>),
    Compaction(&'a AnthropicCompactionBlock),
}

#[inline]
pub(super) fn classify_thinking<'a>(
    thinking: &'a str,
    signature: Option<&'a str>,
) -> Option<ContentBlockView<'a>> {
    // 未请求思考摘要时 thinking 可为空；缺失签名的中间分片不能改写为助手正文。
    let signature = signature.and_then(non_blank)?;
    Some(ContentBlockView::Thinking(ThinkingBlockView {
        thinking,
        signature,
    }))
}

impl<'a> ContentBlockView<'a> {
    pub(super) fn tool_result(item: &'a ToolResultItem) -> Self {
        // 成功且无输出时省略 content。失败结果必须包含文本，媒体由外层用户消息发送。
        let first = item.content.iter().position(|part| match part {
            ToolExecOutput::Text(t) => non_blank(&t.text).is_some(),
            ToolExecOutput::Image(_) => !item.is_error,
            ToolExecOutput::File(f) => !item.is_error && DocumentSourceView::from_file(f).is_some(),
        });
        let content = match first {
            Some(start) => Some(ToolOutputContent::Blocks(ToolOutputSeq {
                parts: &item.content[start..],
                is_error: item.is_error,
            })),
            None if item.is_error => {
                Some(ToolOutputContent::Failure("Tool failed with no output."))
            }
            None => None,
        };
        Self::ToolResult(ToolResultBlockView {
            tool_use_id: item.tool_call_id.as_str(),
            content,
            is_error: item.is_error.then_some(true),
            cache_control: item.cache_control.as_ref(),
        })
    }

    pub(super) fn from_non_text(
        content: &'a ContentBlock,
        endpoint_url: Option<&'a EndpointUrl>,
    ) -> Option<Self> {
        match content {
            ContentBlock::Compaction(s)
                if native_compaction_matches_endpoint(
                    s,
                    ApiProtocol::AnthropicMessages,
                    endpoint_url,
                ) =>
            {
                match &s.payload {
                    CompactionPayload::Anthropic(b) => Some(Self::Compaction(b)),
                    CompactionPayload::Responses { .. } => None,
                }
            }
            ContentBlock::Thinking(t) if t.responses.is_none() => {
                classify_thinking(&t.thinking, t.signature.as_deref())
            }
            ContentBlock::RedactedThinking(rt) => non_blank(&rt.data)
                .map(|data| Self::RedactedThinking(RedactedThinkingBlockView { data })),
            ContentBlock::ToolUse(tu) => Some(Self::ToolUse(ToolUseBlockView {
                id: tu.id.as_str(),
                name: tu.name.as_str(),
                input: tu.input.as_value(),
                cache_control: tu.cache_control.as_ref(),
            })),
            ContentBlock::Text(_)
            | ContentBlock::Refusal(_)
            | ContentBlock::Thinking(_)
            | ContentBlock::Compaction(_)
            | ContentBlock::Image(_)
            | ContentBlock::Audio(_)
            | ContentBlock::Video(_)
            | ContentBlock::File(_)
            | ContentBlock::ToolResult(_) => None,
        }
    }
}

pub(super) fn assistant_text_block(
    content: &ContentBlock,
) -> Option<(&str, Option<&CacheControlEphemeral>)> {
    match content {
        ContentBlock::Text(t) => non_blank(&t.text).map(|text| (text, t.cache_control.as_ref())),
        ContentBlock::Refusal(r) => non_blank(&r.refusal).map(|text| (text, None)),
        ContentBlock::Image(_)
        | ContentBlock::Audio(_)
        | ContentBlock::Video(_)
        | ContentBlock::File(_)
        | ContentBlock::Thinking(_)
        | ContentBlock::RedactedThinking(_)
        | ContentBlock::ToolUse(_)
        | ContentBlock::ToolResult(_)
        | ContentBlock::Compaction(_) => None,
    }
}

#[derive(Serialize)]
pub(super) struct BackendToolTextBlockView<'a> {
    #[serde(rename = "type")]
    pub(super) kind: &'static str,
    pub(super) text: BackendToolSummaryView<'a>,
}

pub(super) struct TextWire<'a> {
    pub(super) text: &'a str,
    pub(super) append_seam: bool,
}

impl Serialize for TextWire<'_> {
    #[inline]
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        if self.append_seam {
            s.collect_str(&format_args!("{}\n", self.text))
        } else {
            s.serialize_str(self.text)
        }
    }
}

#[derive(Serialize)]
pub(super) struct Base64ImageSourceView<'a> {
    data: &'a str,
    media_type: &'a ImageMediaType,
}

#[derive(Serialize)]
pub(super) struct UrlSourceView<'a> {
    url: &'a str,
}

#[derive(Serialize)]
pub(super) struct FileSourceView<'a> {
    file_id: &'a str,
}

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(super) enum ImageSourceView<'a> {
    Base64(Base64ImageSourceView<'a>),
    Url(UrlSourceView<'a>),
    File(FileSourceView<'a>),
}

impl<'a> ImageSourceView<'a> {
    pub(super) fn new(source: &'a ImageSource) -> Self {
        match source {
            ImageSource::Base64(img) => Self::Base64(Base64ImageSourceView {
                data: &img.data,
                media_type: &img.media_type,
            }),
            ImageSource::Url(url) => Self::Url(UrlSourceView { url: url.as_str() }),
            ImageSource::FileId(fid) => Self::File(FileSourceView {
                file_id: fid.as_str(),
            }),
        }
    }
}

#[derive(Serialize)]
pub(super) struct InlineDocumentSourceView<'a> {
    media_type: &'static str,
    data: &'a str,
}

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(super) enum DocumentSourceView<'a> {
    Base64(InlineDocumentSourceView<'a>),
    Text(InlineDocumentSourceView<'a>),
    Url(UrlSourceView<'a>),
    File(FileSourceView<'a>),
}

impl<'a> DocumentSourceView<'a> {
    pub(super) fn from_file(file: &'a File) -> Option<Self> {
        match file.file_id.as_ref() {
            Some(fid) => {
                return Some(Self::File(FileSourceView {
                    file_id: fid.as_str(),
                }));
            }
            None => {
                // 继续检查 `file_url` 与内联 `file_data`。
            }
        }
        match file.file_url.as_ref() {
            Some(url) => return Some(Self::Url(UrlSourceView { url: url.as_str() })),
            None => {
                // 继续检查内联 `file_data`。
            }
        }
        let raw = file.file_data.as_deref().filter(|s| !s.is_empty())?;
        match raw.strip_prefix("data:") {
            Some(rest) => {
                match rest.split_once(";base64,") {
                    Some((mime, data)) => {
                        return (mime.eq_ignore_ascii_case("application/pdf") && !data.is_empty())
                            .then_some(Self::Base64(InlineDocumentSourceView {
                                media_type: "application/pdf",
                                data,
                            }));
                    }
                    None => {
                        // 非 base64 data URL，尝试按 `text/plain` 解析。
                    }
                }
                match rest.split_once(',') {
                    Some((meta, data)) => {
                        let mime = match meta.split(';').next() {
                            Some(head) => head,
                            None => meta,
                        };
                        return (mime.eq_ignore_ascii_case("text/plain") && !data.is_empty())
                            .then_some(Self::Text(InlineDocumentSourceView {
                                media_type: "text/plain",
                                data,
                            }));
                    }
                    None => {
                        // 缺少逗号分隔符，回退到文件扩展名判定。
                    }
                }
            }
            None => {
                // 非 data URL，按文件扩展名判定。
            }
        }
        let ext = file
            .filename
            .as_deref()
            .and_then(|n| n.rsplit_once('.'))
            .map(|(_, ext)| ext)?;
        if ["txt", "md", "csv", "json"]
            .iter()
            .any(|k| ext.eq_ignore_ascii_case(k))
        {
            return Some(Self::Text(InlineDocumentSourceView {
                media_type: "text/plain",
                data: raw,
            }));
        }
        ext.eq_ignore_ascii_case("pdf")
            .then_some(Self::Base64(InlineDocumentSourceView {
                media_type: "application/pdf",
                data: raw,
            }))
    }
}

#[derive(Serialize)]
#[serde(untagged)]
enum ToolOutputContent<'a> {
    Failure(&'static str),
    Blocks(ToolOutputSeq<'a>),
}

struct ToolOutputSeq<'a> {
    parts: &'a [ToolExecOutput],
    is_error: bool,
}

impl Serialize for ToolOutputSeq<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut seq = serializer.serialize_seq(None)?;
        for part in self.parts {
            match part {
                ToolExecOutput::Text(tp) => match non_blank(&tp.text) {
                    Some(text) => {
                        seq.serialize_element(&ContentBlockView::Text(TextBlockView {
                            text: TextWire {
                                text,
                                append_seam: false,
                            },
                            cache_control: tp.cache_control.as_ref(),
                        }))?;
                    }
                    None => {
                        // 忽略空白工具输出文本块，避免触发 Anthropic 空 text 校验错误。
                    }
                },
                ToolExecOutput::Image(img) if !self.is_error => {
                    seq.serialize_element(&ContentBlockView::Image(ImageBlockView {
                        source: ImageSourceView::new(&img.source),
                        cache_control: img.cache_control.as_ref(),
                    }))?;
                }
                ToolExecOutput::File(f) if !self.is_error => {
                    match DocumentSourceView::from_file(f) {
                        Some(source) => {
                            seq.serialize_element(&ContentBlockView::Document(
                                DocumentBlockView {
                                    source,
                                    title: f.filename.as_deref(),
                                },
                            ))?;
                        }
                        None => {
                            // 无法映射为 Anthropic 文档来源的附件按协议忽略。
                        }
                    }
                }
                ToolExecOutput::Image(_) | ToolExecOutput::File(_) => {
                    // `is_error == true` 时的媒体块由外层用户消息第三趟提升发送。
                }
            }
        }
        seq.end()
    }
}
