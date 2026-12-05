//! Aelita 版本化上下文压缩接口与无锁共享工具库。
//!
//! - 核心可插拔契约：[`CompactionStrategy`]（支持按版本替换与扩展）。
//! - 版本体系：[`CompactionVersion`]、[`StrategyDescriptor`] 与版本命名空间（如 [`v1`]）。
//! - 跨版本共享工具：[`util`]（Token 估算与水位、原子分组与配对修复、UTF-8 截断与公平预算、摘要清洗、前缀指纹、5 态抑制与投影防护）。

pub mod error;
pub mod reconstruct;
pub mod strategy;
pub mod types;
pub mod util;
pub mod v1;
pub mod version;

pub use error::CompactionError;
pub use reconstruct::{
    ContextReconstructor, DefaultContextReconstructor, ReconstructionBudget, ReconstructionInput,
    ReconstructionOutput, ReconstructionSnapshot, RestoredFile, RestoredHandback, RestoredPlan,
    RestoredSkill, RestoredTask, RestoredTaskKind,
};
pub use strategy::CompactionStrategy;
pub use types::{
    CompactionCarryover, CompactionOutcome, CompactionRequest, CompactionState,
    CompactionSystemPrompt, CompactionTools, DEFAULT_ANTHROPIC_MAX_REQUEST_BYTES,
    DEFAULT_OPENAI_MAX_REQUEST_BYTES, ModelSwitchAction, ModelSwitchReason, ModelWindowSpec,
    NativeCompactionCapability, OwnedCompactionSystemPrompt, OwnedCompactionTools,
    PrefireRequest, ProjectedContext, ThresholdScope, TokenTracker, UsageAnchor, WindowLevel,
    WindowStatus,
};
pub use version::{CompactionVersion, StrategyDescriptor};
