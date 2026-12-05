//! 单所有权 `StopGuard`：防停止钩子死循环续跑封顶与同 Turn 终态单次认领。

use aelita_types::id::TurnIndex;
use serde::{Deserialize, Serialize};

use crate::constants::DEFAULT_MAX_STOP_CONTINUATIONS;
use crate::lifecycle::StopHookAction;
use crate::sanitize::cap_denial_reason;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TurnEndClaim {
    Stop,
    TurnError,
    TurnInterrupt,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StopGuard {
    pub max_continuations: u32,
    pub current_turn: Option<TurnIndex>,
    pub continuation_count: u32,
    pub claimed_end: Option<TurnEndClaim>,
}

impl Default for StopGuard {
    fn default() -> Self {
        Self::new(DEFAULT_MAX_STOP_CONTINUATIONS)
    }
}

impl StopGuard {
    #[must_use]
    pub const fn new(max_continuations: u32) -> Self {
        Self {
            max_continuations,
            current_turn: None,
            continuation_count: 0,
            claimed_end: None,
        }
    }

    pub fn begin_turn(&mut self, turn: TurnIndex) {
        if self.current_turn != Some(turn) {
            self.current_turn = Some(turn);
            self.continuation_count = 0;
            self.claimed_end = None;
        }
    }

    pub fn reset(&mut self) {
        self.current_turn = None;
        self.continuation_count = 0;
        self.claimed_end = None;
    }
    #[must_use]
    pub const fn stop_hook_active(&self) -> bool {
        self.continuation_count > 0
    }
    #[must_use]
    pub fn is_turn_ended(&self, turn: TurnIndex) -> bool {
        self.current_turn == Some(turn) && self.claimed_end.is_some()
    }

    pub fn try_claim_turn_end(&mut self, turn: TurnIndex, claim: TurnEndClaim) -> bool {
        self.begin_turn(turn);
        if self.claimed_end.is_some() {
            return false;
        }
        self.claimed_end = Some(claim);
        true
    }

    pub fn resolve_stop_action(
        &mut self,
        turn: TurnIndex,
        action: StopHookAction,
    ) -> StopHookAction {
        self.begin_turn(turn);
        self.resolve_stop_action_with_limit(
            turn,
            action,
            self.continuation_count,
            self.max_continuations,
        )
    }

    pub fn resolve_stop_action_with_limit(
        &mut self,
        turn: TurnIndex,
        action: StopHookAction,
        effective_count: u32,
        effective_max: u32,
    ) -> StopHookAction {
        self.begin_turn(turn);
        if self.claimed_end.is_some() {
            return StopHookAction::Allow;
        }
        match action {
            StopHookAction::Allow => {
                self.claimed_end = Some(TurnEndClaim::Stop);
                StopHookAction::Allow
            }
            StopHookAction::ForceStop { reason } => {
                self.claimed_end = Some(TurnEndClaim::Stop);
                StopHookAction::ForceStop {
                    reason: cap_denial_reason(reason),
                }
            }
            StopHookAction::Continue { .. } if effective_count >= effective_max => {
                self.claimed_end = Some(TurnEndClaim::Stop);
                StopHookAction::Allow
            }
            StopHookAction::Continue { feedback } => {
                self.continuation_count = effective_count.saturating_add(1);
                StopHookAction::Continue {
                    feedback: cap_denial_reason(feedback),
                }
            }
        }
    }
}
