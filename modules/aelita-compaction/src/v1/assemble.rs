//! 先划定摘要可见的前缀，再按原顺序拼接未消费的输入。前台与后台共用提交前的重组。

use aelita_types::context::{CompactionItem, CompactionPayload, ConversationItem, SyntheticReason};
use std::slice;

use crate::reconstruct::{
    ReconstructionBudget, ReconstructionInput, ReconstructionOutput, reconstruct_context,
};
use crate::types::CompactionRequest;
use crate::util::grouping::{group_conversations, repair_tool_pairs, synthetic_compaction_user};
use crate::util::token::{estimate_item_tokens, estimate_items_tokens};
use crate::v1::config::TailRetention;
use crate::v1::prompt::{V1_AUTO_CONTINUE_NOTICE, V1_TAIL_RETENTION_NOTICE};

pub(super) struct AssembledContext {
    pub items: Vec<ConversationItem>,
    pub retained_tail_items: usize,
    pub unsampled_tail_span: usize,
    pub reconstructed_items: usize,
    pub used_reconstruction_fallback: bool,
    pub missing_critical_state: bool,
}

pub(super) struct AssembleParams<'a> {
    pub original: &'a [ConversationItem],
    pub compaction_item: CompactionItem,
    pub sampled_through_len: usize,
    /// 后台只摘要了此前缀，拼接时保留其后所有新内容。
    pub prefire_prefix: Option<usize>,
    pub tail_retention: TailRetention,
    pub request: &'a CompactionRequest<'a>,
    pub reconstruction: ReconstructionBudget,
    pub available_tokens: u64,
}

pub(super) fn is_retained_leading_prefix(item: &ConversationItem) -> bool {
    match item {
        ConversationItem::System(_) => true,
        ConversationItem::User(user) => [
            SyntheticReason::SessionPrefix,
            SyntheticReason::ProjectInstructions,
            SyntheticReason::GoalSetup,
        ]
        .contains(&user.synthetic_reason),
        ConversationItem::Assistant(_)
        | ConversationItem::Reasoning(_)
        | ConversationItem::ToolResult(_)
        | ConversationItem::BackendToolCall(_)
        | ConversationItem::MessagesPause(_)
        | ConversationItem::ResponsesOutput(_)
        | ConversationItem::Compaction(_) => false,
    }
}

fn is_pending_input(item: &ConversationItem) -> bool {
    let ConversationItem::User(user) = item else {
        return false;
    };
    user.synthetic_reason == SyntheticReason::AgentMessage
        || user.synthetic_reason == SyntheticReason::Interjection
}

/// 已经到达但未采样的邮件与插话不能进入摘要。保留其后的整个片段以维持因果顺序。
pub(super) fn summary_end(items: &[ConversationItem], sampled: usize) -> usize {
    items
        .iter()
        .enumerate()
        .skip(sampled)
        .find(|(_, item)| is_pending_input(item))
        .map_or(items.len(), |(idx, _)| idx)
}

fn retained_tail(
    items: &[ConversationItem],
    policy: TailRetention,
    bpt: u64,
) -> &[ConversationItem] {
    // 旧检查点和紧随其后的重建提醒不属于新一轮的保尾原文。
    let start = items
        .iter()
        .rposition(ConversationItem::is_compaction)
        .map_or(0, |idx| idx + 1);
    let body = items.split_at(start).1;
    let skip = body
        .iter()
        .take_while(|item| {
            item.synthetic_reason().is_some_and(|reason| {
                reason.is_context_ambient() || reason == SyntheticReason::AutoContinue
            })
        })
        .count();
    let body = body.split_at(skip).1;
    match policy {
        TailRetention::LastHumanOnly => body
            .iter()
            .rfind(|item| item.is_human_user_turn())
            .map_or(&[], slice::from_ref),
        TailRetention::RecentTurns(limit) => {
            let mut remaining = limit.max_tokens;
            let mut first = body.len();
            for group in group_conversations(body).into_iter().rev() {
                let Some(turn) = body.get(group.range.clone()) else {
                    break;
                };
                let cost = estimate_items_tokens(turn, bpt);
                if remaining == 0 || cost > remaining {
                    break;
                }
                remaining -= cost;
                first = group.range.start;
            }
            body.split_at(first).1
        }
    }
}

