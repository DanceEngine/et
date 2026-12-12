//! 发包前零拷贝只读投影防护：单遍巡检、视觉降级、内联图片迟滞字节驱逐与请求副本工具软裁剪。

use aelita_protocol_serialization::anthropic_types::types::content::{
    ContentBlock as NativeBlock, ImageSource as NativeSource,
};
use std::borrow::Cow;
use std::sync::Arc;

use aelita_token_estimation::BYTES_PER_TOKEN;
use aelita_types::basic_types::{ContentBlock, ImageSource, ToolExecOutput};
use aelita_types::context::{
    Context, ConversationItem, IMAGE_STRIP_PLACEHOLDER, ToolResultItem, strip_all_images,
};
use aelita_types::prompt::PromptContent;

use crate::types::{CompactionState, ModelWindowSpec, ProjectedContext, ProjectionScanEntry};
use crate::util::grouping::{ToolPairScanner, repair_tool_pairs};
use crate::util::token::{estimate_items_tokens, measure_item};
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
        let mut budget = EvictionBudget {
            remaining: total_bytes.saturating_sub(reclaim),
        };
        evicted = evicted.saturating_add(evict_item_images(item, &mut budget));
        total_bytes = reclaim.saturating_add(budget.remaining);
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
            ToolPruneAction::Keep => continue,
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

struct ProjectionScan {
    estimated_bytes: u64,
    total_tokens: u64,
    anchor_tail_tokens: u64,
    scan_start: usize,
    has_evictable_b64: bool,
    need_foreign: bool,
    has_tool_result: bool,
    human_turns: usize,
    need_repair: bool,
}

fn reusable_cache_entry<'a>(
    ctx: &Context,
    state: &'a CompactionState,
    bpt: u64,
    model: &ModelWindowSpec,
) -> Option<&'a ProjectionScanEntry> {
    let cached = state.projection_cache.as_ref()?;
    let key_matches = cached.append_epoch == ctx.append_epoch()
        && cached.context_version == state.context_version
        && cached.bpt == bpt
        && cached.protocol == model.protocol
        && cached.endpoint_url == model.endpoint_url;
    if !key_matches || cached.covered_len > ctx.len() {
        return None;
    }
    if cached.covered_len == ctx.len() || !cached.needs_repair {
        Some(cached)
    } else {
        None
    }
}

fn prepare_projection_scan(
    ctx: &Context,
    state: &CompactionState,
    bpt: u64,
    model: &ModelWindowSpec,
) -> ProjectionScan {
    let raw = ctx.conversations();
    let anchor_covered = state
        .tracker
        .anchor
        .filter(|a| a.covered_item_count <= raw.len())
        .map(|a| a.covered_item_count);
    let cached = reusable_cache_entry(ctx, state, bpt, model);
    let start = cached.map_or(0, |c| c.covered_len);
    let (
        mut estimated_bytes,
        mut total_tokens,
        mut has_evictable_b64,
        mut need_foreign,
        mut has_tool_result,
        mut human_turns,
    ) = match cached {
        Some(c) => (
            c.estimated_bytes,
            c.total_tokens,
            c.has_evictable_b64,
            c.need_foreign,
            c.has_tool_result,
            c.human_turns,
        ),
        None => (0_u64, 0_u64, false, false, false, 0_usize),
    };
    let mut anchor_tail_tokens = 0_u64;
    let (_, tail) = raw.split_at(start.min(raw.len()));
    let mut pair_scanner = ToolPairScanner::default();

    for (offset, item) in tail.iter().enumerate() {
        let idx = start.saturating_add(offset);
        let m = measure_item(item, bpt);
        estimated_bytes = estimated_bytes.saturating_add(m.wire_bytes);
        total_tokens = total_tokens.saturating_add(m.tokens);
        if anchor_covered.is_some_and(|covered| idx >= covered) {
            anchor_tail_tokens = anchor_tail_tokens.saturating_add(m.tokens);
        }
        has_evictable_b64 |= m.has_evictable_b64;
        pair_scanner.step(item);
        match item {
            ConversationItem::Compaction(_) if is_foreign_native_with_summary(item, model) => {
                need_foreign = true;
            }
            ConversationItem::User(u) if u.synthetic_reason.is_human() => {
                human_turns = human_turns.saturating_add(1);
            }
            ConversationItem::ToolResult(_) => has_tool_result = true,
            ConversationItem::User(_)
            | ConversationItem::Compaction(_)
            | ConversationItem::Reasoning(_)
            | ConversationItem::System(_)
            | ConversationItem::BackendToolCall(_)
            | ConversationItem::Assistant(_)
            | ConversationItem::ResponsesOutput(_)
            | ConversationItem::MessagesPause(_) => continue,
        }
    }

    let need_repair = match cached {
        Some(c) if tail.is_empty() => c.needs_repair,
        Some(_) | None => pair_scanner.finish(),
    };

    ProjectionScan {
        estimated_bytes,
        total_tokens,
        anchor_tail_tokens,
        scan_start: start,
        has_evictable_b64,
        need_foreign,
        has_tool_result,
        human_turns,
        need_repair,
    }
}

