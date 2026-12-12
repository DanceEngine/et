//! V1 压缩策略配置契约与默认常量。

use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::error::CompactionError;
use crate::reconstruct::ReconstructionBudget;
use crate::types::ThresholdScope;
use crate::util::projection::{DEFAULT_IMAGE_TRIGGER_HEADROOM_BYTES, MIN_IMAGE_BUDGET_CAP_BYTES};
use crate::util::token::{
    DEFAULT_BLOCKING_MARGIN_TOKENS, DEFAULT_OUTPUT_RESERVE_CAP, DEFAULT_PREFIRE_PERCENT,
    DEFAULT_SAFETY_BUFFER_TOKENS, DEFAULT_TRIGGER_PERCENT, DEFAULT_WARN_MARGIN_TOKENS,
    WindowThresholds,
};

pub const DEFAULT_V1_SUMMARY_RESERVE_TOKENS: u64 = 32_768;
pub const DEFAULT_V1_TAIL_RETENTION_TOKENS: u64 = 16_000;
pub const DEFAULT_V1_MIN_SUMMARY_CHARS: usize = 200;
pub const DEFAULT_V1_MAX_SUMMARY_ATTEMPTS: u32 = 3;
pub const DEFAULT_V1_WALL_CLOCK_BUDGET_SECS: u64 = 300;
pub const DEFAULT_V1_MAX_OVERFLOW_PASSES: u8 = 3;
pub const DEFAULT_V1_MIN_OVERFLOW_REDUCTION_PERCENT: u8 = 5;
pub const DEFAULT_V1_PREFIRE_SPLIT_FRACTION: f64 = 0.90;
pub const DEFAULT_V1_PREFIRE_WAIT_TIMEOUT_MS: u64 = 15_000;
pub const DEFAULT_PRUNING_KEEP_LAST_TURNS: usize = 3;
pub const DEFAULT_PRUNING_SOFT_TRIM_THRESHOLD_CHARS: usize = 4_000;
pub const DEFAULT_PRUNING_SOFT_TRIM_HEAD_CHARS: usize = 1_500;
pub const DEFAULT_PRUNING_SOFT_TRIM_TAIL_CHARS: usize = 1_500;
pub const DEFAULT_PRUNING_HARD_CLEAR_AGE_TURNS: usize = 10;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecentTurns {
    pub max_tokens: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum TailRetention {
    LastHumanOnly,
    RecentTurns(RecentTurns),
}
impl Default for TailRetention {
    fn default() -> Self {
        Self::RecentTurns(RecentTurns {
            max_tokens: DEFAULT_V1_TAIL_RETENTION_TOKENS,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PruningPolicy {
    pub enabled: bool,
    pub keep_last_turns: usize,
    pub soft_trim_threshold_chars: usize,
    pub soft_trim_head_chars: usize,
    pub soft_trim_tail_chars: usize,
    pub hard_clear_age_turns: usize,
}
impl Default for PruningPolicy {
    fn default() -> Self {
        Self {
            enabled: true,
            keep_last_turns: DEFAULT_PRUNING_KEEP_LAST_TURNS,
            soft_trim_threshold_chars: DEFAULT_PRUNING_SOFT_TRIM_THRESHOLD_CHARS,
            soft_trim_head_chars: DEFAULT_PRUNING_SOFT_TRIM_HEAD_CHARS,
            soft_trim_tail_chars: DEFAULT_PRUNING_SOFT_TRIM_TAIL_CHARS,
            hard_clear_age_turns: DEFAULT_PRUNING_HARD_CLEAR_AGE_TURNS,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImageBudgetPolicy {
    pub enabled: bool,
    pub trigger_headroom_bytes: u64,
    pub cap_override_bytes: Option<u64>,
}
impl Default for ImageBudgetPolicy {
    fn default() -> Self {
        Self {
            enabled: true,
            trigger_headroom_bytes: DEFAULT_IMAGE_TRIGGER_HEADROOM_BYTES,
            cap_override_bytes: None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct PrefireConfig {
    pub enabled: bool,
    pub trigger_percent: u8,
    pub split_fraction: f64,
    pub wait_timeout_ms: u64,
}
impl Default for PrefireConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            trigger_percent: DEFAULT_PREFIRE_PERCENT,
            split_fraction: DEFAULT_V1_PREFIRE_SPLIT_FRACTION,
            wait_timeout_ms: DEFAULT_V1_PREFIRE_WAIT_TIMEOUT_MS,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LadderStage {
    Verbatim,
    VerbatimFitted,
    Lossy,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct V1Config {
    pub enabled: bool,
    pub trigger_percent: u8,
    pub output_reserve_cap: u64,
    pub safety_buffer_tokens: u64,
    pub warn_margin_tokens: u64,
    pub blocking_margin_tokens: u64,
    pub auto_compact_window: Option<u64>,
    pub threshold_scope: ThresholdScope,
    pub tail_retention: TailRetention,
    pub summary_reserve_tokens: u64,
    pub require_portable_summary_on_switch: bool,
    pub pruning: PruningPolicy,
    pub image_budget: ImageBudgetPolicy,
    pub prefire: PrefireConfig,
    pub reconstruction: ReconstructionBudget,
    pub max_summary_attempts: u32,
    pub wall_clock_budget_secs: u64,
    pub min_summary_chars: usize,
    pub max_overflow_passes: u8,
    pub min_overflow_reduction_percent: u8,
}

impl Default for V1Config {
    fn default() -> Self {
        Self {
            enabled: true,
            trigger_percent: DEFAULT_TRIGGER_PERCENT,
            output_reserve_cap: DEFAULT_OUTPUT_RESERVE_CAP,
            safety_buffer_tokens: DEFAULT_SAFETY_BUFFER_TOKENS,
            warn_margin_tokens: DEFAULT_WARN_MARGIN_TOKENS,
            blocking_margin_tokens: DEFAULT_BLOCKING_MARGIN_TOKENS,
            auto_compact_window: None,
            threshold_scope: ThresholdScope::Total,
            tail_retention: TailRetention::default(),
            summary_reserve_tokens: DEFAULT_V1_SUMMARY_RESERVE_TOKENS,
            require_portable_summary_on_switch: true,
            pruning: PruningPolicy::default(),
            image_budget: ImageBudgetPolicy::default(),
            prefire: PrefireConfig::default(),
            reconstruction: ReconstructionBudget::default(),
            max_summary_attempts: DEFAULT_V1_MAX_SUMMARY_ATTEMPTS,
            wall_clock_budget_secs: DEFAULT_V1_WALL_CLOCK_BUDGET_SECS,
            min_summary_chars: DEFAULT_V1_MIN_SUMMARY_CHARS,
            max_overflow_passes: DEFAULT_V1_MAX_OVERFLOW_PASSES,
            min_overflow_reduction_percent: DEFAULT_V1_MIN_OVERFLOW_REDUCTION_PERCENT,
        }
    }
}

impl V1Config {
    pub fn validate(&self) -> Result<(), CompactionError> {
        macro_rules! ensure_cfg {
            ($cond:expr, $($arg:tt)+) => { if !($cond) { return Err(CompactionError::InvalidConfig(format!($($arg)+))); } };
        }
        ensure_cfg!(
            (1..=100).contains(&self.trigger_percent),
            "trigger_percent must be in 1..=100, got {}",
            self.trigger_percent
        );
        ensure_cfg!(
            !self.prefire.enabled || (1..=100).contains(&self.prefire.trigger_percent),
            "prefire.trigger_percent must be in 1..=100, got {}",
            self.prefire.trigger_percent
        );
        ensure_cfg!(
            !self.prefire.enabled
                || (self.prefire.split_fraction.is_finite()
                    && (0.05..=0.95).contains(&self.prefire.split_fraction)),
            "prefire.split_fraction must be in 0.05..=0.95, got {}",
            self.prefire.split_fraction
        );
        ensure_cfg!(
            self.image_budget
                .cap_override_bytes
                .is_none_or(|c| c >= MIN_IMAGE_BUDGET_CAP_BYTES),
            "image_budget.cap_override_bytes must be >= {MIN_IMAGE_BUDGET_CAP_BYTES}"
        );
        let cap = self
            .image_budget
            .cap_override_bytes
            .unwrap_or(MIN_IMAGE_BUDGET_CAP_BYTES);
        ensure_cfg!(
            !self.image_budget.enabled
                || self.image_budget.trigger_headroom_bytes < cap.div_ceil(2),
            "图片驱逐的触发余量必须小于请求上限的一半"
        );
        ensure_cfg!(
            self.pruning.keep_last_turns <= self.pruning.hard_clear_age_turns,
            "pruning.keep_last_turns ({}) exceeds hard_clear_age_turns ({})",
            self.pruning.keep_last_turns,
            self.pruning.hard_clear_age_turns
        );
        ensure_cfg!(
            self.summary_reserve_tokens > 0,
            "summary_reserve_tokens 必须大于零"
        );
        ensure_cfg!(
            self.max_summary_attempts >= 1,
            "max_summary_attempts must be >= 1, got {}",
            self.max_summary_attempts
        );
        ensure_cfg!(
            self.max_overflow_passes >= 1,
            "max_overflow_passes must be >= 1, got {}",
            self.max_overflow_passes
        );
        ensure_cfg!(
            self.min_overflow_reduction_percent <= 100,
            "min_overflow_reduction_percent must be <= 100, got {}",
            self.min_overflow_reduction_percent
        );
        Ok(())
    }

    #[must_use]
    pub fn window_thresholds(&self) -> WindowThresholds {
        WindowThresholds {
            enabled: self.enabled,
            trigger_percent: self.trigger_percent,
            prefire_percent: self.prefire.enabled.then_some(self.prefire.trigger_percent),
            output_reserve_cap: self.output_reserve_cap,
            safety_buffer_tokens: self.safety_buffer_tokens,
            warn_margin_tokens: self.warn_margin_tokens,
            blocking_margin_tokens: self.blocking_margin_tokens,
        }
    }

    #[must_use]
    pub fn wall_clock_budget(&self) -> Option<Duration> {
        (self.wall_clock_budget_secs > 0).then(|| Duration::from_secs(self.wall_clock_budget_secs))
    }
}
