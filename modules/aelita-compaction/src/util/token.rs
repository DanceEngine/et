//! 零分配 Token 估算、统一条目度量、窗口水位计算与压缩后服务端比率重播。

use std::fmt::{Result as FmtResult, Write as FmtWrite};

use aelita_protocol_serialization::{ToolDefSource, ToolSchemaRef};
use aelita_token_estimation::{
    BYTES_PER_TOKEN, IMAGE_TOKEN_ESTIMATE, estimate_image_tokens, free_tokens, usage_percentage_u8,
};
use aelita_types::anthropic::{CompactionBlock, MessagesContentBlock};
use aelita_types::basic_types::{ContentBlock, ImageSource, ToolExecOutput, ToolSpec, ToolUse};
use aelita_types::context::{
    BackendToolCallItem, BackendToolKind, CompactionPayload, ConversationItem,
    IMAGE_STRIP_PLACEHOLDER, ReasoningItem,
};
use aelita_types::openai::responses::{
    CompactContentBlock, CompactItem, CompactMessageContent, OutputItem,
    ReasoningItem as ResponsesReasoningItem, WebSearchAction,
};
use aelita_types::prompt::PromptContent;
use aelita_types::protocol::Usage;
use serde_json::Value;

use crate::types::{ModelWindowSpec, ThresholdScope, TokenTracker, WindowLevel, WindowStatus};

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
    pub has_image: bool,
    pub has_evictable_b64: bool,
}

