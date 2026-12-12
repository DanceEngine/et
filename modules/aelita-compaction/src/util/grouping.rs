//! 原子轮次分组（`TurnGroup`）、零分配工具配对快检与原地修复、头部合法性兜底。

use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::sync::Arc;

use aelita_protocol_serialization::anthropic_types::types::content::ContentBlock as MessagesContentBlock;
use aelita_types::context::{
    ConversationItem, ConversationRole, InputSource, SyntheticReason, ToolResultItem, UserItem,
};
use aelita_types::id::{PromptId, Timestamp, ToolCallId};
use aelita_types::prompt::{Delivery, Prompt};
use smallvec::SmallVec;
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
    let mut seed = SmallVec::<[u8; 128]>::new();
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
            if found {
                return;
            }
            let Some(blocks) = a.messages_content.as_deref() else {
                return;
            };
            for block in blocks {
                let MessagesContentBlock::ToolUse(call) = block else {
                    continue;
                };
                if !call.id.trim().is_empty() {
                    visit(&call.id);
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
                let MessagesContentBlock::ToolUse(call) = b else {
                    continue;
                };
                if !call.id.trim().is_empty() {
                    visit(&call.id);
                }
            }
        }
        ConversationItem::System(_)
        | ConversationItem::User(_)
        | ConversationItem::ToolResult(_)
        | ConversationItem::BackendToolCall(_)
        | ConversationItem::Reasoning(_)
        | ConversationItem::Compaction(_) => {
            // 这些条目不会产生待配对的客户端调用。
        }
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
                | ConversationItem::Reasoning(_) => has_asst,
                ConversationItem::BackendToolCall(_) => false,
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
            ConversationItem::User(_)
            | ConversationItem::System(_)
            | ConversationItem::BackendToolCall(_)
            | ConversationItem::Compaction(_)
            | ConversationItem::Reasoning(_) => continue,
        }
    }
    groups.push(TurnGroup {
        range: start..items.len(),
        has_human_user: has_human,
        has_assistant: has_asst,
    });
    groups
}

/// 常见工具批次使用栈内存，超过容量后仍走同一套配对算法。
#[derive(Default)]
pub(crate) struct ToolPairScanner<'a> {
    pending: SmallVec<[&'a str; STACK_TOOL_PAIR_CAP]>,
    invalid: bool,
}

impl<'a> ToolPairScanner<'a> {
    pub(crate) fn step(&mut self, item: &'a ConversationItem) {
        if self.invalid {
            return;
        }
        let ConversationItem::ToolResult(result) = item else {
            if !self.pending.is_empty() {
                self.invalid = true;
                return;
            }
            for_each_tool_use_id_str(item, &mut |id| {
                if !self.pending.contains(&id) {
                    self.pending.push(id);
                }
            });
            return;
        };
        match self
            .pending
            .iter()
            .position(|&id| id == result.tool_call_id.as_str())
        {
            Some(index) => {
                self.pending.swap_remove(index);
            }
            None => self.invalid = true,
        }
    }

    pub(crate) fn finish(&self) -> bool {
        self.invalid || !self.pending.is_empty()
    }
}

#[must_use]
pub fn needs_tool_pair_repair(items: &[ConversationItem]) -> bool {
    let mut scanner = ToolPairScanner::default();
    for item in items {
        scanner.step(item);
        if scanner.invalid {
            return true;
        }
    }
    scanner.finish()
}

pub fn repair_tool_pairs(items: &mut Vec<ConversationItem>) -> RepairReport {
    if !needs_tool_pair_repair(items) {
        return RepairReport::default();
    }
    let (mut repaired, mut report) = (Vec::with_capacity(items.len()), RepairReport::default());
    {
        let mut iter = items.drain(..).peekable();
        while let Some(item) = iter.next() {
            if item.role() == ConversationRole::Tool {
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
            while iter
                .peek()
                .is_some_and(|item| item.role() == ConversationRole::Tool)
            {
                let Some(ConversationItem::ToolResult(res)) = iter.next() else {
                    break;
                };
                let Some(&slot) = index.get(res.tool_call_id.as_str()) else {
                    report.removed_orphan_results = report.removed_orphan_results.saturating_add(1);
                    continue;
                };
                let Some(position) = slots.get_mut(slot) else {
                    continue;
                };
                match *position {
                    Some(pos) => {
                        let Some(existing) = matched.get_mut(pos) else {
                            continue;
                        };
                        *existing = res;
                        report.deduplicated_results = report.deduplicated_results.saturating_add(1);
                    }
                    None => {
                        *position = Some(matched.len());
                        matched.push(res);
                    }
                }
            }
            drop(index);
            repaired.extend(matched.into_iter().map(ConversationItem::ToolResult));
            for (slot, id) in expected.into_iter().enumerate() {
                if slots.get(slot) == Some(&None) {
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
        .position(|item| item.role() != ConversationRole::System)?;
    [ConversationRole::Assistant, ConversationRole::Tool]
        .contains(&items.get(idx)?.role())
        .then_some(idx)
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
