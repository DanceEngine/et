//! 发包前零拷贝只读投影防护：视觉降级、内联图片迟滞字节驱逐与请求副本工具软裁剪。

use std::borrow::Cow;
use std::sync::Arc;

use aelita_types::anthropic::MessagesContentBlock;
use aelita_types::basic_types::{ContentBlock, ImageSource, ToolExecOutput};
use aelita_types::context::{
    Context, ConversationItem, IMAGE_STRIP_PLACEHOLDER, ReasoningItem, ToolResultItem,
};
use aelita_types::prompt::PromptContent;

use crate::types::{CompactionState, ModelWindowSpec, ProjectedContext};
use crate::util::grouping::{needs_tool_pair_repair, repair_tool_pairs};
use crate::util::token::{
    backend_tool_call_summary_bytes, estimate_active_tokens, responses_reasoning_plain_bytes,
    tool_use_wire_arg_bytes,
};
use crate::v1::config::{ImageBudgetPolicy, PruningPolicy};

/// 默认距离请求字节上限提前触发图片驱逐的余量（3 MiB）。
pub const DEFAULT_IMAGE_TRIGGER_HEADROOM_BYTES: u64 = 3 * 1024 * 1024;

/// 迟滞图片字节预算允许的最小上限（12 MiB，确保 `cap / 2 < cap - 3 MiB`）。
pub const MIN_IMAGE_BUDGET_CAP_BYTES: u64 = 4 * DEFAULT_IMAGE_TRIGGER_HEADROOM_BYTES;

/// 超龄工具结果硬清理占位文本。
pub const HARD_CLEAR_TOOL_PLACEHOLDER: &str = "[Tool result omitted — too old]";

/// 软裁剪头尾拼接分隔符。
pub const SOFT_TRIM_SEPARATOR: &str = "\n\n[…trimmed…]\n\n";

/// 零堆分配估算单条 `ConversationItem` 的出站线载荷近似字节数（含内联 Base64 媒体数据）。
#[must_use]
pub fn estimate_item_wire_bytes(item: &ConversationItem) -> u64 {
    match item {
        ConversationItem::System(sys) => sys.as_str().len() as u64,
        ConversationItem::User(user) => user.prompt.content.iter().fold(0_u64, |acc, part| {
            let bytes = match part {
                PromptContent::Text(t) => t.as_str().len() as u64,
                PromptContent::Image(img) => image_source_wire_bytes(&img.source),
                PromptContent::Audio(audio) => audio.data.len() as u64,
                PromptContent::Video(video) => video.url.as_str().len() as u64,
                PromptContent::File(file) => file
                    .file_data
                    .as_deref()
                    .map_or(0, |d| d.len() as u64)
                    .saturating_add(file.filename.as_deref().map_or(0, |n| n.len() as u64)),
            };
            acc.saturating_add(bytes)
        }),
        ConversationItem::Assistant(assistant) => {
            assistant.content.iter().fold(0_u64, |acc, block| {
                let bytes = match block {
                    ContentBlock::Text(t) => t.as_str().len() as u64,
                    ContentBlock::Image(img) => image_source_wire_bytes(&img.source),
                    ContentBlock::Audio(a) => a.data.len() as u64,
                    ContentBlock::Video(v) => v.url.as_str().len() as u64,
                    ContentBlock::File(f) => f.file_data.as_deref().map_or(0, |d| d.len() as u64),
                    ContentBlock::Thinking(t) => t.as_str().len() as u64,
                    ContentBlock::RedactedThinking(r) => r.data.len() as u64,
                    ContentBlock::ToolUse(tu) => {
                        (tu.name.as_str().len() as u64).saturating_add(tool_use_wire_arg_bytes(tu))
                    }
                    ContentBlock::ToolResult(tr) => tr.content.iter().fold(0_u64, |a, p| {
                        a.saturating_add(tool_exec_output_wire_bytes(p))
                    }),
                    ContentBlock::Refusal(r) => r.as_str().len() as u64,
                    ContentBlock::Compaction(_) => 0,
                };
                acc.saturating_add(bytes)
            })
        }
        ConversationItem::ToolResult(result) => result.content.iter().fold(0_u64, |acc, p| {
            acc.saturating_add(tool_exec_output_wire_bytes(p))
        }),
        ConversationItem::BackendToolCall(call) => backend_tool_call_summary_bytes(call),
        ConversationItem::Reasoning(reasoning) => match reasoning {
            ReasoningItem::Responses(r) => responses_reasoning_plain_bytes(r),
            ReasoningItem::Anthropic(t) => t.thinking.len() as u64,
            ReasoningItem::AnthropicRedacted(_) => 0,
            ReasoningItem::Text { text } => text.len() as u64,
        },
        ConversationItem::ResponsesOutput(history) => estimate_items_wire_bytes(&history.items),
        ConversationItem::MessagesPause(pause) => pause.content.iter().fold(0_u64, |acc, block| {
            let b = match block {
                MessagesContentBlock::Text(t) => t.text.len() as u64,
                MessagesContentBlock::Thinking(t) => t.thinking.len() as u64,
                _ => 0,
            };
            acc.saturating_add(b)
        }),
        ConversationItem::Compaction(comp) => comp.text_summary().map_or(0, |s| s.len() as u64),
    }
}

