//! 协议无关的强类型统一推理请求与零拷贝配置原语。

use std::fmt::Debug;
use std::sync::Arc;

use aelita_types::anthropic::CacheControl;
use aelita_types::basic_types::{ToolChoice, ToolSpec};
use aelita_types::context::{Context, ConversationItem};
use aelita_types::id::{ContainerId, EndpointUrl, MaxOutputTokens, ModelId, ToolName};
use aelita_types::prompt::SystemPrompt;
use aelita_types::protocol::{ReasoningEffort, ReasoningSummary};
use nutype::nutype;
use serde::{
    Deserialize, Serialize, Serializer,
    ser::{Error as SerializeError, SerializeSeq, SerializeStruct},
};
use serde_json::Value;

use crate::error::ConfigError;
use crate::fast_json::is_valid_json;

/// 采样温度（有限浮点数，`0.0..=2.0`）。
#[nutype(
    validate(finite, greater_or_equal = 0.0, less_or_equal = 2.0),
    derive(Debug, Clone, Copy, PartialEq, PartialOrd, Display, Into, Serialize, Deserialize)
)]
pub struct Temperature(f64);

/// 核采样阈值（有限浮点数，`0.0..=1.0`）。
#[nutype(
    validate(finite, greater_or_equal = 0.0, less_or_equal = 1.0),
    derive(Debug, Clone, Copy, PartialEq, PartialOrd, Display, Into, Serialize, Deserialize)
)]
pub struct TopP(f64);

/// 手动思考 token 预算（协议下限 `>= 1024`）。
#[nutype(
    validate(greater_or_equal = 1024),
    derive(
        Debug,
        Clone,
        Copy,
        PartialEq,
        Eq,
        PartialOrd,
        Ord,
        Hash,
        Display,
        Into,
        Serialize,
        Deserialize
    )
)]
pub struct ThinkingBudget(u32);

/// 合法结构化输出 Schema 名称（`1..=64` ASCII 字母、数字、`_` 或 `-`），构造期校验、零分配借用。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(transparent)]
pub struct SchemaName<'a>(&'a str);

impl<'a> SchemaName<'a> {
    /// 校验并构造借用 Schema 名称。
    ///
    /// # Errors
    ///
    /// 名称为空、超过 64 字节或包含非法字符时返回 [`ConfigError::InvalidSchemaName`]。
    pub fn try_new(raw: &'a str) -> Result<Self, ConfigError> {
        let valid = !raw.is_empty()
            && raw.len() <= 64
            && raw
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-');
        valid.then_some(Self(raw)).ok_or(ConfigError::InvalidSchemaName)
    }

    #[must_use]
    pub const fn as_str(self) -> &'a str {
        self.0
    }
}

/// 激活态推理强度档位（排除 `None`，与 [`ReasoningConfig::Disabled`] 正交）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ReasoningLevel {
    Minimal,
    Low,
    Medium,
    High,
    Xhigh,
    Max,
}

impl ReasoningLevel {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Minimal => "minimal",
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::Xhigh => "xhigh",
            Self::Max => "max",
        }
    }

    #[must_use]
    pub const fn to_anthropic_effort(self) -> Option<&'static str> {
        match self {
            Self::Minimal => None,
            Self::Low | Self::Medium | Self::High | Self::Xhigh | Self::Max => Some(self.as_str()),
        }
    }
}

/// 跨协议统一推理配置（和类型消除 disabled / effort / budget 的互斥组合）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReasoningConfig {
    /// 显式关闭推理/思考。
    Disabled,
    /// 自适应推理档位与可选摘要展示策略。
    Effort {
        effort: ReasoningLevel,
        summary: Option<ReasoningSummary>,
    },
    /// 显式思考 token 预算与可选摘要展示策略。
    Budget {
        budget_tokens: ThinkingBudget,
        summary: Option<ReasoningSummary>,
    },
}

