//! V1 本地摘要的三种模型输入（`Verbatim` → `VerbatimFitted` → `Lossy`）。

use std::slice;
use std::sync::Arc;

use aelita_types::basic_types::{ContentBlock, ToolExecOutput};
use aelita_types::context::{AssistantItem, Context, ConversationItem, SyntheticReason};
use aelita_types::id::Timestamp;
use aelita_types::prompt::PromptContent;
use aelita_types::protocol::ApiProtocol;

use crate::util::grouping::{
    ensure_valid_head, group_conversations, repair_tool_pairs, synthetic_compaction_user,
};
use crate::util::token::{estimate_items_tokens, estimate_text_tokens, normalize_bpt};
use crate::util::truncation::{allocate_fair_budgets, truncate_middle_tokens};
use crate::v1::assemble::is_retained_leading_prefix;
use aelita_protocol_serialization::anthropic_types::types::content::ContentBlock as AnthropicBlock;
use aelita_types::context::strip_all_images;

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
) -> Option<Context> {
    let mut source = clone_filtered_for_protocol(items, protocol, 0);
    let _repair = repair_tool_pairs(&mut source);
    fit_items_to_budget(source, budget_tokens, bytes_per_token, summary_prompt, now)
}

#[must_use]
pub fn prepare_lossy_input(
    items: &[ConversationItem],
    budget_tokens: u64,
    bytes_per_token: u64,
    summary_prompt: &str,
    now: Timestamp,
) -> Option<Context> {
    let mut lossy = Vec::with_capacity(items.len());
    for item in items {
        match item {
            ConversationItem::System(s) => lossy.push(ConversationItem::System(s.clone())),
            ConversationItem::User(u) => {
                let mut c = ConversationItem::User(u.clone());
                let _s = strip_all_images(slice::from_mut(&mut c));
                lossy.push(c);
            }
            ConversationItem::Assistant(a) => {
                let Some(flattened) = flatten_assistant_lossy(a) else {
                    continue;
                };
                lossy.push(ConversationItem::Assistant(flattened));
            }
            ConversationItem::ResponsesOutput(h) => {
                push_lossy_text(&mut lossy, "lossy_responses", &h.text_content(), false, now)
            }
            ConversationItem::MessagesPause(p) => {
                push_lossy_text(&mut lossy, "lossy_pause", &p.text_content(), false, now)
            }
            ConversationItem::Compaction(c) => {
                let text = c.text_summary()?;
                push_lossy_text(&mut lossy, "lossy_compaction", text, true, now);
            }
            ConversationItem::ToolResult(_)
            | ConversationItem::BackendToolCall(_)
            | ConversationItem::Reasoning(_) => continue,
        }
    }
    fit_items_to_budget(lossy, budget_tokens, bytes_per_token, summary_prompt, now)
}

