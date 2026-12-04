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

/// 确定性合成工具输出 ID 所使用的固定 UUIDv5 命名空间。
pub const SYNTHETIC_TOOL_RESULT_NAMESPACE: Uuid =
    Uuid::from_u128(0x90d3_8d3e_6a5b_4d52_bfe2_2f1e_634b_fac4);

/// 缺失工具结果的合成占位文本。
pub const SYNTHETIC_MISSING_TOOL_RESULT: &str = "[tool execution interrupted — no result recorded]";

/// 头部截断后首条非系统消息落到助手/工具角色时前置的合法 user 占位文案。
pub const HEAD_TRUNCATION_PLACEHOLDER: &str = "[earlier conversation omitted for compaction]";

/// 栈上零分配工具配对快检容量上限（单轮并行工具调用 `<= 8` 全程零堆分配）。
const STACK_TOOL_PAIR_CAP: usize = 8;

/// 不可切分的上下文原子切片单元（保证 `ToolUse` ↔ `ToolResult` 与同轮推理永不被撕裂）。
#[derive(Debug, PartialEq, Eq)]
pub struct TurnGroup {
    pub range: Range<usize>,
    pub has_human_user: bool,
    pub has_assistant: bool,
}

/// 配对修复统计结果。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RepairReport {
    pub deduplicated_results: usize,
    pub inserted_synthetic_results: usize,
    pub removed_orphan_results: usize,
}

impl RepairReport {
    /// 累计修改总条目数。
    #[must_use]
    pub const fn total_changes(self) -> usize {
        self.deduplicated_results
            .saturating_add(self.inserted_synthetic_results)
            .saturating_add(self.removed_orphan_results)
    }
}

/// 生成跨重试/恢复字节级稳定的确定性 UUIDv5 标识（短键走 128 字节栈缓冲，零堆分配）。
#[must_use]
pub fn deterministic_synthetic_id(prefix: &str, call_id: &str) -> Uuid {
    let total_len = prefix.len().saturating_add(1).saturating_add(call_id.len());
    if total_len <= 128 {
        let mut stack_buf = [0_u8; 128];
        let p_bytes = prefix.as_bytes();
        let c_bytes = call_id.as_bytes();
        if let Some(head) = stack_buf.get_mut(..p_bytes.len()) {
            head.copy_from_slice(p_bytes);
        }
        if let Some(colon) = stack_buf.get_mut(p_bytes.len()) {
            *colon = b':';
        }
        if let Some(tail) = stack_buf.get_mut(p_bytes.len().saturating_add(1)..total_len) {
            tail.copy_from_slice(c_bytes);
        }
        return Uuid::new_v5(
            &SYNTHETIC_TOOL_RESULT_NAMESPACE,
            stack_buf.split_at(total_len).0,
        );
    }

    let mut seed = Vec::with_capacity(total_len);
    seed.extend_from_slice(prefix.as_bytes());
    seed.push(b':');
    seed.extend_from_slice(call_id.as_bytes());
    Uuid::new_v5(&SYNTHETIC_TOOL_RESULT_NAMESPACE, &seed)
}

/// 零分配借用遍历单个条目中发起的全部本地工具调用 ID 字符串。
pub(crate) fn for_each_tool_use_id_str<'a>(
    item: &'a ConversationItem,
    visit: &mut impl FnMut(&'a str),
) {
    match item {
        ConversationItem::Assistant(assistant) => {
            let mut found_in_content = false;
            for tool_use in assistant.tool_uses() {
                found_in_content = true;
                visit(tool_use.id.as_str());
            }
            if !found_in_content && let Some(blocks) = assistant.messages_content.as_ref() {
                for block in blocks.iter() {
                    if let MessagesContentBlock::ToolUse(tu) = block
                        && !tu.id.trim().is_empty()
                    {
                        visit(tu.id.as_str());
                    }
                }
            }
        }
        ConversationItem::ResponsesOutput(history) => {
            for inner in &history.items {
                for_each_tool_use_id_str(inner, visit);
            }
        }
        ConversationItem::MessagesPause(pause) => {
            for block in pause.content.iter() {
                if let MessagesContentBlock::ToolUse(tu) = block
                    && !tu.id.trim().is_empty()
                {
                    visit(tu.id.as_str());
                }
            }
        }
        ConversationItem::System(_)
        | ConversationItem::User(_)
        | ConversationItem::ToolResult(_)
        | ConversationItem::BackendToolCall(_)
        | ConversationItem::Reasoning(_)
        | ConversationItem::Compaction(_) => {}
    }
}

