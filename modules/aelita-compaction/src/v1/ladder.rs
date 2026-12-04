//! V1 本地摘要四阶降级输入构造（`Verbatim` 零拷贝快路径 → `VerbatimFitted` 单次克隆 → `Lossy` 所有权直传）。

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

/// 判断 `items` 是否已满足 Stage 1 `Verbatim` 原地零拷贝序列化条件
/// （无 Anthropic 独立 `Reasoning`、工具配对完整、首条非系统消息合法）。
#[must_use]
pub(crate) fn can_serialize_verbatim_in_place(
    items: &[ConversationItem],
    protocol: ApiProtocol,
) -> bool {
    if protocol == ApiProtocol::AnthropicMessages
        && items
            .iter()
            .any(|item| matches!(item, ConversationItem::Reasoning(_)))
    {
        return false;
    }
    !needs_tool_pair_repair(items) && !needs_valid_head_insert(items)
}

/// Stage 1 `Verbatim`：保留完整对话结构以最大化命中前缀 KV Cache，仅在末尾追加摘要提示词。
///
/// Anthropic Messages 协议下剥离旧 `Reasoning` 独立项，避免签名校验约束导致摘要请求被拒。
#[must_use]
pub fn prepare_verbatim_input(
    items: &[ConversationItem],
    protocol: ApiProtocol,
    summary_prompt: &str,
    now: Timestamp,
) -> Context {
    let mut out = Vec::with_capacity(items.len().saturating_add(2));
    for item in items {
        if protocol == ApiProtocol::AnthropicMessages
            && matches!(item, ConversationItem::Reasoning(_))
        {
            continue;
        }
        out.push(item.clone());
    }
    let _repair = repair_tool_pairs(&mut out);
    let _head = ensure_valid_head(&mut out, now);
    out.push(make_summary_prompt_item(summary_prompt, now));
    Context::from_conversations(out)
}

/// Stage 2 `VerbatimFitted`：锚定前导 `System`，按原子 `TurnGroup` 淘汰最旧轮次以拟合至 `budget_tokens`。
///
/// 当输入已合法（无需剥离 Anthropic `Reasoning` 或工具配对修复）时直接在切片上筛选保留范围，
/// 被淘汰的旧轮次零克隆，存活条目仅克隆一次。
#[must_use]
pub fn prepare_fitted_input(
    items: &[ConversationItem],
    protocol: ApiProtocol,
    budget_tokens: u64,
    bytes_per_token: u64,
    summary_prompt: &str,
    now: Timestamp,
) -> Context {
    let needs_strip_reasoning = protocol == ApiProtocol::AnthropicMessages
        && items
            .iter()
            .any(|item| matches!(item, ConversationItem::Reasoning(_)));

    if !needs_strip_reasoning && !needs_tool_pair_repair(items) {
        return fit_borrowed_slice_to_budget(
            items,
            budget_tokens,
            bytes_per_token,
            summary_prompt,
            now,
        );
    }

    let mut working = Vec::with_capacity(items.len());
    for item in items {
        if protocol == ApiProtocol::AnthropicMessages
            && matches!(item, ConversationItem::Reasoning(_))
        {
            continue;
        }
        working.push(item.clone());
    }
    let _repair = repair_tool_pairs(&mut working);
    fit_owned_items_to_budget(working, budget_tokens, bytes_per_token, summary_prompt, now)
}

