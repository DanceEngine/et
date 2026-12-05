//! 零分配 Token 估算、窗口水位计算与压缩后服务端比率重播。

use std::io::{self, Write};

use aelita_protocol_serialization::{ToolDefSource, ToolSchemaRef};
use aelita_token_estimation::{
    BYTES_PER_TOKEN, IMAGE_TOKEN_ESTIMATE, estimate_image_tokens, estimate_tokens, free_tokens,
    usage_percentage_u8,
};
use aelita_types::anthropic::MessagesContentBlock;
use aelita_types::basic_types::{ContentBlock, ToolExecOutput, ToolSpec, ToolUse};
use aelita_types::context::{
    BackendToolCallItem, BackendToolKind, CompactionPayload, ConversationItem, ReasoningItem,
};
use aelita_types::openai::responses::{
    CompactContentBlock, CompactItem, CompactMessageContent, OutputItem,
    ReasoningItem as ResponsesReasoningItem, WebSearchAction,
};
use aelita_types::prompt::PromptContent;
use aelita_types::protocol::Usage;
use serde_json::Value;

use crate::types::{ModelWindowSpec, ThresholdScope, TokenTracker, WindowLevel, WindowStatus};

/// 默认自动压缩触发比例（92%，对齐 AgentCore 概念模型）。
pub const DEFAULT_TRIGGER_PERCENT: u8 = 92;

/// 默认后台预压缩触发比例（70%）。
pub const DEFAULT_PREFIRE_PERCENT: u8 = 70;

/// 默认输出预留上限（20,000 tokens，避免大输出上限模型过度侵蚀输入窗口）。
pub const DEFAULT_OUTPUT_RESERVE_CAP: u64 = 20_000;

/// 默认自动压缩距有效窗口的最小绝对安全缓冲（13,000 tokens）。
pub const DEFAULT_SAFETY_BUFFER_TOKENS: u64 = 13_000;

/// 默认警告水位距自动压缩阈值的余量（20,000 tokens）。
pub const DEFAULT_WARN_MARGIN_TOKENS: u64 = 20_000;

/// 默认硬阻塞水位距硬有效窗口的余量（3,000 tokens）。
pub const DEFAULT_BLOCKING_MARGIN_TOKENS: u64 = 3_000;

/// 未知时长音频文件的保守预留 token（按 20 分钟 × 10 tok/s 折算）。
pub const AUDIO_UNKNOWN_DURATION_TOKENS: u64 = 12_000;

/// 加密推理块近似还原时的固定头开销（字节）。
const ENCRYPTED_REASONING_HEADER_BYTES: u64 = 650;

/// 加密压缩块每 token 约占的密文字节数（3x 压缩比 × 4 字节/token）。
const ENCRYPTED_COMPACTION_BYTES_PER_TOKEN: u64 = 12;

/// 零堆分配 JSON 字节计数器：与 `serde_json::to_string(v).len()` 字节级等价，但零堆分配。
struct ByteCountWriter(u64);

impl Write for ByteCountWriter {
    #[inline]
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0 = self.0.saturating_add(buf.len() as u64);
        Ok(buf.len())
    }

    #[inline]
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// 零堆分配计算 `serde_json::Value` 紧凑序列化后的精确字节数。
#[inline]
#[must_use]
pub(crate) fn json_encoded_byte_len(value: &Value) -> u64 {
    let mut counter = ByteCountWriter(0);
    match serde_json::to_writer(&mut counter, value) {
        Ok(()) => counter.0,
        Err(err) => {
            tracing::warn!(
                error = %err,
                "failed to serialize json value while measuring byte length"
            );
            0
        }
    }
}

/// 零堆分配计算 `ToolUse` 线载荷参数字节数（优先直接取 `raw_arguments` 长度）。
#[inline]
#[must_use]
pub(crate) fn tool_use_wire_arg_bytes(tu: &ToolUse) -> u64 {
    match tu.raw_arguments.as_deref() {
        Some(raw) => raw.len() as u64,
        None => json_encoded_byte_len(&tu.input.0),
    }
}