impl ReasoningConfig {
    /// 从统一 [`ReasoningEffort`] 与可选 [`ReasoningSummary`] 构造推理配置。
    #[must_use]
    pub const fn from_effort(effort: ReasoningEffort, summary: Option<ReasoningSummary>) -> Self {
        match effort {
            ReasoningEffort::None => Self::Disabled,
            ReasoningEffort::Minimal => Self::Effort {
                effort: ReasoningLevel::Minimal,
                summary,
            },
            ReasoningEffort::Low => Self::Effort {
                effort: ReasoningLevel::Low,
                summary,
            },
            ReasoningEffort::Medium => Self::Effort {
                effort: ReasoningLevel::Medium,
                summary,
            },
            ReasoningEffort::High => Self::Effort {
                effort: ReasoningLevel::High,
                summary,
            },
            ReasoningEffort::Xhigh => Self::Effort {
                effort: ReasoningLevel::Xhigh,
                summary,
            },
            ReasoningEffort::Max => Self::Effort {
                effort: ReasoningLevel::Max,
                summary,
            },
        }
    }

    #[must_use]
    pub const fn budget(budget_tokens: ThinkingBudget, summary: Option<ReasoningSummary>) -> Self {
        Self::Budget {
            budget_tokens,
            summary,
        }
    }

    #[must_use]
    pub const fn is_active(self) -> bool {
        matches!(self, Self::Effort { .. } | Self::Budget { .. })
    }
}

/// `serde_json::value::RawValue` 内部协议标记，与 `FastJsonSerializer` 共用零拷贝直写通道。
pub(crate) const RAW_VALUE_TOKEN: &str = "$serde_json::private::RawValue";

/// 零拷贝工具参数 Schema 引用。
#[derive(Debug, Clone, Copy)]
pub enum ToolSchemaRef<'a> {
    /// 借用内存中的 `serde_json::Value`。
    Value(&'a Value),
    /// 借用已预编码并校验合法的紧凑 UTF-8 JSON 字节切片（直通单次 `memcpy`）。
    RawJson(&'a str),
}

impl<'a> ToolSchemaRef<'a> {
    #[must_use]
    pub const fn as_value(self) -> Option<&'a Value> {
        match self {
            Self::Value(v) => Some(v),
            Self::RawJson(_) => None,
        }
    }

    #[must_use]
    pub const fn raw_len(self) -> Option<usize> {
        match self {
            Self::Value(_) => None,
            Self::RawJson(raw) => Some(raw.len()),
        }
    }

    /// 校验 Schema（`Value` 零分配直验；`RawJson` 仅在开启 `strict: true` 时解析并执行同等校验）。
    pub(crate) fn validate_with<E, F>(self, validator: F) -> Result<(), E>
    where
        E: SerializeError,
        F: FnOnce(&Value) -> Result<(), E>,
    {
        match self {
            Self::Value(value) => validator(value),
            Self::RawJson(raw) => {
                let parsed: Value = serde_json::from_str(raw).map_err(|err| {
                    E::custom(format!("invalid raw tool schema JSON: {err}"))
                })?;
                validator(&parsed)
            }
        }
    }
}

impl Serialize for ToolSchemaRef<'_> {
    #[inline]
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Value(value) => value.serialize(serializer),
            Self::RawJson(raw) => {
                if !is_valid_json(raw) {
                    return Err(S::Error::custom("raw tool schema is not valid JSON"));
                }
                let mut s = serializer.serialize_struct(RAW_VALUE_TOKEN, 1)?;
                s.serialize_field(RAW_VALUE_TOKEN, raw)?;
                s.end()
            }
        }
    }
}

/// 零拷贝单条工具定义借用视图。
#[derive(Debug, Clone, Copy)]
pub struct ToolDefinition<'a> {
    pub name: &'a ToolName,
    pub description: Option<&'a str>,
    pub parameters: ToolSchemaRef<'a>,
    pub cache_control: Option<&'a CacheControl>,
    pub strict: Option<bool>,
    pub defer_loading: Option<bool>,
}

