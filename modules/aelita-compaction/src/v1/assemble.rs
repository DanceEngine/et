//! V1 压缩后上下文规范化重组（Canonical Ordering、保尾预算、上下文重建移动写入、未采样邮件保序与续跑事实提示）。

use std::sync::Arc;

use aelita_events::CompactionTrigger;
use aelita_types::context::{CompactionItem, ConversationItem, SyntheticReason};
use aelita_types::id::Timestamp;

use crate::reconstruct::{
    ContextReconstructor, ReconstructionInput, ReconstructionOutput, ReconstructionSnapshot,
};
use crate::types::CompactionCarryover;
use crate::util::grouping::{group_conversations, repair_tool_pairs, synthetic_compaction_user};
use crate::util::token::estimate_items_tokens;
use crate::v1::config::TailRetention;
use crate::v1::prompt::{V1_AUTO_CONTINUE_NOTICE, V1_TAIL_RETENTION_NOTICE};

/// 重组后的压缩上下文及重建统计（按 C4 故意不派生 `Clone`，避免重复克隆重建后的完整上下文）。
#[derive(Debug, PartialEq)]
pub struct AssembledContext {
    pub items: Vec<ConversationItem>,
    pub retained_tail_items: usize,
    /// 保存在压缩后上下文中的未采样优先输入（`AgentMessage` / `Interjection`）条目数。
    pub preserved_unsampled_items: usize,
    /// 从最早一条未采样条目至重组后 `items` 末尾的跨度（用于 `sampled_through_len` 上界收敛，防止越过未采样邮件）。
    pub unsampled_tail_span: usize,
    pub reconstructed_items: usize,
    pub restored_files: usize,
    pub restored_artifacts: usize,
    pub restored_skills: usize,
    pub skills_to_reload: Vec<Arc<str>>,
    pub restored_tasks: usize,
    pub restored_handbacks: usize,
    pub truncated_handbacks: usize,
    pub used_reconstruction_fallback: bool,
}

/// 压缩后上下文重组入参。
pub struct AssembleParams<'a> {
    pub original: &'a [ConversationItem],
    pub compaction_item: CompactionItem,
    pub tail_retention: TailRetention,
    pub sampled_through_len: usize,
    pub trigger: CompactionTrigger,
    pub carryover: Option<&'a CompactionCarryover>,
    pub reconstruction_snapshot: Option<&'a ReconstructionSnapshot>,
    pub reconstructor: &'a dyn ContextReconstructor,
    pub bytes_per_token: u64,
    pub now: Timestamp,
    pub tail_unseen_by_summary: bool,
}

