//! 延迟工具目录 FNV-1a Delta 生成器与 4 KiB 公平轮询预算渲染器。

use std::fmt::Write as _;
use std::sync::Arc;

use aelita_tools::{NamespaceFingerprint, ToolRegistry};
use aelita_types::context::{InputSource, SyntheticReason, UserItem};
use aelita_types::id::{PromptId, Timestamp};
use aelita_types::prompt::{Delivery, Prompt};
use ahash::AHashMap;

use crate::query::{TOOL_SEARCH_NAME, USE_TOOL_NAME};

/// 延迟命名空间目录渲染硬预算（4 KiB，对齐 Codex `tools_budget.rs`）。
pub const MAX_CATALOG_RENDER_BYTES: usize = 4_096;
/// 单命名空间描述最大字符数（250 chars）。
pub const MAX_NAMESPACE_DESC_CHARS: usize = 250;

/// 计算延迟工具命名空间 Delta；若无任何变化且非强制重注则返回 `None`（零分配）。
pub fn build_deferred_catalog_delta(
    registry: &ToolRegistry,
    announced: &mut AHashMap<Arc<str>, NamespaceFingerprint>,
    include_use_tool_hint: bool,
    force_full: bool,
) -> Option<UserItem> {
    if registry.namespace_fingerprints.is_empty() && announced.is_empty() {
        return None;
    }

    let mut added: Vec<(&Arc<str>, NamespaceFingerprint)> = Vec::new();
    let mut updated: Vec<(&Arc<str>, NamespaceFingerprint)> = Vec::new();
    let mut removed: Vec<Arc<str>> = Vec::new();

    if force_full {
        for (ns, &fp) in &registry.namespace_fingerprints {
            added.push((ns, fp));
        }
    } else {
        for (ns, &fp) in &registry.namespace_fingerprints {
            match announced.get(ns) {
                None => added.push((ns, fp)),
                Some(&prev) if prev != fp => updated.push((ns, fp)),
                Some(_) => {}
            }
        }
        for prev_ns in announced.keys() {
            if !registry.namespace_fingerprints.contains_key(prev_ns) {
                removed.push(Arc::clone(prev_ns));
            }
        }
    }

    if added.is_empty() && updated.is_empty() && removed.is_empty() {
        return None;
    }

    // 同步更新已宣告指纹快照（确定性排序输出确保前缀一致）。
    announced.clear();
    for (ns, &fp) in &registry.namespace_fingerprints {
        let _prev = announced.insert(Arc::clone(ns), fp);
    }

    added.sort_unstable_by(|a, b| a.0.as_ref().cmp(b.0.as_ref()));
    updated.sort_unstable_by(|a, b| a.0.as_ref().cmp(b.0.as_ref()));
    removed.sort_unstable_by(|a, b| a.as_ref().cmp(b.as_ref()));

    let rendered = render_budgeted_delta(
        registry,
        &added,
        &updated,
        &removed,
        include_use_tool_hint,
        force_full,
    );

    let prompt = Prompt::system_injection_text(
        PromptId::now_v7(),
        Timestamp::new(0),
        Delivery::Steering,
        rendered,
    );
    Some(UserItem::synthetic(
        prompt,
        SyntheticReason::SystemReminder,
        InputSource::Engine,
    ))
}

