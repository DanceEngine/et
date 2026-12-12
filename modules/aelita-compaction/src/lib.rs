//! Aelita 版本化上下文压缩接口与无锁共享工具库。

pub mod error;
mod images;
pub mod reconstruct;
pub mod strategy;
pub mod types;
pub mod util;
pub mod v1;
pub mod version;

pub use error::CompactionError;
pub use images::{ImageRemoval, strip_images_for_retry};
pub use reconstruct::{
    ReconstructionBudget, ReconstructionInput, ReconstructionOutput, ReconstructionSnapshot,
    RestoredFile, RestoredHandback, RestoredPlan, RestoredSkill, RestoredTask, RestoredTaskKind,
    reconstruct_context,
};
pub use strategy::CompactionStrategy;
pub use types::{
    CompactionCarryover, CompactionKind, CompactionOutcome, CompactionRequest, CompactionState,
    CompactionTools, CompactionTransport, CompactionTrigger, DEFAULT_ANTHROPIC_MAX_REQUEST_BYTES,
    DEFAULT_OPENAI_MAX_REQUEST_BYTES, ModelSwitchAction, ModelSwitchReason, ModelWindowSpec,
    NativeCompactionCapability, PrefireRequest, ProjectedContext, ThresholdScope, TokenTracker,
    UsageAnchor, WindowLevel, WindowStatus,
};
pub use version::{CompactionVersion, CustomVersion, StrategyDescriptor};
