//! 原子轮次分组（`TurnGroup`）、零分配工具配对快检与原地修复、头部合法性兜底。

use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::sync::Arc;

use aelita_types::anthropic::MessagesContentBlock;
use aelita_types::context::{
    ConversationItem, ConversationRole, InputSource, SyntheticReason, ToolResultItem, UserItem,
};
use aelita_types::id::{PromptId, Timestamp, ToolCallId};
use aelita_types::prompt::{Delivery, Prompt};
use uuid::Uuid;

pub const SYNTHETIC_TOOL_RESULT_NAMESPACE: Uuid =
    Uuid::from_u128(0x90d3_8d3e_6a5b_4d52_bfe2_2f1e_634b_fac4);
pub const SYNTHETIC_MISSING_TOOL_RESULT: &str = "[tool execution interrupted — no result recorded]";
pub const HEAD_TRUNCATION_PLACEHOLDER: &str = "[earlier conversation omitted for compaction]";
const STACK_TOOL_PAIR_CAP: usize = 8;

#[derive(Debug, PartialEq, Eq)]
pub struct TurnGroup {
    pub range: Range<usize>,
    pub has_human_user: bool,
    pub has_assistant: bool,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RepairReport {
    pub deduplicated_results: usize,
    pub inserted_synthetic_results: usize,
    pub removed_orphan_results: usize,
}
impl RepairReport {
    #[must_use]
    pub const fn total_changes(self) -> usize {
        self.deduplicated_results
            .saturating_add(self.inserted_synthetic_results)
            .saturating_add(self.removed_orphan_results)
    }
}

#[must_use]
pub fn deterministic_synthetic_id(prefix: &str, call_id: &str) -> Uuid {
    let total = prefix.len().saturating_add(1).saturating_add(call_id.len());
    if total <= 128 {
        let mut buf = [0_u8; 128];
        let p = prefix.as_bytes();
        if let Some(h) = buf.get_mut(..p.len()) {
            h.copy_from_slice(p);
        }
        if let Some(c) = buf.get_mut(p.len()) {
            *c = b':';
        }
        if let Some(t) = buf.get_mut(p.len().saturating_add(1)..total) {
            t.copy_from_slice(call_id.as_bytes());
        }
        return Uuid::new_v5(&SYNTHETIC_TOOL_RESULT_NAMESPACE, buf.split_at(total).0);
    }
    let mut seed = Vec::with_capacity(total);
    seed.extend_from_slice(prefix.as_bytes());
    seed.push(b':');
    seed.extend_from_slice(call_id.as_bytes());
    Uuid::new_v5(&SYNTHETIC_TOOL_RESULT_NAMESPACE, &seed)
}

pub(crate) fn for_each_tool_use_id_str<'a>(
    item: &'a ConversationItem,
    visit: &mut impl FnMut(&'a str),
) {
    match item {
        ConversationItem::Assistant(a) => {
            let mut found = false;
            for tu in a.tool_uses() {
                found = true;
                visit(tu.id.as_str());
            }
            if !found && let Some(blocks) = a.messages_content.as_ref() {
                for b in blocks.iter() {
                    if let MessagesContentBlock::ToolUse(tu) = b
                        && !tu.id.trim().is_empty()
                    {
                        visit(tu.id.as_str());
                    }
                }
            }
        }
        ConversationItem::ResponsesOutput(h) => {
            for inner in &h.items {
                for_each_tool_use_id_str(inner, visit);
            }
        }
        ConversationItem::MessagesPause(p) => {
            for b in p.content.iter() {
                if let MessagesContentBlock::ToolUse(tu) = b
                    && !tu.id.trim().is_empty()
                {
                    visit(tu.id.as_str());
                }
            }
        }
        _ => {}
    }
}

#[must_use]
pub fn collect_tool_use_ids(item: &ConversationItem) -> Vec<ToolCallId> {
    let (mut ids, mut seen) = (Vec::new(), HashSet::new());
    for_each_tool_use_id_str(item, &mut |raw| {
        if seen.insert(raw) {
            match ToolCallId::try_new(Arc::<str>::from(raw)) {
                Ok(id) => ids.push(id),
                Err(err) => {
                    tracing::warn!(raw_id = raw, error = %err, "ignoring invalid tool_use id while pairing")
                }
            }
        }
    });
    ids
}

#[must_use]
pub fn group_conversations(items: &[ConversationItem]) -> Vec<TurnGroup> {
    if items.is_empty() {
        return Vec::new();
    }
    let (mut groups, mut start, mut has_human, mut has_asst) = (Vec::new(), 0_usize, false, false);
    let mut pending: HashSet<&str> = HashSet::new();
    for (idx, item) in items.iter().enumerate() {
        let split = idx != start
            && pending.is_empty()
            && match item {
                ConversationItem::Compaction(_) => true,
                ConversationItem::User(u) => u.synthetic_reason.starts_prompt_turn(),
                ConversationItem::Assistant(_)
                | ConversationItem::ResponsesOutput(_)
                | ConversationItem::MessagesPause(_)
                | ConversationItem::Reasoning(_)
                | ConversationItem::BackendToolCall(_) => has_asst,
                ConversationItem::System(_) | ConversationItem::ToolResult(_) => false,
            };
        if split {
            groups.push(TurnGroup {
                range: start..idx,
                has_human_user: has_human,
                has_assistant: has_asst,
            });
            start = idx;
            has_human = false;
            has_asst = false;
        }
        match item {
            ConversationItem::User(u) if u.synthetic_reason.is_human() => has_human = true,
            ConversationItem::Assistant(_)
            | ConversationItem::ResponsesOutput(_)
            | ConversationItem::MessagesPause(_) => {
                has_asst = true;
                for_each_tool_use_id_str(item, &mut |id| {
                    pending.insert(id);
                });
            }
            ConversationItem::ToolResult(r) => {
                pending.remove(r.tool_call_id.as_str());
            }
            _ => {}
        }
    }
    groups.push(TurnGroup {
        range: start..items.len(),
        has_human_user: has_human,
        has_assistant: has_asst,
    });
    groups
}

#[inline]
fn is_tool_caller(item: &ConversationItem) -> bool {
    matches!(
        item,
        ConversationItem::Assistant(_)
            | ConversationItem::ResponsesOutput(_)
            | ConversationItem::MessagesPause(_)
    )
}

/// 零堆分配单遍流式工具配对检查器（`<= 8` 并行调用走栈数组，超限无缝回退 `HashSet`）。
#[derive(Default)]
pub(crate) struct ToolPairScanner<'a> {
    stack: [&'a str; STACK_TOOL_PAIR_CAP],
    len: usize,
    seen_mask: u8,
    seen_count: usize,
    pub(crate) overflow: bool,
    pub(crate) needs_repair: bool,
}

impl<'a> ToolPairScanner<'a> {
    #[inline]
    pub(crate) fn step(&mut self, item: &'a ConversationItem) {
        if self.needs_repair || self.overflow {
            return;
        }
        if let ConversationItem::ToolResult(r) = item {
            let Some(pos) = self
                .stack
                .split_at(self.len)
                .0
                .iter()
                .position(|&e| e == r.tool_call_id.as_str())
            else {
                self.needs_repair = true;
                return;
            };
            let bit = 1_u8 << pos;
            if (self.seen_mask & bit) != 0 {
                self.needs_repair = true;
                return;
            }
            self.seen_mask |= bit;
            self.seen_count = self.seen_count.saturating_add(1);
            return;
        }
        if self.seen_count != self.len {
            self.needs_repair = true;
            return;
        }
        self.len = 0;
        self.seen_mask = 0;
        self.seen_count = 0;
        if is_tool_caller(item) {
            for_each_tool_use_id_str(item, &mut |id| {
                if self.overflow || self.stack.split_at(self.len).0.contains(&id) {
                    return;
                }
                if let Some(slot) = self.stack.get_mut(self.len) {
                    *slot = id;
                    self.len = self.len.saturating_add(1);
                } else {
                    self.overflow = true;
                }
            });
        }
    }

