//! `AgentLoop` 静态运行策略配置、当前生效模型快照与入口收敛默认常量（C3）。

use std::sync::Arc;

use aelita_compaction::ModelWindowSpec;
use aelita_hooks::DEFAULT_MAX_STOP_CONTINUATIONS;
use aelita_protocol_serialization::{
    ConfigError, HostedTool, OutputFormat, ReasoningConfig, SchemaName, ServiceTier, Temperature,
    TextVerbosity, TopP,
};
use aelita_sampler::{Endpoint, RequestOptions};
use aelita_tools::ToolModelProfile;
use aelita_types::id::ContainerId;
use aelita_types::protocol::ReasoningEffort;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::error::LoopError;

/// 默认单次运行最大 Turn 轮数（`None` 表示无轮次上限，但流重试与熔断仍受限）。
pub const DEFAULT_MAX_TURNS: u32 = 100;
/// 流内可重试错误、空闲超时与彻底空包的外层默认最大重试次数。
pub const DEFAULT_STREAM_MAX_RETRIES: u32 = 3;
/// 过载（529 / 503 / `overloaded`）独立重试预算上限。
pub const DEFAULT_OVERLOADED_MAX_RETRIES: u32 = 5;
/// 语义层指数退避基础间隔（1 秒）。
pub const DEFAULT_RETRY_BASE_DELAY_MS: u64 = 1_000;
/// 语义层指数退避基础上限（60 秒，加 25% 确定性抖动封顶 75 秒）。
pub const MAX_RETRY_BACKOFF_MS: u64 = 60_000;
/// 单次 `Retry-After` 允许等待硬上限（120 秒）。
pub const MAX_RETRY_AFTER_WAIT_MS: u64 = 120_000;
/// 服务端高置信 Doom-Loop 独立重采次数上限。
pub const DEFAULT_DOOM_LOOP_MAX_RETRIES: u32 = 2;
/// `StopReason::MaxTokens` 自动截断续写上限（`0` 表示禁用自动续写）。
pub const DEFAULT_MAX_TOKENS_CONTINUATIONS: u32 = 3;
/// `StopReason::PauseTurn` 服务端长循环单轮续传保护上限。
pub const DEFAULT_PAUSE_TURN_CONTINUATIONS: u32 = 16;
/// 畸形工具参数反馈模型自纠次数上限。
pub const DEFAULT_MALFORMED_TOOL_RETRIES: u32 = 2;
/// 反应式溢出压缩单步最大连续 Pass 数（5% 净缩减收敛校验由 `aelita-compaction` 执行）。
pub const DEFAULT_MAX_OVERFLOW_COMPACT_PASSES: u8 = 10;
/// 单次采样流内部 `SamplerEvent` 通道容量。
pub const DEFAULT_SAMPLER_EVENT_CHANNEL_CAPACITY: usize = 256;

/// `AgentLoop` 静态运行策略配置（入口一次性校验收敛，运行期零隐式默认值回退）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentLoopConfig {
    /// 单次运行最大 Turn 数；`None` 表示不限制轮数。
    pub max_turns: Option<u32>,
    /// 流内瞬态错误 / 空闲超时 / 彻底空包外层最大重试次数。
    pub stream_max_retries: u32,
    /// `Overloaded` 独立最大重试次数。
    pub overloaded_max_retries: u32,
    /// 语义重试退避基数（ms）。
    pub retry_base_delay_ms: u64,
    /// 流式可重试预算耗尽且未写入历史时，是否降级尝试 `ResponseMode::UnaryBytes` 非流式回退（默认 `true`）。
    pub enable_non_streaming_fallback: bool,
    /// 服务端高置信 Doom-Loop 独立重采上限（`0` 关闭重采）。
    pub doom_loop_max_retries: u32,
    /// `StopReason::MaxTokens` 自动续写上限（默认 `3`，`0` 禁用自动续写）。
    pub max_tokens_continuations: u32,
    /// `StopReason::PauseTurn` 续传上限。
    pub pause_turn_continuations: u32,
    /// 畸形工具参数反馈自纠上限。
    pub malformed_tool_retries: u32,
    /// 反应式溢出压缩最大 Pass 数。
    pub max_overflow_compact_passes: u8,
    /// 停止门禁单 Turn 最大续跑次数（同步写入 `StopGuard`，默认 `8`）。
    pub max_stop_continuations: u32,
    /// 是否向 `Observation` 转发原始调试帧 `Event::ModelRawFrame`。
    pub emit_raw_frames: bool,
    /// 是否在模型返回 `ToolUse` 时启用基于 `ToolCallCompleted` 的流式边收边派发。
    pub enable_streaming_tool_dispatch: bool,
    /// 单次采样 `SamplerEvent` 内部通道容量。
    pub sampler_event_channel_capacity: usize,
}