impl<'a> ToolDefinition<'a> {
    #[must_use]
    pub const fn new(
        name: &'a ToolName,
        description: Option<&'a str>,
        parameters: &'a Value,
    ) -> Self {
        Self {
            name,
            description,
            parameters: ToolSchemaRef::Value(parameters),
            cache_control: None,
            strict: None,
            defer_loading: None,
        }
    }

    /// 以预编码紧凑 JSON Schema 构造零拷贝工具定义。
    #[must_use]
    pub const fn from_raw_schema(
        name: &'a ToolName,
        description: Option<&'a str>,
        raw_schema: &'a str,
    ) -> Self {
        Self {
            name,
            description,
            parameters: ToolSchemaRef::RawJson(raw_schema),
            cache_control: None,
            strict: None,
            defer_loading: None,
        }
    }

    #[must_use]
    pub const fn with_cache_control(mut self, cache_control: &'a CacheControl) -> Self {
        self.cache_control = Some(cache_control);
        self
    }

    #[must_use]
    pub const fn with_strict(mut self, strict: bool) -> Self {
        self.strict = Some(strict);
        self
    }

    #[must_use]
    pub const fn with_defer_loading(mut self, defer_loading: bool) -> Self {
        self.defer_loading = Some(defer_loading);
        self
    }

    #[must_use]
    pub fn from_spec(spec: &'a ToolSpec) -> Self {
        Self {
            name: &spec.name,
            description: spec.description.as_deref(),
            parameters: ToolSchemaRef::Value(&spec.parameters),
            cache_control: None,
            strict: None,
            defer_loading: None,
        }
    }
}

/// 按索引零拷贝借用工具列表的数据源接口。
pub trait ToolDefSource: Send + Sync + Debug {
    fn tool_len(&self) -> usize;
    fn tool_at(&self, index: usize) -> ToolDefinition<'_>;
}

impl ToolDefSource for [ToolDefinition<'_>] {
    fn tool_len(&self) -> usize {
        self.len()
    }

    fn tool_at(&self, index: usize) -> ToolDefinition<'_> {
        self[index]
    }
}

impl ToolDefSource for [ToolSpec] {
    fn tool_len(&self) -> usize {
        self.len()
    }

    fn tool_at(&self, index: usize) -> ToolDefinition<'_> {
        ToolDefinition::from_spec(&self[index])
    }
}

macro_rules! impl_tool_source_deref {
    ($($ty:ty => [$($gen:tt)*]),* $(,)?) => {
        $(
            impl<$($gen)*> ToolDefSource for $ty {
                fn tool_len(&self) -> usize {
                    (**self).tool_len()
                }

                fn tool_at(&self, index: usize) -> ToolDefinition<'_> {
                    (**self).tool_at(index)
                }
            }
        )*
    };
}

impl_tool_source_deref!(
    Vec<ToolDefinition<'a>> => ['a],
    Vec<ToolSpec> => [],
    &T => [T: ToolDefSource + ?Sized],
    Box<T> => [T: ToolDefSource + ?Sized],
    Arc<T> => [T: ToolDefSource + ?Sized],
);

impl<const N: usize> ToolDefSource for [ToolDefinition<'_>; N] {
    fn tool_len(&self) -> usize {
        N
    }

    fn tool_at(&self, index: usize) -> ToolDefinition<'_> {
        self[index]
    }
}

impl<const N: usize> ToolDefSource for [ToolSpec; N] {
    fn tool_len(&self) -> usize {
        N
    }

    fn tool_at(&self, index: usize) -> ToolDefinition<'_> {
        ToolDefinition::from_spec(&self[index])
    }
}

/// 跨协议统一的服务端托管内置工具声明。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostedTool<'a> {
    WebSearch,
    CodeExecution,
    Custom(&'a Value),
}

