//! 单所有权 `StopGuard`：防停止钩子死循环续跑封顶与同 Turn 终态单次认领（`TurnReport` epoch）。

use aelita_types::id::TurnIndex;
use serde::{Deserialize, Serialize};

use crate::constants::DEFAULT_MAX_STOP_CONTINUATIONS;
use crate::lifecycle::StopHookAction;

/// 单 Turn 终态唯一认领来源（保证 `Stop` / `TurnError` / `TurnInterrupt` 互斥）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TurnEndClaim {
    Stop,
    TurnError,
    TurnInterrupt,
}

/// 停止门禁防死循环与 Turn 终态互斥守卫（零锁单所有权）。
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

    /// 切换至新 Turn 时重置续跑计数与终态认领；同一 Turn 重复调用保持现状。
    pub fn begin_turn(&mut self, turn: TurnIndex) {
        if self.current_turn != Some(turn) {
            self.current_turn = Some(turn);
            self.continuation_count = 0;
            self.claimed_end = None;
        }
    }

    /// 清空当前 epoch 状态（如新一轮 Loop 启动时）。
    pub fn reset(&mut self) {
        self.current_turn = None;
        self.continuation_count = 0;
        self.claimed_end = None;
    }

    /// 当前 Turn 是否已进入由 `before_stop` / `on_subagent_stop` 触发的续跑态。
    #[must_use]
    pub const fn stop_hook_active(&self) -> bool {
        self.continuation_count > 0
    }

    /// 指定 Turn 是否已由任一终态路径完成唯一认领。
    #[must_use]
    pub fn is_turn_ended(&self, turn: TurnIndex) -> bool {
        self.current_turn == Some(turn) && self.claimed_end.is_some()
    }

    /// 尝试认领指定 Turn 的唯一终态；若同 Turn 已被其它终态认领则返回 `false`。
    pub fn try_claim_turn_end(&mut self, turn: TurnIndex, claim: TurnEndClaim) -> bool {
        self.begin_turn(turn);
        if self.claimed_end.is_some() {
            return false;
        }
        self.claimed_end = Some(claim);
        true
    }

    /// 按当前守卫上限裁决停止门禁动作：
    /// - `ForceStop` / `Allow`：立即认领 `TurnEndClaim::Stop`；
    /// - `Continue`：未达上限则递增 `continuation_count` 并允许续跑；达上限则强降为 `Allow` 并认领终态。
    pub fn resolve_stop_action(&mut self, turn: TurnIndex, action: StopHookAction) -> StopHookAction {
        self.begin_turn(turn);
        self.resolve_stop_action_with_limit(
            turn,
            action,
            self.continuation_count,
            self.max_continuations,
        )
    }

    /// 结合调用方传入的外部续跑计数与上限进行从严裁决。
    pub fn resolve_stop_action_with_limit(
        &mut self,
        turn: TurnIndex,
        action: StopHookAction,
        effective_count: u32,
        effective_max: u32,
    ) -> StopHookAction {
        self.begin_turn(turn);
        match action {
            StopHookAction::Allow => {
                self.claimed_end = Some(TurnEndClaim::Stop);
                StopHookAction::Allow
            }
            StopHookAction::ForceStop { reason } => {
                self.claimed_end = Some(TurnEndClaim::Stop);
                StopHookAction::ForceStop { reason }
            }
            StopHookAction::Continue { feedback } => {
                if effective_count >= effective_max {
                    self.claimed_end = Some(TurnEndClaim::Stop);
                    StopHookAction::Allow
                } else {
                    self.continuation_count = effective_count.saturating_add(1);
                    StopHookAction::Continue { feedback }
                }
            }
        }
    }
}
