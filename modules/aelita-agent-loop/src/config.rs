//! `AgentLoop` 静态运行策略配置、当前生效模型快照与入口收敛默认常量（C3）。

use crate::error::LoopError;
use aelita_compaction::ModelWindowSpec;
use aelita_hooks::DEFAULT_MAX_STOP_CONTINUATIONS;
use aelita_protocol_serialization::{
    ConfigError, HostedTool, OutputFormat, ReasoningConfig, SchemaName, ServiceTier, StopSequences,
    Temperature, TextVerbosity, TopP,
};
use aelita_sampler::{Endpoint, RequestOptions};
use aelita_tools::ToolModelProfile;
use aelita_types::{id::ContainerId, protocol::ReasoningEffort};
use serde::{Deserialize, Deserializer, Serialize, de::Error as DeError};
use serde_json::Value;
use std::sync::Arc;

pub const DEFAULT_MAX_TURNS: u32 = 100;
pub const DEFAULT_STREAM_MAX_RETRIES: u32 = 3;
pub const DEFAULT_OVERLOADED_MAX_RETRIES: u32 = 5;
pub const DEFAULT_RETRY_BASE_DELAY_MS: u64 = 1_000;
pub const MAX_RETRY_BACKOFF_MS: u64 = 60_000;
pub const MAX_RETRY_AFTER_WAIT_MS: u64 = 120_000;
pub const DEFAULT_DOOM_LOOP_MAX_RETRIES: u32 = 2;
pub const DEFAULT_MAX_TOKENS_CONTINUATIONS: u32 = 3;
pub const DEFAULT_PAUSE_TURN_CONTINUATIONS: u32 = 16;
pub const DEFAULT_MALFORMED_TOOL_RETRIES: u32 = 2;
pub const DEFAULT_MAX_OVERFLOW_COMPACT_PASSES: u8 = 10;
pub const DEFAULT_SAMPLER_EVENT_CHANNEL_CAPACITY: usize = 256;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentLoopConfig {
    pub max_turns: Option<u32>,
    pub stream_max_retries: u32,
    pub overloaded_max_retries: u32,
    pub retry_base_delay_ms: u64,
    pub enable_non_streaming_fallback: bool,
    pub doom_loop_max_retries: u32,
    pub max_tokens_continuations: u32,
    pub pause_turn_continuations: u32,
    pub malformed_tool_retries: u32,
    pub max_overflow_compact_passes: u8,
    pub max_stop_continuations: u32,
    pub emit_raw_frames: bool,
    pub enable_streaming_tool_dispatch: bool,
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
    pub fn validate(&self) -> Result<(), LoopError> {
        let invalid = |detail: String| Err(LoopError::InvalidConfig { detail });
        if self.max_turns == Some(0) {
            return invalid("max_turns must be None or >= 1".to_owned());
        }
        if self.sampler_event_channel_capacity == 0 {
            return invalid("sampler_event_channel_capacity must be >= 1".to_owned());
        }
        if self.retry_base_delay_ms == 0 {
            return invalid("retry_base_delay_ms must be >= 1".to_owned());
        }
        if self.retry_base_delay_ms > MAX_RETRY_BACKOFF_MS {
            return invalid(format!(
                "retry_base_delay_ms ({}) exceeds MAX_RETRY_BACKOFF_MS ({MAX_RETRY_BACKOFF_MS})",
                self.retry_base_delay_ms
            ));
        }
        if self.max_overflow_compact_passes == 0 {
            return invalid("max_overflow_compact_passes must be >= 1".to_owned());
        }
        Ok(())
    }
}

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
            Self::Custom(v) => HostedTool::Custom(v),
        }
    }
}

macro_rules! impl_validated_de {
    ($ty:ident, $raw:ty) => {
        impl<'de> Deserialize<'de> for $ty {
            fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
                Self::try_new(<$raw>::deserialize(d)?).map_err(DeError::custom)
            }
        }
    };
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize)]
#[serde(transparent)]
pub struct OwnedSchemaName(Arc<str>);
impl OwnedSchemaName {
    pub fn try_new(raw: impl Into<Arc<str>>) -> Result<Self, ConfigError> {
        let arc: Arc<str> = raw.into();
        let _v = SchemaName::try_new(arc.as_ref())?;
        Ok(Self(arc))
    }
    #[must_use]
    pub fn as_str(&self) -> &str {
        self.0.as_ref()
    }
    pub fn try_as_borrowed(&self) -> Result<SchemaName<'_>, ConfigError> {
        SchemaName::try_new(self.0.as_ref())
    }
}
impl_validated_de!(OwnedSchemaName, Arc<str>);

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize)]
#[serde(transparent)]
pub struct RequestPath(Arc<str>);
impl RequestPath {
    pub fn try_new(raw: impl Into<Arc<str>>) -> Result<Self, LoopError> {
        let arc: Arc<str> = raw.into();
        if arc.trim().is_empty() {
            return Err(LoopError::InvalidConfig {
                detail: "active_model.request_path must not be blank".to_owned(),
            });
        }
        Ok(Self(arc))
    }
    #[must_use]
    pub fn as_str(&self) -> &str {
        self.0.as_ref()
    }
}
impl_validated_de!(RequestPath, Arc<str>);

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(transparent)]
pub struct OwnedStopSequences(Box<[Arc<str>]>);
impl OwnedStopSequences {
    pub fn try_new(sequences: impl Into<Vec<Arc<str>>>) -> Result<Self, ConfigError> {
        let vec: Vec<Arc<str>> = sequences.into();
        let _v = StopSequences::try_from_arcs(&vec)?;
        Ok(Self(vec.into_boxed_slice()))
    }
    #[must_use]
    pub fn as_slice(&self) -> &[Arc<str>] {
        &self.0
    }
    pub fn try_as_borrowed(&self) -> Result<StopSequences<'_>, ConfigError> {
        StopSequences::try_from_arcs(&self.0)
    }
}
impl_validated_de!(OwnedStopSequences, Vec<Arc<str>>);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum OwnedOutputFormat {
    Text,
    JsonObject,
    JsonSchema {
        name: OwnedSchemaName,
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
                name: name.try_as_borrowed()?,
                description: description.as_deref(),
                schema,
                strict: *strict,
            }),
        }
    }
}

#[derive(Debug)]
pub struct ActiveModelConfig {
    pub window_spec: ModelWindowSpec,
    pub tool_profile: ToolModelProfile,
    pub endpoint: Arc<Endpoint>,
    pub request_path: RequestPath,
    pub extra_headers: Vec<(Arc<str>, Arc<str>)>,
    pub sampler_options: RequestOptions,
    pub reasoning_effort: ReasoningEffort,
    pub reasoning_config: Option<ReasoningConfig>,
    pub temperature: Option<Temperature>,
    pub top_p: Option<TopP>,
    pub text_verbosity: Option<TextVerbosity>,
    pub service_tier: Option<ServiceTier>,
    pub prompt_cache_key: Option<Arc<str>>,
    pub store: Option<bool>,
    pub user_id: Option<Arc<str>>,
    pub container_id: Option<ContainerId>,
    pub hosted_tools: Vec<OwnedHostedTool>,
    pub output_format: Option<OwnedOutputFormat>,
    pub stop_sequences: Option<OwnedStopSequences>,
}
