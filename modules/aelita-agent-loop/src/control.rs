//! 双语义零锁控制通道（在途 `Interrupt`/`Preempt` + Turn 边界配置/模型/工具热更新）。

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

impl InferencePatch {
    pub fn apply_to(self, model: &mut ActiveModelConfig) {
        macro_rules! apply_opt { ($($f:ident),+ $(,)?) => { $(if let Some(v) = self.$f { model.$f = v; })+ }; }
        if let Some(v) = self.max_output_tokens {
            model.window_spec.max_output_tokens = v;
        }
        apply_opt!(
            reasoning_effort,
            reasoning_config,
            temperature,
            top_p,
            text_verbosity,
            service_tier,
            prompt_cache_key,
            store,
            user_id,
            container_id,
            hosted_tools,
            output_format,
            stop_sequences,
            sampler_options,
        );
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
