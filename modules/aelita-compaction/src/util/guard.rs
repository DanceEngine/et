//! 无锁 5 态自动压缩抑制机、Rapid-Refill 抖动熔断器与错误分类。

use aelita_events::{ModelError, ModelErrorKind};
use serde::{Deserialize, Serialize};

use crate::error::CompactionError;

pub const DEFAULT_CONSECUTIVE_FAILURE_BREAKER: u8 = 3;
pub const DEFAULT_RAPID_REFILL_MIN_TURNS: u32 = 3;
pub const DEFAULT_RAPID_REFILL_MAX_STREAK: u8 = 3;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SuppressionState {
    #[default]
    Active,
    SuppressedForTurn,
    SuppressedSticky,
    SuppressedUntilSuccess,
    SuppressedAuth,
}

impl SuppressionState {
    #[inline]
    const fn severity(self) -> u8 {
        match self {
            Self::Active => 0,
            Self::SuppressedForTurn => 1,
            Self::SuppressedSticky => 2,
            Self::SuppressedAuth => 3,
            Self::SuppressedUntilSuccess => 4,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CompactionFailureClass {
    Transient,
    RateLimit,
    SizeOrSchema,
    BillingOrQuota,
    Auth,
}

#[must_use]
pub fn classify_model_error(err: &ModelError) -> CompactionFailureClass {
    if err.http_status.is_some_and(|s| s.into_inner() == 429) {
        return match err.kind {
            ModelErrorKind::BillingOrQuota => CompactionFailureClass::BillingOrQuota,
            _ => CompactionFailureClass::RateLimit,
        };
    }
    match err.kind {
        ModelErrorKind::RateLimited => CompactionFailureClass::RateLimit,
        ModelErrorKind::BillingOrQuota => CompactionFailureClass::BillingOrQuota,
        ModelErrorKind::Authentication | ModelErrorKind::PermissionDenied => {
            CompactionFailureClass::Auth
        }
        ModelErrorKind::ContextOverflow
        | ModelErrorKind::BadRequest
        | ModelErrorKind::ImageRejected => CompactionFailureClass::SizeOrSchema,
        ModelErrorKind::StreamIncomplete
        | ModelErrorKind::Overloaded
        | ModelErrorKind::ServerError
        | ModelErrorKind::Network
        | ModelErrorKind::Timeout
        | ModelErrorKind::ModelNotFound
        | ModelErrorKind::ContentPolicy
        | ModelErrorKind::ProtocolDecode => CompactionFailureClass::Transient,
    }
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
            return Err(CompactionError::Suppressed { state: self.state });
        }
        if self.consecutive_failures >= self.failure_breaker_threshold {
            return Err(CompactionError::Suppressed {
                state: SuppressionState::SuppressedForTurn,
            });
        }
        Ok(())
    }

    /// 记录一次自动压缩失败（单调不降级，防止瞬态错误覆盖更高严重度抑制）。
    pub fn record_failure(&mut self, class: CompactionFailureClass) {
        self.consecutive_failures = self.consecutive_failures.saturating_add(1);
        let next = match class {
            CompactionFailureClass::Transient | CompactionFailureClass::RateLimit => {
                SuppressionState::SuppressedForTurn
            }
            CompactionFailureClass::SizeOrSchema => SuppressionState::SuppressedSticky,
            CompactionFailureClass::BillingOrQuota => SuppressionState::SuppressedUntilSuccess,
            CompactionFailureClass::Auth => SuppressionState::SuppressedAuth,
        };
        if next.severity() >= self.state.severity() {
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
        if matches!(
            self.state,
            SuppressionState::Active
                | SuppressionState::SuppressedSticky
                | SuppressionState::SuppressedForTurn
        ) {
            self.record_success();
        }
    }

    pub fn on_model_http_200(&mut self) {
        if matches!(
            self.state,
            SuppressionState::SuppressedUntilSuccess | SuppressionState::SuppressedAuth
        ) {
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
                return Err(CompactionError::RapidRefillThrashing {
                    streak: next_streak,
                    turns_since_last: self.turns_since_last_compact,
                });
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

    pub fn check_and_record_compaction(&mut self) -> Result<(), CompactionError> {
        if let Err(err) = self.check_allowed() {
            if let CompactionError::RapidRefillThrashing { streak, .. } = err {
                self.streak = streak;
            }
            return Err(err);
        }
        self.record_compaction_committed();
        Ok(())
    }

    pub fn reset(&mut self) {
        self.has_compacted = false;
        self.turns_since_last_compact = 0;
        self.streak = 0;
    }
}
