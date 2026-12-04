//! 无锁 5 态自动压缩抑制机、Rapid-Refill 抖动熔断器与错误分类。

use aelita_events::{ModelError, ModelErrorKind};
use serde::{Deserialize, Serialize};

use crate::error::CompactionError;

/// 默认连续失败熔断阈值。
pub const DEFAULT_CONSECUTIVE_FAILURE_BREAKER: u8 = 3;

/// 默认快速回填判定间隔（少于 3 轮重新触发计为一次快速回填）。
pub const DEFAULT_RAPID_REFILL_MIN_TURNS: u32 = 3;

/// 默认快速回填连续次数熔断上限。
pub const DEFAULT_RAPID_REFILL_MAX_STREAK: u8 = 3;

/// 自动压缩 5 态抑制状态机。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SuppressionState {
    /// 正常激活态。
    #[default]
    Active,
    /// 本回合内抑制（瞬态错误），下一 Turn 开始自动恢复。
    SuppressedForTurn,
    /// 粘性抑制（尺寸/Schema/不可压缩），仅成功压缩、回滚缩容或切至更大窗口模型时解除。
    SuppressedSticky,
    /// 欠费/额度阻断，仅主推理返回 HTTP 200 时解除（刷新凭据与切模型均不解除）。
    SuppressedUntilSuccess,
    /// 鉴权过期，中止当前 Turn；凭据刷新或主推理返回 HTTP 200 时解除。
    SuppressedAuth,
}

/// 面向压缩状态机的错误语义归类。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CompactionFailureClass {
    /// 瞬态故障（网络、超时、5xx、流中断、退化空摘要）。
    Transient,
    /// HTTP 429 瞬态限流（严禁误判为 `SizeOrSchema`）。
    RateLimit,
    /// 尺寸溢出或请求 Schema 错误。
    SizeOrSchema,
    /// 额度不足 / 欠费阻断。
    BillingOrQuota,
    /// 鉴权失败 / 凭据过期。
    Auth,
}

/// 将统一 `ModelError` 映射为压缩失败归类；显式隔离 HTTP 429，防止将 TPM 限流误判为上下文溢出。
#[must_use]
pub fn classify_model_error(err: &ModelError) -> CompactionFailureClass {
    if err
        .http_status
        .is_some_and(|status| status.into_inner() == 429)
    {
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

/// 5 态自动压缩守卫（单所有权零锁）。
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
    /// 当前是否允许触发自动压缩或后台预压缩。
    #[must_use]
    pub fn is_auto_allowed(&self) -> bool {
        self.state == SuppressionState::Active
            && self.consecutive_failures < self.failure_breaker_threshold
    }

    /// 检查自动压缩准入，被抑制或熔断时返回对应错误。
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

    /// 记录一次自动压缩失败并按错误分类推进状态机。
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
        self.state = next;
    }

    /// 压缩成功时完全重置守卫。
    pub fn record_success(&mut self) {
        self.state = SuppressionState::Active;
        self.consecutive_failures = 0;
    }

    /// 新回合开始时清除本回合瞬态抑制并重置连续失败计数。
    pub fn on_turn_start(&mut self) {
        if self.state == SuppressionState::SuppressedForTurn {
            self.state = SuppressionState::Active;
            self.consecutive_failures = 0;
        }
    }

    /// 上下文预算改善（回滚缩容或切换更大窗口模型）时解除粘性抑制。
    pub fn on_context_budget_improved(&mut self) {
        if matches!(
            self.state,
            SuppressionState::SuppressedSticky | SuppressionState::SuppressedForTurn
        ) {
            self.state = SuppressionState::Active;
            self.consecutive_failures = 0;
        }
    }

    /// 主推理请求返回 HTTP 200 成功时解除欠费与鉴权类抑制。
    pub fn on_model_http_200(&mut self) {
        if matches!(
            self.state,
            SuppressionState::SuppressedUntilSuccess | SuppressionState::SuppressedAuth
        ) {
            self.state = SuppressionState::Active;
            self.consecutive_failures = 0;
        }
    }

    /// 凭据刷新成功时仅解除鉴权抑制（不解除欠费阻断）。
    pub fn on_auth_refreshed(&mut self) {
        if self.state == SuppressionState::SuppressedAuth {
            self.state = SuppressionState::Active;
            self.consecutive_failures = 0;
        }
    }
}

/// 快速回填抖动熔断器：防止压缩后极短轮次内反复打满死循环。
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
    /// 普通回合完成时递增间隔计数。
    pub fn on_turn_completed(&mut self) {
        if self.has_compacted {
            self.turns_since_last_compact = self.turns_since_last_compact.saturating_add(1);
        }
    }

    /// 纯只读校验当前是否触发快速回填抖动熔断（不修改状态，供压缩前门控调用）。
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

    /// 压缩实际提交成功后推进连击计数并归零回合间隔。
    pub fn record_compaction_committed(&mut self) {
        if self.has_compacted {
            if self.turns_since_last_compact < self.min_turns_between {
                self.streak = self.streak.saturating_add(1);
            } else {
                self.streak = 0;
            }
        }
        self.has_compacted = true;
        self.turns_since_last_compact = 0;
    }

    /// 检查即将发生的自动压缩是否触发快速回填熔断；通过则更新连击状态并归零回合计数。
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

    /// 重置抖动追踪器（如手动压缩或历史回滚后）。
    pub fn reset(&mut self) {
        self.has_compacted = false;
        self.turns_since_last_compact = 0;
        self.streak = 0;
    }
}