/// 跨协议统一工具配置（构造期绑定工具定义与选择策略，保证强制 `tool_choice` 必有工具）。
#[derive(Debug, Clone, Copy)]
pub struct ToolsConfig<'a> {
    custom: Option<&'a dyn ToolDefSource>,
    hosted: &'a [HostedTool<'a>],
    choice: Option<&'a ToolChoice>,
    parallel: Option<bool>,
}

impl<'a> ToolsConfig<'a> {
    /// 构造工具配置并校验强制选择策略与工具非空约束。
    ///
    /// # Errors
    ///
    /// 当 `choice` 为 `Required` 或 `Function` 且自定义/托管工具总数均为 0 时返回
    /// [`ConfigError::ForcedToolChoiceWithoutTools`]。
    pub fn try_new(
        custom: Option<&'a dyn ToolDefSource>,
        hosted: &'a [HostedTool<'a>],
        choice: Option<&'a ToolChoice>,
        parallel: Option<bool>,
    ) -> Result<Self, ConfigError> {
        let total = custom.map_or(0, ToolDefSource::tool_len) + hosted.len();
        if matches!(
            choice,
            Some(ToolChoice::Required | ToolChoice::Function { .. })
        ) && total == 0
        {
            return Err(ConfigError::ForcedToolChoiceWithoutTools);
        }
        Ok(Self {
            custom,
            hosted,
            choice,
            parallel,
        })
    }

    #[must_use]
    pub fn from_custom(custom: &'a dyn ToolDefSource) -> Self {
        Self {
            custom: Some(custom),
            hosted: &[],
            choice: None,
            parallel: None,
        }
    }

    #[must_use]
    pub const fn from_hosted(hosted: &'a [HostedTool<'a>]) -> Self {
        Self {
            custom: None,
            hosted,
            choice: None,
            parallel: None,
        }
    }

    #[must_use]
    pub fn custom_len(&self) -> usize {
        self.custom.map_or(0, ToolDefSource::tool_len)
    }

    #[must_use]
    pub const fn hosted_len(&self) -> usize {
        self.hosted.len()
    }

    #[must_use]
    pub fn total_len(&self) -> usize {
        self.custom_len() + self.hosted.len()
    }

    #[must_use]
    pub const fn custom(&self) -> Option<&'a dyn ToolDefSource> {
        self.custom
    }

    #[must_use]
    pub const fn hosted(&self) -> &'a [HostedTool<'a>] {
        self.hosted
    }

    #[must_use]
    pub const fn choice(&self) -> Option<&'a ToolChoice> {
        self.choice
    }

    #[must_use]
    pub const fn parallel(&self) -> Option<bool> {
        self.parallel
    }

    #[must_use]
    pub const fn has_forced_choice(&self) -> bool {
        matches!(
            self.choice,
            Some(ToolChoice::Required | ToolChoice::Function { .. })
        )
    }
}

/// 跨协议统一的结构化输出格式约束。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutputFormat<'a> {
    Text,
    JsonObject,
    JsonSchema {
        name: SchemaName<'a>,
        description: Option<&'a str>,
        schema: &'a Value,
        strict: bool,
    },
}

impl<'a> OutputFormat<'a> {
    #[must_use]
    pub const fn json_schema(name: SchemaName<'a>, schema: &'a Value) -> Self {
        Self::JsonSchema {
            name,
            description: None,
            schema,
            strict: true,
        }
    }
}

/// 响应文本详略程度。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TextVerbosity {
    Low,
    Medium,
    High,
}

impl TextVerbosity {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
        }
    }
}

/// 跨协议统一服务等级。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ServiceTier {
    Auto,
    Standard,
    Flex,
    Priority,
    Fast,
}

