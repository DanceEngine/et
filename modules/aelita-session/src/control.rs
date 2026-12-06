//! `Session` 运行控制面（`ControlAddr` / `SessionCommand`）。

use std::sync::Arc;

use aelita_agent_loop::{
    ActiveModelConfig, AgentLoopConfig, InferencePatch, LoopError, MAX_RETRY_BACKOFF_MS,
};
use aelita_events::{ConfigChange, TurnInterruptReason};
use aelita_hooks::ConfigSource;
use aelita_permission::{PermissionMode, ToolPermissionError};
use aelita_tools::ToolRegistry;
use aelita_types::context::ToolResultItem;
use aelita_types::id::{ModeName, PromptId, ToolCallId, ToolName};
use serde::Serialize;
use serde_json::Value;
use thiserror::Error;
use tokio::sync::oneshot;

use crate::data::{ForkRequest, SessionError};
use crate::mail::{MailAddr, MailBox};
use crate::paths::SessionPaths;
use crate::storage::SessionStorageError;

pub type ControlAddr = MailAddr<SessionCommand>;
pub type ControlBox = MailBox<SessionCommand>;
pub type ControlReply = oneshot::Sender<Result<ControlDisposition, SessionControlError>>;
pub type ForkReply = oneshot::Sender<Result<SessionPaths, SessionControlError>>;

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct LoopConfigPatch {
    pub max_turns: Option<Option<u32>>,
    pub stream_max_retries: Option<u32>,
    pub overloaded_max_retries: Option<u32>,
    pub retry_base_delay_ms: Option<u64>,
    pub enable_non_streaming_fallback: Option<bool>,
    pub doom_loop_max_retries: Option<u32>,
    pub max_tokens_continuations: Option<u32>,
    pub pause_turn_continuations: Option<u32>,
    pub malformed_tool_retries: Option<u32>,
    pub max_overflow_compact_passes: Option<u8>,
    pub max_stop_continuations: Option<u32>,
    pub emit_raw_frames: Option<bool>,
    pub enable_streaming_tool_dispatch: Option<bool>,
    pub sampler_event_channel_capacity: Option<usize>,
}

impl LoopConfigPatch {
    pub fn validate(&self) -> Result<(), LoopError> {
        let invalid = |detail: String| Err(LoopError::InvalidConfig { detail });
        if self.max_turns == Some(Some(0)) {
            return invalid("max_turns must be None or >= 1".to_owned());
        }
        if self.sampler_event_channel_capacity == Some(0) {
            return invalid("sampler_event_channel_capacity must be >= 1".to_owned());
        }
        if let Some(delay) = self.retry_base_delay_ms {
            if delay == 0 {
                return invalid("retry_base_delay_ms must be >= 1".to_owned());
            }
            if delay > MAX_RETRY_BACKOFF_MS {
                return invalid(format!(
                    "retry_base_delay_ms ({delay}) exceeds MAX_RETRY_BACKOFF_MS ({MAX_RETRY_BACKOFF_MS})"
                ));
            }
        }
        if self.max_overflow_compact_passes == Some(0) {
            return invalid("max_overflow_compact_passes must be >= 1".to_owned());
        }
        Ok(())
    }

    pub fn apply_to(self, cfg: &mut AgentLoopConfig) {
        macro_rules! set_some {
            ($($f:ident),+ $(,)?) => { $(if let Some(v) = self.$f { cfg.$f = v; })+ };
        }
        set_some!(
            max_turns,
            stream_max_retries,
            overloaded_max_retries,
            retry_base_delay_ms,
            enable_non_streaming_fallback,
            doom_loop_max_retries,
            max_tokens_continuations,
            pause_turn_continuations,
            malformed_tool_retries,
            max_overflow_compact_passes,
            max_stop_continuations,
            emit_raw_frames,
            enable_streaming_tool_dispatch,
            sampler_event_channel_capacity,
        );
    }

