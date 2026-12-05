//! V1 本地摘要四阶降级输入构造（`Verbatim` → `VerbatimFitted` → `Lossy`）。

use std::borrow::Cow;
use std::ops::Range;
use std::slice;
use std::sync::Arc;

use aelita_types::basic_types::{ContentBlock, ToolExecOutput};
use aelita_types::context::{
    AssistantItem, Context, ConversationItem, IMAGE_STRIP_PLACEHOLDER, SyntheticReason,
};
use aelita_types::id::Timestamp;
use aelita_types::prompt::PromptContent;
use aelita_types::protocol::ApiProtocol;

use crate::util::grouping::{
    ensure_valid_head, group_conversations, needs_tool_pair_repair, needs_valid_head_insert,
    repair_tool_pairs, synthetic_compaction_user,
};
use crate::util::projection::strip_vision_images;
use crate::util::token::{estimate_item_tokens, estimate_items_tokens, estimate_text_tokens};
use crate::util::truncation::truncate_middle_tokens;
use crate::v1::assemble::is_retained_leading_prefix;

#[inline]
fn has_anthropic_reasoning(items: &[ConversationItem], protocol: ApiProtocol) -> bool {
    protocol == ApiProtocol::AnthropicMessages
        && items
            .iter()
            .any(|i| matches!(i, ConversationItem::Reasoning(_)))
}

#[must_use]
pub(crate) fn can_serialize_verbatim_in_place(
    items: &[ConversationItem],
    protocol: ApiProtocol,
) -> bool {
    !has_anthropic_reasoning(items, protocol)
        && !needs_tool_pair_repair(items)
        && !needs_valid_head_insert(items)
}

#[must_use]
pub fn prepare_verbatim_input(
    items: &[ConversationItem],
    protocol: ApiProtocol,
    summary_prompt: &str,
    now: Timestamp,
) -> Context {
    let mut out = clone_filtered_for_protocol(items, protocol, 2);
    let _repair = repair_tool_pairs(&mut out);
    let _head = ensure_valid_head(&mut out, now);
    out.push(make_summary_prompt_item(summary_prompt, now));
    Context::from_conversations(out)
}

#[must_use]
pub fn prepare_fitted_input(
    items: &[ConversationItem],
    protocol: ApiProtocol,
    budget_tokens: u64,
    bytes_per_token: u64,
    summary_prompt: &str,
    now: Timestamp,
) -> Context {
    let source = if !has_anthropic_reasoning(items, protocol) && !needs_tool_pair_repair(items) {
        Cow::Borrowed(items)
    } else {
        let mut working = clone_filtered_for_protocol(items, protocol, 0);
        let _repair = repair_tool_pairs(&mut working);
        Cow::Owned(working)
    };
    fit_items_to_budget(source, budget_tokens, bytes_per_token, summary_prompt, now)
}

#[must_use]
pub fn prepare_lossy_input(
    items: &[ConversationItem],
    budget_tokens: u64,
    bytes_per_token: u64,
    summary_prompt: &str,
    now: Timestamp,
) -> Context {
    let mut lossy = Vec::with_capacity(items.len());
    for item in items {
        match item {
            ConversationItem::System(s) => lossy.push(ConversationItem::System(s.clone())),
            ConversationItem::User(u) => {
                let mut c = ConversationItem::User(u.clone());
                let _s = strip_vision_images(slice::from_mut(&mut c));
                lossy.push(c);
            }
            ConversationItem::Assistant(a) => {
                if let Some(f) = flatten_assistant_lossy(a) {
                    lossy.push(ConversationItem::Assistant(f));
                }
            }
            ConversationItem::ResponsesOutput(h) => {
                push_lossy_text(&mut lossy, "lossy_responses", &h.text_content(), false, now)
            }
            ConversationItem::MessagesPause(p) => {
                push_lossy_text(&mut lossy, "lossy_pause", &p.text_content(), false, now)
            }
            ConversationItem::Compaction(c) => {
                if let Some(t) = c.text_summary() {
                    push_lossy_text(&mut lossy, "lossy_compaction", t, true, now);
                }
            }
            ConversationItem::ToolResult(_)
            | ConversationItem::BackendToolCall(_)
            | ConversationItem::Reasoning(_) => {}
        }
    }
    fit_items_to_budget(
        Cow::Owned(lossy),
        budget_tokens,
        bytes_per_token,
        summary_prompt,
        now,
    )
}

fn clone_filtered_for_protocol(
    items: &[ConversationItem],
    protocol: ApiProtocol,
    extra: usize,
) -> Vec<ConversationItem> {
    let strip = protocol == ApiProtocol::AnthropicMessages;
    let mut out = Vec::with_capacity(items.len().saturating_add(extra));
    for item in items {
        if !(strip && matches!(item, ConversationItem::Reasoning(_))) {
            out.push(item.clone());
        }
    }
    out
}

