//! O(N) 轻量载荷字节容量估算器：让 `serialize_request` 单次分配到位，消除 `Vec` 反复扩容搬运。

use aelita_types::basic_types::{ContentBlock, File, Image, ImageSource, ToolExecOutput};
use aelita_types::context::{CompactionPayload, ConversationItem, ReasoningItem};
use aelita_types::prompt::PromptContent;

use crate::config::{RequestMode, SerializationRequest};

/// 估算最终 JSON 载荷字节数（仅累加切片 `.len()`，零字符串扫描、零堆分配）。
pub(crate) fn estimate_request_bytes(req: &SerializationRequest<'_>) -> usize {
    let mut bytes = 256usize + req.config.model.as_str().len();

    if let Some(sp) = req.config.system {
        for seg in sp.segments.iter() {
            bytes += seg.content.len() + 64;
        }
    }

    if let Some(tools) = req.config.tools {
        if let Some(custom) = tools.custom() {
            for index in 0..custom.tool_len() {
                let def = custom.tool_at(index);
                let schema_bytes = def.parameters.raw_len().unwrap_or(256);
                let desc_bytes = def.description.map_or(0, str::len);
                bytes += def.name.as_str().len() + desc_bytes + schema_bytes + 96;
            }
        }
        bytes += tools.hosted_len() * 48;
    }

    let items = match req.mode {
        RequestMode::WebSocket(frame) => frame.delta_items,
        RequestMode::Standard | RequestMode::Compact | RequestMode::CompactTrigger => {
            req.context.conversations()
        }
    };

    for item in items {
        bytes += estimate_item_bytes(item);
    }

    // 预留 ~12.5% 用于转义字符（`\n` / `\"` 等）与外层字段名。
    bytes + (bytes >> 3)
}

fn estimate_item_bytes(item: &ConversationItem) -> usize {
    match item {
        ConversationItem::System(sys) => sys.content.len() + 48,
        ConversationItem::User(user) => {
            let mut sum = 48usize;
            for part in &user.prompt.content {
                sum += match part {
                    PromptContent::Text(t) => t.text.len() + 32,
                    PromptContent::Image(img) => estimate_image_bytes(img),
                    PromptContent::File(file) => estimate_file_bytes(file),
                    PromptContent::Audio(audio) => audio.data.len() + 64,
                    PromptContent::Video(_) => 0,
                };
            }
            sum
        }
        ConversationItem::Assistant(assistant) => {
            let mut sum = 96usize;
            for block in &assistant.content {
                sum += match block {
                    ContentBlock::Text(t) => t.text.len() + 32,
                    ContentBlock::Thinking(t) => {
                        t.thinking.len() + t.signature.as_deref().map_or(0, str::len) + 64
                    }
                    ContentBlock::RedactedThinking(rt) => rt.data.len() + 48,
                    ContentBlock::ToolUse(tu) => {
                        tu.id.as_str().len()
                            + tu.name.as_str().len()
                            + tu.raw_arguments.as_ref().map_or(160, |s| s.len())
                            + 96
                    }
                    ContentBlock::Refusal(r) => r.refusal.len() + 48,
                    ContentBlock::Image(img) => estimate_image_bytes(img),
                    ContentBlock::File(file) => estimate_file_bytes(file),
                    ContentBlock::Compaction(_)
                    | ContentBlock::ToolResult(_)
                    | ContentBlock::Audio(_)
                    | ContentBlock::Video(_) => 64,
                };
            }
            sum
        }
        ConversationItem::ToolResult(tr) => {
            let mut sum = tr.tool_call_id.as_str().len() + 64;
            for part in &tr.content {
                sum += match part {
                    ToolExecOutput::Text(t) => t.text.len() + 32,
                    ToolExecOutput::Image(img) => estimate_image_bytes(img),
                    ToolExecOutput::File(file) => estimate_file_bytes(file),
                };
            }
            sum
        }
        ConversationItem::Reasoning(reasoning) => match reasoning {
            ReasoningItem::Anthropic(tb) => {
                tb.thinking.len() + tb.signature.as_ref().map_or(0, String::len) + 64
            }
            ReasoningItem::AnthropicRedacted(rt) => rt.data.len() + 48,
            ReasoningItem::Responses(r) => {
                r.id.len()
                    + r.encrypted_content.as_ref().map_or(0, String::len)
                    + r.summary.len() * 64
                    + r.content.len() * 64
                    + 96
            }
            ReasoningItem::Text { text } => text.len() + 32,
        },
        ConversationItem::Compaction(cmp) => {
            let mut sum = cmp.summary.as_ref().map_or(0, |s| s.as_str().len()) + 64;
            if let Some(native) = cmp.native.as_deref() {
                sum += match &native.payload {
                    CompactionPayload::Responses { output } => output.len() * 192,
                    CompactionPayload::Anthropic(block) => {
                        block.content.as_ref().map_or(0, String::len)
                            + block.encrypted_content.as_ref().map_or(0, String::len)
                            + 64
                    }
                };
            }
            sum
        }
        ConversationItem::ResponsesOutput(history) => {
            let mut sum = history.output.len() * 192;
            for sub in &history.items {
                sum += estimate_item_bytes(sub);
            }
            sum
        }
        ConversationItem::MessagesPause(pause) => pause.content.len() * 160 + 64,
        ConversationItem::BackendToolCall(_) => 192,
    }
}

#[inline]
fn estimate_image_bytes(img: &Image) -> usize {
    64 + match &img.source {
        ImageSource::Base64(b64) => b64.data.len() + 48,
        ImageSource::Url(url) => url.as_str().len() + 32,
        ImageSource::FileId(fid) => fid.as_str().len() + 32,
    }
}

#[inline]
fn estimate_file_bytes(file: &File) -> usize {
    64 + file.file_data.as_deref().map_or(0, str::len)
        + file.file_url.as_ref().map_or(0, |u| u.as_str().len())
        + file.file_id.as_ref().map_or(0, |f| f.as_str().len())
}