/// 零堆分配计算 OpenAI Responses 推理项明文总字节数。
#[inline]
#[must_use]
pub(crate) fn responses_reasoning_plain_bytes(r: &ResponsesReasoningItem) -> u64 {
    let mut bytes = 0_u64;
    for s in &r.summary {
        bytes = bytes.saturating_add(s.text.len() as u64);
    }
    for c in &r.content {
        bytes = bytes.saturating_add(c.text.len() as u64);
    }
    bytes
}

/// 零堆分配估算 `BackendToolCallItem` 文本摘要字节数（与 `text_summary()` 近似等价）。
#[inline]
#[must_use]
pub(crate) fn backend_tool_call_summary_bytes(call: &BackendToolCallItem) -> u64 {
    match &call.kind {
        BackendToolKind::WebSearch(ws) => {
            let base = "[backend web_search] ".len() as u64;
            let action = match ws.action.as_ref() {
                Some(WebSearchAction::Search { query, queries, .. }) => {
                    let q_len = query
                        .as_deref()
                        .or_else(|| queries.first().map(String::as_str))
                        .map_or(0, str::len) as u64;
                    ("search: ".len() as u64).saturating_add(q_len)
                }
                Some(WebSearchAction::OpenPage { url }) => {
                    let u_len = url.as_deref().map_or(1, str::len) as u64;
                    ("open: ".len() as u64).saturating_add(u_len)
                }
                Some(WebSearchAction::FindInPage { pattern, url }) => ("find \"\" in ".len()
                    as u64)
                    .saturating_add(pattern.len() as u64)
                    .saturating_add(url.len() as u64),
                Some(WebSearchAction::Unknown) | None => "search".len() as u64,
            };
            base.saturating_add(action)
        }
        BackendToolKind::XSearch(ct) => ("[backend x_search] ()".len() as u64)
            .saturating_add(ct.name.len() as u64)
            .saturating_add(ct.input.len() as u64),
        BackendToolKind::CodeInterpreter(ci) => match ci.code.as_deref() {
            Some(code) => ("[backend code_interpreter] ".len() as u64)
                .saturating_add((code.len().min(103)) as u64),
            None => "[backend code_interpreter]".len() as u64,
        },
        BackendToolKind::Responses { call } => {
            ("[backend ]".len() as u64).saturating_add(call.identity().1.len() as u64)
        }
    }
}

/// 窗口水位判定参数包。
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

/// 按指定字节比估算纯文本 token 数。
#[inline]
#[must_use]
pub fn estimate_text_tokens(text: &str, bytes_per_token: u64) -> u64 {
    if bytes_per_token == BYTES_PER_TOKEN || bytes_per_token == 0 {
        estimate_tokens(text)
    } else {
        (text.len() as u64) / bytes_per_token
    }
}

/// 估算加密推理块（如 OpenAI Responses `encrypted_content`）对应的 token 数。
#[inline]
#[must_use]
pub fn estimate_encrypted_reasoning_tokens(encrypted_len: usize, bytes_per_token: u64) -> u64 {
    let bpt = if bytes_per_token == 0 {
        BYTES_PER_TOKEN
    } else {
        bytes_per_token
    };
    let approx_bytes = ((encrypted_len as u64).saturating_mul(3) / 4)
        .saturating_sub(ENCRYPTED_REASONING_HEADER_BYTES);
    approx_bytes / bpt
}

/// 估算不透明加密压缩项（`Compaction.encrypted_content`）对应的 token 数（每 12 密文字节折合 1 token，向上取整）。
#[inline]
#[must_use]
pub fn estimate_encrypted_compaction_tokens(encrypted_len: usize) -> u64 {
    (encrypted_len as u64).div_ceil(ENCRYPTED_COMPACTION_BYTES_PER_TOKEN)
}