fn push_lossy_text(
    out: &mut Vec<ConversationItem>,
    prefix: &str,
    text: &str,
    is_summary: bool,
    now: Timestamp,
) {
    if !is_summary && text.trim().is_empty() {
        return;
    }
    let body = if is_summary {
        format!("<conversation_summary>\n{text}\n</conversation_summary>")
    } else {
        format!("[Assistant output]: {text}")
    };
    out.push(synthetic_compaction_user(
        prefix,
        &out.len().to_string(),
        body,
        SyntheticReason::CompactionMeta,
        now,
    ));
}

struct FitPlan {
    pinned_end: usize,
    kept_segments: Vec<(Range<usize>, Option<u64>)>,
}

fn is_compaction_summary_item(item: &ConversationItem) -> bool {
    match item {
        ConversationItem::Compaction(_) => true,
        ConversationItem::User(u) if u.synthetic_reason == SyntheticReason::CompactionMeta => u
            .prompt
            .content
            .iter()
            .find_map(|p| match p {
                PromptContent::Text(t) => Some(t.as_str()),
                _ => None,
            })
            .is_some_and(|s| s.starts_with("<conversation_summary>")),
        _ => false,
    }
}

fn plan_budget_fit(
    items: &[ConversationItem],
    budget_tokens: u64,
    bpt: u64,
    summary_prompt: &str,
) -> FitPlan {
    let history_budget = budget_tokens.saturating_sub(estimate_text_tokens(summary_prompt, bpt));
    let groups = group_conversations(items);
    let (mut pinned_end, mut body_groups) = (0_usize, Vec::with_capacity(groups.len()));
    for g in groups {
        let Some(slice) = items.get(g.range.start..g.range.end) else {
            continue;
        };
        if body_groups.is_empty()
            && !slice.is_empty()
            && slice.iter().all(is_retained_leading_prefix)
        {
            pinned_end = g.range.end;
        } else {
            body_groups.push(g);
        }
    }
    let mut rem =
        history_budget.saturating_sub(estimate_items_tokens(items.split_at(pinned_end).0, bpt));
    let mut anchors = [
        body_groups.iter().position(|g| g.has_human_user),
        body_groups.iter().rposition(|g| {
            items
                .get(g.range.start..g.range.end)
                .is_some_and(|s| s.iter().any(is_compaction_summary_item))
        }),
    ];
    if anchors[0].is_some() && anchors[0] == anchors[1] {
        anchors[1] = None;
    }
    if let (Some(a), Some(b)) = (anchors[0], anchors[1])
        && a > b
    {
        anchors.swap(0, 1);
    }
    let n_anchors = usize::from(anchors[0].is_some()) + usize::from(anchors[1].is_some());
    let mut head_rem = if body_groups.len() > n_anchors {
        (rem / 2).max(512).min(rem)
    } else {
        rem
    };
    let (mut kept_segments, mut pinned, mut left) = (Vec::new(), [None; 2], n_anchors as u64);
    for (slot, anchor_idx) in pinned.iter_mut().zip(anchors) {
        let Some(idx) = anchor_idx else { continue };
        let Some(g) = body_groups.get(idx) else {
            continue;
        };
        let Some(slice) = items.get(g.range.start..g.range.end) else {
            continue;
        };
        let (tok, cap) = (estimate_items_tokens(slice, bpt), head_rem / left.max(1));
        left = left.saturating_sub(1);
        if tok <= cap {
            kept_segments.push((g.range.start..g.range.end, None));
            (head_rem, rem, *slot) = (
                head_rem.saturating_sub(tok),
                rem.saturating_sub(tok),
                Some(idx),
            );
        } else if cap > 0 {
            kept_segments.push((g.range.start..g.range.end, Some(cap.max(256))));
            (head_rem, rem, *slot) = (
                head_rem.saturating_sub(cap),
                rem.saturating_sub(cap),
                Some(idx),
            );
        }
    }
    let head_len = kept_segments.len();
    for (idx, g) in body_groups.iter().enumerate().rev() {
        if pinned[0] == Some(idx) || pinned[1] == Some(idx) {
            continue;
        }
        let Some(slice) = items.get(g.range.start..g.range.end) else {
            continue;
        };
        let tok = estimate_items_tokens(slice, bpt);
        if tok <= rem {
            kept_segments.push((g.range.start..g.range.end, None));
            rem = rem.saturating_sub(tok);
        } else {
            if kept_segments.len() == head_len {
                kept_segments.push((g.range.start..g.range.end, Some(rem.max(256))));
            }
            break;
        }
    }
    kept_segments.sort_unstable_by_key(|(r, _)| r.start);
    FitPlan {
        pinned_end,
        kept_segments,
    }
}