impl Default for AgentLoopConfig {
    fn default() -> Self {
        Self {
            max_turns: Some(DEFAULT_MAX_TURNS),
            stream_max_retries: DEFAULT_STREAM_MAX_RETRIES,
            overloaded_max_retries: DEFAULT_OVERLOADED_MAX_RETRIES,
            retry_base_delay_ms: DEFAULT_RETRY_BASE_DELAY_MS,
            enable_non_streaming_fallback: true,
            doom_loop_max_retries: DEFAULT_DOOM_LOOP_MAX_RETRIES,
            max_tokens_continuations: DEFAULT_MAX_TOKENS_CONTINUATIONS,
            pause_turn_continuations: DEFAULT_PAUSE_TURN_CONTINUATIONS,
            malformed_tool_retries: DEFAULT_MALFORMED_TOOL_RETRIES,
            max_overflow_compact_passes: DEFAULT_MAX_OVERFLOW_COMPACT_PASSES,
            max_stop_continuations: DEFAULT_MAX_STOP_CONTINUATIONS,
            emit_raw_frames: false,
            enable_streaming_tool_dispatch: true,
            sampler_event_channel_capacity: DEFAULT_SAMPLER_EVENT_CHANNEL_CAPACITY,
        }
    }
}

impl AgentLoopConfig {
    /// 入口一次性配置校验；拒绝非法边界值。
    pub fn validate(&self) -> Result<(), LoopError> {
        if self.max_turns == Some(0) {
            return Err(LoopError::InvalidConfig {
                detail: "max_turns must be None or >= 1".to_owned(),
            });
        }
        if self.sampler_event_channel_capacity == 0 {
            return Err(LoopError::InvalidConfig {
                detail: "sampler_event_channel_capacity must be >= 1".to_owned(),
            });
        }
        if self.retry_base_delay_ms == 0 {
            return Err(LoopError::InvalidConfig {
                detail: "retry_base_delay_ms must be >= 1".to_owned(),
            });
        }
        if self.retry_base_delay_ms > MAX_RETRY_BACKOFF_MS {
            return Err(LoopError::InvalidConfig {
                detail: format!(
                    "retry_base_delay_ms ({}) exceeds MAX_RETRY_BACKOFF_MS ({MAX_RETRY_BACKOFF_MS})",
                    self.retry_base_delay_ms
                ),
            });
        }
        if self.max_overflow_compact_passes == 0 {
            return Err(LoopError::InvalidConfig {
                detail: "max_overflow_compact_passes must be >= 1".to_owned(),
            });
        }
        Ok(())
    }
}

/// 跨协议服务端托管工具的所有权封装（序列化时零拷贝投影为 [`HostedTool`]）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum OwnedHostedTool {
    WebSearch,
    CodeExecution,
    Custom(Value),
}

impl OwnedHostedTool {
    #[must_use]
    pub fn as_borrowed(&self) -> HostedTool<'_> {
        match self {
            Self::WebSearch => HostedTool::WebSearch,
            Self::CodeExecution => HostedTool::CodeExecution,
            Self::Custom(value) => HostedTool::Custom(value),
        }
    }
}

