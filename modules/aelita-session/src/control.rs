//! `Session` 运行控制面（`ControlAddr` / `SessionCommand`）。

use std::sync::Arc;

use aelita_agent_loop::{ActiveModelConfig, AgentLoopConfig, InferencePatch, LoopError};
use aelita_events::TurnInterruptReason;
use aelita_hooks::ConfigSource;
use aelita_permission::{PermissionMode, ToolPermissionError};
use aelita_tools::ToolRegistry;
use aelita_types::context::ToolResultItem;
use aelita_types::id::{ModeName, PromptId, ToolCallId, ToolName};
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
        config: Box<AgentLoopConfig>,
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