/// 按 V1 规范顺序执行压缩后上下文重建与重组（直接移交 `reconstruction.items` 与 `retained_tail_items` 所有权，零二次克隆）：
/// - 当 `LastHumanOnly` 且仅保留单条人类提问时采用 Canonical Ordering：
///   `[前导前缀, CompactionItem, 重建工作态, 最新人类提问, 未采样输入, 运行态事实提示?]`
/// - 当 `RecentTurns` 保留多条/含助手尾部时采用 Claude Code `bJ` 顺序：
///   `[前导前缀, CompactionItem, 保尾时序提示?, 保尾原文, 未采样输入, 重建工作态, 运行态事实提示?]`
/// - 若 `reconstructor.reconstruct` 失败，自动降级调用 `reconstructor.reconstruct_fallback` 而不阻断压缩。
#[must_use]
pub fn assemble_compacted_context(params: AssembleParams<'_>) -> AssembledContext {
    let mut prefix_end = 0_usize;
    while let Some(item) = params.original.get(prefix_end) {
        if is_retained_leading_prefix(item) {
            prefix_end = prefix_end.saturating_add(1);
        } else {
            break;
        }
    }

    let (leading_prefix, body) = params.original.split_at(prefix_end);

    let mut unsampled_indices = Vec::new();
    for (idx, item) in params
        .original
        .iter()
        .enumerate()
        .skip(params.sampled_through_len.max(prefix_end))
    {
        if is_unsampled_priority_input(item) {
            unsampled_indices.push(idx);
        }
    }

    let retained_tail_indices = select_retained_tail_indices(
        body,
        prefix_end,
        params.tail_retention,
        params.bytes_per_token,
    );
    let retained_tail_items: Vec<ConversationItem> = retained_tail_indices
        .iter()
        .filter_map(|&idx| params.original.get(idx).cloned())
        .collect();
    let retained_tail_count = retained_tail_items.len();

    let has_snapshot = params
        .reconstruction_snapshot
        .is_some_and(|snapshot| !snapshot.is_empty());
    let has_carryover = params.carryover.is_some_and(|c| !c.is_empty());

    let reconstruction = if has_snapshot || has_carryover {
        let recon_input = ReconstructionInput {
            snapshot: params.reconstruction_snapshot,
            carryover: params.carryover,
            retained_tail: &retained_tail_items,
            bytes_per_token: params.bytes_per_token,
            now: params.now,
        };
        match params.reconstructor.reconstruct(&recon_input) {
            Ok(output) => output,
            Err(err) => {
                tracing::warn!(
                    error = %err,
                    "context reconstructor failed during compaction assembly, degrading to fallback"
                );
                params.reconstructor.reconstruct_fallback(&recon_input)
            }
        }
    } else {
        ReconstructionOutput::default()
    };

    let ReconstructionOutput {
        items: recon_items,
        restored_files,
        restored_artifacts,
        restored_skills,
        skills_to_reload,
        restored_tasks,
        restored_handbacks,
        truncated_handbacks,
        used_fallback: used_reconstruction_fallback,
    } = reconstruction;
    let reconstructed_items = recon_items.len();

    let canonical_before_human = matches!(params.tail_retention, TailRetention::LastHumanOnly)
        && retained_tail_count == 1
        && retained_tail_items
            .first()
            .is_some_and(ConversationItem::is_human_user_turn);

    let mut out = Vec::with_capacity(
        leading_prefix
            .len()
            .saturating_add(retained_tail_count)
            .saturating_add(reconstructed_items)
            .saturating_add(unsampled_indices.len())
            .saturating_add(3),
    );

    out.extend_from_slice(leading_prefix);
    out.push(ConversationItem::Compaction(params.compaction_item));

    let mut preserved_unsampled_items = 0_usize;
    let mut first_unsampled_pos: Option<usize> = None;

    let record_tail_unsampled =
        |tail_start: usize, first_pos: &mut Option<usize>, count: &mut usize| {
            for (offset, &orig_idx) in retained_tail_indices.iter().enumerate() {
                if orig_idx >= params.sampled_through_len
                    && params
                        .original
                        .get(orig_idx)
                        .is_some_and(is_unsampled_priority_input)
                {
                    let _ = first_pos.get_or_insert(tail_start.saturating_add(offset));
                    *count = count.saturating_add(1);
                }
            }
        };

    if canonical_before_human {
        out.extend(recon_items);
        if params.tail_unseen_by_summary && retained_tail_count > 0 {
            out.push(synthetic_compaction_user(
                "notice",
                "tail_retention",
                V1_TAIL_RETENTION_NOTICE,
                SyntheticReason::CompactionMeta,
                params.now,
            ));
        }
        let tail_start = out.len();
        out.extend(retained_tail_items);
        record_tail_unsampled(
            tail_start,
            &mut first_unsampled_pos,
            &mut preserved_unsampled_items,
        );
        for idx in unsampled_indices {
            if retained_tail_indices.binary_search(&idx).is_err()
                && let Some(item) = params.original.get(idx)
            {
                let _ = first_unsampled_pos.get_or_insert(out.len());
                out.push(item.clone());
                preserved_unsampled_items = preserved_unsampled_items.saturating_add(1);
            }
        }
    } else {
        if params.tail_unseen_by_summary && retained_tail_count > 0 {
            out.push(synthetic_compaction_user(
                "notice",
                "tail_retention",
                V1_TAIL_RETENTION_NOTICE,
                SyntheticReason::CompactionMeta,
                params.now,
            ));
        }
        let tail_start = out.len();
        out.extend(retained_tail_items);
        record_tail_unsampled(
            tail_start,
            &mut first_unsampled_pos,
            &mut preserved_unsampled_items,
        );
        for idx in unsampled_indices {
            if retained_tail_indices.binary_search(&idx).is_err()
                && let Some(item) = params.original.get(idx)
            {
                let _ = first_unsampled_pos.get_or_insert(out.len());
                out.push(item.clone());
                preserved_unsampled_items = preserved_unsampled_items.saturating_add(1);
            }
        }
        out.extend(recon_items);
    }

    let is_auto_trigger = matches!(
        params.trigger,
        CompactionTrigger::ThresholdReached | CompactionTrigger::ContextOverflow
    );
    let ends_with_human_question = out.last().is_some_and(ConversationItem::is_human_user_turn);
    if is_auto_trigger && !ends_with_human_question {
        out.push(synthetic_compaction_user(
            "notice",
            "auto_continue",
            V1_AUTO_CONTINUE_NOTICE,
            SyntheticReason::AutoContinue,
            params.now,
        ));
    }

    let _repair = repair_tool_pairs(&mut out);
    let unsampled_tail_span = first_unsampled_pos.map_or(0, |pos| out.len().saturating_sub(pos));

    AssembledContext {
        items: out,
        retained_tail_items: retained_tail_count,
        preserved_unsampled_items,
        unsampled_tail_span,
        reconstructed_items,
        restored_files,
        restored_artifacts,
        restored_skills,
        skills_to_reload,
        restored_tasks,
        restored_handbacks,
        truncated_handbacks,
        used_reconstruction_fallback,
    }
}