fn clone_filtered_for_protocol(
    items: &[ConversationItem],
    protocol: ApiProtocol,
    extra: usize,
) -> Vec<ConversationItem> {
    let strip = protocol == ApiProtocol::AnthropicMessages;
    let mut out = Vec::with_capacity(items.len().saturating_add(extra));
    for item in items {
        if !strip {
            out.push(item.clone());
            continue;
        }
        // Anthropic 的思考签名绑定原轮次。统一块与原生块必须同时清理。
        match item {
            ConversationItem::Reasoning(_) => continue,
            ConversationItem::Assistant(assistant) => {
                let mut clean = assistant.clone();
                clean.content.retain(|block| {
                    let (ContentBlock::Thinking(_) | ContentBlock::RedactedThinking(_)) = block
                    else {
                        return true;
                    };
                    false
                });
                clean.messages_content =
                    clean.messages_content.as_deref().and_then(without_thinking);
                if !clean.content.is_empty()
                    || clean.messages_content.is_some()
                    || clean.audio.is_some()
                {
                    out.push(ConversationItem::Assistant(clean));
                }
            }
            ConversationItem::MessagesPause(pause) => {
                let Some(blocks) = without_thinking(&pause.content) else {
                    continue;
                };
                let mut clean = pause.clone();
                clean.content = blocks;
                out.push(ConversationItem::MessagesPause(clean));
            }
            ConversationItem::User(_)
            | ConversationItem::System(_)
            | ConversationItem::ToolResult(_)
            | ConversationItem::BackendToolCall(_)
            | ConversationItem::Compaction(_)
            | ConversationItem::ResponsesOutput(_) => out.push(item.clone()),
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

fn without_thinking(blocks: &[AnthropicBlock]) -> Option<Arc<[AnthropicBlock]>> {
    let filtered: Vec<_> = blocks
        .iter()
        .filter(|block| {
            let (AnthropicBlock::Thinking(_) | AnthropicBlock::RedactedThinking(_)) = block else {
                return true;
            };
            false
        })
        .cloned()
        .collect();
    (!filtered.is_empty()).then(|| filtered.into())
}

fn is_compaction_summary_item(item: &ConversationItem) -> bool {
    if item.is_compaction() {
        return true;
    }
    let ConversationItem::User(user) = item else {
        return false;
    };
    user.synthetic_reason == SyntheticReason::CompactionMeta
        && user.prompt.content.iter().any(|part| {
            let PromptContent::Text(text) = part else {
                return false;
            };
            text.as_str().starts_with("<conversation_summary>")
        })
}

/// 先扣除不可拆的固定前缀及提示词，余量由首个目标、旧摘要与最近完整轮次共享。
/// 无法容纳不可裁剪的载荷时返回 None，由调用方进入下一阶。
fn fit_items_to_budget(
    mut items: Vec<ConversationItem>,
    budget: u64,
    bpt: u64,
    prompt: &str,
    now: Timestamp,
) -> Option<Context> {
    let bpt = normalize_bpt(bpt);
    let prefix_len = items
        .iter()
        .take_while(|item| is_retained_leading_prefix(item))
        .count();
    let (prefix, body) = items.split_at_mut(prefix_len);
    let mut remaining = budget
        .checked_sub(estimate_text_tokens(prompt, bpt))?
        .checked_sub(estimate_items_tokens(prefix, bpt))?;
    let groups = group_conversations(body);
    let first = groups.iter().position(|group| group.has_human_user);
    let checkpoint = groups.iter().rposition(|group| {
        body.get(group.range.clone())
            .is_some_and(|turn| turn.iter().any(is_compaction_summary_item))
    });
    let mut anchors: Vec<usize> = [first, checkpoint].into_iter().flatten().collect();
    anchors.sort_unstable();
    anchors.dedup();
    // 不需要截断时，保留完整输入，避免将大型首轮无谓缩至半窗。
    let fits = estimate_items_tokens(body, bpt) <= remaining;
    let mut anchor_budget = if !fits && groups.len() > anchors.len() {
        remaining / 2
    } else {
        remaining
    };
    let mut keep = vec![false; groups.len()];
    for (position, &idx) in anchors.iter().enumerate() {
        let turn = body.get_mut(groups.get(idx)?.range.clone())?;
        let cap = if fits {
            anchor_budget
        } else {
            anchor_budget / (anchors.len() - position) as u64
        };
        let used = fit_turn(turn, cap, bpt)?;
        remaining = remaining.checked_sub(used)?;
        anchor_budget = anchor_budget.checked_sub(used)?;
        *keep.get_mut(idx)? = true;
    }
    let mut kept_recent = false;
    for (group, selected) in groups.iter().zip(&mut keep).rev() {
        if *selected {
            continue;
        }
        let turn = body.get_mut(group.range.clone())?;
        let cost = estimate_items_tokens(turn, bpt);
        if cost > remaining && kept_recent {
            break;
        }
        let used = fit_turn(turn, remaining, bpt)?;
        remaining = remaining.checked_sub(used)?;
        *selected = true;
        kept_recent = true;
    }
    if !keep.contains(&true) {
        return None;
    }
    let mut selected = groups
        .into_iter()
        .zip(keep)
        .filter_map(|(group, yes)| yes.then_some(group.range))
        .peekable();
    let mut result = Vec::with_capacity(items.len().saturating_add(2));
    for (idx, item) in items.into_iter().enumerate() {
        if idx < prefix_len {
            result.push(item);
            continue;
        }
        let pos = idx - prefix_len;
        while selected.peek().is_some_and(|range| pos >= range.end) {
            selected.next();
        }
        if selected.peek().is_some_and(|range| range.contains(&pos)) {
            result.push(item);
        }
    }
    let _repair = repair_tool_pairs(&mut result);
    let _head = ensure_valid_head(&mut result, now);
    result.push(make_summary_prompt_item(prompt, now));
    (estimate_items_tokens(&result, bpt) <= budget).then(|| Context::from_conversations(result))
}

/// 文本块共享整组额度。调用参数、图片和推理签名等不可拆数据先按原价扣除。
fn fit_turn(turn: &mut [ConversationItem], budget: u64, bpt: u64) -> Option<u64> {
    let cost = estimate_items_tokens(turn, bpt);
    if cost <= budget {
        return Some(cost);
    }
    let mut texts = Vec::new();
    for item in &mut *turn {
        match item {
            ConversationItem::User(user) => {
                for part in &mut user.prompt.content {
                    let PromptContent::Text(text) = part else {
                        continue;
                    };
                    texts.push(&mut text.text);
                }
            }
            ConversationItem::Assistant(assistant) if assistant.messages_content.is_none() => {
                for block in &mut assistant.content {
                    let ContentBlock::Text(text) = block else {
                        continue;
                    };
                    texts.push(&mut text.text);
                }
            }
            ConversationItem::ToolResult(result) => {
                for part in &mut result.content {
                    let ToolExecOutput::Text(text) = part else {
                        continue;
                    };
                    texts.push(&mut text.text);
                }
            }
            ConversationItem::Assistant(_)
            | ConversationItem::System(_)
            | ConversationItem::Compaction(_)
            | ConversationItem::Reasoning(_)
            | ConversationItem::BackendToolCall(_)
            | ConversationItem::MessagesPause(_)
            | ConversationItem::ResponsesOutput(_) => continue,
        }
    }
    let lengths: Vec<usize> = texts
        .iter()
        .map(|text| estimate_text_tokens(text, bpt) as usize)
        .collect();
    let fixed = lengths
        .iter()
        .fold(cost, |total, &len| total.saturating_sub(len as u64));
    let available = budget.checked_sub(fixed)?;
    let grants = allocate_fair_budgets(&lengths, available as usize);
    for (text, granted) in texts.into_iter().zip(grants) {
        if estimate_text_tokens(text, bpt) <= granted as u64 {
            continue;
        }
        if granted == 0 {
            return None;
        }
        let cut = truncate_middle_tokens(text, granted as u64, bpt);
        if cut.len() < text.len() {
            *text = Arc::from(cut.as_ref());
        }
    }
    let after = estimate_items_tokens(turn, bpt);
    (after <= budget).then_some(after)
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

fn make_summary_prompt_item(summary_prompt: &str, now: Timestamp) -> ConversationItem {
    synthetic_compaction_user(
        "summary_prompt",
        "v1",
        summary_prompt,
        SyntheticReason::CompactionMeta,
        now,
    )
}
