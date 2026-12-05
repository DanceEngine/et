//! 发包前零拷贝只读投影防护：单遍巡检、视觉降级、内联图片迟滞字节驱逐与请求副本工具软裁剪。

use std::borrow::Cow;
use std::sync::Arc;

use aelita_token_estimation::BYTES_PER_TOKEN;
use aelita_types::basic_types::{ContentBlock, ImageSource, ToolExecOutput};
use aelita_types::context::{Context, ConversationItem, IMAGE_STRIP_PLACEHOLDER, ToolResultItem};
use aelita_types::prompt::PromptContent;

use crate::types::{CompactionState, ModelWindowSpec, ProjectedContext};
use crate::util::grouping::{ToolPairScanner, repair_tool_pairs};
use crate::util::token::measure_item;
use crate::v1::config::{ImageBudgetPolicy, PruningPolicy};

pub const DEFAULT_IMAGE_TRIGGER_HEADROOM_BYTES: u64 = 3 * 1024 * 1024;
pub const MIN_IMAGE_BUDGET_CAP_BYTES: u64 = 4 * DEFAULT_IMAGE_TRIGGER_HEADROOM_BYTES;
pub const HARD_CLEAR_TOOL_PLACEHOLDER: &str = "[Tool result omitted — too old]";
pub const SOFT_TRIM_SEPARATOR: &str = "\n\n[…trimmed…]\n\n";

#[must_use]
pub fn estimate_item_wire_bytes(item: &ConversationItem) -> u64 {
    measure_item(item, BYTES_PER_TOKEN).wire_bytes
}
#[must_use]
pub fn estimate_items_wire_bytes(items: &[ConversationItem]) -> u64 {
    items
        .iter()
        .fold(0_u64, |a, i| a.saturating_add(estimate_item_wire_bytes(i)))
}
#[must_use]
pub fn contains_any_image(items: &[ConversationItem]) -> bool {
    items.iter().any(item_contains_image)
}

fn item_contains_image(item: &ConversationItem) -> bool {
    match item {
        ConversationItem::User(u) => u.prompt.has_images(),
        ConversationItem::ToolResult(r) => r.has_images(),
        ConversationItem::Assistant(a) => a
            .content
            .iter()
            .any(|b| matches!(b, ContentBlock::Image(_))),
        ConversationItem::ResponsesOutput(h) => contains_any_image(&h.items),
        _ => false,
    }
}

pub fn strip_vision_images(items: &mut [ConversationItem]) -> usize {
    items.iter_mut().fold(0_usize, |acc, item| {
        acc.saturating_add(strip_or_evict_item_images(
            item,
            &mut ImageStripMode::StripAll,
        ))
    })
}

pub fn evict_images_with_hysteresis(
    items: &mut [ConversationItem],
    cap_bytes: u64,
    headroom_bytes: u64,
) -> usize {
    evict_images_with_total(
        items,
        cap_bytes,
        headroom_bytes,
        estimate_items_wire_bytes(items),
    )
}

fn evict_images_with_total(
    items: &mut [ConversationItem],
    cap_bytes: u64,
    headroom_bytes: u64,
    mut total_bytes: u64,
) -> usize {
    let cap = cap_bytes.max(MIN_IMAGE_BUDGET_CAP_BYTES);
    let reclaim = cap / 2;
    if total_bytes < cap.saturating_sub(headroom_bytes) {
        return 0;
    }
    let mut evicted = 0_usize;
    for item in items.iter_mut() {
        if total_bytes <= reclaim {
            break;
        }
        let (mut to_free, mut freed) = (total_bytes.saturating_sub(reclaim), 0_u64);
        evicted = evicted.saturating_add(strip_or_evict_item_images(
            item,
            &mut ImageStripMode::EvictBase64 {
                to_free: &mut to_free,
                freed: &mut freed,
            },
        ));
        total_bytes = total_bytes.saturating_sub(freed);
    }
    evicted
}

