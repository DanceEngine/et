//! 双语义零锁控制通道（在途 `Interrupt`/`Preempt` + Turn 边界配置/模型/工具热更新）。

use std::sync::Arc;

use aelita_events::{ConfigChange, TurnInterruptReason};
use aelita_hooks::ConfigSource;
use aelita_protocol_serialization::{
    ReasoningConfig, ServiceTier, Temperature, TextVerbosity, TopP,
};
use aelita_sampler::RequestOptions;
use aelita_tools::ToolRegistry;
use aelita_types::id::{ContainerId, MaxOutputTokens, PromptId, ToolName};
use aelita_types::protocol::ReasoningEffort;
use tokio::sync::mpsc;

use crate::config::{
    ActiveModelConfig, OwnedHostedTool, OwnedOutputFormat, OwnedStopSequences,
};

/// 推理参数局部热更新补丁（不切换模型、协议或端点）。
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
    /// 将本补丁内非 `None` 的变更原子写入当前模型配置。
    pub fn apply_to(self, model: &mut ActiveModelConfig) {
        if let Some(max_output_tokens) = self.max_output_tokens {
            model.window_spec.max_output_tokens = max_output_tokens;
        }
        if let Some(reasoning_effort) = self.reasoning_effort {
            model.reasoning_effort = reasoning_effort;
        }
        if let Some(reasoning_config) = self.reasoning_config {
            model.reasoning_config = reasoning_config;
        }
        if let Some(temperature) = self.temperature {
            model.temperature = temperature;
        }
        if let Some(top_p) = self.top_p {
            model.top_p = top_p;
        }
        if let Some(text_verbosity) = self.text_verbosity {
            model.text_verbosity = text_verbosity;
        }
        if let Some(service_tier) = self.service_tier {
            model.service_tier = service_tier;
        }
        if let Some(prompt_cache_key) = self.prompt_cache_key {
            model.prompt_cache_key = prompt_cache_key;
        }
        if let Some(store) = self.store {
            model.store = store;
        }
        if let Some(user_id) = self.user_id {
            model.user_id = user_id;
        }
        if let Some(container_id) = self.container_id {
            model.container_id = container_id;
        }
        if let Some(hosted_tools) = self.hosted_tools {
            model.hosted_tools = hosted_tools;
        }
        if let Some(output_format) = self.output_format {
            model.output_format = output_format;
        }
        if let Some(stop_sequences) = self.stop_sequences {
            model.stop_sequences = stop_sequences;
        }
        if let Some(sampler_options) = self.sampler_options {
            model.sampler_options = sampler_options;
        }
    }
}

/// 经由外圈发往 `AgentLoop` 的零锁双语义控制指令：
/// - **立即中断类**（`Interrupt` / `Preempt`）：流消费与审批等待期间通过 `select!` 实时监听并立刻取消 `turn_token`；
/// - **下一 Turn 边界生效类**（`UpdateInference` / `SwitchModel` / `SwapToolRegistry` / `ForceCompact`）：
///   若在途到达则暂存入 `deferred_controls` 队列，绝不撕裂在途 Turn，待下一 Turn 入口排空应用。
#[derive(Debug)]
pub enum LoopControlCommand {
    /// 【立即中断】中止当前在途 Turn 并收敛退出。
    Interrupt { reason: TurnInterruptReason },
    /// 【立即中断】强行抢占：立刻取消在途 `turn_token`、1:1 抢救后保留其余队列，并在下轮优先经 `claim_by_id` 消费目标 Prompt。
    Preempt { prompt_id: PromptId },
    /// 【Turn 边界】热更新推理参数（不改模型/协议）。
    UpdateInference {
        source: ConfigSource,
        changes: Vec<ConfigChange>,
        patch: Box<InferencePatch>,
    },
    /// 【Turn 边界】切换目标模型（丢弃旧 `PrefireSlot` 并自动触发窗口降档/异构原生压缩预检）。
    SwitchModel {
        source: ConfigSource,
        changes: Vec<ConfigChange>,
        next_model: Box<ActiveModelConfig>,
    },
    /// 【Turn 边界】原子替换不可变工具注册表快照（经 `on_tools_update` 门控）。
    SwapToolRegistry {
        next_registry: Arc<ToolRegistry>,
        activated: Vec<ToolName>,
        deactivated: Vec<ToolName>,
    },
    /// 【Turn 边界】主动触发一次手动压缩。
    ForceCompact {
        custom_instructions: Option<Arc<str>>,
    },
}

/// `AgentLoop` 控制通道发送端（多写端无锁无界通道）。
pub type LoopControlSender = mpsc::UnboundedSender<LoopControlCommand>;

/// `AgentLoop` 控制通道接收端（单任务独占）。
pub type LoopControlReceiver = mpsc::UnboundedReceiver<LoopControlCommand>;

/// 创建一对全新的 `(LoopControlSender, LoopControlReceiver)`。
#[must_use]
pub fn loop_control_channel() -> (LoopControlSender, LoopControlReceiver) {
    mpsc::unbounded_channel()
}
