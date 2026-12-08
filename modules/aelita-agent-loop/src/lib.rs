//! `aelita-agent-loop` — 零锁单所有权 AgentLoop 采样/工具/压缩状态机内核。

#![deny(clippy::indexing_slicing)]

pub mod config;
pub mod control;
pub mod deps;
pub mod error;
pub mod prompt_queue;
pub mod runner;
pub mod state;

pub use config::{
    ActiveModelConfig, AgentLoopConfig, MAX_RETRY_BACKOFF_MS, OwnedHostedTool, OwnedOutputFormat,
    OwnedSchemaName, OwnedStopSequences, RequestPath,
};
pub use control::{
    InferencePatch, LoopControlCommand, LoopControlReceiver, LoopControlSender,
    loop_control_channel,
};
pub use deps::{LoopDeps, LoopIo};
pub use error::LoopError;
pub use runner::run_agent_loop;
pub use state::{DeferredSuspension, LoopEnd, LoopState};