/// 提取单个条目中发起的全部本地工具调用 ID（去重并保持原始发射顺序）。
#[must_use]
pub fn collect_tool_use_ids(item: &ConversationItem) -> Vec<ToolCallId> {
    let mut ids = Vec::new();
    let mut seen: HashSet<&str> = HashSet::new();
    collect_tool_use_ids_into(item, &mut ids, &mut seen);
    ids
}

fn collect_tool_use_ids_into<'a>(
    item: &'a ConversationItem,
    out: &mut Vec<ToolCallId>,
    seen: &mut HashSet<&'a str>,
) {
    match item {
        ConversationItem::Assistant(assistant) => {
            let before = out.len();
            for tool_use in assistant.tool_uses() {
                if seen.insert(tool_use.id.as_str()) {
                    out.push(tool_use.id.clone());
                }
            }
            if out.len() == before
                && let Some(blocks) = assistant.messages_content.as_ref()
            {
                for block in blocks.iter() {
                    if let MessagesContentBlock::ToolUse(tu) = block
                        && seen.insert(tu.id.as_str())
                    {
                        match ToolCallId::try_new(Arc::<str>::from(tu.id.as_str())) {
                            Ok(id) => out.push(id),
                            Err(err) => {
                                tracing::warn!(
                                    raw_id = %tu.id,
                                    error = %err,
                                    "ignoring invalid anthropic tool_use id while pairing"
                                );
                            }
                        }
                    }
                }
            }
        }
        ConversationItem::ResponsesOutput(history) => {
            for inner in &history.items {
                collect_tool_use_ids_into(inner, out, seen);
            }
        }
        ConversationItem::MessagesPause(pause) => {
            for block in pause.content.iter() {
                if let MessagesContentBlock::ToolUse(tu) = block
                    && seen.insert(tu.id.as_str())
                {
                    match ToolCallId::try_new(Arc::<str>::from(tu.id.as_str())) {
                        Ok(id) => out.push(id),
                        Err(err) => {
                            tracing::warn!(
                                raw_id = %tu.id,
                                error = %err,
                                "ignoring invalid messages_pause tool_use id while pairing"
                            );
                        }
                    }
                }
            }
        }
        ConversationItem::System(_)
        | ConversationItem::User(_)
        | ConversationItem::ToolResult(_)
        | ConversationItem::BackendToolCall(_)
        | ConversationItem::Reasoning(_)
        | ConversationItem::Compaction(_) => {}
    }
}