/// Stage 3 `Lossy`：彻底剥离 `ToolResult`、`BackendToolCall`、`Reasoning` 与图片，
/// 将工具调用展平为文本记录后直接移交所有权拟合至 `budget_tokens`（零二次克隆）。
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
            ConversationItem::System(sys) => lossy.push(ConversationItem::System(sys.clone())),
            ConversationItem::User(user) => {
                let mut cloned = ConversationItem::User(user.clone());
                let _stripped = strip_vision_images(slice::from_mut(&mut cloned));
                lossy.push(cloned);
            }
            ConversationItem::Assistant(assistant) => {
                if let Some(flattened) = flatten_assistant_lossy(assistant) {
                    lossy.push(ConversationItem::Assistant(flattened));
                }
            }
            ConversationItem::ResponsesOutput(history) => {
                let text = history.text_content();
                if !text.trim().is_empty() {
                    lossy.push(synthetic_compaction_user(
                        "lossy_responses",
                        &lossy.len().to_string(),
                        format!("[Assistant output]: {text}"),
                        SyntheticReason::CompactionMeta,
                        now,
                    ));
                }
            }
            ConversationItem::MessagesPause(pause) => {
                let text = pause.text_content();
                if !text.trim().is_empty() {
                    lossy.push(synthetic_compaction_user(
                        "lossy_pause",
                        &lossy.len().to_string(),
                        format!("[Assistant output]: {text}"),
                        SyntheticReason::CompactionMeta,
                        now,
                    ));
                }
            }
            ConversationItem::Compaction(comp) => {
                if let Some(text) = comp.text_summary() {
                    lossy.push(synthetic_compaction_user(
                        "lossy_compaction",
                        &lossy.len().to_string(),
                        format!("<conversation_summary>\n{text}\n</conversation_summary>"),
                        SyntheticReason::CompactionMeta,
                        now,
                    ));
                }
            }
            ConversationItem::ToolResult(_)
            | ConversationItem::BackendToolCall(_)
            | ConversationItem::Reasoning(_) => {}
        }
    }

    fit_owned_items_to_budget(lossy, budget_tokens, bytes_per_token, summary_prompt, now)
}

/// 预算拟合筛选计划：仅产出索引范围，零条目克隆。
struct FitPlan {
    pinned_end: usize,
    kept_ranges: Vec<Range<usize>>,
    truncate_single_budget: Option<u64>,
}

