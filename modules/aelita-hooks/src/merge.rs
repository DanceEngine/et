//! 纯函数偏序冲突裁决格（零锁、零冗余分配）。

use std::sync::Arc;

use crate::lifecycle::{TurnErrorHookAction, UserPromptSubmitAction};
use crate::model::PreCompactAction;
use crate::sanitize::cap_denial_reason;
use crate::tool::PostToolUseDecision;

fn join_two_arc_str(lhs: &str, sep: &str, rhs: &str) -> Arc<str> {
    let mut s = String::with_capacity(
        lhs.len()
            .saturating_add(sep.len())
            .saturating_add(rhs.len()),
    );
    s.push_str(lhs);
    s.push_str(sep);
    s.push_str(rhs);
    Arc::from(s)
}

pub fn merge_system_message(target: &mut Option<Arc<str>>, next: Option<Arc<str>>) {
    let Some(msg) = next else { return };
    if msg.is_empty() {
        return;
    }
    match target {
        Some(existing) if !existing.is_empty() => {
            *existing = join_two_arc_str(existing, "\n", &msg)
        }
        _ => *target = Some(msg),
    }
}

macro_rules! impl_two_tier_merge {
    ($fn_name:ident, $ty:ident, $top:ident, $mid:ident, $base:ident) => {
        #[must_use]
        pub fn $fn_name(current: $ty, next: $ty) -> $ty {
            match (current, next) {
                (v @ $ty::$top { .. }, _) => v,
                (_, $ty::$top { reason }) => $ty::$top {
                    reason: cap_denial_reason(reason),
                },
                (v @ $ty::$mid { .. }, _) => v,
                (_, $ty::$mid { reason }) => $ty::$mid {
                    reason: cap_denial_reason(reason),
                },
                ($ty::$base, $ty::$base) => $ty::$base,
            }
        }
    };
}

impl_two_tier_merge!(
    merge_post_tool_use_decision,
    PostToolUseDecision,
    AbortTurn,
    Block,
    Proceed
);
impl_two_tier_merge!(
    merge_user_prompt_submit_action,
    UserPromptSubmitAction,
    Abort,
    Block,
    Proceed
);

#[must_use]
pub fn merge_pre_compact_action(
    current: PreCompactAction,
    next: PreCompactAction,
) -> PreCompactAction {
    match (current, next) {
        (v @ PreCompactAction::Abort { .. }, _) => v,
        (_, PreCompactAction::Abort { reason }) => PreCompactAction::Abort {
            reason: cap_denial_reason(reason),
        },
        (v @ PreCompactAction::Skip { .. }, _) => v,
        (_, PreCompactAction::Skip { reason }) => PreCompactAction::Skip {
            reason: cap_denial_reason(reason),
        },
        (
            PreCompactAction::ProceedWithInstructions { instructions: l },
            PreCompactAction::ProceedWithInstructions { instructions: r },
        ) => PreCompactAction::ProceedWithInstructions {
            instructions: if l.is_empty() {
                r
            } else if r.is_empty() {
                l
            } else {
                join_two_arc_str(&l, "\n", &r)
            },
        },
        (v @ PreCompactAction::ProceedWithInstructions { .. }, PreCompactAction::Proceed)
        | (PreCompactAction::Proceed, v @ PreCompactAction::ProceedWithInstructions { .. }) => v,
        (PreCompactAction::Proceed, PreCompactAction::Proceed) => PreCompactAction::Proceed,
    }
}

#[must_use]
pub fn merge_turn_error_action(
    current: TurnErrorHookAction,
    next: TurnErrorHookAction,
) -> TurnErrorHookAction {
    match (current, next) {
        (v @ TurnErrorHookAction::Abort { .. }, _) => v,
        (_, TurnErrorHookAction::Abort { reason }) => TurnErrorHookAction::Abort {
            reason: cap_denial_reason(reason),
        },
        (TurnErrorHookAction::CompactAndRetry, _) | (_, TurnErrorHookAction::CompactAndRetry) => {
            TurnErrorHookAction::CompactAndRetry
        }
        (
            TurnErrorHookAction::Retry { delay_ms: l },
            TurnErrorHookAction::Retry { delay_ms: r },
        ) => TurnErrorHookAction::Retry { delay_ms: l.or(r) },
        (v @ TurnErrorHookAction::Retry { .. }, TurnErrorHookAction::Pass)
        | (TurnErrorHookAction::Pass, v @ TurnErrorHookAction::Retry { .. }) => v,
        (TurnErrorHookAction::Pass, TurnErrorHookAction::Pass) => TurnErrorHookAction::Pass,
    }
}