/// 将扁平上下文序列切分为不可破坏工具配对与同轮推理的原子 [`TurnGroup`] 列表（借用 `&str` 追踪未闭合调用，零 `ToolCallId` 克隆）。
#[must_use]
pub fn group_conversations(items: &[ConversationItem]) -> Vec<TurnGroup> {
    if items.is_empty() {
        return Vec::new();
    }

    let mut groups = Vec::new();
    let mut group_start = 0_usize;
    let mut has_human_user = false;
    let mut has_assistant = false;
    let mut pending_calls: HashSet<&str> = HashSet::new();

    for (idx, item) in items.iter().enumerate() {
        let should_split = if idx == group_start {
            false
        } else {
            match item {
                ConversationItem::System(_) => false,
                ConversationItem::Compaction(_) => pending_calls.is_empty(),
                ConversationItem::User(user) => {
                    pending_calls.is_empty() && user.synthetic_reason.starts_prompt_turn()
                }
                ConversationItem::Assistant(_)
                | ConversationItem::ResponsesOutput(_)
                | ConversationItem::MessagesPause(_)
                | ConversationItem::Reasoning(_)
                | ConversationItem::BackendToolCall(_) => has_assistant && pending_calls.is_empty(),
                ConversationItem::ToolResult(_) => false,
            }
        };

        if should_split {
            groups.push(TurnGroup {
                range: group_start..idx,
                has_human_user,
                has_assistant,
            });
            group_start = idx;
            has_human_user = false;
            has_assistant = false;
        }

        match item {
            ConversationItem::User(user) => {
                if user.synthetic_reason.is_human() {
                    has_human_user = true;
                }
            }
            ConversationItem::Assistant(_)
            | ConversationItem::ResponsesOutput(_)
            | ConversationItem::MessagesPause(_) => {
                has_assistant = true;
                for_each_tool_use_id_str(item, &mut |id| {
                    pending_calls.insert(id);
                });
            }
            ConversationItem::ToolResult(result) => {
                pending_calls.remove(result.tool_call_id.as_str());
            }
            ConversationItem::System(_)
            | ConversationItem::BackendToolCall(_)
            | ConversationItem::Reasoning(_)
            | ConversationItem::Compaction(_) => {}
        }
    }

    groups.push(TurnGroup {
        range: group_start..items.len(),
        has_human_user,
        has_assistant,
    });
    groups
}

/// 零堆分配快检上下文序列是否已经满足严格的 1:1 工具调用-结果配对，无重复且无孤儿。
///
/// 单轮并行调用 `<= 8` 条时全程使用栈数组与位掩码，零堆分配。
#[must_use]
pub fn needs_tool_pair_repair(items: &[ConversationItem]) -> bool {
    let mut idx = 0_usize;
    while let Some(item) = items.get(idx) {
        idx = idx.saturating_add(1);
        match item {
            ConversationItem::ToolResult(_) => return true,
            ConversationItem::Assistant(_)
            | ConversationItem::ResponsesOutput(_)
            | ConversationItem::MessagesPause(_) => {}
            ConversationItem::System(_)
            | ConversationItem::User(_)
            | ConversationItem::BackendToolCall(_)
            | ConversationItem::Reasoning(_)
            | ConversationItem::Compaction(_) => continue,
        }

        let mut stack_ids = [""; STACK_TOOL_PAIR_CAP];
        let mut stack_len = 0_usize;
        let mut overflow = false;
        for_each_tool_use_id_str(item, &mut |id| {
            if overflow {
                return;
            }
            if let Some(existing) = stack_ids.get(..stack_len)
                && existing.contains(&id)
            {
                return;
            }
            if let Some(slot) = stack_ids.get_mut(stack_len) {
                *slot = id;
                stack_len = stack_len.saturating_add(1);
            } else {
                overflow = true;
            }
        });

        if !overflow {
            if stack_len == 0 {
                continue;
            }
            let expected = stack_ids.split_at(stack_len).0;
            let mut seen_mask = 0_u8;
            let mut seen_count = 0_usize;
            while let Some(ConversationItem::ToolResult(result)) = items.get(idx) {
                let res_id = result.tool_call_id.as_str();
                let Some(pos) = expected.iter().position(|&e| e == res_id) else {
                    return true;
                };
                let bit = 1_u8 << pos;
                if (seen_mask & bit) != 0 {
                    return true;
                }
                seen_mask |= bit;
                seen_count = seen_count.saturating_add(1);
                idx = idx.saturating_add(1);
            }
            if seen_count != stack_len {
                return true;
            }
            continue;
        }

        // > 8 并行调用回退：零 `ToolCallId` 克隆，仅借用 `&str`。
        let mut expected_set: HashSet<&str> = HashSet::new();
        for_each_tool_use_id_str(item, &mut |id| {
            expected_set.insert(id);
        });
        let mut seen: HashSet<&str> = HashSet::with_capacity(expected_set.len());
        while let Some(ConversationItem::ToolResult(result)) = items.get(idx) {
            let res_id = result.tool_call_id.as_str();
            if !expected_set.contains(res_id) || !seen.insert(res_id) {
                return true;
            }
            idx = idx.saturating_add(1);
        }
        if seen.len() != expected_set.len() {
            return true;
        }
    }
    false
}

