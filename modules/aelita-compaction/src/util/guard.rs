//! 无锁 5 态自动压缩抑制机与 Rapid-Refill 抖动熔断器。

use aelita_sampler::CanonicalErrorKind;
use serde::{Deserialize, Serialize};

use crate::error::{CompactionError, RapidRefill};

pub const DEFAULT_CONSECUTIVE_FAILURE_BREAKER: u8 = 3;
pub const DEFAULT_RAPID_REFILL_MIN_TURNS: u32 = 3;
pub const DEFAULT_RAPID_REFILL_MAX_STREAK: u8 = 3;

/// 按恢复条件从宽到严排列，后续失败只会提高抑制级别。
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum SuppressionState {
    #[default]
    Active,
    SuppressedForTurn,
    SuppressedSticky,
    SuppressedAuth,
    SuppressedUntilSuccess,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompactionGuard {
    pub state: SuppressionState,
    pub consecutive_failures: u8,
    pub failure_breaker_threshold: u8,
}

impl Default for CompactionGuard {
    fn default() -> Self {
        Self {
            state: SuppressionState::Active,
            consecutive_failures: 0,
            failure_breaker_threshold: DEFAULT_CONSECUTIVE_FAILURE_BREAKER,
        }
    }
}

impl CompactionGuard {
    #[must_use]
    pub fn is_auto_allowed(&self) -> bool {
        self.state == SuppressionState::Active
            && self.consecutive_failures < self.failure_breaker_threshold
    }

    pub fn check_auto_allowed(&self) -> Result<(), CompactionError> {
        if self.state != SuppressionState::Active {
            return Err(CompactionError::Suppressed(self.state));
        }
        if self.consecutive_failures >= self.failure_breaker_threshold {
            return Err(CompactionError::Suppressed(
                SuppressionState::SuppressedForTurn,
            ));
        }
        Ok(())
    }

    /// 直接按采样器的错误类型更新抑制状态。取消不计入失败，限流只暂停当前回合。
    pub fn record_failure(&mut self, kind: CanonicalErrorKind) {
        let next = match kind {
            CanonicalErrorKind::Cancelled => return,
            CanonicalErrorKind::AuthError | CanonicalErrorKind::PermissionDenied => {
                SuppressionState::SuppressedAuth
            }
            CanonicalErrorKind::QuotaOrBalance => SuppressionState::SuppressedUntilSuccess,
            CanonicalErrorKind::ContextLength | CanonicalErrorKind::BadRequest => {
                SuppressionState::SuppressedSticky
            }
            CanonicalErrorKind::RateLimit
            | CanonicalErrorKind::StreamError
            | CanonicalErrorKind::NotFound
            | CanonicalErrorKind::ContentPolicy
            | CanonicalErrorKind::ConflictOrState
            | CanonicalErrorKind::ServerError
            | CanonicalErrorKind::Unknown => SuppressionState::SuppressedForTurn,
        };
        self.suppress(next);
    }

    /// 压缩自身的错误按恢复条件处理，不伪造传输错误。
    pub(crate) fn on_compaction_error(&mut self, error: &CompactionError) {
        match error {
            CompactionError::Sampler(error) => self.record_failure(error.canonical_kind()),
            CompactionError::InvalidSummary(_)
            | CompactionError::OutputLimit
            | CompactionError::UnexpectedStop(_)
            | CompactionError::Timeout
            | CompactionError::IncompleteResponse => {
                self.suppress(SuppressionState::SuppressedForTurn)
            }
            CompactionError::NotCompactable(_)
            | CompactionError::OverflowConvergenceFailed(_)
            | CompactionError::IncompatibleNativeState(_)
            | CompactionError::Serialization(_) => {
                self.suppress(SuppressionState::SuppressedSticky)
            }
            CompactionError::Cancelled
            | CompactionError::Suppressed(_)
            | CompactionError::RapidRefillThrashing(_)
            | CompactionError::InvalidConfig(_)
            | CompactionError::Fingerprint(_) => {
                // 用户取消、已熔断或本地配置错误都不增加模型失败次数。
            }
        }
    }

    /// 较轻的错误不能覆盖更严格的恢复条件。
    fn suppress(&mut self, next: SuppressionState) {
        self.consecutive_failures = self.consecutive_failures.saturating_add(1);
        if next >= self.state {
            self.state = next;
        }
    }

    pub fn record_success(&mut self) {
        self.state = SuppressionState::Active;
        self.consecutive_failures = 0;
    }

    /// 新回合开始时清除本回合瞬态抑制（保留连续失败计数，确保跨回合熔断器生效）。
    pub fn on_turn_start(&mut self) {
        if self.state == SuppressionState::SuppressedForTurn {
            self.state = SuppressionState::Active;
        }
    }

    pub fn on_context_budget_improved(&mut self) {
        if [
            SuppressionState::Active,
            SuppressionState::SuppressedSticky,
            SuppressionState::SuppressedForTurn,
        ]
        .contains(&self.state)
        {
            self.record_success();
        }
    }

    pub fn on_model_http_200(&mut self) {
        if [
            SuppressionState::SuppressedUntilSuccess,
            SuppressionState::SuppressedAuth,
        ]
        .contains(&self.state)
        {
            self.record_success();
        }
    }

    pub fn on_auth_refreshed(&mut self) {
        if self.state == SuppressionState::SuppressedAuth {
            self.record_success();
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct RapidRefillTracker {
    pub has_compacted: bool,
    pub turns_since_last_compact: u32,
    pub streak: u8,
    pub min_turns_between: u32,
    pub max_streak: u8,
}

impl Default for RapidRefillTracker {
    fn default() -> Self {
        Self {
            has_compacted: false,
            turns_since_last_compact: 0,
            streak: 0,
            min_turns_between: DEFAULT_RAPID_REFILL_MIN_TURNS,
            max_streak: DEFAULT_RAPID_REFILL_MAX_STREAK,
        }
    }
}

impl RapidRefillTracker {
    pub fn on_turn_completed(&mut self) {
        if self.has_compacted {
            self.turns_since_last_compact = self.turns_since_last_compact.saturating_add(1);
        }
    }

    pub fn check_allowed(&self) -> Result<(), CompactionError> {
        if self.has_compacted && self.turns_since_last_compact < self.min_turns_between {
            let next_streak = self.streak.saturating_add(1);
            if next_streak >= self.max_streak {
                return Err(CompactionError::RapidRefillThrashing(RapidRefill {
                    streak: next_streak,
                    turns_since_last: self.turns_since_last_compact,
                }));
            }
        }
        Ok(())
    }

    pub fn record_compaction_committed(&mut self) {
        if self.has_compacted {
            self.streak = if self.turns_since_last_compact < self.min_turns_between {
                self.streak.saturating_add(1)
            } else {
                0
            };
        }
        self.has_compacted = true;
        self.turns_since_last_compact = 0;
    }

    pub fn reset(&mut self) {
        self.has_compacted = false;
        self.turns_since_last_compact = 0;
        self.streak = 0;
    }
}
