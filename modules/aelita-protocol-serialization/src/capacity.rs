//! O(N) 轻量载荷字节容量估算器。

use aelita_types::anthropic::MessagesContentBlock;
use aelita_types::basic_types::{ContentBlock, File, Image, ImageSource, ToolExecOutput};
use aelita_types::context::{CompactionPayload, ConversationItem, ReasoningItem};
use aelita_types::prompt::PromptContent;

use crate::config::{RequestMode, SerializationRequest};

pub(crate) fn estimate_request_bytes(req: &SerializationRequest<'_>) -> usize {
    let mut bytes = 256usize + req.config.model.as_str().len();
    if let Some(sp) = req.config.system {
        bytes += sp
            .segments
            .iter()
            .map(|s| s.content.len() + 64)
            .sum::<usize>();
    }
    if let Some(tools) = req.config.tools {
        if let Some(custom) = tools.custom() {
            for i in 0..custom.tool_len() {
                let d = custom.tool_at(i);
                bytes += d.name.as_str().len()
                    + d.description.map_or(0, str::len)
                    + d.parameters.raw_len().unwrap_or(256)
                    + 96;
            }
        }
        bytes += tools.hosted_len() * 48;
    }
    let items = match req.mode {
        RequestMode::WebSocket(f) => f.delta_items,
        _ => req.context.conversations(),
    };
    bytes += items.iter().map(estimate_item_bytes).sum::<usize>();
    bytes + (bytes >> 3)
}

fn estimate_messages_blocks(blocks: &[MessagesContentBlock]) -> usize {
    blocks
        .iter()
        .map(|b| match b {
            MessagesContentBlock::Text(t) => t.text.len() + 32,
            MessagesContentBlock::Thinking(t) => {
                t.thinking.len() + t.signature.as_deref().map_or(0, str::len) + 64
            }
            MessagesContentBlock::RedactedThinking(rt) => rt.data.len() + 48,
            _ => 160,
        })
        .sum()
}

fn estimate_item_bytes(item: &ConversationItem) -> usize {
    match item {
        ConversationItem::System(s) => s.content.len() + 48,
        ConversationItem::User(u) => {
            48 + u
                .prompt
                .content
                .iter()
                .map(|p| match p {
                    PromptContent::Text(t) => t.text.len() + 32,
                    PromptContent::Image(img) => estimate_image_bytes(img),
                    PromptContent::File(f) => estimate_file_bytes(f),
                    PromptContent::Audio(a) => a.data.len() + 64,
                    PromptContent::Video(_) => 0,
                })
                .sum::<usize>()
        }
        ConversationItem::Assistant(a) => {
            let generic: usize = a
                .content
                .iter()
                .map(|b| match b {
                    ContentBlock::Text(t) => t.text.len() + 32,
                    ContentBlock::Thinking(t) => {
                        t.thinking.len() + t.signature.as_deref().map_or(0, str::len) + 64
                    }
                    ContentBlock::RedactedThinking(rt) => rt.data.len() + 48,
                    ContentBlock::ToolUse(tu) => {
                        tu.id.as_str().len()
                            + tu.name.as_str().len()
                            + tu.raw_arguments.as_deref().map_or(160, str::len)
                            + 96
                    }
                    ContentBlock::Refusal(r) => r.refusal.len() + 48,
                    ContentBlock::Image(img) => estimate_image_bytes(img),
                    ContentBlock::File(f) => estimate_file_bytes(f),
                    _ => 64,
                })
                .sum();
            96 + generic.max(
                a.messages_content
                    .as_deref()
                    .map_or(0, estimate_messages_blocks),
            )
        }
        ConversationItem::ToolResult(tr) => {
            tr.tool_call_id.as_str().len()
                + 64
                + tr.content
                    .iter()
                    .map(|p| match p {
                        ToolExecOutput::Text(t) => t.text.len() + 32,
                        ToolExecOutput::Image(img) => estimate_image_bytes(img),
                        ToolExecOutput::File(f) => estimate_file_bytes(f),
                    })
                    .sum::<usize>()
        }
        ConversationItem::Reasoning(r) => match r {
            ReasoningItem::Anthropic(tb) => {
                tb.thinking.len() + tb.signature.as_ref().map_or(0, String::len) + 64
            }
            ReasoningItem::AnthropicRedacted(rt) => rt.data.len() + 48,
            ReasoningItem::Responses(r) => {
                r.id.len()
                    + r.encrypted_content.as_ref().map_or(0, String::len)
                    + r.summary.iter().map(|s| s.text.len() + 32).sum::<usize>()
                    + r.content.iter().map(|c| c.text.len() + 32).sum::<usize>()
                    + 96
            }
            ReasoningItem::Text { text } => text.len() + 32,
        },
        ConversationItem::Compaction(c) => {
            let native = c.native.as_deref().map_or(0, |n| match &n.payload {
                CompactionPayload::Responses { output } => output.len() * 192,
                CompactionPayload::Anthropic(b) => {
                    b.content.as_ref().map_or(0, String::len)
                        + b.encrypted_content.as_ref().map_or(0, String::len)
                        + 64
                }
            });
            c.summary.as_ref().map_or(0, |s| s.as_str().len()) + 64 + native
        }
        ConversationItem::ResponsesOutput(h) => {
            h.output.len() * 192 + h.items.iter().map(estimate_item_bytes).sum::<usize>()
        }
        ConversationItem::MessagesPause(p) => 64 + estimate_messages_blocks(&p.content),
        ConversationItem::BackendToolCall(_) => 192,
    }
}

#[inline]
fn estimate_image_bytes(img: &Image) -> usize {
    64 + match &img.source {
        ImageSource::Base64(b) => b.data.len() + 48,
        ImageSource::Url(u) => u.as_str().len() + 32,
        ImageSource::FileId(f) => f.as_str().len() + 32,
    }
}

#[inline]
fn estimate_file_bytes(f: &File) -> usize {
    64 + f.file_data.as_deref().map_or(0, str::len)
        + f.file_url.as_ref().map_or(0, |u| u.as_str().len())
        + f.file_id.as_ref().map_or(0, |id| id.as_str().len())
}