fn update_projection_cache(
    ctx: &Context,
    state: &mut CompactionState,
    bpt: u64,
    model: &ModelWindowSpec,
    scan: &ProjectionScan,
) {
    let append_epoch = ctx.append_epoch();
    let context_version = state.context_version;
    let covered_len = ctx.len();
    state.projection_cache = Some(ProjectionScanEntry {
        append_epoch,
        context_version,
        bpt,
        protocol: model.protocol,
        endpoint_url: model.endpoint_url.clone(),
        covered_len,
        estimated_bytes: scan.estimated_bytes,
        total_tokens: scan.total_tokens,
        has_evictable_b64: scan.has_evictable_b64,
        need_foreign: scan.need_foreign,
        has_tool_result: scan.has_tool_result,
        human_turns: scan.human_turns,
        needs_repair: scan.need_repair,
    });
}

fn apply_projection<'a>(
    ctx: &'a Context,
    state: &CompactionState,
    bpt: u64,
    scan: ProjectionScan,
    model: &ModelWindowSpec,
    pruning: PruningPolicy,
    image_budget: ImageBudgetPolicy,
) -> ProjectedContext<'a> {
    let raw = ctx.conversations();
    let physical_cw = u64::from(model.context_window.into_inner());
    let cap = image_budget
        .cap_override_bytes
        .unwrap_or_else(|| model.effective_max_request_bytes())
        .max(MIN_IMAGE_BUDGET_CAP_BYTES);
    let image_trigger = cap.saturating_sub(image_budget.trigger_headroom_bytes);

    let need_repair = scan.need_repair;
    let need_foreign = scan.need_foreign;
    let need_vision = !model.supports_vision && ctx.has_images();
    let need_evict =
        image_budget.enabled && scan.estimated_bytes >= image_trigger && scan.has_evictable_b64;
    let need_prune = pruning.enabled
        && scan.human_turns > pruning.keep_last_turns
        && scan.has_tool_result
        && {
            let active_tokens = match state.tracker.anchor {
                Some(a) if a.covered_item_count <= raw.len() => {
                    let gap = if a.covered_item_count < scan.scan_start {
                        raw.get(a.covered_item_count..scan.scan_start)
                            .map_or(0, |s| estimate_items_tokens(s, bpt))
                    } else {
                        0
                    };
                    a.reported_tokens
                        .saturating_add(gap.saturating_add(scan.anchor_tail_tokens))
                }
                Some(_) | None => scan.total_tokens,
            };
            active_tokens.saturating_mul(2) > physical_cw
        }
        && has_prunable_tool_result(raw, scan.human_turns, pruning);

    if !need_repair && !need_foreign && !need_vision && !need_evict && !need_prune {
        return ProjectedContext {
            items: Cow::Borrowed(raw),
            repaired_tool_pairs: 0,
            stripped_images: 0,
            pruned_tool_results: 0,
            estimated_bytes: scan.estimated_bytes,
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
            if !is_foreign_native_with_summary(item, model) {
                continue;
            }
            let ConversationItem::Compaction(checkpoint) = item else {
                continue;
            };
            checkpoint.native = None;
        }
    }
    let mut stripped_images = if need_vision {
        strip_all_images(&mut owned).count
    } else {
        0
    };
    if need_evict {
        let pre = if need_repair || need_vision || need_foreign {
            estimate_items_wire_bytes(&owned)
        } else {
            scan.estimated_bytes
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

/// 单遍 O(N) 只读巡检 + 按需发包前投影（干净上下文零堆分配返回 `Cow::Borrowed`）。
#[must_use]
pub fn project_context_for_request<'a>(
    ctx: &'a Context,
    state: &CompactionState,
    model: &ModelWindowSpec,
    pruning: PruningPolicy,
    image_budget: ImageBudgetPolicy,
) -> ProjectedContext<'a> {
    let bpt = model.effective_bytes_per_token();
    let scan = prepare_projection_scan(ctx, state, bpt, model);
    apply_projection(ctx, state, bpt, scan, model, pruning, image_budget)
}

/// 增量缓存版发包前投影：仅扫描上次 `covered_len` 之后的新增条目并回写 Token 估算缓存。
#[must_use]
pub fn project_context_for_request_cached<'a>(
    ctx: &'a Context,
    state: &mut CompactionState,
    model: &ModelWindowSpec,
    pruning: PruningPolicy,
    image_budget: ImageBudgetPolicy,
) -> ProjectedContext<'a> {
    let bpt = model.effective_bytes_per_token();
    let scan = prepare_projection_scan(ctx, state, bpt, model);
    update_projection_cache(ctx, state, bpt, model, &scan);
    state.seed_token_cache(ctx, bpt, scan.total_tokens);
    apply_projection(ctx, state, bpt, scan, model, pruning, image_budget)
}

