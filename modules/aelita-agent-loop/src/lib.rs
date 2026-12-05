//! Aelita L1 无持久状态、零锁单所有权 ReAct 执行循环内核。

#![deny(clippy::indexing_slicing)]

pub mod classifier;
pub mod config;
pub mod control;
pub mod deps;
pub mod error;
pub mod prompt_queue;
pub mod runner;
pub mod state;

pub use classifier::{
    ClassifiedModelError, RecoveryHint, classify_empty_response, classify_malformed_tool_arguments,
    classify_transport_error, compute_backoff_ms, extract_rejected_image_urls,
    map_sampler_retry_reason, model_error_to_retry_reason,
};
pub use config::{
    ActiveModelConfig, AgentLoopConfig, DEFAULT_DOOM_LOOP_MAX_RETRIES,
    DEFAULT_MALFORMED_TOOL_RETRIES, DEFAULT_MAX_OVERFLOW_COMPACT_PASSES,
    DEFAULT_MAX_TOKENS_CONTINUATIONS, DEFAULT_MAX_TURNS, DEFAULT_OVERLOADED_MAX_RETRIES,
    DEFAULT_PAUSE_TURN_CONTINUATIONS, DEFAULT_RETRY_BASE_DELAY_MS,
    DEFAULT_SAMPLER_EVENT_CHANNEL_CAPACITY, DEFAULT_STREAM_MAX_RETRIES, MAX_RETRY_AFTER_WAIT_MS,
    MAX_RETRY_BACKOFF_MS, OwnedHostedTool, OwnedOutputFormat, OwnedSchemaName, OwnedStopSequences,
    RequestPath,
};
pub use control::{
    InferencePatch, LoopControlCommand, LoopControlReceiver, LoopControlSender,
    loop_control_channel,
};
pub use deps::{LoopDeps, LoopIo};
pub use error::LoopError;
pub use runner::run_agent_loop;
pub use state::{
    DeferredSuspension, LoopEnd, LoopState, TurnState, TurnUsage, compute_final_output_index,
    extract_last_assistant_text,
};
