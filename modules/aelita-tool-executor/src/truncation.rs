//! `O(1)` 零拷贝快路径截断、可插拔落盘与 `ContentReplacementState` 三桶聚合预算。

use aelita_tools::{ContentReplacementState, OutputSpillStore};
use aelita_types::basic_types::ToolExecOutput;
use aelita_types::context::ToolResultItem;
use aelita_types::id::{SessionId, ToolCallId};
use std::cmp::Reverse;
use std::fmt::Write as _;
use std::sync::Arc;

pub const DEFAULT_SINGLE_RESULT_CHARS: usize = 50_000;
pub const DEFAULT_PREVIEW_CHARS: usize = 2_000;
pub const DEFAULT_TURN_AGGREGATE_CHARS: usize = 200_000;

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

#[inline]
pub(crate) fn str_chars(s: &str) -> usize {
    if s.is_ascii() {
        s.len()
    } else {
        s.chars().count()
    }
}
fn nth_char_byte_idx(s: &str, n: usize) -> usize {
    s.char_indices().nth(n).map_or(s.len(), |(i, _)| i)
}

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
    let (head_chars, tail_chars) = (max_chars / 2, max_chars.saturating_sub(max_chars / 2));
    let omitted = char_count.saturating_sub(head_chars + tail_chars);
    let head_end = nth_char_byte_idx(text, head_chars);
    let tail_start = if tail_chars == 0 {
        text.len()
    } else {
        text.char_indices()
            .rev()
            .nth(tail_chars - 1)
            .map_or(0, |(i, _)| i)
    };
    let (Some(head), Some(tail)) = (text.get(..head_end), text.get(tail_start..)) else {
        return Arc::clone(text);
    };
    let mut out = String::with_capacity(head.len() + tail.len() + 40);
    out.push_str(head);
    let _w = write!(out, "\n... {omitted} chars truncated ...\n");
    out.push_str(tail);
    Arc::from(out)
}

#[must_use]
pub fn format_persisted_preview(text: &str, path: &str, preview_chars: usize) -> Arc<str> {
    let end_limit = nth_char_byte_idx(text, preview_chars);
    let half = text.floor_char_boundary(end_limit / 2);
    let cut = text
        .get(half..end_limit)
        .and_then(|t| t.rfind('\n'))
        .map_or(end_limit, |rel| half + rel + 1);
    let preview = match text.get(..cut) {
        Some(slice) => slice,
        None => text,
    };
    let mut out = String::with_capacity(preview.len() + path.len() + 160);
    let _w = write!(
        out,
        "<persisted-output>\nFull output ({} bytes) saved to: {path}\nPreview (first {} bytes):\n{preview}\n</persisted-output>",
        text.len(),
        preview.len()
    );
    Arc::from(out)
}

pub async fn apply_single_result_limit(
    session_id: SessionId,
    tool_call_id: &ToolCallId,
    content: &mut [ToolExecOutput],
    tool_limit: Option<usize>,
    cfg: TruncationConfig,
    spill_store: Option<&dyn OutputSpillStore>,
) {
    let limit = match tool_limit {
        Some(usize::MAX) => return,
        Some(custom) => custom,
        None => cfg.single_result_ceiling,
    };
    for block in content.iter_mut() {
        let ToolExecOutput::Text(tb) = block else {
            continue;
        };
        if tb.text.len() <= limit || tb.text.chars().count() <= limit {
            continue;
        }
        let replaced = spill_or_truncate(
            session_id,
            tool_call_id,
            &tb.text,
            limit,
            cfg.preview_chars.min(limit),
            spill_store,
        )
        .await;
        if replaced.len() < tb.text.len() {
            tb.text = replaced;
        }
    }
}

pub async fn apply_turn_aggregate_budget(
    session_id: SessionId,
    results: &mut [(ToolResultItem, bool)],
    state: &mut ContentReplacementState,
    cfg: TruncationConfig,
    spill_store: Option<&dyn OutputSpillStore>,
) {
    let (mut total_chars, mut fresh) = (0usize, Vec::new());
    for (idx, (item, skip_budget)) in results.iter_mut().enumerate() {
        let id_str = item.tool_call_id.as_str();
        if let Some(cached) = state.replacements.get(id_str) {
            replace_text_blocks_in_place(item, Arc::clone(cached));
            total_chars = total_chars.saturating_add(str_chars(cached));
            continue;
        }
        let has_media = item
            .content
            .iter()
            .any(|b| !matches!(b, ToolExecOutput::Text(_)));
        let text_chars = item_text_chars(item);
        total_chars = total_chars.saturating_add(text_chars);
        if *skip_budget || has_media || state.seen_ids.contains(id_str) {
            let _ins = state
                .seen_ids
                .insert(Arc::clone(item.tool_call_id.as_ref()));
            continue;
        }
        fresh.push((idx, text_chars));
    }
    if total_chars > cfg.turn_aggregate_chars {
        fresh.sort_unstable_by_key(|a| Reverse(a.1));
        for &(idx, orig_chars) in &fresh {
            if total_chars <= cfg.turn_aggregate_chars || orig_chars <= cfg.preview_chars {
                break;
            }
            let Some((item, _)) = results.get_mut(idx) else {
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
            let new_chars = str_chars(&replacement);
            if new_chars >= orig_chars {
                continue;
            }
            replace_text_blocks_in_place(item, Arc::clone(&replacement));
            let key = Arc::clone(item.tool_call_id.as_ref());
            let _prev = state.replacements.insert(Arc::clone(&key), replacement);
            let _seen = state.seen_ids.insert(key);
            total_chars = total_chars
                .saturating_sub(orig_chars)
                .saturating_add(new_chars);
        }
    }
    for (idx, _) in fresh {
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

pub(crate) fn item_text_chars(item: &ToolResultItem) -> usize {
    item.content
        .iter()
        .map(|b| match b {
            ToolExecOutput::Text(t) => str_chars(&t.text),
            _ => 0,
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