impl ItemMetrics {
    #[inline]
    fn add_assign(&mut self, o: Self) {
        self.tokens = self.tokens.saturating_add(o.tokens);
        self.wire_bytes = self.wire_bytes.saturating_add(o.wire_bytes);
        self.has_image |= o.has_image;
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
    fn add_image(&mut self, source: &ImageSource, track: bool) {
        self.tokens = self.tokens.saturating_add(IMAGE_TOKEN_ESTIMATE);
        self.wire_bytes = self.wire_bytes.saturating_add(match source {
            ImageSource::Base64(b) => b.data.len() as u64,
            ImageSource::Url(u) => u.as_str().len() as u64,
            ImageSource::FileId(id) => id.as_str().len() as u64,
        });
        if track {
            self.has_image = true;
            self.has_evictable_b64 |= matches!(source, ImageSource::Base64(b) if b.data.len() > IMAGE_STRIP_PLACEHOLDER.len());
        }
    }
}

#[inline]
pub(crate) const fn normalize_bpt(bpt: u64) -> u64 {
    if bpt == 0 { BYTES_PER_TOKEN } else { bpt }
}
#[inline]
const fn div_bpt(bytes: u64, bpt: u64) -> u64 {
    if bpt == BYTES_PER_TOKEN {
        bytes >> 2
    } else {
        bytes / bpt
    }
}
#[inline]
fn u64_decimal_len(n: u64) -> u64 {
    if n == 0 { 1 } else { u64::from(n.ilog10()) + 1 }
}

#[inline]
fn json_str_encoded_len(s: &str) -> u64 {
    let mut extra = 2_u64;
    for &b in s.as_bytes() {
        if b < 0x20 || b == b'"' || b == b'\\' {
            extra = extra.saturating_add(match b {
                b'"' | b'\\' | 0x08 | 0x0C | b'\n' | b'\r' | b'\t' => 1,
                _ => 5,
            });
        }
    }
    (s.len() as u64).saturating_add(extra)
}

struct FmtByteCounter(u64);
impl FmtWrite for FmtByteCounter {
    #[inline]
    fn write_str(&mut self, s: &str) -> FmtResult {
        self.0 = self.0.saturating_add(s.len() as u64);
        Ok(())
    }
}

/// 零堆分配直接计算 `serde_json::Value` 紧凑 JSON 精确字节数。
#[must_use]
pub(crate) fn json_encoded_byte_len(value: &Value) -> u64 {
    match value {
        Value::Null => 4,
        Value::Bool(b) => {
            if *b {
                4
            } else {
                5
            }
        }
        Value::Number(n) => {
            if let Some(u) = n.as_u64() {
                u64_decimal_len(u)
            } else if let Some(i) = n.as_i64() {
                1_u64.saturating_add(u64_decimal_len(i.unsigned_abs()))
            } else {
                let mut c = FmtByteCounter(0);
                if write!(c, "{n}").is_ok() { c.0 } else { 0 }
            }
        }
        Value::String(s) => json_str_encoded_len(s),
        Value::Array(arr) => arr.iter().fold(
            2_u64.saturating_add(arr.len().saturating_sub(1) as u64),
            |a, v| a.saturating_add(json_encoded_byte_len(v)),
        ),
        Value::Object(map) => map.iter().fold(
            2_u64.saturating_add(map.len().saturating_sub(1) as u64),
            |a, (k, v)| {
                a.saturating_add(json_str_encoded_len(k))
                    .saturating_add(1)
                    .saturating_add(json_encoded_byte_len(v))
            },
        ),
    }
}

#[inline]
fn tool_use_wire_arg_bytes(tu: &ToolUse) -> u64 {
    tu.raw_arguments
        .as_deref()
        .map_or_else(|| json_encoded_byte_len(&tu.input.0), |r| r.len() as u64)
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

#[inline]
fn backend_tool_call_summary_bytes(call: &BackendToolCallItem) -> u64 {
    match &call.kind {
        BackendToolKind::WebSearch(ws) => 21_u64.saturating_add(match ws.action.as_ref() {
            Some(WebSearchAction::Search { query, queries, .. }) => 8_u64.saturating_add(
                query
                    .as_deref()
                    .or_else(|| queries.first().map(String::as_str))
                    .map_or(0, str::len) as u64,
            ),
            Some(WebSearchAction::OpenPage { url }) => {
                6_u64.saturating_add(url.as_deref().map_or(1, str::len) as u64)
            }
            Some(WebSearchAction::FindInPage { pattern, url }) => 11_u64
                .saturating_add(pattern.len() as u64)
                .saturating_add(url.len() as u64),
            Some(WebSearchAction::Unknown) | None => 6,
        }),
        BackendToolKind::XSearch(ct) => 21_u64
            .saturating_add(ct.name.len() as u64)
            .saturating_add(ct.input.len() as u64),
        BackendToolKind::CodeInterpreter(ci) => ci
            .code
            .as_deref()
            .map_or(26, |c| 27_u64.saturating_add(c.len().min(103) as u64)),
        BackendToolKind::Responses { call } => {
            10_u64.saturating_add(call.identity().1.len() as u64)
        }
    }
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
    div_bpt(text.len() as u64, normalize_bpt(bytes_per_token))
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
    let scaled = ((base_estimate as f64)
        * ((pre_compaction_total as f64) / (estimate_at_last_response as f64)))
        .round();
    if !scaled.is_finite() || scaled <= 0.0 {
        return base_estimate.min(pre_compaction_total);
    }
    (if scaled >= u64::MAX as f64 {
        u64::MAX
    } else {
        scaled as u64
    })
    .min(pre_compaction_total)
}

/// 评估五级上下文窗口水位（单调性不变量：`prefire_threshold <= warn_threshold <= compact_threshold`）。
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
        ((u128::from(effective_window) * u128::from(pct.min(100)) / 100) as u64)
            .min(warn_threshold)
            .min(compact_threshold)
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
#[must_use]
pub(crate) fn measure_item(item: &ConversationItem, bpt: u64) -> ItemMetrics {
    let mut m = ItemMetrics::default();
    match item {
        ConversationItem::System(sys) => m.add_text(sys.as_str().len(), bpt),
        ConversationItem::User(u) => {
            for part in &u.prompt.content {
                match part {
                    PromptContent::Text(t) => m.add_text(t.as_str().len(), bpt),
                    PromptContent::Image(img) => m.add_image(&img.source, true),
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
        ConversationItem::Assistant(a) if a.content.is_empty() => {
            if let Some(blocks) = a.messages_content.as_ref() {
                for b in blocks.iter() {
                    m.tokens = m
                        .tokens
                        .saturating_add(estimate_anthropic_block_tokens(b, bpt));
                }
            }
        }
        ConversationItem::Assistant(a) => {
            for block in &a.content {
                match block {
                    ContentBlock::Text(t) => m.add_text(t.as_str().len(), bpt),
                    ContentBlock::Thinking(t) => m.add_text(t.as_str().len(), bpt),
                    ContentBlock::RedactedThinking(r) => m.add_text(r.data.len(), bpt),
                    ContentBlock::Refusal(r) => m.add_text(r.as_str().len(), bpt),
                    ContentBlock::Image(img) => m.add_image(&img.source, true),
                    ContentBlock::Video(v) => m.add_video(v.url.as_str().len()),
                    ContentBlock::Audio(au) => m.add_audio(au.data.len(), bpt),
                    ContentBlock::File(f) => {
                        if let Some(d) = f.file_data.as_deref() {
                            m.add_text(d.len(), bpt);
                        }
                    }
                    ContentBlock::ToolUse(tu) => {
                        let b = (tu.name.as_str().len() as u64)
                            .saturating_add(tool_use_wire_arg_bytes(tu));
                        m.wire_bytes = m.wire_bytes.saturating_add(b);
                        m.tokens = m.tokens.saturating_add(div_bpt(b, bpt));
                    }
                    ContentBlock::ToolResult(tr) => {
                        for p in &tr.content {
                            match p {
                                ToolExecOutput::Text(t) => m.add_text(t.as_str().len(), bpt),
                                ToolExecOutput::Image(img) => m.add_image(&img.source, false),
                                ToolExecOutput::File(f) => {
                                    m.wire_bytes = m.wire_bytes.saturating_add(
                                        f.file_data.as_deref().map_or(0, str::len) as u64,
                                    )
                                }
                            }
                        }
                    }
                    ContentBlock::Compaction(n) => {
                        m.tokens = m
                            .tokens
                            .saturating_add(estimate_native_payload_tokens(&n.payload, bpt))
                    }
                }
            }
        }
        ConversationItem::ToolResult(res) => {
            for part in &res.content {
                match part {
                    ToolExecOutput::Text(t) => m.add_text(t.as_str().len(), bpt),
                    ToolExecOutput::Image(img) => m.add_image(&img.source, true),
                    ToolExecOutput::File(f) => {
                        if let Some(d) = f.file_data.as_deref() {
                            m.add_text(d.len(), bpt);
                        }
                    }
                }
            }
        }
        ConversationItem::BackendToolCall(c) => {
            let b = backend_tool_call_summary_bytes(c);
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
                m.wire_bytes = p;
                m.tokens = div_bpt(p, bpt).max(e);
            }
            ReasoningItem::Anthropic(t) => m.add_text(t.thinking.len(), bpt),
            ReasoningItem::AnthropicRedacted(r) => m.tokens = div_bpt(r.data.len() as u64, bpt),
            ReasoningItem::Text { text } => m.add_text(text.len(), bpt),
        },
        ConversationItem::ResponsesOutput(h) => {
            for inner in &h.items {
                m.add_assign(measure_item(inner, bpt));
            }
            for out in h.output.iter() {
                if let OutputItem::Compaction(c) = out {
                    m.tokens = m
                        .tokens
                        .saturating_add(estimate_encrypted_compaction_tokens(
                            c.encrypted_content.len(),
                        ));
                }
            }
        }
        ConversationItem::MessagesPause(p) => {
            for b in p.content.iter() {
                m.tokens = m
                    .tokens
                    .saturating_add(estimate_anthropic_block_tokens(b, bpt));
                m.wire_bytes = m.wire_bytes.saturating_add(match b {
                    MessagesContentBlock::Text(t) => t.text.len() as u64,
                    MessagesContentBlock::Thinking(t) => t.thinking.len() as u64,
                    _ => 0,
                });
            }
        }
        ConversationItem::Compaction(c) => {
            m.wire_bytes = c.text_summary().map_or(0, str::len) as u64;
            if let Some(s) = c.summary.as_ref() {
                m.tokens = div_bpt(s.as_str().len() as u64, bpt);
            } else if let Some(n) = c.native.as_deref() {
                m.tokens = estimate_native_payload_tokens(&n.payload, bpt);
            }
        }
    }
    m
}

#[must_use]
pub fn estimate_item_tokens(item: &ConversationItem, bytes_per_token: u64) -> u64 {
    measure_item(item, normalize_bpt(bytes_per_token)).tokens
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
pub fn estimate_tool_specs_tokens(tools: &[ToolSpec], bytes_per_token: u64) -> u64 {
    estimate_tool_defs_tokens(Some(&tools), bytes_per_token)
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
        _ => 0,
    }
}

fn estimate_compact_item_tokens(item: &CompactItem, bpt: u64) -> u64 {
    match item {
        CompactItem::Compaction {
            encrypted_content, ..
        } => estimate_encrypted_compaction_tokens(encrypted_content.len()),
        CompactItem::Message {
            content: CompactMessageContent::Text(s),
            ..
        } => div_bpt(s.len() as u64, bpt),
        CompactItem::Message {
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
                    CompactContentBlock::InputImage { .. }
                    | CompactContentBlock::InputVideo { .. } => imgs = imgs.saturating_add(1),
                    CompactContentBlock::Refusal { refusal } => {
                        tok = tok.saturating_add(div_bpt(refusal.len() as u64, bpt))
                    }
                    _ => {}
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
        CompactItem::FunctionCallOutput {
            output: CompactMessageContent::Text(s),
            ..
        } => div_bpt(s.len() as u64, bpt),
        CompactItem::FunctionCallOutput {
            output: CompactMessageContent::Blocks(b),
            ..
        } => estimate_image_tokens(b.len() as u64),
    }
}