    #[inline]
    pub(crate) fn finish(&self, full_items: &[ConversationItem]) -> bool {
        if self.needs_repair {
            true
        } else if self.overflow {
            needs_tool_pair_repair_slow(full_items)
        } else {
            self.seen_count != self.len
        }
    }
}

fn needs_tool_pair_repair_slow(items: &[ConversationItem]) -> bool {
    let (mut expected, mut seen) = (HashSet::new(), HashSet::new());
    for item in items {
        if let ConversationItem::ToolResult(r) = item {
            let id = r.tool_call_id.as_str();
            if !expected.contains(id) || !seen.insert(id) {
                return true;
            }
            continue;
        }
        if seen.len() != expected.len() {
            return true;
        }
        expected.clear();
        seen.clear();
        if is_tool_caller(item) {
            for_each_tool_use_id_str(item, &mut |id| {
                expected.insert(id);
            });
        }
    }
    seen.len() != expected.len()
}

#[must_use]
pub fn needs_tool_pair_repair(items: &[ConversationItem]) -> bool {
    let mut s = ToolPairScanner::default();
    for item in items {
        s.step(item);
        if s.needs_repair {
            return true;
        }
        if s.overflow {
            return needs_tool_pair_repair_slow(items);
        }
    }
    s.finish(items)
}

pub fn repair_tool_pairs(items: &mut Vec<ConversationItem>) -> RepairReport {
    if !needs_tool_pair_repair(items) {
        return RepairReport::default();
    }
    let (mut repaired, mut report) = (Vec::with_capacity(items.len()), RepairReport::default());
    {
        let mut iter = items.drain(..).peekable();
        while let Some(item) = iter.next() {
            if matches!(item, ConversationItem::ToolResult(_)) {
                report.removed_orphan_results = report.removed_orphan_results.saturating_add(1);
                continue;
            }
            let expected = collect_tool_use_ids(&item);
            repaired.push(item);
            if expected.is_empty() {
                continue;
            }
            let index: HashMap<&str, usize> = expected
                .iter()
                .enumerate()
                .map(|(i, id)| (id.as_str(), i))
                .collect();
            let (mut matched, mut slots) = (
                Vec::with_capacity(expected.len()),
                vec![None; expected.len()],
            );
            while matches!(iter.peek(), Some(ConversationItem::ToolResult(_))) {
                let Some(ConversationItem::ToolResult(res)) = iter.next() else {
                    break;
                };
                let Some(&slot) = index.get(res.tool_call_id.as_str()) else {
                    report.removed_orphan_results = report.removed_orphan_results.saturating_add(1);
                    continue;
                };
                if let Some(pos_slot) = slots.get_mut(slot) {
                    if let Some(pos) = *pos_slot {
                        if let Some(existing) = matched.get_mut(pos) {
                            *existing = res;
                        }
                        report.deduplicated_results = report.deduplicated_results.saturating_add(1);
                    } else {
                        *pos_slot = Some(matched.len());
                        matched.push(res);
                    }
                }
            }
            drop(index);
            repaired.extend(matched.into_iter().map(ConversationItem::ToolResult));
            for (slot, id) in expected.into_iter().enumerate() {
                if matches!(slots.get(slot), Some(None)) {
                    repaired.push(ConversationItem::ToolResult(ToolResultItem::error_text(
                        id,
                        SYNTHETIC_MISSING_TOOL_RESULT,
                    )));
                    report.inserted_synthetic_results =
                        report.inserted_synthetic_results.saturating_add(1);
                }
            }
        }
    }
    *items = repaired;
    report
}

fn find_invalid_head_idx(items: &[ConversationItem]) -> Option<usize> {
    let idx = items
        .iter()
        .position(|i| !matches!(i, ConversationItem::System(_)))?;
    matches!(
        items.get(idx)?.role(),
        ConversationRole::Assistant | ConversationRole::Tool
    )
    .then_some(idx)
}

#[must_use]
pub(crate) fn needs_valid_head_insert(items: &[ConversationItem]) -> bool {
    find_invalid_head_idx(items).is_some()
}

#[must_use]
pub(crate) fn synthetic_compaction_user(
    key_prefix: &str,
    key_id: &str,
    text: impl Into<Arc<str>>,
    reason: SyntheticReason,
    now: Timestamp,
) -> ConversationItem {
    let prompt_id = PromptId::new(deterministic_synthetic_id(key_prefix, key_id));
    ConversationItem::User(UserItem::synthetic(
        Prompt::system_injection_text(prompt_id, now, Delivery::Steering, text),
        reason,
        InputSource::Compaction,
    ))
}

pub fn ensure_valid_head(items: &mut Vec<ConversationItem>, now: Timestamp) -> bool {
    let Some(idx) = find_invalid_head_idx(items) else {
        return false;
    };
    items.insert(
        idx,
        synthetic_compaction_user(
            "head_placeholder",
            "0",
            HEAD_TRUNCATION_PLACEHOLDER,
            SyntheticReason::CompactionMeta,
            now,
        ),
    );
    true
}