/// 非空零拷贝停止序列切片视图（构造期保证非空）。
#[derive(Debug, Clone, Copy)]
pub enum StopSequences<'a> {
    Strs(&'a [&'a str]),
    Strings(&'a [String]),
    Arcs(&'a [Arc<str>]),
}

impl<'a> StopSequences<'a> {
    /// 从 `&[&str]` 构造非空停止序列。
    ///
    /// # Errors
    ///
    /// 切片为空或含空字符串时返回 [`ConfigError::EmptyStopSequences`]。
    pub fn try_from_strs(slice: &'a [&'a str]) -> Result<Self, ConfigError> {
        (!slice.is_empty() && slice.iter().all(|s| !s.is_empty()))
            .then_some(Self::Strs(slice))
            .ok_or(ConfigError::EmptyStopSequences)
    }

    /// 从 `&[String]` 构造非空停止序列。
    ///
    /// # Errors
    ///
    /// 切片为空或含空字符串时返回 [`ConfigError::EmptyStopSequences`]。
    pub fn try_from_strings(slice: &'a [String]) -> Result<Self, ConfigError> {
        (!slice.is_empty() && slice.iter().all(|s| !s.is_empty()))
            .then_some(Self::Strings(slice))
            .ok_or(ConfigError::EmptyStopSequences)
    }

    /// 从 `&[Arc<str>]` 构造非空停止序列。
    ///
    /// # Errors
    ///
    /// 切片为空或含空字符串时返回 [`ConfigError::EmptyStopSequences`]。
    pub fn try_from_arcs(slice: &'a [Arc<str>]) -> Result<Self, ConfigError> {
        (!slice.is_empty() && slice.iter().all(|s| !s.is_empty()))
            .then_some(Self::Arcs(slice))
            .ok_or(ConfigError::EmptyStopSequences)
    }

    #[must_use]
    pub fn len(self) -> usize {
        match self {
            Self::Strs(slice) => slice.len(),
            Self::Strings(slice) => slice.len(),
            Self::Arcs(slice) => slice.len(),
        }
    }

    #[must_use]
    pub fn is_empty(self) -> bool {
        self.len() == 0
    }
}

impl Serialize for StopSequences<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut seq = serializer.serialize_seq(Some(self.len()))?;
        match *self {
            Self::Strs(slice) => {
                for item in slice {
                    seq.serialize_element(item)?;
                }
            }
            Self::Strings(slice) => {
                for item in slice {
                    seq.serialize_element(item.as_str())?;
                }
            }
            Self::Arcs(slice) => {
                for item in slice {
                    seq.serialize_element(item.as_ref())?;
                }
            }
        }
        seq.end()
    }
}

/// 增量请求路由元数据。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct WebSocketMetadata<'a> {
    pub session_id: &'a str,
    pub thread_id: &'a str,
    #[serde(rename = "x-codex-turn-state", skip_serializing_if = "Option::is_none")]
    pub turn_state: Option<&'a str>,
}

/// 增量请求帧载荷。
#[derive(Debug, Clone, Copy)]
pub struct WebSocketFrame<'a> {
    pub delta_items: &'a [ConversationItem],
    pub previous_response_id: Option<&'a str>,
    pub metadata: Option<WebSocketMetadata<'a>>,
}

/// 统一请求形态。
#[derive(Debug, Clone, Copy, Default)]
pub enum RequestMode<'a> {
    #[default]
    Standard,
    Compact,
    CompactTrigger,
    WebSocket(WebSocketFrame<'a>),
}

/// 协议无关的强类型统一推理参数配置（全借用 `Copy` 视图）。
#[derive(Debug, Clone, Copy)]
pub struct InferenceConfig<'a> {
    pub model: &'a ModelId,
    pub max_tokens: MaxOutputTokens,
    pub stream: bool,
    pub system: Option<&'a SystemPrompt>,
    pub tools: Option<ToolsConfig<'a>>,
    pub temperature: Option<Temperature>,
    pub top_p: Option<TopP>,
    pub stop_sequences: Option<StopSequences<'a>>,
    pub reasoning: Option<ReasoningConfig>,
    pub output_format: Option<&'a OutputFormat<'a>>,
    pub text_verbosity: Option<TextVerbosity>,
    pub service_tier: Option<ServiceTier>,
    pub prompt_cache_key: Option<&'a str>,
    pub store: Option<bool>,
    pub user_id: Option<&'a str>,
    pub container_id: Option<&'a ContainerId>,
    pub endpoint_url: Option<&'a EndpointUrl>,
}

