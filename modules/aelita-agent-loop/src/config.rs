//! `AgentLoop` 静态运行策略配置、当前生效模型快照与默认常量。

use crate::error::LoopError;
use aelita_compaction::ModelWindowSpec;
use aelita_hooks::DEFAULT_MAX_STOP_CONTINUATIONS;
use aelita_protocol_serialization::{
    ConfigError, HostedTool, OutputFormat, ReasoningConfig, SchemaName, ServiceTier, StopSequences,
    Temperature, TextVerbosity, TopP,
};
use aelita_sampler::{Endpoint, MAX_RETRY_AFTER_SECS, RequestOptions};
use aelita_tools::ToolModelProfile;
use aelita_types::{id::ContainerId, protocol::ReasoningEffort};
use serde::Serialize;
use serde_json::Value;
use std::sync::Arc;

pub const MAX_RETRY_BACKOFF_MS: u64 = 60_000;
pub const MAX_RETRY_AFTER_WAIT_MS: u64 = MAX_RETRY_AFTER_SECS * 1_000;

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
            max_turns: Some(100),
            stream_max_retries: 3,
            overloaded_max_retries: 5,
            retry_base_delay_ms: 1_000,
            enable_non_streaming_fallback: true,
            doom_loop_max_retries: 2,
            max_tokens_continuations: 3,
            pause_turn_continuations: 16,
            malformed_tool_retries: 2,
            max_overflow_compact_passes: 10,
            max_stop_continuations: DEFAULT_MAX_STOP_CONTINUATIONS,
            emit_raw_frames: false,
            enable_streaming_tool_dispatch: true,
            sampler_event_channel_capacity: 256,
        }
    }
}

impl AgentLoopConfig {
    pub fn validate(&self) -> Result<(), LoopError> {
        let bad = if self.max_turns == Some(0) {
            "max_turns must be None or >= 1"
        } else if self.sampler_event_channel_capacity == 0 {
            "sampler_event_channel_capacity must be >= 1"
        } else if self.retry_base_delay_ms == 0 || self.retry_base_delay_ms > MAX_RETRY_BACKOFF_MS {
            "retry_base_delay_ms must be in 1..=MAX_RETRY_BACKOFF_MS"
        } else if self.max_overflow_compact_passes == 0 {
            "max_overflow_compact_passes must be >= 1"
        } else {
            return Ok(());
        };
        Err(LoopError::InvalidConfig {
            detail: bad.to_owned(),
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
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
            Self::Custom(val) => HostedTool::Custom(val),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize)]
#[serde(transparent)]
pub struct OwnedSchemaName(Arc<str>);

impl OwnedSchemaName {
    pub fn try_new(raw: impl Into<Arc<str>>) -> Result<Self, ConfigError> {
        let val = raw.into();
        let _ok = SchemaName::try_new(&val)?;
        Ok(Self(val))
    }

    pub fn try_as_borrowed(&self) -> Result<SchemaName<'_>, ConfigError> {
        SchemaName::try_new(&self.0)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(transparent)]
pub struct OwnedStopSequences(pub(crate) Box<[Arc<str>]>);

impl OwnedStopSequences {
    pub fn try_new(raw: impl Into<Vec<Arc<str>>>) -> Result<Self, ConfigError> {
        let val = raw.into();
        let _ok = StopSequences::try_from_arcs(&val)?;
        Ok(Self(val.into_boxed_slice()))
    }

    pub fn try_as_borrowed(&self) -> Result<StopSequences<'_>, ConfigError> {
        Ok(StopSequences::Arcs(&self.0))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct RequestPath(Arc<str>);

impl RequestPath {
    pub fn try_new(raw: impl Into<Arc<str>>) -> Result<Self, LoopError> {
        let arc = raw.into();
        (!arc.trim().is_empty())
            .then_some(Self(arc))
            .ok_or_else(|| LoopError::InvalidConfig {
                detail: "request_path must not be blank".to_owned(),
            })
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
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
