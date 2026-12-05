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
    kept_ranges: Vec<Range<usize>>,
    truncate_single_budget: Option<u64>,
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
            && slice
                .iter()
                .all(|i| matches!(i, ConversationItem::System(_)))
        {
            pinned_end = g.range.end;
        } else {
            body_groups.push(g);
        }
    }
    let mut rem =
        history_budget.saturating_sub(estimate_items_tokens(items.split_at(pinned_end).0, bpt));
    let (mut kept_ranges, mut truncate_single_budget) = (Vec::new(), None);
    for g in body_groups.iter().rev() {
        let Some(slice) = items.get(g.range.start..g.range.end) else {
            continue;
        };
        let tok = estimate_items_tokens(slice, bpt);
        if tok <= rem {
            kept_ranges.push(g.range.start..g.range.end);
            rem = rem.saturating_sub(tok);
        } else if kept_ranges.is_empty() {
            kept_ranges.push(g.range.start..g.range.end);
            truncate_single_budget = Some(rem.max(256));
            break;
        } else {
            break;
        }
    }
    kept_ranges.reverse();
    FitPlan {
        pinned_end,
        kept_ranges,
        truncate_single_budget,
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
        .kept_ranges
        .iter()
        .map(|r| r.end.saturating_sub(r.start))
        .sum();
    let mut final_items =
        Vec::with_capacity(plan.pinned_end.saturating_add(kept).saturating_add(2));
    let body_start = match source {
        Cow::Borrowed(items) => {
            if let Some(p) = items.get(..plan.pinned_end) {
                final_items.extend_from_slice(p);
            }
            let b_start = final_items.len();
            for r in plan.kept_ranges {
                if let Some(s) = items.get(r) {
                    final_items.extend_from_slice(s);
                }
            }
            b_start
        }
        Cow::Owned(working) => {
            let (mut cursor, mut b_start) = (0_usize, 0_usize);
            for (idx, item) in working.into_iter().enumerate() {
                if idx < plan.pinned_end {
                    final_items.push(item);
                    b_start = final_items.len();
                    continue;
                }
                while plan.kept_ranges.get(cursor).is_some_and(|r| idx >= r.end) {
                    cursor = cursor.saturating_add(1);
                }
                if plan
                    .kept_ranges
                    .get(cursor)
                    .is_some_and(|r| idx >= r.start && idx < r.end)
                {
                    final_items.push(item);
                }
            }
            b_start
        }
    };
    if let Some(budget) = plan.truncate_single_budget
        && let Some(tail) = final_items.get_mut(body_start..)
    {
        truncate_items_in_place(tail, budget, bpt);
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