pub(super) fn assemble_compacted_context(params: AssembleParams<'_>) -> AssembledContext {
    let request = params.request;
    let bpt = request.model.effective_bytes_per_token();
    let end = summary_end(params.original, params.sampled_through_len);
    let (sampled, pending) = params.original.split_at(end);
    let prefix_len = sampled
        .iter()
        .take_while(|item| is_retained_leading_prefix(item))
        .count();
    let (prefix, body) = sampled.split_at(prefix_len);
    // 独立 Responses 端点可返回含原文和工具调用的完整窗口。重复拼入已提交的尾部会重放同一调用。
    let has_replay_window = params
        .compaction_item
        .native
        .as_deref()
        .is_some_and(|native| {
            let CompactionPayload::Responses { output } = &native.payload else {
                return false;
            };
            output.len() > 1
        });
    let tail = match params.prefire_prefix {
        Some(split) => sampled.split_at(split).1,
        None if has_replay_window => &[],
        None => retained_tail(body, params.tail_retention, bpt),
    };
    let mut items = Vec::with_capacity(prefix.len() + tail.len() + pending.len() + 3);
    items.extend_from_slice(prefix);
    items.push(ConversationItem::Compaction(params.compaction_item));
    let checkpoint_end = items.len();
    if params.prefire_prefix.is_some() && !tail.is_empty() {
        items.push(synthetic_compaction_user(
            "notice",
            "tail_retention",
            V1_TAIL_RETENTION_NOTICE,
            SyntheticReason::CompactionMeta,
            request.now,
        ));
    }
    let tail_start = items.len();
    items.extend_from_slice(tail);
    // 插话与邮件一定从用户项开始，不可能与前一个工具批次配对。
    // 先修复可见尾部，再原样保留未消费输入，重复消息也有各自的游标。
    let _repair = repair_tool_pairs(&mut items);
    let pending_start = items.len();
    items.extend_from_slice(pending);
    let input = ReconstructionInput {
        snapshot: request.reconstruction,
        carryover: request.carryover,
        retained_tail: items.split_at(tail_start).1,
        bytes_per_token: bpt,
        now: request.now,
    };
    let canonical = params.prefire_prefix.is_none()
        && params.tail_retention == TailRetention::LastHumanOnly
        && tail.len() == 1
        && pending.is_empty();
    // 尾部无真实用户提问时，自动续跑提示与恢复内容共用同一份预算。
    let continuation = (request.trigger.is_auto() && !canonical).then(|| {
        synthetic_compaction_user(
            "notice",
            "auto_continue",
            V1_AUTO_CONTINUE_NOTICE,
            SyntheticReason::AutoContinue,
            request.now,
        )
    });
    let available = params
        .available_tokens
        .saturating_sub(estimate_items_tokens(&items, bpt))
        .saturating_sub(
            continuation
                .as_ref()
                .map_or(0, |item| estimate_item_tokens(item, bpt)),
        );
    let ReconstructionOutput {
        items: reminders,
        used_fallback,
        missing_critical_state,
        ..
    } = reconstruct_context(&input, params.reconstruction, available);
    let reconstructed_items = reminders.len();
    if canonical {
        items.splice(checkpoint_end..checkpoint_end, reminders);
    } else {
        items.extend(reminders);
    }
    if !items
        .last()
        .is_some_and(ConversationItem::is_human_user_turn)
    {
        items.extend(continuation);
    }
    let pending_position = if pending.is_empty() {
        items.len()
    } else {
        pending_start
    };
    let cursor = match params.prefire_prefix {
        Some(split) if params.sampled_through_len < end => tail_start
            .saturating_add(params.sampled_through_len.saturating_sub(split))
            .min(pending_position),
        Some(_) | None => pending_position,
    };
    AssembledContext {
        unsampled_tail_span: items.len().saturating_sub(cursor),
        items,
        retained_tail_items: tail.len(),
        reconstructed_items,
        used_reconstruction_fallback: used_fallback,
        missing_critical_state,
    }
}
