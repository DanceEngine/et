//! Anthropic Messages 内容块与媒体源零拷贝视图。

use aelita_types::anthropic::{CacheControl, CompactionBlock as AnthropicCompactionBlock};
use aelita_types::basic_types::{
    ContentBlock, File, ImageMediaType, ImageSource, ToolExecOutput,
};
use aelita_types::context::{CompactionPayload, ToolResultItem};
use aelita_types::id::EndpointUrl;
use aelita_types::protocol::ApiProtocol;
use serde::{Serialize, Serializer, ser::SerializeSeq};
use serde_json::Value;

use crate::common::{BackendToolSummaryView, native_compaction_matches_endpoint, non_blank};

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(super) enum ContentBlockView<'a> {
    Text {
        text: TextWire<'a>,
        #[serde(skip_serializing_if = "Option::is_none")]
        cache_control: Option<&'a CacheControl>,
    },
    Image {
        source: ImageSourceView<'a>,
        #[serde(skip_serializing_if = "Option::is_none")]
        cache_control: Option<&'a CacheControl>,
    },
    Document {
        source: DocumentSourceView<'a>,
        #[serde(skip_serializing_if = "Option::is_none")]
        title: Option<&'a str>,
    },
    Thinking {
        thinking: &'a str,
        #[serde(skip_serializing_if = "Option::is_none")]
        signature: Option<&'a str>,
    },
    RedactedThinking {
        data: &'a str,
    },
    ToolUse {
        id: &'a str,
        name: &'a str,
        input: &'a Value,
        #[serde(skip_serializing_if = "Option::is_none")]
        cache_control: Option<&'a CacheControl>,
    },
    ToolResult {
        tool_use_id: &'a str,
        content: ToolOutputSeq<'a>,
        #[serde(skip_serializing_if = "Option::is_none")]
        is_error: Option<bool>,
        #[serde(skip_serializing_if = "Option::is_none")]
        cache_control: Option<&'a CacheControl>,
    },
    Compaction(&'a AnthropicCompactionBlock),
}

/// 统一判定 Anthropic 思考块输出形态：有非空签名输出 `thinking`，无签名有文本降级为 `text`，均为空跳过。
#[inline]
pub(super) fn classify_thinking<'a>(
    thinking: &'a str,
    signature: Option<&'a str>,
) -> Option<ContentBlockView<'a>> {
    if let Some(sig) = signature.and_then(non_blank) {
        return Some(ContentBlockView::Thinking {
            thinking,
            signature: Some(sig),
        });
    }
    non_blank(thinking).map(|text| ContentBlockView::Text {
        text: TextWire {
            text,
            append_seam: false,
        },
        cache_control: None,
    })
}

impl<'a> ContentBlockView<'a> {
    pub(super) fn tool_result(item: &'a ToolResultItem) -> Self {
        Self::ToolResult {
            tool_use_id: item.tool_call_id.as_str(),
            content: ToolOutputSeq {
                parts: &item.content,
                is_error: item.is_error,
            },
            is_error: item.is_error.then_some(true),
            cache_control: item.cache_control.as_ref(),
        }
    }

    pub(super) fn new(
        content: &'a ContentBlock,
        append_seam: bool,
        endpoint_url: Option<&'a EndpointUrl>,
    ) -> Option<Self> {
        match content {
            ContentBlock::Compaction(state) => {
                if !native_compaction_matches_endpoint(
                    state,
                    ApiProtocol::AnthropicMessages,
                    endpoint_url,
                ) {
                    return None;
                }
                match &state.payload {
                    CompactionPayload::Anthropic(block) => Some(Self::Compaction(block)),
                    CompactionPayload::Responses { .. } => None,
                }
            }
            ContentBlock::Text(text) => non_blank(&text.text).map(|text_str| Self::Text {
                text: TextWire {
                    text: text_str,
                    append_seam,
                },
                cache_control: text.cache_control.as_ref(),
            }),
            ContentBlock::Thinking(thinking) if thinking.responses.is_none() => {
                classify_thinking(&thinking.thinking, thinking.signature.as_deref())
            }
            ContentBlock::RedactedThinking(rt) => {
                non_blank(&rt.data).map(|data| Self::RedactedThinking { data })
            }
            ContentBlock::ToolUse(tu) => Some(Self::ToolUse {
                id: tu.id.as_str(),
                name: tu.name.as_str(),
                input: &tu.input.0,
                cache_control: tu.cache_control.as_ref(),
            }),
            ContentBlock::Image(_)
            | ContentBlock::File(_)
            | ContentBlock::ToolResult(_)
            | ContentBlock::Thinking(_)
            | ContentBlock::Audio(_)
            | ContentBlock::Video(_)
            | ContentBlock::Refusal(_) => None,
        }
    }
}

#[derive(Serialize)]
pub(super) struct BackendToolTextBlockView<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    text: BackendToolSummaryView<'a>,
}

impl<'a> BackendToolTextBlockView<'a> {
    pub(super) const fn new(text: BackendToolSummaryView<'a>) -> Self {
        Self { kind: "text", text }
    }
}

pub(super) struct TextWire<'a> {
    pub(super) text: &'a str,
    pub(super) append_seam: bool,
}

impl Serialize for TextWire<'_> {
    #[inline]
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        if self.append_seam {
            serializer.collect_str(&format_args!("{}\n", self.text))
        } else {
            serializer.serialize_str(self.text)
        }
    }
}

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(super) enum ImageSourceView<'a> {
    Base64 {
        data: &'a str,
        media_type: &'a ImageMediaType,
    },
    Url {
        url: &'a str,
    },
    File {
        file_id: &'a str,
    },
}