#[inline]
fn is_foreign_native_with_summary(item: &ConversationItem, model: &ModelWindowSpec) -> bool {
    let ConversationItem::Compaction(checkpoint) = item else {
        return false;
    };
    checkpoint.summary.is_some()
        && checkpoint.native.as_deref().is_some_and(|native| {
            !native
                .origin
                .matches_endpoint(model.protocol, &model.endpoint_url)
        })
}

struct EvictionBudget {
    remaining: u64,
}

impl EvictionBudget {
    fn try_consume(&mut self, source: &ImageSource, keep_placeholder: bool) -> bool {
        let ImageSource::Base64(image) = source else {
            return false;
        };
        let size = image.data.len() as u64;
        let placeholder = IMAGE_STRIP_PLACEHOLDER.len() as u64;
        if self.remaining == 0 || size <= placeholder {
            return false;
        }
        self.remaining = self.remaining.saturating_sub(if keep_placeholder {
            size - placeholder
        } else {
            size
        });
        true
    }
}

/// 原生历史由 Arc 共享。只在确实需要淘汰内联图片时复制保留块。
fn evict_native_images(blocks: &mut Arc<[NativeBlock]>, budget: &mut EvictionBudget) -> usize {
    if budget.remaining == 0 {
        return 0;
    }
    let mut removed = 0;
    let mut kept = Vec::new();
    let mut start = 0;
    for (index, block) in blocks.iter().enumerate() {
        let NativeBlock::Image(image) = block else {
            continue;
        };
        let NativeSource::Base64 { data, .. } = &image.source else {
            continue;
        };
        if data.len() <= IMAGE_STRIP_PLACEHOLDER.len() {
            continue;
        }
        kept.extend_from_slice(blocks.split_at(index).0.split_at(start).1);
        start = index + 1;
        removed += 1;
        budget.remaining = budget.remaining.saturating_sub(data.len() as u64);
        if budget.remaining == 0 {
            break;
        }
    }
    if removed > 0 {
        kept.extend_from_slice(blocks.split_at(start).1);
        *blocks = kept.into();
    }
    removed
}

fn evict_item_images(item: &mut ConversationItem, mode: &mut EvictionBudget) -> usize {
    let mut count = 0_usize;
    match item {
        ConversationItem::User(user) => {
            for part in &mut user.prompt.content {
                let PromptContent::Image(img) = part else {
                    continue;
                };
                if mode.try_consume(&img.source, true) {
                    *part = PromptContent::text(IMAGE_STRIP_PLACEHOLDER);
                    count += 1;
                }
            }
        }
        ConversationItem::Assistant(assistant) => {
            for block in &mut assistant.content {
                let ContentBlock::Image(img) = block else {
                    continue;
                };
                if mode.try_consume(&img.source, true) {
                    *block = ContentBlock::text(IMAGE_STRIP_PLACEHOLDER, None);
                    count += 1;
                }
            }
            let Some(native) = assistant.messages_content.as_mut() else {
                return count;
            };
            count += evict_native_images(native, mode);
        }
        ConversationItem::MessagesPause(pause) => {
            count = evict_native_images(&mut pause.content, mode)
        }
        ConversationItem::ToolResult(result) => {
            let before = result.content.len();
            result.content.retain(|part| {
                let ToolExecOutput::Image(image) = part else {
                    return true;
                };
                !mode.try_consume(&image.source, false)
            });
            count = before - result.content.len();
            if count > 0 && result.content.is_empty() {
                result
                    .content
                    .push(ToolExecOutput::text(IMAGE_STRIP_PLACEHOLDER, None));
                mode.remaining = mode
                    .remaining
                    .saturating_add(IMAGE_STRIP_PLACEHOLDER.len() as u64);
            }
        }
        ConversationItem::ResponsesOutput(history) => {
            for inner in &mut history.items {
                if mode.remaining == 0 {
                    break;
                }
                count += evict_item_images(inner, mode);
            }
        }
        ConversationItem::System(_)
        | ConversationItem::BackendToolCall(_)
        | ConversationItem::Compaction(_)
        | ConversationItem::Reasoning(_) => return 0,
    }
    count
}

#[derive(Clone, Copy, PartialEq, Eq)]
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
        let [ToolExecOutput::Text(text)] = res.content.as_slice() else {
            return ToolPruneAction::HardClear;
        };
        return if text.as_str() == HARD_CLEAR_TOOL_PLACEHOLDER {
            ToolPruneAction::Keep
        } else {
            ToolPruneAction::HardClear
        };
    }
    for part in &res.content {
        let ToolExecOutput::Text(text) = part else {
            continue;
        };
        if compute_soft_trim_slices(text.as_str(), p).is_some() {
            return ToolPruneAction::SoftTrim;
        }
    }
    ToolPruneAction::Keep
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
        let ConversationItem::ToolResult(res) = item else {
            continue;
        };
        if classify_tool_prune_action(res, total_human.saturating_sub(seen), p)
            != ToolPruneAction::Keep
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
