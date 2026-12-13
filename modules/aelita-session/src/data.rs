//! 宿主提供在线配置和执行资源。每次运行借用它们构造 AgentLoop 请求。

use std::sync::Arc;

use aelita_absolute_path::AbsolutePathBuf;
use aelita_agent_loop::{LoopConfig, LoopLimits, TurnRequest};
use aelita_compaction::{
    CompactionCarryover, CompactionTools, ModelWindowSpec, ReconstructionSnapshot,
    v1::V1CompactionStrategy,
};
use aelita_events::Observation;
use aelita_hooks::Hook;
use aelita_permission::{AutoReviewer, PermissionMode, PermissionRequest, PermissionSession};
use aelita_protocol_serialization::{
    InferenceConfig, ReasoningConfig, ServiceTier, Temperature, TextVerbosity, ToolDefSource,
    ToolDefinition, ToolsConfig, TopP,
};
use aelita_sampler::{Endpoint, RequestOptions, ResponseMode, SamplerMailAddr};
use aelita_tool_executor::ExecutionConfig;
use aelita_types::id::{ChannelCapacity, MaxOutputTokens, Timestamp};
use aelita_types::prompt::{PromptContent, SystemPrompt};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::SessionMode;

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

/// 两个只读目录共用原始 Schema。模式退出后宿主配置仍是原来的目录。
#[derive(Debug)]
struct CombinedTools {
    base: Arc<dyn ToolDefSource>,
    extra: Arc<dyn ToolDefSource>,
}

impl ToolDefSource for CombinedTools {
    fn tool_len(&self) -> usize {
        self.base.tool_len() + self.extra.tool_len()
    }

    fn tool_at(&self, index: usize) -> ToolDefinition<'_> {
        let count = self.base.tool_len();
        if index < count {
            self.base.tool_at(index)
        } else {
            self.extra.tool_at(index - count)
        }
    }
}

impl RunConfig {
    pub(crate) fn run_tools(&self, extra: Option<&CompactionTools>) -> Option<CompactionTools> {
        match (self.tools.as_ref(), extra) {
            (None, None) => None,
            (Some(tools), None) | (None, Some(tools)) => Some(CompactionTools {
                defs: Arc::clone(&tools.defs),
                precomputed_wire_bytes: tools.precomputed_wire_bytes,
            }),
            (Some(base), Some(extra)) => Some(CompactionTools {
                defs: Arc::new(CombinedTools {
                    base: Arc::clone(&base.defs),
                    extra: Arc::clone(&extra.defs),
                }),
                precomputed_wire_bytes: base
                    .precomputed_wire_bytes
                    .saturating_add(extra.precomputed_wire_bytes),
            }),
        }
    }

    pub(crate) fn inference<'a>(
        &'a self,
        tools: Option<&'a CompactionTools>,
    ) -> InferenceConfig<'a> {
        let mut request = InferenceConfig::new(&self.window.model_id, self.max_tokens);
        request.stream = self.options.response_mode == ResponseMode::SseStream;
        request.system = self.system.as_deref();
        request.tools = tools.map(|tools| ToolsConfig::from_custom(tools.defs.as_ref()));
        request.reasoning = self.reasoning;
        request.temperature = self.temperature;
        request.top_p = self.top_p;
        request.text_verbosity = self.text_verbosity;
        request.service_tier = self.service_tier;
        request.prompt_cache_key = self.prompt_cache_key.as_deref();
        request.endpoint_url = Some(&self.window.endpoint_url);
        request
    }

    pub(crate) fn bind<'a>(
        &'a self,
        inference: &'a InferenceConfig<'a>,
        tools: Option<&'a CompactionTools>,
    ) -> LoopConfig<'a> {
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
            compaction_tools: tools,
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