fn plan_budget_fit(
    items: &[ConversationItem],
    budget_tokens: u64,
    bytes_per_token: u64,
    summary_prompt: &str,
) -> FitPlan {
    let prompt_tokens = estimate_text_tokens(summary_prompt, bytes_per_token);
    let history_budget = budget_tokens.saturating_sub(prompt_tokens);

    let groups = group_conversations(items);
    let mut pinned_end = 0_usize;
    let mut body_groups = Vec::with_capacity(groups.len());

    for group in groups {
        let Some(slice) = items.get(group.range.start..group.range.end) else {
            continue;
        };
        let is_system_only = !slice.is_empty()
            && slice
                .iter()
                .all(|item| matches!(item, ConversationItem::System(_)));
        if body_groups.is_empty() && is_system_only {
            pinned_end = group.range.end;
        } else {
            body_groups.push(group);
        }
    }

    let pinned_slice = items.split_at(pinned_end).0;
    let pinned_tokens = estimate_items_tokens(pinned_slice, bytes_per_token);
    let mut remaining = history_budget.saturating_sub(pinned_tokens);

    let mut kept_ranges = Vec::new();
    let mut truncate_single_budget = None;
    for group in body_groups.iter().rev() {
        let Some(slice) = items.get(group.range.start..group.range.end) else {
            continue;
        };
        let group_tokens = estimate_items_tokens(slice, bytes_per_token);
        if group_tokens <= remaining {
            kept_ranges.push(group.range.start..group.range.end);
            remaining = remaining.saturating_sub(group_tokens);
        } else if kept_ranges.is_empty() {
            kept_ranges.push(group.range.start..group.range.end);
            truncate_single_budget = Some(remaining.max(256));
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

fn fit_borrowed_slice_to_budget(
    items: &[ConversationItem],
    budget_tokens: u64,
    bytes_per_token: u64,
    summary_prompt: &str,
    now: Timestamp,
) -> Context {
    let plan = plan_budget_fit(items, budget_tokens, bytes_per_token, summary_prompt);
    let kept_count: usize = plan
        .kept_ranges
        .iter()
        .map(|r| r.end.saturating_sub(r.start))
        .sum();
    let mut final_items =
        Vec::with_capacity(plan.pinned_end.saturating_add(kept_count).saturating_add(2));

    if let Some(pinned) = items.get(..plan.pinned_end) {
        final_items.extend_from_slice(pinned);
    }
    let body_start = final_items.len();
    for range in plan.kept_ranges {
        if let Some(slice) = items.get(range) {
            final_items.extend_from_slice(slice);
        }
    }
    if let Some(budget) = plan.truncate_single_budget
        && let Some(tail_slice) = final_items.get_mut(body_start..)
    {
        truncate_items_in_place(tail_slice, budget, bytes_per_token);
    }

    let _repair = repair_tool_pairs(&mut final_items);
    let _head = ensure_valid_head(&mut final_items, now);
    final_items.push(make_summary_prompt_item(summary_prompt, now));
    Context::from_conversations(final_items)
}

fn fit_owned_items_to_budget(
    working: Vec<ConversationItem>,
    budget_tokens: u64,
    bytes_per_token: u64,
    summary_prompt: &str,
    now: Timestamp,
) -> Context {
    let plan = plan_budget_fit(&working, budget_tokens, bytes_per_token, summary_prompt);
    let kept_count: usize = plan
        .kept_ranges
        .iter()
        .map(|r| r.end.saturating_sub(r.start))
        .sum();
    let mut final_items =
        Vec::with_capacity(plan.pinned_end.saturating_add(kept_count).saturating_add(2));

    let mut range_cursor = 0_usize;
    let mut body_start = 0_usize;
    for (idx, item) in working.into_iter().enumerate() {
        if idx < plan.pinned_end {
            final_items.push(item);
            body_start = final_items.len();
            continue;
        }
        while let Some(r) = plan.kept_ranges.get(range_cursor)
            && idx >= r.end
        {
            range_cursor = range_cursor.saturating_add(1);
        }
        if let Some(r) = plan.kept_ranges.get(range_cursor)
            && idx >= r.start
            && idx < r.end
        {
            final_items.push(item);
        }
    }

    if let Some(budget) = plan.truncate_single_budget
        && let Some(tail_slice) = final_items.get_mut(body_start..)
    {
        truncate_items_in_place(tail_slice, budget, bytes_per_token);
    }

    let _repair = repair_tool_pairs(&mut final_items);
    let _head = ensure_valid_head(&mut final_items, now);
    final_items.push(make_summary_prompt_item(summary_prompt, now));
    Context::from_conversations(final_items)
}

fn flatten_assistant_lossy(assistant: &AssistantItem) -> Option<AssistantItem> {
    let mut text = assistant.text_content();
    let mut tool_iter = assistant.tool_uses().peekable();
    if tool_iter.peek().is_some() {
        if !text.is_empty() {
            text.push('\n');
        }
        text.push_str("[Called tools: ");
        for (idx, tu) in tool_iter.enumerate() {
            if idx > 0 {
                text.push_str(", ");
            }
            text.push_str(tu.name.as_str());
        }
        text.push(']');
    }
    if text.trim().is_empty() {
        return None;
    }
    Some(AssistantItem::new(
        assistant.response_id,
        assistant.received_at,
        assistant.model_id.clone(),
        assistant.reasoning_effort,
        vec![ContentBlock::text(text, None)],
    ))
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
            ConversationItem::User(user) => {
                for part in &mut user.prompt.content {
                    match part {
                        PromptContent::Text(t) => {
                            if let Cow::Owned(cut) =
                                truncate_middle_tokens(t.as_str(), per_item, bpt)
                            {
                                *part = PromptContent::text(Arc::<str>::from(cut));
                            }
                        }
                        PromptContent::Image(_) => {
                            *part = PromptContent::text(Arc::<str>::from(IMAGE_STRIP_PLACEHOLDER));
                        }
                        _ => {}
                    }
                }
            }
            ConversationItem::ToolResult(result) => {
                for part in &mut result.content {
                    if let ToolExecOutput::Text(t) = part
                        && let Cow::Owned(cut) = truncate_middle_tokens(t.as_str(), per_item, bpt)
                    {
                        t.text = Arc::from(cut);
                    }
                }
            }
            ConversationItem::Assistant(assistant) => {
                for block in &mut assistant.content {
                    if let ContentBlock::Text(t) = block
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