impl<'a> InferenceConfig<'a> {
    #[must_use]
    pub const fn new(model: &'a ModelId, max_tokens: MaxOutputTokens) -> Self {
        Self {
            model,
            max_tokens,
            stream: true,
            system: None,
            tools: None,
            temperature: None,
            top_p: None,
            stop_sequences: None,
            reasoning: None,
            output_format: None,
            text_verbosity: None,
            service_tier: None,
            prompt_cache_key: None,
            store: None,
            user_id: None,
            container_id: None,
            endpoint_url: None,
        }
    }

    #[must_use]
    pub const fn with_stream(mut self, stream: bool) -> Self {
        self.stream = stream;
        self
    }

    #[must_use]
    pub const fn with_system(mut self, system: &'a SystemPrompt) -> Self {
        self.system = Some(system);
        self
    }

    #[must_use]
    pub const fn with_tools(mut self, tools: ToolsConfig<'a>) -> Self {
        self.tools = Some(tools);
        self
    }

    #[must_use]
    pub const fn with_temperature(mut self, temperature: Temperature) -> Self {
        self.temperature = Some(temperature);
        self
    }

    #[must_use]
    pub const fn with_top_p(mut self, top_p: TopP) -> Self {
        self.top_p = Some(top_p);
        self
    }

    #[must_use]
    pub const fn with_stop_sequences(mut self, stop_sequences: StopSequences<'a>) -> Self {
        self.stop_sequences = Some(stop_sequences);
        self
    }

    #[must_use]
    pub const fn with_reasoning(mut self, reasoning: ReasoningConfig) -> Self {
        self.reasoning = Some(reasoning);
        self
    }

    #[must_use]
    pub const fn with_output_format(mut self, output_format: &'a OutputFormat<'a>) -> Self {
        self.output_format = Some(output_format);
        self
    }

    #[must_use]
    pub const fn with_text_verbosity(mut self, verbosity: TextVerbosity) -> Self {
        self.text_verbosity = Some(verbosity);
        self
    }

    #[must_use]
    pub const fn with_service_tier(mut self, service_tier: ServiceTier) -> Self {
        self.service_tier = Some(service_tier);
        self
    }

    #[must_use]
    pub const fn with_prompt_cache_key(mut self, key: &'a str) -> Self {
        self.prompt_cache_key = Some(key);
        self
    }

    #[must_use]
    pub const fn with_store(mut self, store: bool) -> Self {
        self.store = Some(store);
        self
    }

    #[must_use]
    pub const fn with_user_id(mut self, user_id: &'a str) -> Self {
        self.user_id = Some(user_id);
        self
    }

    #[must_use]
    pub const fn with_container_id(mut self, container_id: &'a ContainerId) -> Self {
        self.container_id = Some(container_id);
        self
    }

    #[must_use]
    pub const fn with_endpoint_url(mut self, endpoint_url: &'a EndpointUrl) -> Self {
        self.endpoint_url = Some(endpoint_url);
        self
    }
}

/// 统一序列化输入载体：仅持有对 `Context` 与统一推理配置的只读借用。
#[derive(Debug, Clone, Copy)]
pub struct SerializationRequest<'a> {
    pub context: &'a Context,
    pub config: &'a InferenceConfig<'a>,
    pub mode: RequestMode<'a>,
}

impl<'a> SerializationRequest<'a> {
    #[must_use]
    pub const fn new(context: &'a Context, config: &'a InferenceConfig<'a>) -> Self {
        Self {
            context,
            config,
            mode: RequestMode::Standard,
        }
    }

    #[must_use]
    pub const fn with_mode(mut self, mode: RequestMode<'a>) -> Self {
        self.mode = mode;
        self
    }
}