/// 零堆分配估算上下文条目切片的总出站近似字节数。
#[must_use]
pub fn estimate_items_wire_bytes(items: &[ConversationItem]) -> u64 {
    items.iter().fold(0_u64, |acc, item| {
        acc.saturating_add(estimate_item_wire_bytes(item))
    })
}

/// 判断条目切片中是否包含任意图片内容。
#[must_use]
pub fn contains_any_image(items: &[ConversationItem]) -> bool {
    items.iter().any(item_contains_image)
}

/// 单遍原地剥离不支持视觉的模型切片中的全部图片（无多余扫描与 URL Vec 分配），返回替换计数。
pub fn strip_vision_images(items: &mut [ConversationItem]) -> usize {
    let mut count = 0_usize;
    for item in items.iter_mut() {
        count = count.saturating_add(strip_item_images_in_place(item));
    }
    count
}

/// 迟滞内联图片字节驱逐：仅当总字节 `>= cap - headroom` 时，从最旧条目开始逐一驱逐内联图片直至 `<= cap / 2`。
///
/// 未达触发线时零修改，保护前缀 KV Cache。
pub fn evict_images_with_hysteresis(
    items: &mut [ConversationItem],
    cap_bytes: u64,
    headroom_bytes: u64,
) -> usize {
    let initial_bytes = estimate_items_wire_bytes(items);
    evict_images_with_hysteresis_with_total(items, cap_bytes, headroom_bytes, initial_bytes)
}

fn evict_images_with_hysteresis_with_total(
    items: &mut [ConversationItem],
    cap_bytes: u64,
    headroom_bytes: u64,
    mut total_bytes: u64,
) -> usize {
    let effective_cap = cap_bytes.max(MIN_IMAGE_BUDGET_CAP_BYTES);
    let trigger = effective_cap.saturating_sub(headroom_bytes);
    let reclaim_target = effective_cap / 2;

    if total_bytes < trigger {
        return 0;
    }

    let mut evicted = 0_usize;
    for item in items.iter_mut() {
        if total_bytes <= reclaim_target {
            break;
        }
        let freed = evict_images_in_item(
            item,
            total_bytes.saturating_sub(reclaim_target),
            &mut evicted,
        );
        total_bytes = total_bytes.saturating_sub(freed);
    }
    evicted
}

/// 请求副本工具结果两级裁剪（保留最近 `keep_last_turns` 轮，软截断中等轮龄大结果，硬清理超龄结果）。
pub fn prune_old_tool_results(items: &mut [ConversationItem], policy: PruningPolicy) -> usize {
    if !policy.enabled || items.is_empty() {
        return 0;
    }

    let total_human_turns = items
        .iter()
        .filter(|item| item.is_human_user_turn())
        .count();
    if total_human_turns <= policy.keep_last_turns {
        return 0;
    }

    let mut pruned = 0_usize;
    let mut seen_human_turns = 0_usize;

    for item in items.iter_mut() {
        if item.is_human_user_turn() {
            seen_human_turns = seen_human_turns.saturating_add(1);
            continue;
        }
        let ConversationItem::ToolResult(result) = item else {
            continue;
        };

        let turns_ago = total_human_turns.saturating_sub(seen_human_turns);
        if turns_ago < policy.keep_last_turns {
            continue;
        }

        if turns_ago >= policy.hard_clear_age_turns {
            if !is_already_hard_cleared(result) {
                result.content = vec![ToolExecOutput::text(HARD_CLEAR_TOOL_PLACEHOLDER, None)];
                pruned = pruned.saturating_add(1);
            }
        } else if soft_trim_tool_result(result, policy) {
            pruned = pruned.saturating_add(1);
        }
    }

    pruned
}

