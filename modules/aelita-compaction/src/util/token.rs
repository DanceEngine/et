//! 零分配 Token 估算、统一条目度量、窗口水位计算与压缩后服务端比率重播。

use std::io::{self, Write};

use aelita_protocol_serialization::anthropic_types::types::content::{
    CompactionBlock, ContentBlock as MessagesContentBlock, ImageSource as NativeImageSource,
};
use aelita_protocol_serialization::openai_responses_types::{
    compaction::{CompactContentBlock, CompactItem, CompactMessageContent},
    items::{OutputItem, ReasoningItem as ResponsesReasoningItem},
};
use aelita_protocol_serialization::{ToolDefSource, ToolSchemaRef};
use aelita_token_estimation::{
    BYTES_PER_TOKEN, IMAGE_TOKEN_ESTIMATE, estimate_image_tokens, estimate_tokens, free_tokens,
    usage_percentage_u8,
};
use aelita_types::basic_types::{ContentBlock, ImageSource, ToolExecOutput, ToolUse};
use aelita_types::context::{
    CompactionPayload, Context, ConversationItem, IMAGE_STRIP_PLACEHOLDER, ReasoningItem,
};
use aelita_types::prompt::PromptContent;
use aelita_types::protocol::Usage;
use serde::Serialize;

use crate::types::{
    CompactionState, ModelWindowSpec, ThresholdScope, TokenTracker, WindowLevel, WindowStatus,
};

pub const DEFAULT_TRIGGER_PERCENT: u8 = 92;
pub const DEFAULT_PREFIRE_PERCENT: u8 = 70;
pub const DEFAULT_OUTPUT_RESERVE_CAP: u64 = 20_000;
pub const DEFAULT_SAFETY_BUFFER_TOKENS: u64 = 13_000;
pub const DEFAULT_WARN_MARGIN_TOKENS: u64 = 20_000;
pub const DEFAULT_BLOCKING_MARGIN_TOKENS: u64 = 3_000;
pub const AUDIO_UNKNOWN_DURATION_TOKENS: u64 = 12_000;
const ENCRYPTED_REASONING_HEADER_BYTES: u64 = 650;
const ENCRYPTED_COMPACTION_BYTES_PER_TOKEN: u64 = 12;

#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct ItemMetrics {
    pub tokens: u64,
    pub wire_bytes: u64,
    pub has_evictable_b64: bool,
}

impl ItemMetrics {
    #[inline]
    fn add_assign(&mut self, o: Self) {
        self.tokens = self.tokens.saturating_add(o.tokens);
        self.wire_bytes = self.wire_bytes.saturating_add(o.wire_bytes);
        self.has_evictable_b64 |= o.has_evictable_b64;
    }
    #[inline]
    fn add_text(&mut self, len: usize, bpt: u64) {
        let b = len as u64;
        self.wire_bytes = self.wire_bytes.saturating_add(b);
        self.tokens = self.tokens.saturating_add(div_bpt(b, bpt));
    }
    #[inline]
    fn add_audio(&mut self, len: usize, bpt: u64) {
        let b = len as u64;
        self.wire_bytes = self.wire_bytes.saturating_add(b);
        self.tokens = self
            .tokens
            .saturating_add(div_bpt(b, bpt).min(AUDIO_UNKNOWN_DURATION_TOKENS));
    }
    #[inline]
    fn add_video(&mut self, url_len: usize) {
        self.wire_bytes = self.wire_bytes.saturating_add(url_len as u64);
        self.tokens = self.tokens.saturating_add(IMAGE_TOKEN_ESTIMATE);
    }
    #[inline]
    fn add_image(&mut self, source: &ImageSource) {
        self.tokens = self.tokens.saturating_add(IMAGE_TOKEN_ESTIMATE);
        self.wire_bytes = self.wire_bytes.saturating_add(match source {
            ImageSource::Base64(b) => b.data.len() as u64,
            ImageSource::Url(u) => u.as_str().len() as u64,
            ImageSource::FileId(id) => id.as_str().len() as u64,
        });
        let ImageSource::Base64(image) = source else {
            return;
        };
        self.has_evictable_b64 |= image.data.len() > IMAGE_STRIP_PLACEHOLDER.len();
    }
}

