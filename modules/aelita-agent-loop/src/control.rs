//! 双语义零锁控制通道（在途 `Interrupt`/`Preempt` + Turn 边界热更新）。

use crate::config::{ActiveModelConfig, OwnedHostedTool, OwnedOutputFormat, OwnedStopSequences};
use aelita_events::{ConfigChange, TurnInterruptReason};
use aelita_hooks::ConfigSource;
use aelita_protocol_serialization::{
    ReasoningConfig, ServiceTier, Temperature, TextVerbosity, TopP,
};
use aelita_sampler::RequestOptions;
use aelita_tools::ToolRegistry;
use aelita_types::{
    id::{ContainerId, MaxOutputTokens, PromptId, ToolName},
    protocol::ReasoningEffort,
};
use std::sync::Arc;
use tokio::sync::mpsc;

#[derive(Debug, Default)]
pub struct InferencePatch {
    pub max_output_tokens: Option<MaxOutputTokens>,
    pub reasoning_effort: Option<ReasoningEffort>,
    pub reasoning_config: Option<Option<ReasoningConfig>>,
    pub temperature: Option<Option<Temperature>>,
    pub top_p: Option<Option<TopP>>,
    pub text_verbosity: Option<Option<TextVerbosity>>,
    pub service_tier: Option<Option<ServiceTier>>,
    pub prompt_cache_key: Option<Option<Arc<str>>>,
    pub store: Option<Option<bool>>,
    pub user_id: Option<Option<Arc<str>>>,
    pub container_id: Option<Option<ContainerId>>,
    pub hosted_tools: Option<Vec<OwnedHostedTool>>,
    pub output_format: Option<Option<OwnedOutputFormat>>,
    pub stop_sequences: Option<Option<OwnedStopSequences>>,
    pub sampler_options: Option<RequestOptions>,
}

fn assign_if_some<T>(target: &mut T, next: Option<T>) {
    if let Some(value) = next {
        *target = value;
    }
}

impl InferencePatch {
    pub fn apply_to(self, model: &mut ActiveModelConfig) {
        let spec = &mut model.window_spec;
        assign_if_some(&mut spec.max_output_tokens, self.max_output_tokens);
        assign_if_some(&mut model.reasoning_effort, self.reasoning_effort);
        assign_if_some(&mut model.reasoning_config, self.reasoning_config);
        assign_if_some(&mut model.temperature, self.temperature);
        assign_if_some(&mut model.top_p, self.top_p);
        assign_if_some(&mut model.text_verbosity, self.text_verbosity);
        assign_if_some(&mut model.service_tier, self.service_tier);
        assign_if_some(&mut model.prompt_cache_key, self.prompt_cache_key);
        assign_if_some(&mut model.store, self.store);
        assign_if_some(&mut model.user_id, self.user_id);
        assign_if_some(&mut model.container_id, self.container_id);
        assign_if_some(&mut model.hosted_tools, self.hosted_tools);
        assign_if_some(&mut model.output_format, self.output_format);
        assign_if_some(&mut model.stop_sequences, self.stop_sequences);
        assign_if_some(&mut model.sampler_options, self.sampler_options);
    }
}

#[derive(Debug)]
pub enum LoopControlCommand {
    Interrupt {
        reason: TurnInterruptReason,
    },
    Preempt {
        prompt_id: PromptId,
    },
    UpdateInference {
        source: ConfigSource,
        changes: Vec<ConfigChange>,
        patch: Box<InferencePatch>,
    },
    SwitchModel {
        source: ConfigSource,
        changes: Vec<ConfigChange>,
        next_model: Box<ActiveModelConfig>,
    },
    SwapToolRegistry {
        next_registry: Arc<ToolRegistry>,
        activated: Vec<ToolName>,
        deactivated: Vec<ToolName>,
    },
    ForceCompact {
        custom_instructions: Option<Arc<str>>,
    },
}

pub type LoopControlSender = mpsc::UnboundedSender<LoopControlCommand>;
pub type LoopControlReceiver = mpsc::UnboundedReceiver<LoopControlCommand>;

#[must_use]
pub fn loop_control_channel() -> (LoopControlSender, LoopControlReceiver) {
    mpsc::unbounded_channel()
}