impl<'a> ImageSourceView<'a> {
    pub(super) fn new(source: &'a ImageSource) -> Self {
        match source {
            ImageSource::Base64(img) => Self::Base64 {
                data: &img.data,
                media_type: &img.media_type,
            },
            ImageSource::Url(url) => Self::Url { url: url.as_str() },
            ImageSource::FileId(file_id) => Self::File {
                file_id: file_id.as_str(),
            },
        }
    }
}

pub(super) struct DocumentParts<'a> {
    pub(super) source: DocumentSourceView<'a>,
    pub(super) title: Option<&'a str>,
}

impl<'a> DocumentParts<'a> {
    pub(super) fn from_file(file: &'a File) -> Option<Self> {
        Some(Self {
            source: DocumentSourceView::from_file(file)?,
            title: file.filename.as_deref(),
        })
    }
}

enum ParsedFileData<'a> {
    Base64Uri { mime: &'a str, data: &'a str },
    PlainUri { mime: &'a str, data: &'a str },
    Raw(&'a str),
}

fn parse_file_data(raw: &str) -> ParsedFileData<'_> {
    let Some(rest) = raw.strip_prefix("data:") else {
        return ParsedFileData::Raw(raw);
    };
    if let Some((mime, data)) = rest.split_once(";base64,") {
        return ParsedFileData::Base64Uri { mime, data };
    }
    if let Some((meta, data)) = rest.split_once(',') {
        let mime = meta.split(';').next().unwrap_or(meta);
        return ParsedFileData::PlainUri { mime, data };
    }
    ParsedFileData::Raw(raw)
}

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(super) enum DocumentSourceView<'a> {
    Base64 {
        media_type: &'static str,
        data: &'a str,
    },
    Text {
        media_type: &'static str,
        data: &'a str,
    },
    Url {
        url: &'a str,
    },
    File {
        file_id: &'a str,
    },
}

impl<'a> DocumentSourceView<'a> {
    pub(super) fn from_file(file: &'a File) -> Option<Self> {
        if let Some(file_id) = file.file_id.as_ref() {
            return Some(Self::File {
                file_id: file_id.as_str(),
            });
        }
        if let Some(url) = file.file_url.as_ref() {
            return Some(Self::Url { url: url.as_str() });
        }
        match parse_file_data(file.file_data.as_deref()?) {
            ParsedFileData::Base64Uri { mime, data } => mime
                .eq_ignore_ascii_case("application/pdf")
                .then_some(Self::Base64 {
                    media_type: "application/pdf",
                    data,
                }),
            ParsedFileData::PlainUri { mime, data } => mime
                .eq_ignore_ascii_case("text/plain")
                .then_some(Self::Text {
                    media_type: "text/plain",
                    data,
                }),
            ParsedFileData::Raw(data) => Some(if is_plain_text_filename(file.filename.as_deref()) {
                Self::Text {
                    media_type: "text/plain",
                    data,
                }
            } else {
                Self::Base64 {
                    media_type: "application/pdf",
                    data,
                }
            }),
        }
    }
}

fn is_plain_text_filename(filename: Option<&str>) -> bool {
    filename
        .and_then(|name| name.rsplit_once('.'))
        .is_some_and(|(_, ext)| {
            ["txt", "md", "csv", "json"]
                .iter()
                .any(|known| ext.eq_ignore_ascii_case(known))
        })
}

pub(super) struct ToolOutputSeq<'a> {
    parts: &'a [ToolExecOutput],
    is_error: bool,
}

impl Serialize for ToolOutputSeq<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        // 单段非空文本快路径（覆盖绝大多数工具执行结果，避免二次扫描）。
        if let [ToolExecOutput::Text(tp)] = self.parts {
            if let Some(text) = non_blank(&tp.text) {
                let mut seq = serializer.serialize_seq(Some(1))?;
                seq.serialize_element(&ToolOutputView::Text { text })?;
                return seq.end();
            }
            return serializer.serialize_str(if self.is_error {
                "Tool failed with no output."
            } else {
                ""
            });
        }

        let first_idx = self.parts.iter().position(|part| match part {
            ToolExecOutput::Text(text) => non_blank(&text.text).is_some(),
            ToolExecOutput::Image(_) => !self.is_error,
            ToolExecOutput::File(file) => {
                !self.is_error && DocumentSourceView::from_file(file).is_some()
            }
        });
        let Some(start) = first_idx else {
            return serializer.serialize_str(if self.is_error {
                "Tool failed with no output."
            } else {
                ""
            });
        };
        let mut seq = serializer.serialize_seq(None)?;
        for part in self.parts.get(start..).unwrap_or(&[]) {
            match part {
                ToolExecOutput::Text(tp) => {
                    if let Some(text) = non_blank(&tp.text) {
                        seq.serialize_element(&ToolOutputView::Text { text })?;
                    }
                }
                ToolExecOutput::Image(img) if !self.is_error => {
                    seq.serialize_element(&ToolOutputView::Image {
                        source: ImageSourceView::new(&img.source),
                    })?;
                }
                ToolExecOutput::File(file) if !self.is_error => {
                    if let Some(doc) = DocumentParts::from_file(file) {
                        seq.serialize_element(&ToolOutputView::Document {
                            source: doc.source,
                            title: doc.title,
                        })?;
                    }
                }
                _ => {}
            }
        }
        seq.end()
    }
}

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum ToolOutputView<'a> {
    Text {
        text: &'a str,
    },
    Image {
        source: ImageSourceView<'a>,
    },
    Document {
        source: DocumentSourceView<'a>,
        #[serde(skip_serializing_if = "Option::is_none")]
        title: Option<&'a str>,
    },
}
