//! `O(1)` 零拷贝快路径截断、可插拔落盘与 `ContentReplacementState` 三桶聚合预算。

use std::cmp::Reverse;
use std::fmt::Write as _;
use std::sync::Arc;

use aelita_tools::{ContentReplacementState, OutputSpillStore};
use aelita_types::basic_types::ToolExecOutput;
use aelita_types::context::ToolResultItem;
use aelita_types::id::{SessionId, ToolCallId};

/// 单条工具结果默认字符上限（50,000 chars，对齐 `ToolExecutor细化设计_2026-11-30.md` §六）。
pub const DEFAULT_SINGLE_RESULT_CHARS: usize = 50_000;
/// 落盘替换预览字符数（2,000 chars）。
pub const DEFAULT_PREVIEW_CHARS: usize = 2_000;
/// 单 Turn 本地工具聚合文本总预算（200,000 chars）。
pub const DEFAULT_TURN_AGGREGATE_CHARS: usize = 200_000;

/// 结果截断与预算配置。
#[derive(Debug, Clone, Copy)]
pub struct TruncationConfig {
    pub single_result_ceiling: usize,
    pub preview_chars: usize,
    pub turn_aggregate_chars: usize,
}

impl Default for TruncationConfig {
    fn default() -> Self {
        Self {
            single_result_ceiling: DEFAULT_SINGLE_RESULT_CHARS,
            preview_chars: DEFAULT_PREVIEW_CHARS,
            turn_aggregate_chars: DEFAULT_TURN_AGGREGATE_CHARS,
        }
    }
}

/// 对称 50%/50% UTF-8 字符边界安全头尾截断（预算内 `O(1)` 零拷贝直通）。
///
/// 利用 UTF-8 恒等式 `chars <= bytes`：当 `text.len() <= max_chars` 时直接 `Arc::clone` 零扫描零拷贝返回。
#[must_use]
pub fn truncate_head_tail_arc(text: &Arc<str>, max_chars: usize) -> Arc<str> {
    if text.len() <= max_chars {
        return Arc::clone(text);
    }
    let char_count = text.chars().count();
    if char_count <= max_chars {
        return Arc::clone(text);
    }
    if max_chars == 0 {
        return Arc::from("");
    }

    let head_chars = max_chars / 2;
    let tail_chars = max_chars.saturating_sub(head_chars);
    let omitted = char_count.saturating_sub(head_chars + tail_chars);

    let head_end = nth_char_byte_idx(text, head_chars);
    let tail_start = nth_char_from_end_byte_idx(text, tail_chars);

    let (Some(head), Some(tail)) = (text.get(..head_end), text.get(tail_start..)) else {
        return Arc::clone(text);
    };
    let marker = format!("\n... {omitted} chars truncated ...\n");

    let mut out = String::with_capacity(head.len() + marker.len() + tail.len());
    out.push_str(head);
    out.push_str(&marker);
    out.push_str(tail);
    Arc::from(out)
}

/// 构造落盘后的 2,000 字符预览（后半段优先对齐最后一个 `\n`，零拷贝借用切片）。
#[must_use]
pub fn format_persisted_preview(text: &str, path: &str, preview_chars: usize) -> Arc<str> {
    let end_limit = nth_char_byte_idx(text, preview_chars);
    let half = end_limit / 2;
    let cut = text
        .get(half..end_limit)
        .and_then(|tail| tail.as_bytes().iter().rposition(|&b| b == b'\n'))
        .map_or(end_limit, |rel| half + rel + 1);
    let preview = match text.get(..cut) {
        Some(slice) => slice,
        None => text,
    };
    let total_bytes = text.len();

    let mut out = String::with_capacity(preview.len() + path.len() + 160);
    let _w = write!(
        out,
        "<persisted-output>\nFull output ({total_bytes} bytes) saved to: {path}\nPreview (first {} bytes):\n",
        preview.len()
    );
    out.push_str(preview);
    out.push_str("\n</persisted-output>");
    Arc::from(out)
}

/// 单条工具结果兜底截断/落盘处理。
/// 预算内 `O(1)` 原样放行，零拷贝、零堆分配。
pub async fn apply_single_result_limit(
    session_id: SessionId,
    tool_call_id: &ToolCallId,
    content: &mut [ToolExecOutput],
    tool_limit: Option<usize>,
    cfg: TruncationConfig,
    spill_store: Option<&dyn OutputSpillStore>,
) {
    let effective_limit = match tool_limit {
        Some(usize::MAX) => return,
        Some(custom) => custom.min(cfg.single_result_ceiling),
        None => cfg.single_result_ceiling,
    };

    for block in content.iter_mut() {
        let ToolExecOutput::Text(text_block) = block else {
            continue;
        };
        // O(1) 零拷贝快路径：UTF-8 字节数 <= 字符上限则必然不超限，直接跳过。
        if text_block.text.len() <= effective_limit {
            continue;
        }
        if text_block.text.chars().count() <= effective_limit {
            continue;
        }

        let preview_limit = cfg.preview_chars.min(effective_limit);
        let replaced = spill_or_truncate(
            session_id,
            tool_call_id,
            &text_block.text,
            effective_limit,
            preview_limit,
            spill_store,
        )
        .await;
        if replaced.len() < text_block.text.len() {
            text_block.text = replaced;
        }
    }
}