/// 原地修复上下文中的工具调用-结果配对完整性（合法序列 O(N) 零分配直接返回）：
/// 1. 同一 `tool_call_id` 出现重复 `ToolResult` 时仅保留最后一条；
/// 2. 缺失 `ToolResult` 的调用按原始调用顺序补全合成错误结果；
/// 3. 剔除找不到对应前置调用的孤立 `ToolResult`。
pub fn repair_tool_pairs(items: &mut Vec<ConversationItem>) -> RepairReport {
    if !needs_tool_pair_repair(items) {
        return RepairReport::default();
    }

    let mut repaired = Vec::with_capacity(items.len());
    let mut report = RepairReport::default();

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

            let expected_index: HashMap<&str, usize> = expected
                .iter()
                .enumerate()
                .map(|(i, id)| (id.as_str(), i))
                .collect();
            let mut matched: Vec<ToolResultItem> = Vec::with_capacity(expected.len());
            let mut slot_to_matched: Vec<Option<usize>> = vec![None; expected.len()];

            while matches!(iter.peek(), Some(ConversationItem::ToolResult(_))) {
                let Some(ConversationItem::ToolResult(result)) = iter.next() else {
                    break;
                };
                let Some(&slot_idx) = expected_index.get(result.tool_call_id.as_str()) else {
                    report.removed_orphan_results = report.removed_orphan_results.saturating_add(1);
                    continue;
                };
                if let Some(pos_slot) = slot_to_matched.get_mut(slot_idx) {
                    if let Some(pos) = *pos_slot {
                        if let Some(existing) = matched.get_mut(pos) {
                            *existing = result;
                        }
                        report.deduplicated_results = report.deduplicated_results.saturating_add(1);
                    } else {
                        *pos_slot = Some(matched.len());
                        matched.push(result);
                    }
                }
            }
            drop(expected_index);

            for result in matched {
                repaired.push(ConversationItem::ToolResult(result));
            }
            for (slot_idx, id) in expected.into_iter().enumerate() {
                if matches!(slot_to_matched.get(slot_idx), Some(None)) {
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

/// 检查切片是否需要头部合法性修补（首条非系统消息是否落到 `Assistant` 或 `Tool`）。
#[must_use]
pub(crate) fn needs_valid_head_insert(items: &[ConversationItem]) -> bool {
    let Some(first_item) = items
        .iter()
        .find(|item| !matches!(item, ConversationItem::System(_)))
    else {
        return false;
    };
    matches!(
        first_item.role(),
        ConversationRole::Assistant | ConversationRole::Tool
    )
}

/// 构造带确定性 UUIDv5 `PromptId` 的合成压缩/重建用户条目（遵循 G9，跨重放逐字节一致）。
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

/// 确保上下文中首条非系统消息不落到 `Assistant` 或 `Tool` 角色；否则自动前置合成 `User` 占位消息。
pub fn ensure_valid_head(items: &mut Vec<ConversationItem>, now: Timestamp) -> bool {
    let Some(first_non_system_idx) = items
        .iter()
        .position(|item| !matches!(item, ConversationItem::System(_)))
    else {
        return false;
    };

    let Some(first_item) = items.get(first_non_system_idx) else {
        return false;
    };

    if matches!(
        first_item.role(),
        ConversationRole::Assistant | ConversationRole::Tool
    ) {
        items.insert(
            first_non_system_idx,
            synthetic_compaction_user(
                "head_placeholder",
                "0",
                HEAD_TRUNCATION_PLACEHOLDER,
                SyntheticReason::CompactionMeta,
                now,
            ),
        );
        return true;
    }
    false
}
