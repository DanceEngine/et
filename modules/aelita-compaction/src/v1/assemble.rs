//! V1 压缩后上下文规范化重组（Canonical Ordering、保尾预算、上下文重建、未采样输入保序与续跑提示）。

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

#[derive(Debug, PartialEq)]
pub struct AssembledContext {
    pub items: Vec<ConversationItem>,
    pub retained_tail_items: usize,
    pub preserved_unsampled_items: usize,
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

pub(crate) fn reconstruct_or_fallback(
    reconstructor: &dyn ContextReconstructor,
    snapshot: Option<&ReconstructionSnapshot>,
    carryover: Option<&CompactionCarryover>,
    retained_tail: &[ConversationItem],
    bytes_per_token: u64,
    now: Timestamp,
) -> ReconstructionOutput {
    if !snapshot.is_some_and(|s| !s.is_empty()) && !carryover.is_some_and(|c| !c.is_empty()) {
        return ReconstructionOutput::default();
    }
    let input = ReconstructionInput {
        snapshot,
        carryover,
        retained_tail,
        bytes_per_token,
        now,
    };
    match reconstructor.reconstruct(&input) {
        Ok(out) => out,
        Err(err) => {
            tracing::warn!(error = %err, "context reconstructor failed during compaction assembly, degrading to fallback");
            reconstructor.reconstruct_fallback(&input)
        }
    }
}

#[must_use]
pub fn assemble_compacted_context(params: AssembleParams<'_>) -> AssembledContext {
    let prefix_end = params
        .original
        .iter()
        .take_while(|i| is_retained_leading_prefix(i))
        .count();
    let (leading_prefix, body) = params.original.split_at(prefix_end);
    let unsampled_indices: Vec<usize> = params
        .original
        .iter()
        .enumerate()
        .skip(params.sampled_through_len.max(prefix_end))
        .filter_map(|(idx, item)| is_unsampled_priority_input(item).then_some(idx))
        .collect();
    let retained_tail_indices = select_retained_tail_indices(
        body,
        prefix_end,
        params.tail_retention,
        params.bytes_per_token,
    );
    let retained_tail_items: Vec<ConversationItem> = retained_tail_indices
        .iter()
        .filter_map(|&i| params.original.get(i).cloned())
        .collect();
    let retained_tail_count = retained_tail_items.len();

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
    } = reconstruct_or_fallback(
        params.reconstructor,
        params.reconstruction_snapshot,
        params.carryover,
        &retained_tail_items,
        params.bytes_per_token,
        params.now,
    );
    let reconstructed_items = recon_items.len();
    let canonical_before_human = matches!(params.tail_retention, TailRetention::LastHumanOnly)
        && retained_tail_count == 1
        && retained_tail_items
            .first()
            .is_some_and(ConversationItem::is_human_user_turn);
    let (before_recon, after_recon) = if canonical_before_human {
        (recon_items, Vec::new())
    } else {
        (Vec::new(), recon_items)
    };

    let mut out = Vec::with_capacity(
        leading_prefix.len()
            + retained_tail_count
            + reconstructed_items
            + unsampled_indices.len()
            + 3,
    );
    out.extend_from_slice(leading_prefix);
    out.push(ConversationItem::Compaction(params.compaction_item));
    out.extend(before_recon);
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
    let (mut preserved_unsampled_items, mut first_unsampled_pos) = (0_usize, None);
    for (off, &orig_idx) in retained_tail_indices.iter().enumerate() {
        if orig_idx >= params.sampled_through_len
            && params
                .original
                .get(orig_idx)
                .is_some_and(is_unsampled_priority_input)
        {
            if first_unsampled_pos.is_none() {
                first_unsampled_pos = Some(tail_start.saturating_add(off));
            }
            preserved_unsampled_items = preserved_unsampled_items.saturating_add(1);
        }
    }
    for idx in unsampled_indices {
        if retained_tail_indices.binary_search(&idx).is_err()
            && let Some(item) = params.original.get(idx)
        {
            if first_unsampled_pos.is_none() {
                first_unsampled_pos = Some(out.len());
            }
            out.push(item.clone());
            preserved_unsampled_items = preserved_unsampled_items.saturating_add(1);
        }
    }
    out.extend(after_recon);

    if matches!(
        params.trigger,
        CompactionTrigger::ThresholdReached | CompactionTrigger::ContextOverflow
    ) && !out.last().is_some_and(ConversationItem::is_human_user_turn)
    {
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
        ConversationItem::User(u) => matches!(
            u.synthetic_reason,
            SyntheticReason::SessionPrefix
                | SyntheticReason::ProjectInstructions
                | SyntheticReason::GoalSetup
        ),
        _ => false,
    }
}

fn is_unsampled_priority_input(item: &ConversationItem) -> bool {
    matches!(item, ConversationItem::User(u) if matches!(u.synthetic_reason, SyntheticReason::AgentMessage | SyntheticReason::Interjection))
}

fn select_retained_tail_indices(
    body: &[ConversationItem],
    offset: usize,
    retention: TailRetention,
    bpt: u64,
) -> Vec<usize> {
    if body.is_empty() {
        return Vec::new();
    }
    match retention {
        TailRetention::LastHumanOnly => body
            .iter()
            .rposition(ConversationItem::is_human_user_turn)
            .map_or_else(Vec::new, |rel| vec![offset.saturating_add(rel)]),
        TailRetention::RecentTurns { max_tokens } => {
            if max_tokens == 0 {
                return Vec::new();
            }
            let groups = group_conversations(body);
            let (mut rem, mut chosen) = (max_tokens, Vec::new());
            for g in groups.iter().rev() {
                let Some(slice) = body.get(g.range.start..g.range.end) else {
                    continue;
                };
                if slice.is_empty() || slice.iter().all(ConversationItem::is_compaction) {
                    continue;
                }
                let tok = estimate_items_tokens(slice, bpt);
                if tok <= rem {
                    chosen.push(g.range.start..g.range.end);
                    rem = rem.saturating_sub(tok);
                } else {
                    break;
                }
            }
            chosen.reverse();
            chosen
                .into_iter()
                .flat_map(|r| r.map(|rel| offset.saturating_add(rel)))
                .collect()
        }
    }
}