/// 从跨协议归一化 `Usage` 中提取单轮活跃上下文实测锚点 token 数。
#[inline]
#[must_use]
pub fn usage_anchor_tokens(usage: &Usage) -> u64 {
    let input_with_cache = usage.prompt_tokens.max(
        usage
            .cached_prompt_tokens
            .saturating_add(usage.cache_creation_prompt_tokens),
    );
    let sum = input_with_cache.saturating_add(usage.completion_tokens);
    usage.total_tokens.max(sum)
}

/// 计算扣除输出预留后的有效上下文窗口。
#[inline]
#[must_use]
pub fn compute_effective_window(
    context_window: u64,
    max_output_tokens: u64,
    output_reserve_cap: u64,
) -> u64 {
    let reserve = max_output_tokens.min(output_reserve_cap);
    context_window.saturating_sub(reserve)
}

/// 计算自动压缩触发阈值：`min(floor(eff * pct / 100), eff - safety_buffer)`。
#[inline]
#[must_use]
pub fn compute_auto_compact_limit(
    effective_window: u64,
    trigger_percent: u8,
    safety_buffer_tokens: u64,
) -> u64 {
    let pct_limit =
        (u128::from(effective_window) * u128::from(trigger_percent.min(100)) / 100) as u64;
    let buf_limit = effective_window.saturating_sub(safety_buffer_tokens);
    pct_limit.min(buf_limit)
}

/// 压缩替换后按服务端实测膨胀比率重播初始占用估算，并硬顶为 `pre_compaction_total`。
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
    let scaled_u64 = if scaled >= u64::MAX as f64 {
        u64::MAX
    } else {
        scaled as u64
    };
    scaled_u64.min(pre_compaction_total)
}