pub fn prune_old_tool_results(items: &mut [ConversationItem], policy: PruningPolicy) -> usize {
    if !policy.enabled || items.is_empty() {
        return 0;
    }
    let total_human = items.iter().filter(|i| i.is_human_user_turn()).count();
    if total_human <= policy.keep_last_turns {
        return 0;
    }
    let (mut pruned, mut seen) = (0_usize, 0_usize);
    for item in items.iter_mut() {
        if item.is_human_user_turn() {
            seen = seen.saturating_add(1);
            continue;
        }
        let ConversationItem::ToolResult(res) = item else {
            continue;
        };
        match classify_tool_prune_action(res, total_human.saturating_sub(seen), policy) {
            ToolPruneAction::Keep => {}
            ToolPruneAction::HardClear => {
                res.content = vec![ToolExecOutput::text(HARD_CLEAR_TOOL_PLACEHOLDER, None)];
                pruned = pruned.saturating_add(1);
            }
            ToolPruneAction::SoftTrim => {
                if soft_trim_tool_result(res, policy) {
                    pruned = pruned.saturating_add(1);
                }
            }
        }
    }
    pruned
}

/// 单遍 O(N) 只读巡检 + 按需发包前投影（干净上下文零堆分配返回 `Cow::Borrowed`）。
#[must_use]
pub fn project_context_for_request<'a>(
    ctx: &'a Context,
    state: &CompactionState,
    model: &ModelWindowSpec,
    pruning: PruningPolicy,
    image_budget: ImageBudgetPolicy,
) -> ProjectedContext<'a> {
    let raw = ctx.conversations();
    let bpt = model.effective_bytes_per_token();
    let physical_cw = u64::from(model.context_window.into_inner());
    let cap = image_budget
        .cap_override_bytes
        .unwrap_or_else(|| model.effective_max_request_bytes())
        .max(MIN_IMAGE_BUDGET_CAP_BYTES);
    let image_trigger = cap.saturating_sub(image_budget.trigger_headroom_bytes);
    let (base_tokens, tail_start) = match state.tracker.anchor {
        Some(a) if a.covered_item_count <= raw.len() => (a.reported_tokens, a.covered_item_count),
        _ => (0_u64, 0_usize),
    };

    let (mut estimated_bytes, mut tail_tokens) = (0_u64, 0_u64);
    let (mut has_image, mut has_evictable_b64, mut need_foreign, mut has_tool_result) =
        (false, false, false, false);
    let (mut human_turns, mut pair_scanner) = (0_usize, ToolPairScanner::default());

    for (idx, item) in raw.iter().enumerate() {
        let m = measure_item(item, bpt);
        estimated_bytes = estimated_bytes.saturating_add(m.wire_bytes);
        if idx >= tail_start {
            tail_tokens = tail_tokens.saturating_add(m.tokens);
        }
        has_image |= m.has_image;
        has_evictable_b64 |= m.has_evictable_b64;
        pair_scanner.step(item);
        match item {
            ConversationItem::Compaction(_) if is_foreign_native_with_summary(item, model) => {
                need_foreign = true
            }
            ConversationItem::User(u) if u.synthetic_reason.is_human() => {
                human_turns = human_turns.saturating_add(1)
            }
            ConversationItem::ToolResult(_) => has_tool_result = true,
            _ => {}
        }
    }

    let active_tokens = base_tokens.saturating_add(tail_tokens);
    let need_repair = pair_scanner.finish(raw);
    let need_vision = !model.supports_vision && has_image;
    let need_evict = image_budget.enabled && estimated_bytes >= image_trigger && has_evictable_b64;
    let need_prune = pruning.enabled
        && active_tokens.saturating_mul(2) > physical_cw
        && human_turns > pruning.keep_last_turns
        && has_tool_result
        && has_prunable_tool_result(raw, human_turns, pruning);

    if !need_repair && !need_foreign && !need_vision && !need_evict && !need_prune {
        return ProjectedContext {
            items: Cow::Borrowed(raw),
            repaired_tool_pairs: 0,
            stripped_images: 0,
            pruned_tool_results: 0,
            estimated_bytes,
        };
    }

    let mut owned = raw.to_vec();
    let repaired_tool_pairs = if need_repair {
        repair_tool_pairs(&mut owned).total_changes()
    } else {
        0
    };
    if need_foreign {
        for item in &mut owned {
            if is_foreign_native_with_summary(item, model)
                && let ConversationItem::Compaction(c) = item
            {
                c.native = None;
            }
        }
    }
    let mut stripped_images = if need_vision {
        strip_vision_images(&mut owned)
    } else {
        0
    };
    if need_evict {
        let pre = if need_repair || need_vision || need_foreign {
            estimate_items_wire_bytes(&owned)
        } else {
            estimated_bytes
        };
        stripped_images = stripped_images.saturating_add(evict_images_with_total(
            &mut owned,
            cap,
            image_budget.trigger_headroom_bytes,
            pre,
        ));
    }
    let pruned_tool_results = if need_prune {
        prune_old_tool_results(&mut owned, pruning)
    } else {
        0
    };
    let final_bytes = estimate_items_wire_bytes(&owned);
    ProjectedContext {
        items: Cow::Owned(owned),
        repaired_tool_pairs,
        stripped_images,
        pruned_tool_results,
        estimated_bytes: final_bytes,
    }
}