pub(crate) fn is_retained_leading_prefix(item: &ConversationItem) -> bool {
    match item {
        ConversationItem::System(_) => true,
        ConversationItem::User(user) => matches!(
            user.synthetic_reason,
            SyntheticReason::SessionPrefix
                | SyntheticReason::ProjectInstructions
                | SyntheticReason::GoalSetup
        ),
        _ => false,
    }
}

fn is_unsampled_priority_input(item: &ConversationItem) -> bool {
    matches!(
        item,
        ConversationItem::User(user)
            if matches!(
                user.synthetic_reason,
                SyntheticReason::AgentMessage | SyntheticReason::Interjection
            )
    )
}

fn select_retained_tail_indices(
    body: &[ConversationItem],
    offset: usize,
    retention: TailRetention,
    bytes_per_token: u64,
) -> Vec<usize> {
    if body.is_empty() {
        return Vec::new();
    }

    match retention {
        TailRetention::LastHumanOnly => {
            if let Some(rel_idx) = body.iter().rposition(ConversationItem::is_human_user_turn) {
                vec![offset.saturating_add(rel_idx)]
            } else {
                Vec::new()
            }
        }
        TailRetention::RecentTurns { max_tokens } => {
            if max_tokens == 0 {
                return Vec::new();
            }
            let groups = group_conversations(body);
            let mut remaining = max_tokens;
            let mut chosen_ranges = Vec::new();

            for group in groups.iter().rev() {
                let Some(slice) = body.get(group.range.start..group.range.end) else {
                    continue;
                };
                if slice.is_empty()
                    || slice
                        .iter()
                        .all(|item| matches!(item, ConversationItem::Compaction(_)))
                {
                    continue;
                }
                let group_tokens = estimate_items_tokens(slice, bytes_per_token);
                if group_tokens <= remaining {
                    chosen_ranges.push(group.range.start..group.range.end);
                    remaining = remaining.saturating_sub(group_tokens);
                } else {
                    break;
                }
            }
            chosen_ranges.reverse();

            let mut indices = Vec::new();
            for range in chosen_ranges {
                for rel in range {
                    indices.push(offset.saturating_add(rel));
                }
            }
            indices
        }
    }
}