    pub(crate) fn changes(&self, cur: &AgentLoopConfig) -> Option<Vec<ConfigChange>> {
        let Self {
            max_turns,
            stream_max_retries,
            overloaded_max_retries,
            retry_base_delay_ms,
            enable_non_streaming_fallback,
            doom_loop_max_retries,
            max_tokens_continuations,
            pause_turn_continuations,
            malformed_tool_retries,
            max_overflow_compact_passes,
            max_stop_continuations,
            emit_raw_frames,
            enable_streaming_tool_dispatch,
            sampler_event_channel_capacity,
        } = self;
        let mut out = Vec::new();
        if let Some(next) = max_turns {
            out.push(ConfigChange {
                key: Arc::from("max_turns"),
                previous: cur.max_turns.map(Value::from),
                current: next.map(Value::from),
            });
        }
        macro_rules! push_some {
            ($(($key:expr, $cur:expr, $opt:expr)),+ $(,)?) => {
                $(if let Some(next) = $opt {
                    out.push(ConfigChange {
                        key: Arc::from($key),
                        previous: Some(json_value($key, $cur)),
                        current: Some(json_value($key, next)),
                    });
                })+
            };
        }
        push_some!(
            ("stream_max_retries", &cur.stream_max_retries, stream_max_retries),
            ("overloaded_max_retries", &cur.overloaded_max_retries, overloaded_max_retries),
            ("retry_base_delay_ms", &cur.retry_base_delay_ms, retry_base_delay_ms),
            ("enable_non_streaming_fallback", &cur.enable_non_streaming_fallback, enable_non_streaming_fallback),
            ("doom_loop_max_retries", &cur.doom_loop_max_retries, doom_loop_max_retries),
            ("max_tokens_continuations", &cur.max_tokens_continuations, max_tokens_continuations),
            ("pause_turn_continuations", &cur.pause_turn_continuations, pause_turn_continuations),
            ("malformed_tool_retries", &cur.malformed_tool_retries, malformed_tool_retries),
            ("max_overflow_compact_passes", &cur.max_overflow_compact_passes, max_overflow_compact_passes),
            ("max_stop_continuations", &cur.max_stop_continuations, max_stop_continuations),
            ("emit_raw_frames", &cur.emit_raw_frames, emit_raw_frames),
            ("enable_streaming_tool_dispatch", &cur.enable_streaming_tool_dispatch, enable_streaming_tool_dispatch),
            ("sampler_event_channel_capacity", &cur.sampler_event_channel_capacity, sampler_event_channel_capacity),
        );
        (!out.is_empty()).then_some(out)
    }
}

pub(crate) fn json_value<T: Serialize>(key: &'static str, value: &T) -> Value {
    match serde_json::to_value(value) {
        Ok(v) => v,
        Err(err) => {
            tracing::error!(key, %err, "failed to serialize config change value");
            Value::String(format!("<unserializable:{key}:{err}>"))
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ControlDisposition {
    Applied,
    Forwarded,
    Deferred,
    NoOp,
}

#[derive(Debug)]
pub enum SessionCommand {
    Interrupt {
        reason: TurnInterruptReason,
        reply: ControlReply,
    },
    Preempt {
        prompt_id: PromptId,
        reply: ControlReply,
    },
    UpdateInference {
        source: ConfigSource,
        patch: Box<InferencePatch>,
        reply: ControlReply,
    },
    SwitchModel {
        source: ConfigSource,
        next_model: Box<ActiveModelConfig>,
        reply: ControlReply,
    },
    SwapToolRegistry {
        next_registry: Arc<ToolRegistry>,
        activated: Vec<ToolName>,
        deactivated: Vec<ToolName>,
        reply: ControlReply,
    },
    ForceCompact {
        custom_instructions: Option<Arc<str>>,
        reply: ControlReply,
    },
    UpdateLoopConfig {
        source: ConfigSource,
        patch: Box<LoopConfigPatch>,
        reply: ControlReply,
    },
    SetPermissionMode {
        mode: PermissionMode,
        reply: ControlReply,
    },
    SwitchMode {
        mode: ModeName,
        reason: Option<Arc<str>>,
        reply: ControlReply,
    },
    ResolveDeferred {
        result: Box<ToolResultItem>,
        reply: ControlReply,
    },
    Fork {
        request: Box<ForkRequest>,
        reply: ForkReply,
    },
}

#[derive(Debug, Error)]
pub enum SessionControlError {
    #[error("session control channel is closed")]
    Closed,
    #[error("invalid agent loop configuration: {0}")]
    InvalidLoopConfig(#[from] LoopError),
    #[error("permission mode change rejected: {0}")]
    Permission(#[from] ToolPermissionError),
    #[error("active run control channel is closed")]
    ActiveRunUnavailable,
    #[error("no pending deferred tool call to resolve")]
    NoDeferredCall,
    #[error("deferred tool call id mismatch: expected `{expected}`, got `{actual}`")]
    DeferredCallMismatch {
        expected: ToolCallId,
        actual: ToolCallId,
    },
    #[error("deferred placeholder tool result `{tool_call_id}` not found in context")]
    DeferredPlaceholderNotFound { tool_call_id: ToolCallId },
    #[error("cannot resolve deferred tool call while session is busy")]
    DeferredBusy,
    #[error("fork target paths must differ from source session paths")]
    ForkSamePaths,
    #[error("fork failed: {0}")]
    Fork(#[source] Box<SessionError>),
    #[error("session storage error: {0}")]
    Storage(#[from] SessionStorageError),
}