#[inline]
fn is_foreign_native_with_summary(item: &ConversationItem, model: &ModelWindowSpec) -> bool {
    matches!(item, ConversationItem::Compaction(c) if c.summary.is_some()
        && c.native.as_deref().is_some_and(|n| !n.origin.matches_endpoint(model.protocol, &model.endpoint_url)))
}

enum ImageStripMode<'a> {
    StripAll,
    EvictBase64 {
        to_free: &'a mut u64,
        freed: &'a mut u64,
    },
}

impl ImageStripMode<'_> {
    #[inline]
    fn exhausted(&self) -> bool {
        matches!(self, Self::EvictBase64 { to_free, .. } if **to_free == 0)
    }
    fn try_consume(&mut self, source: &ImageSource, keep_placeholder: bool) -> bool {
        let ph = IMAGE_STRIP_PLACEHOLDER.len() as u64;
        match self {
            Self::StripAll => true,
            Self::EvictBase64 { to_free, freed } => {
                let ImageSource::Base64(b) = source else {
                    return false;
                };
                let len = b.data.len() as u64;
                if **to_free == 0 || len <= ph {
                    return false;
                }
                let net = if keep_placeholder {
                    len.saturating_sub(ph)
                } else {
                    len
                };
                **freed = freed.saturating_add(net);
                **to_free = to_free.saturating_sub(net);
                true
            }
        }
    }
}

fn strip_or_evict_item_images(item: &mut ConversationItem, mode: &mut ImageStripMode<'_>) -> usize {
    let mut count = 0_usize;
    match item {
        ConversationItem::User(u) => {
            for p in &mut u.prompt.content {
                if mode.exhausted() {
                    break;
                }
                if let PromptContent::Image(img) = p
                    && mode.try_consume(&img.source, true)
                {
                    *p = PromptContent::text(Arc::<str>::from(IMAGE_STRIP_PLACEHOLDER));
                    count = count.saturating_add(1);
                }
            }
        }
        ConversationItem::Assistant(a) => {
            for b in &mut a.content {
                if mode.exhausted() {
                    break;
                }
                if let ContentBlock::Image(img) = b
                    && mode.try_consume(&img.source, true)
                {
                    *b = ContentBlock::text(IMAGE_STRIP_PLACEHOLDER, None);
                    count = count.saturating_add(1);
                }
            }
        }
        ConversationItem::ToolResult(r) => {
            r.content.retain(|p| {
                if let ToolExecOutput::Image(img) = p
                    && mode.try_consume(&img.source, false)
                {
                    count = count.saturating_add(1);
                    false
                } else {
                    true
                }
            });
            if count > 0 && r.content.is_empty() {
                r.content
                    .push(ToolExecOutput::text(IMAGE_STRIP_PLACEHOLDER, None));
                if let ImageStripMode::EvictBase64 { freed, .. } = mode {
                    **freed = freed.saturating_sub(IMAGE_STRIP_PLACEHOLDER.len() as u64);
                }
            }
        }
        ConversationItem::ResponsesOutput(h) => {
            for inner in &mut h.items {
                if mode.exhausted() {
                    break;
                }
                count = count.saturating_add(strip_or_evict_item_images(inner, mode));
            }
        }
        _ => {}
    }
    count
}