/// 跨协议结构化输出约束的所有权封装（序列化时零拷贝投影为 [`OutputFormat`]）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum OwnedOutputFormat {
    Text,
    JsonObject,
    JsonSchema {
        name: Arc<str>,
        description: Option<Arc<str>>,
        schema: Value,
        strict: bool,
    },
}

impl OwnedOutputFormat {
    pub fn try_as_borrowed(&self) -> Result<OutputFormat<'_>, ConfigError> {
        match self {
            Self::Text => Ok(OutputFormat::Text),
            Self::JsonObject => Ok(OutputFormat::JsonObject),
            Self::JsonSchema {
                name,
                description,
                schema,
                strict,
            } => Ok(OutputFormat::JsonSchema {
                name: SchemaName::try_new(name.as_ref())?,
                description: description.as_deref(),
                schema,
                strict: *strict,
            }),
        }
    }
}

/// 当前生效的模型、协议、端点与推理参数快照（仅在 Turn 边界原子替换）。
#[derive(Debug)]
pub struct ActiveModelConfig {
    /// 窗口大小、协议、端点、原生压缩与视觉能力画像（直通 `aelita-compaction`）。
    pub window_spec: ModelWindowSpec,
    /// 工具投影能力画像（直通 `aelita-tools::ToolRuntime::plan_turn`）。
    pub tool_profile: ToolModelProfile,
    /// 网络采样与当轮压缩共用端点（URL、动态凭据源、鉴权方案、可选 mTLS，直通 `aelita-sampler` 与 `CompactionRequest`）。
    pub endpoint: Arc<Endpoint>,
    /// 目标协议请求相对路径（如 `"/v1/messages"`、`"/v1/responses"`、`"/v1/chat/completions"`）。
    pub request_path: Arc<str>,
    /// 额外非认证固定请求头（如协议版本头、beta 头）。
    pub extra_headers: Vec<(Arc<str>, Arc<str>)>,
    /// 基础采样选项（超时、压缩策略、传输层重试策略、Doom-Loop 检测配置）。
    pub sampler_options: RequestOptions,
    /// 推理强度等级。
    pub reasoning_effort: ReasoningEffort,
    /// 可选跨协议推理摘要/预算配置。
    pub reasoning_config: Option<ReasoningConfig>,
    pub temperature: Option<Temperature>,
    pub top_p: Option<TopP>,
    pub text_verbosity: Option<TextVerbosity>,
    pub service_tier: Option<ServiceTier>,
    pub prompt_cache_key: Option<Arc<str>>,
    pub store: Option<bool>,
    pub user_id: Option<Arc<str>>,
    pub container_id: Option<ContainerId>,
    /// 服务端托管工具声明切片（由外圈按模型能力配置）。
    pub hosted_tools: Vec<OwnedHostedTool>,
    /// 结构化输出约束（如有）。
    pub output_format: Option<OwnedOutputFormat>,
    /// 停止序列（如有）。
    pub stop_sequences: Vec<Arc<str>>,
}

impl ActiveModelConfig {
    /// 校验当前模型配置快照合法性（路径非空、停止序列无空串、结构化输出 Schema 名称合法）。
    pub fn validate(&self) -> Result<(), LoopError> {
        if self.request_path.trim().is_empty() {
            return Err(LoopError::InvalidConfig {
                detail: "active_model.request_path must not be blank".to_owned(),
            });
        }
        if self.stop_sequences.iter().any(|s| s.is_empty()) {
            return Err(LoopError::InvalidConfig {
                detail: "active_model.stop_sequences must not contain empty strings".to_owned(),
            });
        }
        if let Some(format) = self.output_format.as_ref()
            && let Err(err) = format.try_as_borrowed()
        {
            return Err(LoopError::InvalidConfig {
                detail: format!("active_model.output_format invalid: {err}"),
            });
        }
        Ok(())
    }
}