fn fit_items_to_budget(
    source: Cow<'_, [ConversationItem]>,
    budget_tokens: u64,
    bpt: u64,
    summary_prompt: &str,
    now: Timestamp,
) -> Context {
    let plan = plan_budget_fit(&source, budget_tokens, bpt, summary_prompt);
    let kept: usize = plan
        .kept_segments
        .iter()
        .map(|(r, _)| r.end.saturating_sub(r.start))
        .sum();
    let mut final_items =
        Vec::with_capacity(plan.pinned_end.saturating_add(kept).saturating_add(2));
    match source {
        Cow::Borrowed(items) => {
            if let Some(p) = items.get(..plan.pinned_end) {
                final_items.extend_from_slice(p);
            }
            for (r, trunc) in plan.kept_segments {
                if let Some(s) = items.get(r) {
                    let start = final_items.len();
                    final_items.extend_from_slice(s);
                    if let Some(b) = trunc
                        && let Some(dst) = final_items.get_mut(start..)
                    {
                        truncate_items_in_place(dst, b, bpt);
                    }
                }
            }
        }
        Cow::Owned(working) => {
            let (mut cursor, mut active) = (0_usize, None::<(usize, u64)>);
            for (idx, item) in working.into_iter().enumerate() {
                if idx < plan.pinned_end {
                    final_items.push(item);
                    continue;
                }
                while plan
                    .kept_segments
                    .get(cursor)
                    .is_some_and(|(r, _)| idx >= r.end)
                {
                    if let Some((start, b)) = active.take()
                        && let Some(dst) = final_items.get_mut(start..)
                    {
                        truncate_items_in_place(dst, b, bpt);
                    }
                    cursor = cursor.saturating_add(1);
                }
                if let Some((r, trunc)) = plan.kept_segments.get(cursor)
                    && idx >= r.start
                    && idx < r.end
                {
                    if active.is_none()
                        && let Some(b) = *trunc
                    {
                        active = Some((final_items.len(), b));
                    }
                    final_items.push(item);
                }
            }
            if let Some((start, b)) = active
                && let Some(dst) = final_items.get_mut(start..)
            {
                truncate_items_in_place(dst, b, bpt);
            }
        }
    }
    let _repair = repair_tool_pairs(&mut final_items);
    let _head = ensure_valid_head(&mut final_items, now);
    final_items.push(make_summary_prompt_item(summary_prompt, now));
    Context::from_conversations(final_items)
}

fn flatten_assistant_lossy(a: &AssistantItem) -> Option<AssistantItem> {
    let mut text = a.text_content();
    let mut iter = a.tool_uses().peekable();
    if iter.peek().is_some() {
        if !text.is_empty() {
            text.push('\n');
        }
        text.push_str("[Called tools: ");
        for (i, tu) in iter.enumerate() {
            if i > 0 {
                text.push_str(", ");
            }
            text.push_str(tu.name.as_str());
        }
        text.push(']');
    }
    (!text.trim().is_empty()).then(|| {
        AssistantItem::new(
            a.response_id,
            a.received_at,
            a.model_id.clone(),
            a.reasoning_effort,
            vec![ContentBlock::text(text, None)],
        )
    })
}

fn truncate_items_in_place(items: &mut [ConversationItem], budget_tokens: u64, bpt: u64) {
    if items.is_empty() {
        return;
    }
    let per_item = (budget_tokens / (items.len() as u64)).max(64);
    for item in items.iter_mut() {
        if estimate_item_tokens(item, bpt) <= per_item {
            continue;
        }
        match item {
            ConversationItem::User(u) => {
                for p in &mut u.prompt.content {
                    match p {
                        PromptContent::Text(t) => {
                            if let Cow::Owned(cut) =
                                truncate_middle_tokens(t.as_str(), per_item, bpt)
                            {
                                *p = PromptContent::text(Arc::<str>::from(cut));
                            }
                        }
                        PromptContent::Image(_) => {
                            *p = PromptContent::text(Arc::<str>::from(IMAGE_STRIP_PLACEHOLDER))
                        }
                        _ => {}
                    }
                }
            }
            ConversationItem::ToolResult(r) => {
                for p in &mut r.content {
                    if let ToolExecOutput::Text(t) = p
                        && let Cow::Owned(cut) = truncate_middle_tokens(t.as_str(), per_item, bpt)
                    {
                        t.text = Arc::from(cut);
                    }
                }
            }
            ConversationItem::Assistant(a) => {
                for b in &mut a.content {
                    if let ContentBlock::Text(t) = b
                        && let Cow::Owned(cut) = truncate_middle_tokens(t.as_str(), per_item, bpt)
                    {
                        t.text = Arc::from(cut);
                    }
                }
            }
            _ => {}
        }
    }
}

pub(crate) fn make_summary_prompt_item(summary_prompt: &str, now: Timestamp) -> ConversationItem {
    synthetic_compaction_user(
        "summary_prompt",
        "v1",
        summary_prompt,
        SyntheticReason::CompactionMeta,
        now,
    )
}
