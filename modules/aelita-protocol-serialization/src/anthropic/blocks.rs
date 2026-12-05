//! Anthropic Messages 内容块与媒体源零拷贝视图。

use aelita_types::anthropic::{CacheControl, CompactionBlock as AnthropicCompactionBlock};
use aelita_types::basic_types::{ContentBlock, File, ImageMediaType, ImageSource, ToolExecOutput};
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
            ContentBlock::Text(t) => non_blank(&t.text).map(|text| Self::Text {
                text: TextWire { text, append_seam },
                cache_control: t.cache_control.as_ref(),
            }),
            ContentBlock::Thinking(t) if t.responses.is_none() => {
                classify_thinking(&t.thinking, t.signature.as_deref())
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
            _ => None,
        }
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
            ImageSource::FileId(fid) => Self::File {
                file_id: fid.as_str(),
            },
        }
    }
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
        if let Some(fid) = file.file_id.as_ref() {
            return Some(Self::File {
                file_id: fid.as_str(),
            });
        }
        if let Some(url) = file.file_url.as_ref() {
            return Some(Self::Url { url: url.as_str() });
        }
        let raw = file.file_data.as_deref()?;
        if let Some(rest) = raw.strip_prefix("data:") {
            if let Some((mime, data)) = rest.split_once(";base64,") {
                return mime
                    .eq_ignore_ascii_case("application/pdf")
                    .then_some(Self::Base64 {
                        media_type: "application/pdf",
                        data,
                    });
            }
            if let Some((meta, data)) = rest.split_once(',') {
                let mime = meta.split(';').next().unwrap_or(meta);
                return mime
                    .eq_ignore_ascii_case("text/plain")
                    .then_some(Self::Text {
                        media_type: "text/plain",
                        data,
                    });
            }
        }
        let is_plain = file
            .filename
            .as_deref()
            .and_then(|n| n.rsplit_once('.'))
            .is_some_and(|(_, ext)| {
                ["txt", "md", "csv", "json"]
                    .iter()
                    .any(|k| ext.eq_ignore_ascii_case(k))
            });
        Some(if is_plain {
            Self::Text {
                media_type: "text/plain",
                data: raw,
            }
        } else {
            Self::Base64 {
                media_type: "application/pdf",
                data: raw,
            }
        })
    }
}

pub(super) struct ToolOutputSeq<'a> {
    parts: &'a [ToolExecOutput],
    is_error: bool,
}

impl Serialize for ToolOutputSeq<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let empty = if self.is_error {
            "Tool failed with no output."
        } else {
            ""
        };
        if let [ToolExecOutput::Text(tp)] = self.parts {
            let Some(text) = non_blank(&tp.text) else {
                return serializer.serialize_str(empty);
            };
            let mut seq = serializer.serialize_seq(Some(1))?;
            seq.serialize_element(&ContentBlockView::Text {
                text: TextWire {
                    text,
                    append_seam: false,
                },
                cache_control: None,
            })?;
            return seq.end();
        }
        let Some(start) = self.parts.iter().position(|p| match p {
            ToolExecOutput::Text(t) => non_blank(&t.text).is_some(),
            ToolExecOutput::Image(_) => !self.is_error,
            ToolExecOutput::File(f) => !self.is_error && DocumentSourceView::from_file(f).is_some(),
        }) else {
            return serializer.serialize_str(empty);
        };
        let mut seq = serializer.serialize_seq(None)?;
        for part in self.parts.get(start..).unwrap_or(&[]) {
            match part {
                ToolExecOutput::Text(tp) => {
                    if let Some(text) = non_blank(&tp.text) {
                        seq.serialize_element(&ContentBlockView::Text {
                            text: TextWire {
                                text,
                                append_seam: false,
                            },
                            cache_control: None,
                        })?;
                    }
                }
                ToolExecOutput::Image(img) if !self.is_error => {
                    seq.serialize_element(&ContentBlockView::Image {
                        source: ImageSourceView::new(&img.source),
                        cache_control: None,
                    })?
                }
                ToolExecOutput::File(f) if !self.is_error => {
                    if let Some(source) = DocumentSourceView::from_file(f) {
                        seq.serialize_element(&ContentBlockView::Document {
                            source,
                            title: f.filename.as_deref(),
                        })?;
                    }
                }
                _ => {}
            }
        }
        seq.end()
    }
}