/// 评估五级上下文窗口水位。
#[must_use]
pub fn evaluate_window_status(
    active_tokens: u64,
    prefill_tokens: Option<u64>,
    scope: ThresholdScope,
    model: &ModelWindowSpec,
    auto_compact_window: Option<u64>,
    thresholds: WindowThresholds,
) -> WindowStatus {
    let physical_cw = u64::from(model.context_window.into_inner());
    let max_out = u64::from(model.max_output_tokens.into_inner());
    let hard_effective_window =
        compute_effective_window(physical_cw, max_out, thresholds.output_reserve_cap);
    let scoped_cw = auto_compact_window.map_or(physical_cw, |w| w.min(physical_cw));
    let effective_window =
        compute_effective_window(scoped_cw, max_out, thresholds.output_reserve_cap);

    let scope_tokens = match scope {
        ThresholdScope::Total => active_tokens,
        ThresholdScope::BodyAfterPrefix => {
            let base = prefill_tokens.unwrap_or(active_tokens);
            active_tokens.saturating_sub(base)
        }
    };

    let compact_threshold = compute_auto_compact_limit(
        effective_window,
        thresholds.trigger_percent,
        thresholds.safety_buffer_tokens,
    );
    let prefire_threshold = thresholds.prefire_percent.map_or(u64::MAX, |pct| {
        let pct_limit = (u128::from(effective_window) * u128::from(pct.min(100)) / 100) as u64;
        pct_limit.min(compact_threshold)
    });
    let warn_base = if thresholds.enabled {
        compact_threshold
    } else {
        effective_window
    };
    let warn_threshold = warn_base.saturating_sub(thresholds.warn_margin_tokens);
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

/// 零堆分配估算单条 `ConversationItem` 的 token 占用。
#[must_use]
pub fn estimate_item_tokens(item: &ConversationItem, bytes_per_token: u64) -> u64 {
    let bpt = if bytes_per_token == 0 {
        BYTES_PER_TOKEN
    } else {
        bytes_per_token
    };
    match item {
        ConversationItem::System(sys) => estimate_text_tokens(sys.as_str(), bpt),
        ConversationItem::User(user) => {
            let mut total = 0_u64;
            for part in &user.prompt.content {
                match part {
                    PromptContent::Text(t) => {
                        total = total.saturating_add(estimate_text_tokens(t.as_str(), bpt));
                    }
                    PromptContent::Image(_) => {
                        total = total.saturating_add(IMAGE_TOKEN_ESTIMATE);
                    }
                    PromptContent::Audio(audio) => {
                        let data_est = estimate_text_tokens(&audio.data, bpt);
                        total = total.saturating_add(data_est.min(AUDIO_UNKNOWN_DURATION_TOKENS));
                    }
                    PromptContent::Video(_) => {
                        total = total.saturating_add(IMAGE_TOKEN_ESTIMATE);
                    }
                    PromptContent::File(file) => {
                        if let Some(data) = file.file_data.as_deref() {
                            total = total.saturating_add(estimate_text_tokens(data, bpt));
                        } else if let Some(name) = file.filename.as_deref() {
                            total = total.saturating_add(estimate_text_tokens(name, bpt));
                        }
                    }
                }
            }
            total
        }
        ConversationItem::Assistant(assistant) => {
            let mut total = 0_u64;
            if assistant.content.is_empty() {
                if let Some(blocks) = assistant.messages_content.as_ref() {
                    for block in blocks.iter() {
                        total = total.saturating_add(estimate_anthropic_block_tokens(block, bpt));
                    }
                }
            } else {
                for block in &assistant.content {
                    total = total.saturating_add(estimate_content_block_tokens(block, bpt));
                }
            }
            total
        }
        ConversationItem::ToolResult(res) => {
            let mut total = 0_u64;
            for part in &res.content {
                match part {
                    ToolExecOutput::Text(t) => {
                        total = total.saturating_add(estimate_text_tokens(t.as_str(), bpt));
                    }
                    ToolExecOutput::Image(_) => {
                        total = total.saturating_add(IMAGE_TOKEN_ESTIMATE);
                    }
                    ToolExecOutput::File(file) => {
                        if let Some(data) = file.file_data.as_deref() {
                            total = total.saturating_add(estimate_text_tokens(data, bpt));
                        }
                    }
                }
            }
            total
        }
        ConversationItem::BackendToolCall(call) => backend_tool_call_summary_bytes(call) / bpt,
        ConversationItem::Reasoning(reasoning) => estimate_reasoning_tokens(reasoning, bpt),
        ConversationItem::ResponsesOutput(history) => {
            let mut total = estimate_items_tokens(&history.items, bpt);
            for out in history.output.iter() {
                if let OutputItem::Compaction(c) = out {
                    total = total.saturating_add(estimate_encrypted_compaction_tokens(
                        c.encrypted_content.len(),
                    ));
                }
            }
            total
        }
        ConversationItem::MessagesPause(pause) => pause.content.iter().fold(0_u64, |acc, b| {
            acc.saturating_add(estimate_anthropic_block_tokens(b, bpt))
        }),
        ConversationItem::Compaction(comp) => {
            if let Some(summary) = comp.summary.as_ref() {
                return estimate_text_tokens(summary.as_str(), bpt);
            }
            let Some(native) = comp.native.as_deref() else {
                return 0;
            };
            match &native.payload {
                CompactionPayload::Responses { output } => {
                    output.iter().fold(0_u64, |acc, item| {
                        acc.saturating_add(estimate_compact_item_tokens(item, bpt))
                    })
                }
                CompactionPayload::Anthropic(block) => {
                    if let Some(text) = block.content.as_deref() {
                        estimate_text_tokens(text, bpt)
                    } else if let Some(enc) = block.encrypted_content.as_deref() {
                        estimate_encrypted_compaction_tokens(enc.len())
                    } else {
                        0
                    }
                }
            }
        }
    }
}

/// 零堆分配估算条目切片的总 token 占用。
#[must_use]
pub fn estimate_items_tokens(items: &[ConversationItem], bytes_per_token: u64) -> u64 {
    items.iter().fold(0_u64, |acc, item| {
        acc.saturating_add(estimate_item_tokens(item, bytes_per_token))
    })
}

/// 零堆分配估算工具定义源的 token 占用（`ToolSchemaRef::RawJson` 直接 O(1) 读取字节长）。
#[must_use]
pub fn estimate_tool_defs_tokens(
    tools: Option<&dyn ToolDefSource>,
    bytes_per_token: u64,
) -> u64 {
    let Some(source) = tools else {
        return 0;
    };
    let bpt = if bytes_per_token == 0 {
        BYTES_PER_TOKEN
    } else {
        bytes_per_token
    };
    (0..source.tool_len()).fold(0_u64, |acc, idx| {
        let def = source.tool_at(idx);
        let mut bytes = def.name.as_str().len() as u64;
        if let Some(desc) = def.description {
            bytes = bytes.saturating_add(desc.len() as u64);
        }
        let schema_bytes = match def.parameters {
            ToolSchemaRef::RawJson(raw) => raw.len() as u64,
            ToolSchemaRef::Value(val) => json_encoded_byte_len(val),
        };
        bytes = bytes.saturating_add(schema_bytes);
        acc.saturating_add(bytes / bpt)
    })
}

/// 零堆分配估算工具定义集合的 token 占用。
#[must_use]
pub fn estimate_tool_specs_tokens(tools: &[ToolSpec], bytes_per_token: u64) -> u64 {
    estimate_tool_defs_tokens(Some(&tools), bytes_per_token)
}

/// 结合实测 `UsageAnchor` 与锚点后新增条目估算，零堆分配计算当前活跃上下文总 token。
#[must_use]
pub fn estimate_active_tokens(
    items: &[ConversationItem],
    tracker: &TokenTracker,
    bytes_per_token: u64,
) -> u64 {
    let Some(anchor) = tracker.anchor else {
        return estimate_items_tokens(items, bytes_per_token);
    };
    let Some(tail) = items.get(anchor.covered_item_count..) else {
        return estimate_items_tokens(items, bytes_per_token);
    };
    let tail_tokens = estimate_items_tokens(tail, bytes_per_token);
    anchor.reported_tokens.saturating_add(tail_tokens)
}

fn estimate_content_block_tokens(block: &ContentBlock, bpt: u64) -> u64 {
    match block {
        ContentBlock::Text(t) => estimate_text_tokens(t.as_str(), bpt),
        ContentBlock::Image(_) | ContentBlock::Video(_) => IMAGE_TOKEN_ESTIMATE,
        ContentBlock::Audio(a) => {
            estimate_text_tokens(&a.data, bpt).min(AUDIO_UNKNOWN_DURATION_TOKENS)
        }
        ContentBlock::File(f) => f
            .file_data
            .as_deref()
            .map_or(0, |d| estimate_text_tokens(d, bpt)),
        ContentBlock::Thinking(t) => estimate_text_tokens(t.as_str(), bpt),
        ContentBlock::RedactedThinking(r) => estimate_text_tokens(&r.data, bpt),
        ContentBlock::ToolUse(tu) => {
            let bytes = (tu.name.as_str().len() as u64).saturating_add(tool_use_wire_arg_bytes(tu));
            bytes / bpt
        }
        ContentBlock::ToolResult(tr) => tr.content.iter().fold(0_u64, |acc, part| match part {
            ToolExecOutput::Text(t) => acc.saturating_add(estimate_text_tokens(t.as_str(), bpt)),
            ToolExecOutput::Image(_) => acc.saturating_add(IMAGE_TOKEN_ESTIMATE),
            ToolExecOutput::File(_) => acc,
        }),
        ContentBlock::Refusal(r) => estimate_text_tokens(r.as_str(), bpt),
        ContentBlock::Compaction(native) => match &native.payload {
            CompactionPayload::Responses { output } => output.iter().fold(0_u64, |acc, item| {
                acc.saturating_add(estimate_compact_item_tokens(item, bpt))
            }),
            CompactionPayload::Anthropic(c) => {
                match (c.content.as_deref(), c.encrypted_content.as_deref()) {
                    (Some(t), _) => estimate_text_tokens(t, bpt),
                    (None, Some(e)) => estimate_encrypted_compaction_tokens(e.len()),
                    (None, None) => 0,
                }
            }
        },
    }
}

fn estimate_reasoning_tokens(reasoning: &ReasoningItem, bpt: u64) -> u64 {
    match reasoning {
        ReasoningItem::Responses(r) => {
            let plain = responses_reasoning_plain_bytes(r) / bpt;
            let enc = r
                .encrypted_content
                .as_deref()
                .map_or(0, |s| estimate_encrypted_reasoning_tokens(s.len(), bpt));
            plain.max(enc)
        }
        ReasoningItem::Anthropic(t) => estimate_text_tokens(&t.thinking, bpt),
        ReasoningItem::AnthropicRedacted(r) => estimate_text_tokens(&r.data, bpt),
        ReasoningItem::Text { text } => estimate_text_tokens(text, bpt),
    }
}

fn estimate_anthropic_block_tokens(block: &MessagesContentBlock, bpt: u64) -> u64 {
    match block {
        MessagesContentBlock::Text(t) => estimate_text_tokens(&t.text, bpt),
        MessagesContentBlock::Image(_) => IMAGE_TOKEN_ESTIMATE,
        MessagesContentBlock::Thinking(t) => estimate_text_tokens(&t.thinking, bpt),
        MessagesContentBlock::RedactedThinking(r) => estimate_text_tokens(&r.data, bpt),
        MessagesContentBlock::ToolUse(tu) => {
            let bytes = (tu.name.len() as u64).saturating_add(json_encoded_byte_len(&tu.input));
            bytes / bpt
        }
        MessagesContentBlock::Compaction(c) => {
            match (c.content.as_deref(), c.encrypted_content.as_deref()) {
                (Some(t), _) => estimate_text_tokens(t, bpt),
                (None, Some(e)) => estimate_encrypted_compaction_tokens(e.len()),
                (None, None) => 0,
            }
        }
        _ => 0,
    }
}

fn estimate_compact_item_tokens(item: &CompactItem, bpt: u64) -> u64 {
    match item {
        CompactItem::Compaction {
            encrypted_content, ..
        } => estimate_encrypted_compaction_tokens(encrypted_content.len()),
        CompactItem::Message { content, .. } => match content {
            CompactMessageContent::Text(s) => estimate_text_tokens(s, bpt),
            CompactMessageContent::Blocks(blocks) => {
                let mut total = 0_u64;
                let mut images = 0_u64;
                for block in blocks {
                    match block {
                        CompactContentBlock::InputText { text }
                        | CompactContentBlock::OutputText { text, .. } => {
                            total = total.saturating_add(estimate_text_tokens(text, bpt));
                        }
                        CompactContentBlock::InputImage { .. }
                        | CompactContentBlock::InputVideo { .. } => {
                            images = images.saturating_add(1);
                        }
                        CompactContentBlock::Refusal { refusal } => {
                            total = total.saturating_add(estimate_text_tokens(refusal, bpt));
                        }
                        _ => {}
                    }
                }
                total.saturating_add(estimate_image_tokens(images))
            }
        },
        CompactItem::Reasoning {
            encrypted_content, ..
        } => encrypted_content
            .as_deref()
            .map_or(0, |s| estimate_encrypted_reasoning_tokens(s.len(), bpt)),
        CompactItem::FunctionCall {
            name, arguments, ..
        } => ((name.len() as u64).saturating_add(arguments.len() as u64)) / bpt,
        CompactItem::FunctionCallOutput { output, .. } => match output {
            CompactMessageContent::Text(s) => estimate_text_tokens(s, bpt),
            CompactMessageContent::Blocks(blocks) => estimate_image_tokens(blocks.len() as u64),
        },
    }
}
