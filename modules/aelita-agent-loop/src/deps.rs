//! `run_agent_loop` 零锁单所有权借用包（`LoopDeps` / `LoopIo`）。

use crate::{
    config::{ActiveModelConfig, AgentLoopConfig},
    control::LoopControlReceiver,
    prompt_queue::{PromptPendingQueue, PromptQueueReceiver},
    state::LoopState,
};
use aelita_compaction::{CompactionState, CompactionStrategy, ReconstructionSnapshot};
use aelita_events::Observation;
use aelita_hooks::{AgentLoopHook, StopGuard};
use aelita_permission::{PermissionRequestSender, ToolPermission};
use aelita_sampler::SamplerMailAddr;
use aelita_tools::{ServiceMap, ToolRuntime, ToolSessionState};
use aelita_types::{context::Context, id::SessionId, prompt::SystemPrompt};
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

pub struct LoopDeps<
    'a,
    R: ToolRuntime,
    C: CompactionStrategy + ?Sized,
    H: AgentLoopHook + ?Sized,
    P: ToolPermission + Send + ?Sized,
> {
    pub session_id: SessionId,
    pub system_prompt: Option<&'a SystemPrompt>,
    pub sampler: &'a SamplerMailAddr,
    pub tool_runtime: &'a R,
    pub compaction: &'a C,
    pub hooks: &'a mut H,
    pub permission: &'a mut P,
    pub permission_tx: Option<&'a PermissionRequestSender>,
    pub observation: Option<&'a Observation>,
    pub services: Arc<ServiceMap>,
    pub cancel: &'a CancellationToken,
    pub config: &'a AgentLoopConfig,
    pub reconstruction_provider:
        Option<&'a (dyn Fn(&Context) -> ReconstructionSnapshot + Send + Sync)>,
}

pub struct LoopIo<'a> {
    pub context: &'a mut Context,
    pub prompt_rx: &'a mut PromptQueueReceiver,
    pub pending_queue: &'a mut PromptPendingQueue,
    pub control_rx: &'a mut LoopControlReceiver,
    pub active_model: &'a mut ActiveModelConfig,
    pub tool_state: &'a mut ToolSessionState,
    pub compaction_state: &'a mut CompactionState,
    pub stop_guard: &'a mut StopGuard,
    pub loop_state: &'a mut LoopState,
}
