//! 第 1 代上下文压缩策略命名空间。

mod assemble;
pub mod config;
mod generate;
pub mod ladder;
pub mod prefire;
pub mod prompt;
mod sample;
pub mod strategy;

pub use config::{
    ImageBudgetPolicy, LadderStage, PrefireConfig, PruningPolicy, RecentTurns, TailRetention,
    V1Config,
};
pub use ladder::{prepare_fitted_input, prepare_lossy_input, prepare_verbatim_input};
pub use prefire::{PrefireSlot, evaluate_model_switch, select_prefire_prefix_len};
pub use prompt::{
    V1_AUTO_CONTINUE_NOTICE, V1_RUNTIME_NOTICE_MAX_TOKENS, V1_SUMMARY_PROMPT_HEADER,
    V1_SUMMARY_PROMPT_MAX_TOKENS, V1_TAIL_RETENTION_NOTICE, V1SummaryPromptOptions,
    build_v1_summary_prompt,
};
pub use strategy::{V1_SUPPORTED_KINDS, V1CompactionStrategy};

use crate::version::CompactionVersion;

pub const VERSION: CompactionVersion = CompactionVersion::V1;
