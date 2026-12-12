//! 宿主持有会话和采样器。循环在轮间处理输入、配置和压缩，单轮负责一次模型请求及工具写回。

#![deny(clippy::indexing_slicing)]

mod agent_loop;
mod compaction;
mod config;
mod errors;
mod input;
mod prompt_queue;
mod recovery;
mod turn;

pub use agent_loop::{AgentLoop, LoopState, LoopTools, run_agent_loop};
pub use config::{ConfigUpdate, LoopCommand, LoopConfig, LoopLimits};
pub use errors::LoopError;
pub use prompt_queue::{FollowUpMode, PromptChange, PromptQueue, QueueRecord, QueuedPrompt};
pub use turn::{Turn, TurnCompletion, TurnEnd, TurnRequest, TurnResult, TurnTools, run_turn};
