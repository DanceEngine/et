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

/// V1 默认摘要输出预留上限（tokens）。
pub const DEFAULT_V1_SUMMARY_RESERVE_TOKENS: u64 = 32_768;

/// V1 默认保尾预算（tokens）。
pub const DEFAULT_V1_TAIL_RETENTION_TOKENS: u64 = 16_000;

/// V1 默认最小有效摘要字符数。
pub const DEFAULT_V1_MIN_SUMMARY_CHARS: usize = 200;

/// V1 默认摘要最大尝试次数。
pub const DEFAULT_V1_MAX_SUMMARY_ATTEMPTS: u32 = 3;

/// V1 默认压缩墙钟超时（秒）。
pub const DEFAULT_V1_WALL_CLOCK_BUDGET_SECS: u64 = 300;

/// V1 默认溢出被动压缩最大 Pass 数。
pub const DEFAULT_V1_MAX_OVERFLOW_PASSES: u8 = 3;

/// V1 默认溢出多 Pass 最低净缩减比例（%）。
pub const DEFAULT_V1_MIN_OVERFLOW_REDUCTION_PERCENT: u8 = 5;

/// V1 默认后台预压缩前缀切分比例（90%）。
pub const DEFAULT_V1_PREFIRE_SPLIT_FRACTION: f64 = 0.90;

/// V1 默认后台预压缩验收等待超时（15 秒）。
pub const DEFAULT_V1_PREFIRE_WAIT_TIMEOUT_MS: u64 = 15_000;

/// 请求副本裁剪默认保留最近完整回合数。
pub const DEFAULT_PRUNING_KEEP_LAST_TURNS: usize = 3;

/// 请求副本工具结果软裁剪字符阈值。
pub const DEFAULT_PRUNING_SOFT_TRIM_THRESHOLD_CHARS: usize = 4_000;

/// 请求副本工具结果软裁剪保留头部字符数。
pub const DEFAULT_PRUNING_SOFT_TRIM_HEAD_CHARS: usize = 1_500;

/// 请求副本工具结果软裁剪保留尾部字符数。
pub const DEFAULT_PRUNING_SOFT_TRIM_TAIL_CHARS: usize = 1_500;

/// 请求副本工具结果硬清理最小轮龄。
pub const DEFAULT_PRUNING_HARD_CLEAR_AGE_TURNS: usize = 10;

/// V1 压缩保尾策略。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum TailRetention {
    /// 仅保留最近一条真实人类提问（Clean Slate）。
    LastHumanOnly,
    /// 按 token 预算从新到旧保留最近完整 `TurnGroup`。
    RecentTurns { max_tokens: u64 },
}

impl Default for TailRetention {
    fn default() -> Self {
        Self::RecentTurns {
            max_tokens: DEFAULT_V1_TAIL_RETENTION_TOKENS,
        }
    }
}

/// 请求副本工具结果两级裁剪策略（仅在 `active_tokens > context_window / 2` 时激活）。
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

/// 内联图片迟滞字节预算策略。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImageBudgetPolicy {
    pub enabled: bool,
    /// 距离请求字节上限提前触发驱逐的余量（默认 3 MiB）。
    pub trigger_headroom_bytes: u64,
    /// 可选显式字节上限覆写；为 `None` 时取 `ModelWindowSpec::effective_max_request_bytes`。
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

/// 零锁投机后台预压缩配置。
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

/// V1 本地摘要四阶降级阶段。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LadderStage {
    Verbatim,
    VerbatimFitted,
    Lossy,
    DeterministicTruncation,
}

/// V1 压缩策略完整配置。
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
    /// 校验 V1 配置参数合法性。
    pub fn validate(&self) -> Result<(), CompactionError> {
        if self.trigger_percent == 0 || self.trigger_percent > 100 {
            return Err(CompactionError::InvalidConfig {
                detail: format!(
                    "trigger_percent must be in 1..=100, got {}",
                    self.trigger_percent
                ),
            });
        }
        if self.prefire.enabled
            && (self.prefire.trigger_percent == 0 || self.prefire.trigger_percent > 100)
        {
            return Err(CompactionError::InvalidConfig {
                detail: format!(
                    "prefire.trigger_percent must be in 1..=100, got {}",
                    self.prefire.trigger_percent
                ),
            });
        }
        if self.prefire.enabled
            && (!self.prefire.split_fraction.is_finite()
                || self.prefire.split_fraction < 0.05
                || self.prefire.split_fraction > 0.95)
        {
            return Err(CompactionError::InvalidConfig {
                detail: format!(
                    "prefire.split_fraction must be in 0.05..=0.95, got {}",
                    self.prefire.split_fraction
                ),
            });
        }
        if let Some(cap) = self.image_budget.cap_override_bytes
            && cap < MIN_IMAGE_BUDGET_CAP_BYTES
        {
            return Err(CompactionError::InvalidConfig {
                detail: format!(
                    "image_budget.cap_override_bytes must be >= {MIN_IMAGE_BUDGET_CAP_BYTES}, got {cap}"
                ),
            });
        }
        if self.pruning.keep_last_turns > self.pruning.hard_clear_age_turns {
            return Err(CompactionError::InvalidConfig {
                detail: format!(
                    "pruning.keep_last_turns ({}) exceeds hard_clear_age_turns ({})",
                    self.pruning.keep_last_turns, self.pruning.hard_clear_age_turns
                ),
            });
        }
        if self.max_summary_attempts == 0 {
            return Err(CompactionError::InvalidConfig {
                detail: "max_summary_attempts must be >= 1".to_owned(),
            });
        }
        if self.max_overflow_passes == 0 {
            return Err(CompactionError::InvalidConfig {
                detail: "max_overflow_passes must be >= 1".to_owned(),
            });
        }
        if self.min_overflow_reduction_percent > 100 {
            return Err(CompactionError::InvalidConfig {
                detail: format!(
                    "min_overflow_reduction_percent must be <= 100, got {}",
                    self.min_overflow_reduction_percent
                ),
            });
        }
        Ok(())
    }

    /// 导出供通用水位评估器消费的阈值参数包。
    #[must_use]
    pub fn window_thresholds(&self) -> WindowThresholds {
        WindowThresholds {
            enabled: self.enabled,
            trigger_percent: self.trigger_percent,
            prefire_percent: if self.prefire.enabled {
                Some(self.prefire.trigger_percent)
            } else {
                None
            },
            output_reserve_cap: self.output_reserve_cap,
            safety_buffer_tokens: self.safety_buffer_tokens,
            warn_margin_tokens: self.warn_margin_tokens,
            blocking_margin_tokens: self.blocking_margin_tokens,
        }
    }

    /// 返回墙钟超时时长（`0` 表示不限制）。
    #[must_use]
    pub fn wall_clock_budget(&self) -> Option<Duration> {
        (self.wall_clock_budget_secs > 0).then(|| Duration::from_secs(self.wall_clock_budget_secs))
    }
}
