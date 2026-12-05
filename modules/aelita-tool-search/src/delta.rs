//! 延迟工具目录 FNV-1a Delta 生成器与 4 KiB 公平轮询预算渲染器。

use std::borrow::Cow;
use std::fmt::Write as _;
use std::sync::Arc;

use aelita_tools::{NamespaceFingerprint, ToolRegistry};
use aelita_types::context::{InputSource, SyntheticReason, UserItem};
use aelita_types::id::{PromptId, Timestamp};
use aelita_types::prompt::{Delivery, Prompt};
use ahash::AHashMap;

use crate::query::{TOOL_SEARCH_NAME, USE_TOOL_NAME};

pub const MAX_CATALOG_RENDER_BYTES: usize = 4_096;
pub const MAX_NAMESPACE_DESC_CHARS: usize = 250;
const OMIT_LINE_RESERVE: usize = 48;
const DESC_OVERHEAD_BYTES: usize = 5;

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
    let mut active: Vec<(&Arc<str>, u32)> = registry
        .namespace_fingerprints
        .iter()
        .filter(|&(ns, &fp)| force_full || announced.get(ns).copied() != Some(fp))
        .map(|(ns, &fp)| (ns, fp.tool_count))
        .collect();
    let mut removed: Vec<Arc<str>> = if force_full {
        Vec::new()
    } else {
        announced
            .keys()
            .filter(|ns| !registry.namespace_fingerprints.contains_key(*ns))
            .map(Arc::clone)
            .collect()
    };
    if active.is_empty() && removed.is_empty() {
        return None;
    }

    announced.clear();
    for (ns, &fp) in &registry.namespace_fingerprints {
        let _prev = announced.insert(Arc::clone(ns), fp);
    }
    active.sort_unstable_by(|a, b| a.0.as_ref().cmp(b.0.as_ref()));
    removed.sort_unstable_by(|a, b| a.as_ref().cmp(b.as_ref()));

    let rendered = render_budgeted_delta(
        registry,
        &active,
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
    active: &[(&Arc<str>, u32)],
    removed: &[Arc<str>],
    use_hint: bool,
    is_full: bool,
) -> String {
    let entries: Vec<(Cow<'_, str>, u32, Option<Cow<'_, str>>)> = active
        .iter()
        .map(|&(ns, count)| {
            let desc = registry
                .namespace_descriptions
                .get(ns)
                .map(|d| sanitize_reminder_text(d))
                .filter(|d| !d.is_empty());
            (sanitize_reminder_text(ns), count, desc)
        })
        .collect();
    let clean_removed: Vec<Cow<'_, str>> = removed
        .iter()
        .map(|ns| sanitize_reminder_text(ns))
        .collect();

    let header = match (is_full, use_hint) {
        (false, _) => format!(
            "<system-reminder>\nDeferred tool namespace changes (schemas inspectable via `{TOOL_SEARCH_NAME}`):\n"
        ),
        (true, true) => format!(
            "<system-reminder>\nAvailable deferred tool namespaces (schemas inspectable via `{TOOL_SEARCH_NAME}`, invocable via `{USE_TOOL_NAME}`):\n"
        ),
        (true, false) => format!(
            "<system-reminder>\nAvailable deferred tool namespaces (schemas inspectable via `{TOOL_SEARCH_NAME}`):\n"
        ),
    };
    let (footer, framing) = (
        "</system-reminder>",
        header.len() + "</system-reminder>".len(),
    );
    let active_len =
        |ns: &str, c: u32| ns.len() + if c == 0 { 1 } else { c.ilog10() as usize + 1 } + 12;
    let total_base = framing
        + entries
            .iter()
            .map(|(ns, c, _)| active_len(ns, *c))
            .sum::<usize>()
        + clean_removed.iter().map(|ns| ns.len() + 12).sum::<usize>();

    let (emit_a, emit_r, omitted, budgets) = if total_base <= MAX_CATALOG_RENDER_BYTES {
        (
            entries.len(),
            clean_removed.len(),
            0,
            allocate_desc_budgets(&entries, MAX_CATALOG_RENDER_BYTES - total_base),
        )
    } else {
        let (cap, mut used, mut ea, mut er) = (
            MAX_CATALOG_RENDER_BYTES.saturating_sub(OMIT_LINE_RESERVE),
            framing,
            0,
            0,
        );
        for (ns, c, _) in &entries {
            let l = active_len(ns, *c);
            if used + l > cap {
                break;
            }
            used += l;
            ea += 1;
        }
        for ns in &clean_removed {
            let l = ns.len() + 12;
            if used + l > cap {
                break;
            }
            used += l;
            er += 1;
        }
        (
            ea,
            er,
            (entries.len() - ea) + (clean_removed.len() - er),
            Vec::new(),
        )
    };

    let mut out = String::with_capacity(MAX_CATALOG_RENDER_BYTES.min(total_base));
    out.push_str(&header);
    for (idx, (ns, count, desc_opt)) in entries.iter().take(emit_a).enumerate() {
        let _w = write!(out, "- {ns} ({count} tools)");
        if let Some(&budget) = budgets.get(idx)
            && budget > 0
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
    for ns in clean_removed.iter().take(emit_r) {
        let _w = writeln!(out, "- removed: {ns}");
    }
    if omitted > 0 {
        let _w = writeln!(out, "- ... and {omitted} more omitted");
    }
    out.push_str(footer);
    out
}
type DeltaEntry<'a> = (Cow<'a, str>, u32, Option<Cow<'a, str>>);
fn allocate_desc_budgets(entries: &[DeltaEntry<'_>], mut left: usize) -> Vec<usize> {
    let mut budgets = vec![0usize; entries.len()];
    if left <= DESC_OVERHEAD_BYTES || entries.is_empty() {
        return budgets;
    }
    let caps: Vec<usize> = entries
        .iter()
        .map(|(_, _, d)| {
            d.as_deref().map_or(0, |s| {
                s.char_indices()
                    .nth(MAX_NAMESPACE_DESC_CHARS)
                    .map_or(s.len(), |(i, _)| i)
            })
        })
        .collect();
    let mut progressed = true;
    while left > 0 && progressed {
        progressed = false;
        for (slot, &cap) in budgets.iter_mut().zip(&caps) {
            let overhead = if *slot == 0 { DESC_OVERHEAD_BYTES } else { 0 };
            if *slot >= cap || left <= overhead {
                continue;
            }
            let step = (cap - *slot).min(16).min(left - overhead);
            *slot += step;
            left -= overhead + step;
            progressed = true;
        }
    }
    budgets
}
fn starts_with_reminder_tag(bytes: &[u8]) -> bool {
    let rest = match bytes {
        [b'<', b'/', tail @ ..] | [b'<', tail @ ..] => tail,
        _ => return false,
    };
    rest.get(..15)
        .is_some_and(|p| p.eq_ignore_ascii_case(b"system-reminder"))
}
fn sanitize_reminder_text(raw: &str) -> Cow<'_, str> {
    let trimmed = raw.trim();
    let bytes = trimmed.as_bytes();
    let dirty = trimmed.chars().any(char::is_control)
        || bytes
            .iter()
            .enumerate()
            .any(|(i, &b)| b == b'<' && bytes.get(i..).is_some_and(starts_with_reminder_tag));
    if !dirty {
        return Cow::Borrowed(trimmed);
    }
    let (mut out, mut last_ws) = (String::with_capacity(trimmed.len()), false);
    for (idx, ch) in trimmed.char_indices() {
        if ch.is_control() {
            if !last_ws && !out.is_empty() {
                out.push(' ');
                last_ws = true;
            }
        } else if ch == '<' && bytes.get(idx..).is_some_and(starts_with_reminder_tag) {
            out.push('[');
            last_ws = false;
        } else {
            out.push(ch);
            last_ws = ch == ' ';
        }
    }
    out.truncate(out.trim_end().len());
    Cow::Owned(out)
}