#[derive(Clone, Copy)]
enum ToolPruneAction {
    Keep,
    HardClear,
    SoftTrim,
}

fn classify_tool_prune_action(
    res: &ToolResultItem,
    turns_ago: usize,
    p: PruningPolicy,
) -> ToolPruneAction {
    if turns_ago < p.keep_last_turns {
        return ToolPruneAction::Keep;
    }
    if turns_ago >= p.hard_clear_age_turns {
        if matches!(res.content.as_slice(), [ToolExecOutput::Text(t)] if t.as_str() == HARD_CLEAR_TOOL_PLACEHOLDER) {
            ToolPruneAction::Keep
        } else { ToolPruneAction::HardClear }
    } else if res.content.iter().any(|x| matches!(x, ToolExecOutput::Text(t) if compute_soft_trim_slices(t.as_str(), p).is_some())) {
        ToolPruneAction::SoftTrim
    } else { ToolPruneAction::Keep }
}

fn has_prunable_tool_result(
    items: &[ConversationItem],
    total_human: usize,
    p: PruningPolicy,
) -> bool {
    let mut seen = 0_usize;
    for item in items {
        if item.is_human_user_turn() {
            seen = seen.saturating_add(1);
            continue;
        }
        if let ConversationItem::ToolResult(res) = item
            && !matches!(
                classify_tool_prune_action(res, total_human.saturating_sub(seen), p),
                ToolPruneAction::Keep
            )
        {
            return true;
        }
    }
    false
}

fn compute_soft_trim_slices(raw: &str, p: PruningPolicy) -> Option<(&str, &str)> {
    if raw.len() <= p.soft_trim_threshold_chars {
        return None;
    }
    raw.chars().nth(p.soft_trim_threshold_chars)?;
    let head_end = if p.soft_trim_head_chars == 0 {
        0
    } else {
        raw.char_indices()
            .nth(p.soft_trim_head_chars)
            .map_or(raw.len(), |(i, _)| i)
    };
    let tail_start = if p.soft_trim_tail_chars == 0 {
        raw.len()
    } else {
        raw.char_indices()
            .rev()
            .nth(p.soft_trim_tail_chars.saturating_sub(1))
            .map_or(0, |(i, _)| i)
    }
    .max(head_end);
    if head_end
        .saturating_add(SOFT_TRIM_SEPARATOR.len())
        .saturating_add(raw.len().saturating_sub(tail_start))
        >= raw.len()
    {
        return None;
    }
    Some((raw.get(..head_end)?, raw.get(tail_start..)?))
}

fn soft_trim_tool_result(res: &mut ToolResultItem, p: PruningPolicy) -> bool {
    let mut changed = false;
    for part in &mut res.content {
        let ToolExecOutput::Text(text) = part else {
            continue;
        };
        let Some((head, tail)) = compute_soft_trim_slices(text.as_str(), p) else {
            continue;
        };
        let mut trimmed =
            String::with_capacity(head.len() + SOFT_TRIM_SEPARATOR.len() + tail.len());
        trimmed.push_str(head);
        trimmed.push_str(SOFT_TRIM_SEPARATOR);
        trimmed.push_str(tail);
        text.text = Arc::from(trimmed);
        changed = true;
    }
    changed
}
