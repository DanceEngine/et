//! Aelita 版本化上下文压缩接口与无锁共享工具库。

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
    CompactionSystemPrompt, CompactionTools, CompactionTransport,
    DEFAULT_ANTHROPIC_MAX_REQUEST_BYTES, DEFAULT_OPENAI_MAX_REQUEST_BYTES, ModelSwitchAction,
    ModelSwitchReason, ModelWindowSpec, NativeCompactionCapability, OwnedCompactionSystemPrompt,
    OwnedCompactionTools, OwnedCompactionTransport, PrefireRequest, ProjectedContext,
    ThresholdScope, TokenTracker, UsageAnchor, WindowLevel, WindowStatus,
};
pub use version::{CompactionVersion, StrategyDescriptor};