/// 组合执行发包前只读投影（配对修复 → 视觉降级 → 图片迟滞驱逐 → >50% 窗口副本工具软裁剪）。
///
/// 仅当实际存在至少一项需改写内容时才克隆切片，否则零拷贝返回 `Cow::Borrowed(ctx.conversations())`。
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
    let active_tokens = estimate_active_tokens(raw, &state.tracker, bpt);
    let physical_cw = u64::from(model.context_window.into_inner());
    let estimated_bytes = estimate_items_wire_bytes(raw);

    let cap = image_budget
        .cap_override_bytes
        .unwrap_or_else(|| model.effective_max_request_bytes())
        .max(MIN_IMAGE_BUDGET_CAP_BYTES);
    let image_trigger = cap.saturating_sub(image_budget.trigger_headroom_bytes);

    let need_repair = needs_tool_pair_repair(raw);
    let need_foreign_native_fallback = has_foreign_native_with_portable_summary(raw, model);
    let need_vision_strip = !model.supports_vision && contains_any_image(raw);
    let need_image_evict =
        image_budget.enabled && estimated_bytes >= image_trigger && has_evictable_base64_image(raw);
    let need_prune = pruning.enabled
        && active_tokens.saturating_mul(2) > physical_cw
        && has_prunable_tool_result(raw, pruning);

    if !need_repair
        && !need_foreign_native_fallback
        && !need_vision_strip
        && !need_image_evict
        && !need_prune
    {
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
    if need_foreign_native_fallback {
        strip_foreign_native_with_portable_summary(&mut owned, model);
    }

    let mut stripped_images = 0_usize;
    if need_vision_strip {
        stripped_images = stripped_images.saturating_add(strip_vision_images(&mut owned));
    }
    if need_image_evict {
        let pre_evict_bytes = if need_repair || need_vision_strip || need_foreign_native_fallback {
            estimate_items_wire_bytes(&owned)
        } else {
            estimated_bytes
        };
        stripped_images = stripped_images.saturating_add(evict_images_with_hysteresis_with_total(
            &mut owned,
            cap,
            image_budget.trigger_headroom_bytes,
            pre_evict_bytes,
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

fn has_foreign_native_with_portable_summary(
    items: &[ConversationItem],
    model: &ModelWindowSpec,
) -> bool {
    items.iter().any(|item| match item {
        ConversationItem::Compaction(comp) => {
            comp.summary.is_some()
                && comp.native.as_deref().is_some_and(|n| {
                    !n.origin
                        .matches_endpoint(model.protocol, &model.endpoint_url)
                })
        }
        _ => false,
    })
}

fn strip_foreign_native_with_portable_summary(
    items: &mut [ConversationItem],
    model: &ModelWindowSpec,
) {
    for item in items.iter_mut() {
        if let ConversationItem::Compaction(comp) = item
            && comp.summary.is_some()
            && comp.native.as_deref().is_some_and(|n| {
                !n.origin
                    .matches_endpoint(model.protocol, &model.endpoint_url)
            })
        {
            comp.native = None;
        }
    }
}

fn image_source_wire_bytes(source: &ImageSource) -> u64 {
    match source {
        ImageSource::Base64(b64) => b64.data.len() as u64,
        ImageSource::Url(url) => url.as_str().len() as u64,
        ImageSource::FileId(id) => id.as_str().len() as u64,
    }
}

fn tool_exec_output_wire_bytes(output: &ToolExecOutput) -> u64 {
    match output {
        ToolExecOutput::Text(t) => t.as_str().len() as u64,
        ToolExecOutput::Image(img) => image_source_wire_bytes(&img.source),
        ToolExecOutput::File(f) => f.file_data.as_deref().map_or(0, |d| d.len() as u64),
    }
}

fn item_contains_image(item: &ConversationItem) -> bool {
    match item {
        ConversationItem::User(u) => u.prompt.has_images(),
        ConversationItem::ToolResult(r) => r.has_images(),
        ConversationItem::ResponsesOutput(h) => contains_any_image(&h.items),
        ConversationItem::Assistant(a) => a
            .content
            .iter()
            .any(|b| matches!(b, ContentBlock::Image(_))),
        _ => false,
    }
}

fn has_evictable_base64_image(items: &[ConversationItem]) -> bool {
    let placeholder_bytes = IMAGE_STRIP_PLACEHOLDER.len();
    items.iter().any(|item| match item {
        ConversationItem::User(u) => u.prompt.content.iter().any(|p| {
            matches!(
                p,
                PromptContent::Image(img)
                    if matches!(&img.source, ImageSource::Base64(b) if b.data.len() > placeholder_bytes)
            )
        }),
        ConversationItem::ToolResult(r) => r.content.iter().any(|p| {
            matches!(
                p,
                ToolExecOutput::Image(img)
                    if matches!(&img.source, ImageSource::Base64(b) if b.data.len() > placeholder_bytes)
            )
        }),
        ConversationItem::ResponsesOutput(h) => has_evictable_base64_image(&h.items),
        _ => false,
    })
}

fn has_prunable_tool_result(items: &[ConversationItem], policy: PruningPolicy) -> bool {
    let total_human_turns = items.iter().filter(|i| i.is_human_user_turn()).count();
    if total_human_turns <= policy.keep_last_turns {
        return false;
    }

    let mut seen_human_turns = 0_usize;
    for item in items {
        if item.is_human_user_turn() {
            seen_human_turns = seen_human_turns.saturating_add(1);
            continue;
        }
        let ConversationItem::ToolResult(result) = item else {
            continue;
        };
        let turns_ago = total_human_turns.saturating_sub(seen_human_turns);
        if turns_ago < policy.keep_last_turns {
            continue;
        }
        if turns_ago >= policy.hard_clear_age_turns {
            if !is_already_hard_cleared(result) {
                return true;
            }
        } else if result.content.iter().any(|part| match part {
            ToolExecOutput::Text(t) => will_soft_trim_shrink(t.as_str(), policy),
            _ => false,
        }) {
            return true;
        }
    }
    false
}

fn strip_item_images_in_place(item: &mut ConversationItem) -> usize {
    match item {
        ConversationItem::User(user) => {
            let mut stripped = 0_usize;
            for part in &mut user.prompt.content {
                if matches!(part, PromptContent::Image(_)) {
                    *part = PromptContent::text(Arc::<str>::from(IMAGE_STRIP_PLACEHOLDER));
                    stripped = stripped.saturating_add(1);
                }
            }
            stripped
        }
        ConversationItem::ToolResult(result) => {
            let before = result.content.len();
            result
                .content
                .retain(|part| !matches!(part, ToolExecOutput::Image(_)));
            let stripped = before.saturating_sub(result.content.len());
            if stripped > 0 && result.content.is_empty() {
                result
                    .content
                    .push(ToolExecOutput::text(IMAGE_STRIP_PLACEHOLDER, None));
            }
            stripped
        }
        ConversationItem::Assistant(assistant) => {
            let mut stripped = 0_usize;
            for block in &mut assistant.content {
                if matches!(block, ContentBlock::Image(_)) {
                    *block = ContentBlock::text(IMAGE_STRIP_PLACEHOLDER, None);
                    stripped = stripped.saturating_add(1);
                }
            }
            stripped
        }
        ConversationItem::ResponsesOutput(history) => history
            .items
            .iter_mut()
            .map(strip_item_images_in_place)
            .sum(),
        _ => 0,
    }
}

fn evict_images_in_item(
    item: &mut ConversationItem,
    mut bytes_to_free: u64,
    evicted: &mut usize,
) -> u64 {
    let mut freed = 0_u64;
    let placeholder_bytes = IMAGE_STRIP_PLACEHOLDER.len() as u64;
    match item {
        ConversationItem::User(user) => {
            for part in &mut user.prompt.content {
                if bytes_to_free == 0 {
                    break;
                }
                if let PromptContent::Image(img) = part
                    && let ImageSource::Base64(b64) = &img.source
                {
                    let img_bytes = b64.data.len() as u64;
                    if img_bytes <= placeholder_bytes {
                        continue;
                    }
                    *part = PromptContent::text(Arc::<str>::from(IMAGE_STRIP_PLACEHOLDER));
                    *evicted = evicted.saturating_add(1);
                    let net = img_bytes.saturating_sub(placeholder_bytes);
                    freed = freed.saturating_add(net);
                    bytes_to_free = bytes_to_free.saturating_sub(net);
                }
            }
        }
        ConversationItem::ToolResult(result) => {
            let before = *evicted;
            result.content.retain(|part| {
                if bytes_to_free > 0
                    && let ToolExecOutput::Image(img) = part
                    && let ImageSource::Base64(b64) = &img.source
                    && (b64.data.len() as u64) > placeholder_bytes
                {
                    let img_bytes = b64.data.len() as u64;
                    *evicted = evicted.saturating_add(1);
                    freed = freed.saturating_add(img_bytes);
                    bytes_to_free = bytes_to_free.saturating_sub(img_bytes);
                    return false;
                }
                true
            });
            if *evicted > before && result.content.is_empty() {
                result
                    .content
                    .push(ToolExecOutput::text(IMAGE_STRIP_PLACEHOLDER, None));
                freed = freed.saturating_sub(placeholder_bytes);
            }
        }
        ConversationItem::ResponsesOutput(history) => {
            for inner in &mut history.items {
                if bytes_to_free == 0 {
                    break;
                }
                let sub = evict_images_in_item(inner, bytes_to_free, evicted);
                freed = freed.saturating_add(sub);
                bytes_to_free = bytes_to_free.saturating_sub(sub);
            }
        }
        _ => {}
    }
    freed
}

fn is_already_hard_cleared(result: &ToolResultItem) -> bool {
    matches!(
        result.content.as_slice(),
        [ToolExecOutput::Text(t)] if t.as_str() == HARD_CLEAR_TOOL_PLACEHOLDER
    )
}

/// 零分配计算软裁剪首尾切片（短文本 O(1) 跳过，长文本首尾双端扫描无需遍历中段）。
fn compute_soft_trim_slices(raw: &str, policy: PruningPolicy) -> Option<(&str, &str)> {
    // 每个 UTF-8 字符至少占 1 字节：字节长度未超阈值则字符数必不超阈值。
    if raw.len() <= policy.soft_trim_threshold_chars {
        return None;
    }
    // 最多扫描 threshold + 1 个字符即可判定是否超限。
    raw.chars().nth(policy.soft_trim_threshold_chars)?;
    let head_end = nth_char_byte_offset(raw, policy.soft_trim_head_chars);
    let tail_start = rnth_char_byte_offset(raw, policy.soft_trim_tail_chars).max(head_end);
    let new_len = head_end
        .saturating_add(SOFT_TRIM_SEPARATOR.len())
        .saturating_add(raw.len().saturating_sub(tail_start));
    if new_len >= raw.len() {
        return None;
    }
    Some((raw.get(..head_end)?, raw.get(tail_start..)?))
}

fn will_soft_trim_shrink(raw: &str, policy: PruningPolicy) -> bool {
    compute_soft_trim_slices(raw, policy).is_some()
}

fn soft_trim_tool_result(result: &mut ToolResultItem, policy: PruningPolicy) -> bool {
    let mut changed = false;
    for part in &mut result.content {
        let ToolExecOutput::Text(text) = part else {
            continue;
        };
        let Some((head, tail)) = compute_soft_trim_slices(text.as_str(), policy) else {
            continue;
        };
        let mut trimmed = String::with_capacity(
            head.len()
                .saturating_add(SOFT_TRIM_SEPARATOR.len())
                .saturating_add(tail.len()),
        );
        trimmed.push_str(head);
        trimmed.push_str(SOFT_TRIM_SEPARATOR);
        trimmed.push_str(tail);
        text.text = Arc::from(trimmed);
        changed = true;
    }
    changed
}

fn nth_char_byte_offset(s: &str, char_index: usize) -> usize {
    if char_index == 0 {
        return 0;
    }
    s.char_indices()
        .nth(char_index)
        .map_or(s.len(), |(byte_idx, _)| byte_idx)
}

fn rnth_char_byte_offset(s: &str, tail_chars: usize) -> usize {
    if tail_chars == 0 {
        return s.len();
    }
    s.char_indices()
        .rev()
        .nth(tail_chars.saturating_sub(1))
        .map_or(0, |(byte_idx, _)| byte_idx)
}