fn render_budgeted_delta(
    registry: &ToolRegistry,
    added: &[(&Arc<str>, NamespaceFingerprint)],
    updated: &[(&Arc<str>, NamespaceFingerprint)],
    removed: &[Arc<str>],
    include_use_tool_hint: bool,
    is_full: bool,
) -> String {
    // 不可信扩展命名空间与描述进入 <system-reminder> 前先中和控制字符与 Harness 标签（G3）。
    let mut active_entries: Vec<(String, u32, Option<String>)> =
        Vec::with_capacity(added.len() + updated.len());
    for &(ns, fp) in added.iter().chain(updated.iter()) {
        let clean_ns = sanitize_reminder_text(ns.as_ref());
        let clean_desc = registry
            .namespace_descriptions
            .get(ns)
            .map(|d| sanitize_reminder_text(d.as_ref()))
            .filter(|d| !d.is_empty());
        active_entries.push((clean_ns, fp.tool_count, clean_desc));
    }
    let clean_removed: Vec<String> = removed
        .iter()
        .map(|ns| sanitize_reminder_text(ns.as_ref()))
        .collect();

    let header = if is_full {
        if include_use_tool_hint {
            format!(
                "<system-reminder>\nAvailable deferred tool namespaces (schemas inspectable via `{TOOL_SEARCH_NAME}`, invocable via `{USE_TOOL_NAME}`):\n"
            )
        } else {
            format!(
                "<system-reminder>\nAvailable deferred tool namespaces (schemas inspectable via `{TOOL_SEARCH_NAME}`):\n"
            )
        }
    } else {
        format!(
            "<system-reminder>\nDeferred tool namespace changes (schemas inspectable via `{TOOL_SEARCH_NAME}`):\n"
        )
    };
    let footer = "</system-reminder>";

    // 第一遍：先为全部命名空间名称行与移除行预留字节（保证不丢失任何命名空间名）。
    let mut base_bytes = header.len() + footer.len();
    for (ns, count, _) in &active_entries {
        base_bytes += ns.len() + 24 + digits_len(*count);
    }
    for ns in &clean_removed {
        base_bytes += ns.len() + 14;
    }

    // 第二遍：将剩余预算按 round-robin 公平分配给各命名空间描述（每条封顶 MAX_NAMESPACE_DESC_CHARS）。
    let remaining_budget = MAX_CATALOG_RENDER_BYTES.saturating_sub(base_bytes);
    let mut desc_budgets = vec![0usize; active_entries.len()];
    if remaining_budget > 0 && !active_entries.is_empty() {
        let mut left = remaining_budget;
        let max_caps: Vec<usize> = active_entries
            .iter()
            .map(|(_, _, desc)| match desc.as_deref() {
                Some(text) => truncate_chars_end(text, MAX_NAMESPACE_DESC_CHARS),
                None => 0,
            })
            .collect();

        let mut progressed = true;
        while left > 0 && progressed {
            progressed = false;
            for (slot, &cap) in desc_budgets.iter_mut().zip(max_caps.iter()) {
                if left == 0 {
                    break;
                }
                if *slot < cap {
                    let step = (cap - *slot).min(16).min(left);
                    *slot += step;
                    left -= step;
                    progressed = true;
                }
            }
        }
    }

    let mut out = String::with_capacity(MAX_CATALOG_RENDER_BYTES.min(base_bytes + remaining_budget));
    out.push_str(&header);
    for (idx, (ns, count, desc_opt)) in active_entries.iter().enumerate() {
        let _w = write!(out, "- {ns} ({count} tools)");
        let budget = desc_budgets.get(idx).copied().unwrap_or(0);
        if budget > 0
            && let Some(desc) = desc_opt.as_deref()
        {
            let cut = desc.floor_char_boundary(budget.min(desc.len()));
            if let Some(slice) = desc.get(..cut)
                && !slice.is_empty()
            {
                out.push_str(": ");
                out.push_str(slice);
                if cut < desc.len() {
                    out.push('…');
                }
            }
        }
        out.push('\n');
    }
    for ns in &clean_removed {
        let _w = writeln!(out, "- removed: {ns}");
    }
    out.push_str(footer);
    out
}

/// 中和不可信文本中的换行、控制字符与 `<system-reminder>` / `</system-reminder>` 标签，防止边界逃逸（G3）。
fn sanitize_reminder_text(raw: &str) -> String {
    let mut single_line = String::with_capacity(raw.len());
    let mut last_ws = false;
    for ch in raw.chars() {
        if ch.is_control() || ch == '\n' || ch == '\r' || ch == '\t' {
            if !last_ws && !single_line.is_empty() {
                single_line.push(' ');
                last_ws = true;
            }
        } else {
            single_line.push(ch);
            last_ws = ch == ' ';
        }
    }
    let trimmed = single_line.trim();
    neutralize_tag_case_insensitive(trimmed, "system-reminder")
}

fn neutralize_tag_case_insensitive(input: &str, tag: &str) -> String {
    let lower = input.to_ascii_lowercase();
    let open_pat = format!("<{tag}");
    let close_pat = format!("</{tag}");
    if !lower.contains(&open_pat) && !lower.contains(&close_pat) {
        return input.to_owned();
    }
    let mut out = String::with_capacity(input.len());
    let bytes = input.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if let Some(rest_lower) = lower.get(i..)
            && (rest_lower.starts_with(&open_pat) || rest_lower.starts_with(&close_pat))
        {
            out.push('[');
            i += 1;
        } else if let Some(ch) = input.get(i..).and_then(|s| s.chars().next()) {
            out.push(ch);
            i += ch.len_utf8();
        } else {
            break;
        }
    }
    out
}

fn truncate_chars_end(s: &str, max_chars: usize) -> usize {
    match s.char_indices().nth(max_chars) {
        Some((byte_idx, _)) => byte_idx,
        None => s.len(),
    }
}

const fn digits_len(mut n: u32) -> usize {
    if n == 0 {
        return 1;
    }
    let mut len = 0;
    while n > 0 {
        n /= 10;
        len += 1;
    }
    len
}
