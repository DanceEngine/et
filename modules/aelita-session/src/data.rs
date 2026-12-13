//! 宿主提供在线配置和执行资源。每次运行借用它们构造 AgentLoop 请求。

use std::sync::Arc;

use aelita_absolute_path::AbsolutePathBuf;
use aelita_agent_loop::{LoopConfig, LoopLimits, QueuedPrompt, TurnRequest};
use aelita_compaction::{
    CompactionCarryover, CompactionTools, ModelWindowSpec, ReconstructionSnapshot,
    v1::V1CompactionStrategy,
};
use aelita_events::{AgentLoopFinished, Observation};
use aelita_hooks::Hook;
use aelita_permission::{AutoReviewer, PermissionMode, PermissionRequest, PermissionSession};
use aelita_protocol_serialization::{
    InferenceConfig, ReasoningConfig, ServiceTier, Temperature, TextVerbosity, ToolsConfig, TopP,
};
use aelita_sampler::{Endpoint, RequestOptions, ResponseMode, SamplerMailAddr};
use aelita_tool_executor::ExecutionConfig;
use aelita_types::context::Context;
use aelita_types::id::{ChannelCapacity, MaxOutputTokens, ModeName, SessionId, Timestamp};
use aelita_types::prompt::{PromptContent, SystemPrompt};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

/// 基础模式只处理外部输入。扩展模式还可以在一次回答完成后提交下一条任务。
pub struct SessionMode {
    pub name: ModeName,
    pub extension: Option<Box<dyn ModeExtension>>,
}

pub struct ModeInput<'a> {
    pub session_id: SessionId,
    pub context: &'a Context,
    pub finished: &'a AgentLoopFinished,
}

/// 模式自身的进度由扩展持有。返回的输入仍经过普通队列、Hook 和权限检查。
pub trait ModeExtension: Send {
    fn next_prompt(&mut self, input: ModeInput<'_>) -> Option<QueuedPrompt>;
}

pub struct SessionConfig {
    /// 本会话的上下文文件，父目录在新建时按需创建。
    pub context_path: AbsolutePathBuf,
    pub mode: SessionMode,
    pub permission_mode: PermissionMode,
    pub run: RunConfig,
    pub mail_capacity: ChannelCapacity,
    pub control_capacity: ChannelCapacity,
}

/// 由会话持有的请求参数。工具目录同时供主请求和压缩使用。
pub struct RunConfig {
    pub window: ModelWindowSpec,
    pub endpoint: Arc<Endpoint>,
    pub path: String,
    pub headers: Vec<(String, String)>,
    pub options: RequestOptions,
    pub channel_capacity: ChannelCapacity,
    pub max_tokens: MaxOutputTokens,
    pub system: Option<Arc<SystemPrompt>>,
    pub tools: Option<CompactionTools>,
    pub reasoning: Option<ReasoningConfig>,
    pub temperature: Option<Temperature>,
    pub top_p: Option<TopP>,
    pub text_verbosity: Option<TextVerbosity>,
    pub service_tier: Option<ServiceTier>,
    pub prompt_cache_key: Option<String>,
    pub limits: LoopLimits,
    pub length_continuation: Vec<PromptContent>,
    pub carryover: Option<CompactionCarryover>,
    pub reconstruction: Option<ReconstructionSnapshot>,
}

impl RunConfig {
    pub(crate) fn inference(&self) -> InferenceConfig<'_> {
        let mut request = InferenceConfig::new(&self.window.model_id, self.max_tokens);
        request.stream = self.options.response_mode == ResponseMode::SseStream;
        request.system = self.system.as_deref();
        request.tools = self
            .tools
            .as_ref()
            .map(|tools| ToolsConfig::from_custom(tools.defs.as_ref()));
        request.reasoning = self.reasoning;
        request.temperature = self.temperature;
        request.top_p = self.top_p;
        request.text_verbosity = self.text_verbosity;
        request.service_tier = self.service_tier;
        request.prompt_cache_key = self.prompt_cache_key.as_deref();
        request.endpoint_url = Some(&self.window.endpoint_url);
        request
    }

    pub(crate) fn bind<'a>(&'a self, inference: &'a InferenceConfig<'a>) -> LoopConfig<'a> {
        LoopConfig {
            request: TurnRequest {
                inference,
                endpoint: Arc::clone(&self.endpoint),
                path: self.path.clone(),
                headers: self.headers.clone(),
                options: self.options.clone(),
                channel_capacity: self.channel_capacity,
            },
            window: self.window.clone(),
            limits: LoopLimits { ..self.limits },
            length_continuation: &self.length_continuation,
            compaction_tools: self.tools.as_ref(),
            carryover: self.carryover.as_ref(),
            reconstruction: self.reconstruction.as_ref(),
        }
    }
}

/// 与 AgentLoop 共用的批次工厂，每次把独占工具资源交给该轮执行器。
pub type Execution<C> = dyn FnMut(&LoopConfig<'_>, CancellationToken) -> ExecutionConfig<C> + Send;

pub struct SessionRuntime<C> {
    pub sampler: SamplerMailAddr,
    pub compaction: V1CompactionStrategy,
    pub hooks: Box<dyn Hook>,
    pub permission: PermissionSession,
    pub approvals: Option<mpsc::Sender<PermissionRequest>>,
    pub reviewer: Option<Box<dyn AutoReviewer>>,
    pub execution: Box<Execution<C>>,
    /// 每个会话独立的输出端，完整事件的消费与存储归宿主。
    pub events: Observation,
    pub now: fn() -> Timestamp,
}