/// 单 Turn 聚合预算（`ContentReplacementState` 三桶算法：`mustReapply` / `frozen` / `fresh` 降序贪心）。
/// 保证跨 Turn 逐字节重放且绝不回溯改写已冻结结果，保护前缀 KV Cache。
pub async fn apply_turn_aggregate_budget(
    session_id: SessionId,
    results: &mut [(ToolResultItem, bool /* skip_aggregate_budget */)],
    state: &mut ContentReplacementState,
    cfg: TruncationConfig,
    spill_store: Option<&dyn OutputSpillStore>,
) {
    let mut total_chars = 0usize;
    let mut fresh_indices: Vec<(usize, usize)> = Vec::new();

    for (idx, (item, skip_budget)) in results.iter_mut().enumerate() {
        let id_str = item.tool_call_id.as_str();

        // 桶 1：mustReapply —— 历史已有替换记录，逐字节精确重放。
        if let Some(cached_replacement) = state.replacements.get(id_str) {
            replace_text_blocks_in_place(item, Arc::clone(cached_replacement));
            total_chars = total_chars.saturating_add(cached_replacement.len());
            continue;
        }

        let has_media = item
            .content
            .iter()
            .any(|b| !matches!(b, ToolExecOutput::Text(_)));
        let text_len = item_text_bytes(item);
        total_chars = total_chars.saturating_add(text_len);

        // 桶 2：frozen —— 已见过且未替换者永久冻结；媒体/显式豁免项同样豁免。
        if *skip_budget || has_media || state.seen_ids.contains(id_str) {
            let _ins = state.seen_ids.insert(Arc::clone(item.tool_call_id.as_ref()));
            continue;
        }

        // 桶 3：fresh —— 本轮新增文本结果候选。
        fresh_indices.push((idx, text_len));
    }

    if total_chars > cfg.turn_aggregate_chars {
        // 按体积从大到小贪心替换为落盘预览，直至满足单 Turn 聚合预算。
        fresh_indices.sort_unstable_by_key(|a| Reverse(a.1));

        for (idx, orig_len) in &fresh_indices {
            if total_chars <= cfg.turn_aggregate_chars || *orig_len <= cfg.preview_chars {
                break;
            }
            let Some((item, _)) = results.get_mut(*idx) else {
                continue;
            };
            let full_text = collect_item_text_arc(item);
            let replacement = spill_or_truncate(
                session_id,
                &item.tool_call_id,
                &full_text,
                cfg.preview_chars,
                cfg.preview_chars,
                spill_store,
            )
            .await;

            let new_len = replacement.len();
            if new_len >= *orig_len {
                continue;
            }
            replace_text_blocks_in_place(item, Arc::clone(&replacement));
            let key = Arc::clone(item.tool_call_id.as_ref());
            let _prev = state.replacements.insert(Arc::clone(&key), replacement);
            let _seen = state.seen_ids.insert(key);
            total_chars = total_chars
                .saturating_sub(*orig_len)
                .saturating_add(new_len);
        }
    }

    for (idx, _) in fresh_indices {
        if let Some((item, _)) = results.get(idx) {
            let _seen = state
                .seen_ids
                .insert(Arc::clone(item.tool_call_id.as_ref()));
        }
    }
}

pub(crate) async fn spill_or_truncate(
    session_id: SessionId,
    tool_call_id: &ToolCallId,
    text: &Arc<str>,
    fallback_limit: usize,
    preview_chars: usize,
    spill_store: Option<&dyn OutputSpillStore>,
) -> Arc<str> {
    let Some(store) = spill_store else {
        return truncate_head_tail_arc(text, fallback_limit);
    };
    match store
        .spill(session_id, tool_call_id, "txt", text.as_bytes())
        .await
    {
        Ok(path) => format_persisted_preview(text.as_ref(), path.as_ref(), preview_chars),
        Err(err) => {
            let truncated = truncate_head_tail_arc(text, fallback_limit);
            let mut out = String::with_capacity(truncated.len() + 96);
            out.push_str(truncated.as_ref());
            let _w = write!(out, "\n[output spill failed: {err}; truncated in place]");
            Arc::from(out)
        }
    }
}

pub(crate) fn item_text_bytes(item: &ToolResultItem) -> usize {
    item.content
        .iter()
        .map(|b| match b {
            ToolExecOutput::Text(t) => t.text.len(),
            ToolExecOutput::Image(_) | ToolExecOutput::File(_) => 0,
        })
        .sum()
}

pub(crate) fn collect_item_text_arc(item: &ToolResultItem) -> Arc<str> {
    if item.content.len() == 1
        && let Some(ToolExecOutput::Text(t)) = item.content.first()
    {
        return Arc::clone(&t.text);
    }
    Arc::from(item.text_content())
}

pub(crate) fn replace_text_blocks_in_place(item: &mut ToolResultItem, replacement: Arc<str>) {
    item.content.clear();
    item.content.push(ToolExecOutput::text(replacement, None));
}

fn nth_char_byte_idx(s: &str, n: usize) -> usize {
    match s.char_indices().nth(n) {
        Some((idx, _)) => idx,
        None => s.len(),
    }
}

fn nth_char_from_end_byte_idx(s: &str, n: usize) -> usize {
    if n == 0 {
        return s.len();
    }
    match s.char_indices().rev().nth(n.saturating_sub(1)) {
        Some((idx, _)) => idx,
        None => 0,
    }
}
