//! 全路径 1:1 配对不变式与确定性 UUIDv5 孤儿修复。

use aelita_types::basic_types::ContentBlock;
use aelita_types::context::{ConversationItem, ToolResultItem};
use aelita_types::id::ToolCallId;
use ahash::AHashSet;
use smallvec::SmallVec;
use std::sync::Arc;
use uuid::Uuid;

pub const SYNTHETIC_OUTPUT_NAMESPACE: Uuid =
    Uuid::from_u128(0x90d3_8d3e_6a5b_4d52_bfe2_2f1e_634b_fac4);
pub const MISSING_RESULT_TEXT: &str = "[Tool result missing due to internal error]";

#[must_use]
pub fn deterministic_synthetic_id(tool_call_id: &ToolCallId) -> Uuid {
    Uuid::new_v5(
        &SYNTHETIC_OUTPUT_NAMESPACE,
        tool_call_id.as_str().as_bytes(),
    )
}

#[must_use]
pub fn synthetic_missing_result(tool_call_id: ToolCallId) -> ToolResultItem {
    ToolResultItem::error_text(tool_call_id, Arc::<str>::from(MISSING_RESULT_TEXT))
}

fn is_pairing_valid(items: &[ConversationItem]) -> bool {
    let mut i = 0usize;
    while let Some(item) = items.get(i) {
        match item {
            ConversationItem::ToolResult(_) => return false,
            ConversationItem::Assistant(assistant) => {
                i += 1;
                let mut calls = assistant.content.iter().filter_map(|b| match b {
                    ContentBlock::ToolUse(tu) => Some(tu.id.as_str()),
                    _ => None,
                });
                let Some(first) = calls.next() else {
                    if matches!(items.get(i), Some(ConversationItem::ToolResult(_))) {
                        return false;
                    }
                    continue;
                };
                let Some(second) = calls.next() else {
                    match items.get(i) {
                        Some(ConversationItem::ToolResult(tr))
                            if tr.tool_call_id.as_str() == first =>
                        {
                            i += 1
                        }
                        _ => return false,
                    }
                    if matches!(items.get(i), Some(ConversationItem::ToolResult(_))) {
                        return false;
                    }
                    continue;
                };
                let mut expected: SmallVec<[(&str, bool); 16]> = SmallVec::new();
                expected.push((first, false));
                if second != first {
                    expected.push((second, false));
                }
                for id in calls {
                    if !expected.iter().any(|(e, _)| *e == id) {
                        expected.push((id, false));
                    }
                }
                let mut matched = 0usize;
                while let Some(ConversationItem::ToolResult(tr)) = items.get(i) {
                    let Some((_, seen)) = expected
                        .iter_mut()
                        .find(|(e, _)| *e == tr.tool_call_id.as_str())
                    else {
                        return false;
                    };
                    if *seen {
                        return false;
                    }
                    *seen = true;
                    matched += 1;
                    i += 1;
                }
                if matched != expected.len() {
                    return false;
                }
            }
            _ => i += 1,
        }
    }
    true
}

fn flush_missing(
    expected: &mut Vec<ToolCallId>,
    pending: &mut AHashSet<Arc<str>>,
    out: &mut Vec<ConversationItem>,
    inserted: &mut usize,
) {
    if !pending.is_empty() {
        for id in expected.drain(..) {
            if pending.remove(id.as_str()) {
                out.push(ConversationItem::ToolResult(synthetic_missing_result(id)));
                *inserted += 1;
            }
        }
        pending.clear();
    } else {
        expected.clear();
    }
}

pub fn ensure_tool_result_pairing(items: &mut Vec<ConversationItem>) -> (usize, usize) {
    if is_pairing_valid(items) {
        return (0, 0);
    }
    let (mut out, mut expected, mut pending) =
        (Vec::with_capacity(items.len()), Vec::new(), AHashSet::new());
    let (mut removed, mut inserted) = (0usize, 0usize);
    for item in items.drain(..) {
        match item {
            ConversationItem::Assistant(assistant) => {
                flush_missing(&mut expected, &mut pending, &mut out, &mut inserted);
                for block in &assistant.content {
                    if let ContentBlock::ToolUse(tu) = block
                        && pending.insert(Arc::clone(tu.id.as_ref()))
                    {
                        expected.push(tu.id.clone());
                    }
                }
                out.push(ConversationItem::Assistant(assistant));
            }
            ConversationItem::ToolResult(tr) => {
                if pending.remove(tr.tool_call_id.as_str()) {
                    out.push(ConversationItem::ToolResult(tr));
                } else {
                    removed += 1;
                }
            }
            other => {
                flush_missing(&mut expected, &mut pending, &mut out, &mut inserted);
                out.push(other);
            }
        }
    }
    flush_missing(&mut expected, &mut pending, &mut out, &mut inserted);
    *items = out;
    (removed, inserted)
}
