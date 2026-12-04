//! 全路径 1:1 配对不变式与确定性 UUIDv5 孤儿修复。

use std::sync::Arc;

use aelita_types::basic_types::ContentBlock;
use aelita_types::context::{ConversationItem, ToolResultItem};
use aelita_types::id::ToolCallId;
use ahash::AHashSet;
use uuid::Uuid;

/// 确定性 UUIDv5 命名空间（保障重放与跨轮前缀 KV Cache 字节稳定）。
pub const SYNTHETIC_OUTPUT_NAMESPACE: Uuid = Uuid::from_u128(0x90d3_8d3e_6a5b_4d52_bfe2_2f1e_634b_fac4);

/// 缺失工具结果时的合成兜底文本。
pub const MISSING_RESULT_TEXT: &str = "[Tool result missing due to internal error]";

/// 为给定 `tool_call_id` 生成跨重启确定的合成标识（可用于审计/去重锚点）。
#[must_use]
pub fn deterministic_synthetic_id(tool_call_id: &ToolCallId) -> Uuid {
    Uuid::new_v5(&SYNTHETIC_OUTPUT_NAMESPACE, tool_call_id.as_str().as_bytes())
}

/// 构造标准合成错误配对结果。
#[must_use]
pub fn synthetic_missing_result(tool_call_id: ToolCallId) -> ToolResultItem {
    ToolResultItem::error_text(tool_call_id, Arc::<str>::from(MISSING_RESULT_TEXT))
}

/// 双向校验并修复会话历史中的 `ToolUse` ↔ `ToolResultItem` 1:1 紧邻配对不变式（零消息体深克隆）：
/// 1. 清除任何没有紧邻前置 `Assistant::ToolUse` 对应项的孤儿、错位或重复 `ToolResultItem`；
/// 2. 为任何缺失 `ToolResultItem` 的 `ToolUse` 紧跟在对应 `Assistant` 组后补齐合成错误结果。
///
/// 返回 `(removed_orphans, inserted_synthetic)` 计数。
pub fn ensure_tool_result_pairing(items: &mut Vec<ConversationItem>) -> (usize, usize) {
    let mut active_assistant_calls: AHashSet<Arc<str>> = AHashSet::new();
    let mut seen_results: AHashSet<Arc<str>> = AHashSet::new();
    let mut removed_orphans = 0usize;

    // 第一趟：按所有权移动遍历，仅保留紧邻其所属 Assistant 组的合法非重复 ToolResult。
    let mut cleaned = Vec::with_capacity(items.len());
    for item in items.drain(..) {
        match &item {
            ConversationItem::Assistant(assistant) => {
                active_assistant_calls.clear();
                for block in &assistant.content {
                    if let ContentBlock::ToolUse(tu) = block {
                        let _ins = active_assistant_calls.insert(Arc::<str>::from(tu.id.as_str()));
                    }
                }
                cleaned.push(item);
            }
            ConversationItem::ToolResult(tr) => {
                let id_str = tr.tool_call_id.as_str();
                if active_assistant_calls.contains(id_str)
                    && seen_results.insert(Arc::<str>::from(id_str))
                {
                    cleaned.push(item);
                } else {
                    removed_orphans += 1;
                }
            }
            _ => {
                active_assistant_calls.clear();
                cleaned.push(item);
            }
        }
    }

    // 第二趟：按值消费 `cleaned`（零 `ConversationItem::clone`），为缺失结果的 ToolUse 紧邻补齐合成结果。
    let mut inserted_synthetic = 0usize;
    let mut final_items = Vec::with_capacity(cleaned.len());
    let mut iter = cleaned.into_iter().peekable();
    while let Some(item) = iter.next() {
        let missing_ids: Vec<ToolCallId> = match &item {
            ConversationItem::Assistant(assistant) => assistant
                .content
                .iter()
                .filter_map(|block| match block {
                    ContentBlock::ToolUse(tu) if !seen_results.contains(tu.id.as_str()) => {
                        Some(tu.id.clone())
                    }
                    _ => None,
                })
                .collect(),
            _ => Vec::new(),
        };

        final_items.push(item);

        if !missing_ids.is_empty() {
            while matches!(iter.peek(), Some(ConversationItem::ToolResult(_))) {
                if let Some(tr) = iter.next() {
                    final_items.push(tr);
                }
            }
            for missing_id in missing_ids {
                let _ins = seen_results.insert(Arc::<str>::from(missing_id.as_str()));
                final_items.push(ConversationItem::ToolResult(synthetic_missing_result(
                    missing_id,
                )));
                inserted_synthetic += 1;
            }
        }
    }

    *items = final_items;
    (removed_orphans, inserted_synthetic)
}
