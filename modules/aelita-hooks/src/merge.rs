//! 纯函数偏序冲突裁决格（对齐设计文档 §5.2，零锁、零死代码、零冗余分配）。

use std::sync::Arc;

use crate::lifecycle::{TurnErrorHookAction, UserPromptSubmitAction};
use crate::model::PreCompactAction;
use crate::sanitize::cap_denial_reason;
use crate::tool::PostToolUseDecision;

fn join_two_arc_str(lhs: &str, sep: &str, rhs: &str) -> Arc<str> {
    let mut joined = String::with_capacity(lhs.len().saturating_add(sep.len()).saturating_add(rhs.len()));
    joined.push_str(lhs);
    joined.push_str(sep);
    joined.push_str(rhs);
    Arc::from(joined)
}

/// 顺序拼接系统提示文本（首条直接转移所有权，零拷贝）。
pub fn merge_system_message(target: &mut Option<Arc<str>>, next: Option<Arc<str>>) {
    let Some(msg) = next else {
        return;
    };
    if msg.is_empty() {
        return;
    }
    match target {
        Some(existing) if !existing.is_empty() => {
            *existing = join_two_arc_str(existing, "\n", &msg);
        }
        _ => {
            *target = Some(msg);
        }
    }
}

/// 合并 `PreCompactAction`（偏序：`Abort > Skip > ProceedWithInstructions > Proceed`）。
#[must_use]
pub fn merge_pre_compact_action(
    current: PreCompactAction,
    next: PreCompactAction,
) -> PreCompactAction {
    match (current, next) {
        (abort @ PreCompactAction::Abort { .. }, _) => abort,
        (_, PreCompactAction::Abort { reason }) => PreCompactAction::Abort {
            reason: cap_denial_reason(reason),
        },
        (skip @ PreCompactAction::Skip { .. }, _) => skip,
        (_, PreCompactAction::Skip { reason }) => PreCompactAction::Skip {
            reason: cap_denial_reason(reason),
        },
        (
            PreCompactAction::ProceedWithInstructions { instructions: lhs },
            PreCompactAction::ProceedWithInstructions { instructions: rhs },
        ) => {
            let instructions = if lhs.is_empty() {
                rhs
            } else if rhs.is_empty() {
                lhs
            } else {
                join_two_arc_str(&lhs, "\n", &rhs)
            };
            PreCompactAction::ProceedWithInstructions { instructions }
        }
        (inst @ PreCompactAction::ProceedWithInstructions { .. }, PreCompactAction::Proceed) => {
            inst
        }
        (PreCompactAction::Proceed, inst @ PreCompactAction::ProceedWithInstructions { .. }) => {
            inst
        }
        (PreCompactAction::Proceed, PreCompactAction::Proceed) => PreCompactAction::Proceed,
    }
}

/// 合并 `TurnErrorHookAction`（偏序：`Abort > CompactAndRetry > Retry > Pass`；多条 `Retry` 取首个显式 `delay_ms`）。
#[must_use]
pub fn merge_turn_error_action(
    current: TurnErrorHookAction,
    next: TurnErrorHookAction,
) -> TurnErrorHookAction {
    match (current, next) {
        (abort @ TurnErrorHookAction::Abort { .. }, _) => abort,
        (_, TurnErrorHookAction::Abort { reason }) => TurnErrorHookAction::Abort {
            reason: cap_denial_reason(reason),
        },
        (TurnErrorHookAction::CompactAndRetry, _) | (_, TurnErrorHookAction::CompactAndRetry) => {
            TurnErrorHookAction::CompactAndRetry
        }
        (
            TurnErrorHookAction::Retry { delay_ms: lhs },
            TurnErrorHookAction::Retry { delay_ms: rhs },
        ) => TurnErrorHookAction::Retry {
            delay_ms: lhs.or(rhs),
        },
        (retry @ TurnErrorHookAction::Retry { .. }, TurnErrorHookAction::Pass) => retry,
        (TurnErrorHookAction::Pass, retry @ TurnErrorHookAction::Retry { .. }) => retry,
        (TurnErrorHookAction::Pass, TurnErrorHookAction::Pass) => TurnErrorHookAction::Pass,
    }
}

/// 合并 `PostToolUseDecision`（偏序：`AbortTurn > Block > Proceed`）。
#[must_use]
pub fn merge_post_tool_use_decision(
    current: PostToolUseDecision,
    next: PostToolUseDecision,
) -> PostToolUseDecision {
    match (current, next) {
        (abort @ PostToolUseDecision::AbortTurn { .. }, _) => abort,
        (_, PostToolUseDecision::AbortTurn { reason }) => PostToolUseDecision::AbortTurn {
            reason: cap_denial_reason(reason),
        },
        (block @ PostToolUseDecision::Block { .. }, _) => block,
        (_, PostToolUseDecision::Block { reason }) => PostToolUseDecision::Block {
            reason: cap_denial_reason(reason),
        },
        (PostToolUseDecision::Proceed, PostToolUseDecision::Proceed) => {
            PostToolUseDecision::Proceed
        }
    }
}

/// 合并 `UserPromptSubmitAction`（偏序：`Abort > Block > Proceed`）。
#[must_use]
pub fn merge_user_prompt_submit_action(
    current: UserPromptSubmitAction,
    next: UserPromptSubmitAction,
) -> UserPromptSubmitAction {
    match (current, next) {
        (abort @ UserPromptSubmitAction::Abort { .. }, _) => abort,
        (_, UserPromptSubmitAction::Abort { reason }) => UserPromptSubmitAction::Abort {
            reason: cap_denial_reason(reason),
        },
        (block @ UserPromptSubmitAction::Block { .. }, _) => block,
        (_, UserPromptSubmitAction::Block { reason }) => UserPromptSubmitAction::Block {
            reason: cap_denial_reason(reason),
        },
        (UserPromptSubmitAction::Proceed, UserPromptSubmitAction::Proceed) => {
            UserPromptSubmitAction::Proceed
        }
    }
}