#[inline]
pub(crate) const fn normalize_bpt(bpt: u64) -> u64 {
    if bpt == 0 { BYTES_PER_TOKEN } else { bpt }
}
#[inline]
const fn div_bpt(bytes: u64, bpt: u64) -> u64 {
    bytes / bpt
}

/// 直接让协议使用的 JSON 序列化器计长，不复制参数或重复实现转义规则。
struct ByteCount(u64);

impl Write for ByteCount {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0 = self.0.saturating_add(bytes.len() as u64);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn json_encoded_byte_len(value: &impl Serialize) -> u64 {
    let mut bytes = ByteCount(0);
    match serde_json::to_writer(&mut bytes, value) {
        Ok(()) => bytes.0,
        Err(error) => {
            tracing::warn!(%error, "无法估算请求字段，按超窗处理");
            u64::MAX
        }
    }
}

fn tool_use_wire_arg_bytes(tu: &ToolUse) -> u64 {
    tu.raw_arguments.as_deref().map_or_else(
        || json_encoded_byte_len(tu.input.as_value()),
        |r| r.len() as u64,
    )
}

#[inline]
fn responses_reasoning_plain_bytes(r: &ResponsesReasoningItem) -> u64 {
    r.content.iter().fold(
        r.summary
            .iter()
            .fold(0_u64, |a, s| a.saturating_add(s.text.len() as u64)),
        |a, c| a.saturating_add(c.text.len() as u64),
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WindowThresholds {
    pub enabled: bool,
    pub trigger_percent: u8,
    pub prefire_percent: Option<u8>,
    pub output_reserve_cap: u64,
    pub safety_buffer_tokens: u64,
    pub warn_margin_tokens: u64,
    pub blocking_margin_tokens: u64,
}
impl Default for WindowThresholds {
    fn default() -> Self {
        Self {
            enabled: true,
            trigger_percent: DEFAULT_TRIGGER_PERCENT,
            prefire_percent: Some(DEFAULT_PREFIRE_PERCENT),
            output_reserve_cap: DEFAULT_OUTPUT_RESERVE_CAP,
            safety_buffer_tokens: DEFAULT_SAFETY_BUFFER_TOKENS,
            warn_margin_tokens: DEFAULT_WARN_MARGIN_TOKENS,
            blocking_margin_tokens: DEFAULT_BLOCKING_MARGIN_TOKENS,
        }
    }
}

#[inline]
#[must_use]
pub fn estimate_text_tokens(text: &str, bytes_per_token: u64) -> u64 {
    if normalize_bpt(bytes_per_token) == BYTES_PER_TOKEN {
        estimate_tokens(text)
    } else {
        text.len() as u64 / bytes_per_token
    }
}
#[inline]
#[must_use]
pub fn estimate_encrypted_reasoning_tokens(encrypted_len: usize, bytes_per_token: u64) -> u64 {
    div_bpt(
        ((encrypted_len as u64).saturating_mul(3) / 4)
            .saturating_sub(ENCRYPTED_REASONING_HEADER_BYTES),
        normalize_bpt(bytes_per_token),
    )
}
#[inline]
#[must_use]
pub fn estimate_encrypted_compaction_tokens(encrypted_len: usize) -> u64 {
    (encrypted_len as u64).div_ceil(ENCRYPTED_COMPACTION_BYTES_PER_TOKEN)
}
#[inline]
#[must_use]
pub fn usage_anchor_tokens(usage: &Usage) -> u64 {
    usage.total_tokens.max(
        usage
            .prompt_tokens
            .max(
                usage
                    .cached_prompt_tokens
                    .saturating_add(usage.cache_creation_prompt_tokens),
            )
            .saturating_add(usage.completion_tokens),
    )
}
#[inline]
#[must_use]
pub fn compute_effective_window(
    context_window: u64,
    max_output_tokens: u64,
    output_reserve_cap: u64,
) -> u64 {
    context_window.saturating_sub(max_output_tokens.min(output_reserve_cap))
}
#[inline]
#[must_use]
pub fn compute_auto_compact_limit(
    effective_window: u64,
    trigger_percent: u8,
    safety_buffer_tokens: u64,
) -> u64 {
    ((u128::from(effective_window) * u128::from(trigger_percent.min(100)) / 100) as u64)
        .min(effective_window.saturating_sub(safety_buffer_tokens))
}

#[must_use]
pub fn reseed_tokens_after_compaction(
    base_estimate: u64,
    pre_compaction_total: u64,
    estimate_at_last_response: u64,
) -> u64 {
    if pre_compaction_total == 0 || estimate_at_last_response == 0 {
        return base_estimate;
    }
    let divisor = u128::from(estimate_at_last_response);
    let product = u128::from(base_estimate) * u128::from(pre_compaction_total);
    ((product + divisor / 2) / divisor).min(u128::from(pre_compaction_total)) as u64
}

/// 预热按总水位独立判断，预警或正文阈值不能提前触发预热。
#[must_use]
pub fn evaluate_window_status(
    active_tokens: u64,
    prefill_tokens: Option<u64>,
    scope: ThresholdScope,
    model: &ModelWindowSpec,
    auto_compact_window: Option<u64>,
    thresholds: WindowThresholds,
) -> WindowStatus {
    let (physical_cw, max_out) = (
        u64::from(model.context_window.into_inner()),
        u64::from(model.max_output_tokens.into_inner()),
    );
    let hard_effective_window =
        compute_effective_window(physical_cw, max_out, thresholds.output_reserve_cap);
    let effective_window = compute_effective_window(
        auto_compact_window.map_or(physical_cw, |w| w.min(physical_cw)),
        max_out,
        thresholds.output_reserve_cap,
    );
    let scope_tokens = match scope {
        ThresholdScope::Total => active_tokens,
        ThresholdScope::BodyAfterPrefix => {
            active_tokens.saturating_sub(prefill_tokens.unwrap_or(active_tokens))
        }
    };
    let compact_threshold = compute_auto_compact_limit(
        effective_window,
        thresholds.trigger_percent,
        thresholds.safety_buffer_tokens,
    );
    let warn_threshold = (if thresholds.enabled {
        compact_threshold
    } else {
        effective_window
    })
    .saturating_sub(thresholds.warn_margin_tokens);
    let prefire_threshold = thresholds.prefire_percent.map_or(u64::MAX, |pct| {
        (u128::from(effective_window) * u128::from(pct.min(100))).div_ceil(100) as u64
    });
    let blocking_threshold =
        hard_effective_window.saturating_sub(thresholds.blocking_margin_tokens);
    let level = if active_tokens >= blocking_threshold {
        WindowLevel::Blocked
    } else if thresholds.enabled && scope_tokens >= compact_threshold {
        WindowLevel::Compact
    } else if scope_tokens >= warn_threshold {
        WindowLevel::Warn
    } else if thresholds.enabled
        && thresholds.prefire_percent.is_some()
        && active_tokens >= prefire_threshold
    {
        WindowLevel::Prefire
    } else {
        WindowLevel::Ok
    };
    WindowStatus {
        level,
        active_tokens,
        scope_tokens,
        effective_window,
        hard_effective_window,
        compact_threshold,
        prefire_threshold,
        warn_threshold,
        blocking_threshold,
        free_tokens: free_tokens(hard_effective_window, active_tokens),
        usage_percent: usage_percentage_u8(active_tokens, hard_effective_window),
    }
}

#[inline]
fn measure_assistant_block(m: &mut ItemMetrics, block: &ContentBlock, bpt: u64) {
    match block {
        ContentBlock::Text(t) => m.add_text(t.as_str().len(), bpt),
        ContentBlock::Thinking(t) => m.add_text(t.as_str().len(), bpt),
        ContentBlock::RedactedThinking(r) => m.add_text(r.data.len(), bpt),
        ContentBlock::Refusal(r) => m.add_text(r.refusal.len(), bpt),
        ContentBlock::Image(img) => m.add_image(&img.source),
        ContentBlock::Video(v) => m.add_video(v.url.as_str().len()),
        ContentBlock::Audio(au) => m.add_audio(au.data.len(), bpt),
        ContentBlock::File(file) => m.add_text(
            file.file_data
                .as_deref()
                .or(file.filename.as_deref())
                .map_or(0, str::len),
            bpt,
        ),
        ContentBlock::ToolUse(tu) => {
            let b = (tu.name.as_str().len() as u64).saturating_add(tool_use_wire_arg_bytes(tu));
            m.wire_bytes = m.wire_bytes.saturating_add(b);
            m.tokens = m.tokens.saturating_add(div_bpt(b, bpt));
        }
        ContentBlock::ToolResult(_) => {
            // 三种协议都会跳过助手块内的 ToolResult，工具回包单独计量。
        }
        ContentBlock::Compaction(n) => {
            m.tokens = m
                .tokens
                .saturating_add(estimate_native_payload_tokens(&n.payload, bpt));
        }
    }
}

#[inline]
#[must_use]
pub(crate) fn measure_item(item: &ConversationItem, bpt: u64) -> ItemMetrics {
    let mut m = ItemMetrics::default();
    match item {
        ConversationItem::System(sys) => m.add_text(sys.as_str().len(), bpt),
        ConversationItem::User(u) => {
            for part in &u.prompt.content {
                match part {
                    PromptContent::Text(t) => m.add_text(t.as_str().len(), bpt),
                    PromptContent::Image(img) => m.add_image(&img.source),
                    PromptContent::Audio(a) => m.add_audio(a.data.len(), bpt),
                    PromptContent::Video(v) => m.add_video(v.url.as_str().len()),
                    PromptContent::File(f) => {
                        let (d, n) = (
                            f.file_data.as_deref().map_or(0, str::len) as u64,
                            f.filename.as_deref().map_or(0, str::len) as u64,
                        );
                        m.wire_bytes = m.wire_bytes.saturating_add(d).saturating_add(n);
                        m.tokens = m.tokens.saturating_add(div_bpt(
                            if f.file_data.is_some() { d } else { n },
                            bpt,
                        ));
                    }
                }
            }
        }
        ConversationItem::Assistant(assistant) => {
            for block in &assistant.content {
                measure_assistant_block(&mut m, block, bpt);
            }
            // 统一内容与原生历史可能描述同一条回复，两份表示不能重复计费。
            let Some(blocks) = assistant.messages_content.as_deref() else {
                return m;
            };
            let native = measure_messages(blocks, bpt);
            m.tokens = m.tokens.max(native.tokens);
            m.wire_bytes = m.wire_bytes.max(native.wire_bytes);
            m.has_evictable_b64 |= native.has_evictable_b64;
        }
        ConversationItem::ToolResult(res) => {
            for part in &res.content {
                match part {
                    ToolExecOutput::Text(t) => m.add_text(t.as_str().len(), bpt),
                    ToolExecOutput::Image(img) => m.add_image(&img.source),
                    ToolExecOutput::File(file) => m.add_text(
                        file.file_data
                            .as_deref()
                            .or(file.filename.as_deref())
                            .map_or(0, str::len),
                        bpt,
                    ),
                }
            }
        }
        ConversationItem::BackendToolCall(c) => {
            let b = json_encoded_byte_len(c);
            m.wire_bytes = b;
            m.tokens = div_bpt(b, bpt);
        }
        ConversationItem::Reasoning(r) => match r {
            ReasoningItem::Responses(rr) => {
                let p = responses_reasoning_plain_bytes(rr);
                let e = rr
                    .encrypted_content
                    .as_deref()
                    .map_or(0, |s| estimate_encrypted_reasoning_tokens(s.len(), bpt));
                m.wire_bytes =
                    p.saturating_add(rr.encrypted_content.as_deref().map_or(0, str::len) as u64);
                m.tokens = div_bpt(p, bpt).max(e);
            }
            ReasoningItem::Anthropic(t) => m.add_text(t.thinking.len(), bpt),
            ReasoningItem::AnthropicRedacted(r) => m.add_text(r.data.len(), bpt),
            ReasoningItem::Text { text } => m.add_text(text.len(), bpt),
        },
        ConversationItem::ResponsesOutput(h) => {
            for inner in &h.items {
                m.add_assign(measure_item(inner, bpt));
            }
            for out in h.output.iter() {
                let OutputItem::Compaction(checkpoint) = out else {
                    continue;
                };
                let len = checkpoint.encrypted_content.len();
                m.wire_bytes = m.wire_bytes.saturating_add(len as u64);
                m.tokens = m
                    .tokens
                    .saturating_add(estimate_encrypted_compaction_tokens(len));
            }
        }
        ConversationItem::MessagesPause(pause) => m = measure_messages(&pause.content, bpt),
        ConversationItem::Compaction(checkpoint) => {
            match (checkpoint.native.as_deref(), checkpoint.summary.as_ref()) {
                (Some(native), _) => {
                    m.tokens = estimate_native_payload_tokens(&native.payload, bpt);
                    m.wire_bytes = json_encoded_byte_len(&native.payload);
                }
                (None, Some(summary)) => m.add_text(summary.as_str().len(), bpt),
                (None, None) => { /* 空检查点没有可回放内容。 */ }
            }
        }
    }
    m
}

fn measure_messages(blocks: &[MessagesContentBlock], bpt: u64) -> ItemMetrics {
    let mut metrics = ItemMetrics::default();
    for block in blocks {
        metrics.tokens = metrics
            .tokens
            .saturating_add(estimate_anthropic_block_tokens(block, bpt));
        metrics.wire_bytes = metrics
            .wire_bytes
            .saturating_add(json_encoded_byte_len(block));
        let MessagesContentBlock::Image(image) = block else {
            continue;
        };
        let NativeImageSource::Base64 { data, .. } = &image.source else {
            continue;
        };
        metrics.has_evictable_b64 |= data.len() > IMAGE_STRIP_PLACEHOLDER.len();
    }
    metrics
}

#[must_use]
pub fn estimate_item_tokens(item: &ConversationItem, bytes_per_token: u64) -> u64 {
    measure_item(item, normalize_bpt(bytes_per_token)).tokens
}

#[inline]
#[must_use]
pub fn estimate_item_recompact_tokens(
    item: &ConversationItem,
    bytes_per_token: u64,
    exclude_reasoning: bool,
) -> u64 {
    let bpt = normalize_bpt(bytes_per_token);
    if !exclude_reasoning {
        return measure_item(item, bpt).tokens;
    }
    estimate_item_tokens_without_reasoning(item, bpt)
}

fn estimate_item_tokens_without_reasoning(item: &ConversationItem, bpt: u64) -> u64 {
    match item {
        ConversationItem::Reasoning(_) => 0,
        ConversationItem::Assistant(a) if a.content.is_empty() => {
            a.messages_content.as_deref().map_or(0, |blocks| {
                blocks.iter().fold(0_u64, |acc, b| match b {
                    MessagesContentBlock::Thinking(_)
                    | MessagesContentBlock::RedactedThinking(_) => acc,
                    other => acc.saturating_add(estimate_anthropic_block_tokens(other, bpt)),
                })
            })
        }
        ConversationItem::Assistant(a) => {
            let mut m = ItemMetrics::default();
            for block in &a.content {
                match block {
                    ContentBlock::Thinking(_) | ContentBlock::RedactedThinking(_) => continue,
                    visible => measure_assistant_block(&mut m, visible, bpt),
                }
            }
            m.tokens
        }
        ConversationItem::ResponsesOutput(h) => {
            let mut tokens = h.items.iter().fold(0_u64, |acc, inner| {
                acc.saturating_add(estimate_item_tokens_without_reasoning(inner, bpt))
            });
            for out in h.output.iter() {
                let OutputItem::Compaction(checkpoint) = out else {
                    continue;
                };
                tokens = tokens.saturating_add(estimate_encrypted_compaction_tokens(
                    checkpoint.encrypted_content.len(),
                ));
            }
            tokens
        }
        ConversationItem::MessagesPause(p) => p.content.iter().fold(0_u64, |acc, b| match b {
            MessagesContentBlock::Thinking(_) | MessagesContentBlock::RedactedThinking(_) => acc,
            other => acc.saturating_add(estimate_anthropic_block_tokens(other, bpt)),
        }),
        other => measure_item(other, bpt).tokens,
    }
}
#[must_use]
pub fn estimate_items_tokens(items: &[ConversationItem], bytes_per_token: u64) -> u64 {
    let bpt = normalize_bpt(bytes_per_token);
    items.iter().fold(0_u64, |acc, item| {
        acc.saturating_add(measure_item(item, bpt).tokens)
    })
}
#[must_use]
pub fn estimate_tool_defs_tokens(tools: Option<&dyn ToolDefSource>, bytes_per_token: u64) -> u64 {
    let Some(source) = tools else {
        return 0;
    };
    let bpt = normalize_bpt(bytes_per_token);
    (0..source.tool_len()).fold(0_u64, |acc, idx| {
        let d = source.tool_at(idx);
        let sb = match d.parameters {
            ToolSchemaRef::RawJson(raw) => raw.len() as u64,
            ToolSchemaRef::Value(v) => json_encoded_byte_len(v),
        };
        acc.saturating_add(div_bpt(
            (d.name.as_str().len() as u64)
                .saturating_add(d.description.map_or(0, str::len) as u64)
                .saturating_add(sb),
            bpt,
        ))
    })
}
#[must_use]
pub fn estimate_active_tokens(
    items: &[ConversationItem],
    tracker: &TokenTracker,
    bytes_per_token: u64,
) -> u64 {
    let Some(a) = tracker.anchor else {
        return estimate_items_tokens(items, bytes_per_token);
    };
    let Some(tail) = items.get(a.covered_item_count..) else {
        return estimate_items_tokens(items, bytes_per_token);
    };
    a.reported_tokens
        .saturating_add(estimate_items_tokens(tail, bytes_per_token))
}

#[must_use]
pub fn estimate_active_tokens_cached(
    ctx: &Context,
    state: &CompactionState,
    bytes_per_token: u64,
) -> u64 {
    let items = ctx.conversations();
    let bpt = normalize_bpt(bytes_per_token);
    match state.tracker.anchor {
        Some(anchor) if anchor.covered_item_count <= items.len() => {
            anchor.reported_tokens.saturating_add(estimate_items_tokens(
                items.split_at(anchor.covered_item_count).1,
                bpt,
            ))
        }
        Some(_) | None => state.estimate_tokens_readonly(ctx, bpt),
    }
}

#[inline]
fn estimate_anthropic_compaction_tokens(c: &CompactionBlock, bpt: u64) -> u64 {
    match (c.content.as_deref(), c.encrypted_content.as_deref()) {
        (Some(t), _) => div_bpt(t.len() as u64, bpt),
        (None, Some(e)) => estimate_encrypted_compaction_tokens(e.len()),
        (None, None) => 0,
    }
}

fn estimate_native_payload_tokens(payload: &CompactionPayload, bpt: u64) -> u64 {
    match payload {
        CompactionPayload::Responses { output } => output.iter().fold(0_u64, |a, i| {
            a.saturating_add(estimate_compact_item_tokens(i, bpt))
        }),
        CompactionPayload::Anthropic(c) => estimate_anthropic_compaction_tokens(c, bpt),
    }
}

fn estimate_anthropic_block_tokens(block: &MessagesContentBlock, bpt: u64) -> u64 {
    match block {
        MessagesContentBlock::Text(t) => div_bpt(t.text.len() as u64, bpt),
        MessagesContentBlock::Image(_) => IMAGE_TOKEN_ESTIMATE,
        MessagesContentBlock::Thinking(t) => div_bpt(t.thinking.len() as u64, bpt),
        MessagesContentBlock::RedactedThinking(r) => div_bpt(r.data.len() as u64, bpt),
        MessagesContentBlock::ToolUse(tu) => div_bpt(
            (tu.name.len() as u64).saturating_add(json_encoded_byte_len(&tu.input)),
            bpt,
        ),
        MessagesContentBlock::Compaction(c) => estimate_anthropic_compaction_tokens(c, bpt),
        MessagesContentBlock::ServerToolUse(_)
        | MessagesContentBlock::WebSearchToolResult(_)
        | MessagesContentBlock::WebFetchToolResult(_)
        | MessagesContentBlock::CodeExecutionToolResult(_)
        | MessagesContentBlock::BashCodeExecutionToolResult(_)
        | MessagesContentBlock::TextEditorCodeExecutionToolResult(_)
        | MessagesContentBlock::ToolSearchToolResult(_)
        | MessagesContentBlock::ContainerUpload(_)
        | MessagesContentBlock::AdvisorToolResult(_)
        | MessagesContentBlock::McpToolUse(_)
        | MessagesContentBlock::McpToolResult(_)
        | MessagesContentBlock::McpToolListing(_)
        | MessagesContentBlock::Fallback(_)
        | MessagesContentBlock::Unknown => div_bpt(json_encoded_byte_len(block), bpt),
    }
}

fn estimate_compact_item_tokens(item: &CompactItem, bpt: u64) -> u64 {
    match item {
        CompactItem::Compaction {
            encrypted_content, ..
        } => estimate_encrypted_compaction_tokens(encrypted_content.len()),
        CompactItem::FunctionCallOutput {
            output: CompactMessageContent::Text(s),
            ..
        }
        | CompactItem::Message {
            content: CompactMessageContent::Text(s),
            ..
        } => div_bpt(s.len() as u64, bpt),
        CompactItem::FunctionCallOutput {
            output: CompactMessageContent::Blocks(blocks),
            ..
        }
        | CompactItem::Message {
            content: CompactMessageContent::Blocks(blocks),
            ..
        } => {
            let (mut tok, mut imgs) = (0_u64, 0_u64);
            for b in blocks {
                match b {
                    CompactContentBlock::InputText { text }
                    | CompactContentBlock::OutputText { text, .. } => {
                        tok = tok.saturating_add(div_bpt(text.len() as u64, bpt))
                    }
                    CompactContentBlock::InputImage { .. } => imgs = imgs.saturating_add(1),
                    CompactContentBlock::Refusal { refusal } => {
                        tok = tok.saturating_add(div_bpt(refusal.len() as u64, bpt))
                    }
                    CompactContentBlock::InputFile { .. } => {
                        tok = tok.saturating_add(div_bpt(json_encoded_byte_len(b), bpt));
                    }
                }
            }
            tok.saturating_add(estimate_image_tokens(imgs))
        }
        CompactItem::Reasoning {
            encrypted_content, ..
        } => encrypted_content
            .as_deref()
            .map_or(0, |s| estimate_encrypted_reasoning_tokens(s.len(), bpt)),
        CompactItem::FunctionCall {
            name, arguments, ..
        } => div_bpt(
            (name.len() as u64).saturating_add(arguments.len() as u64),
            bpt,
        ),
    }
}
