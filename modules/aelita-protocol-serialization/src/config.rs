//! 协议无关的强类型统一推理请求与零拷贝配置原语。

use std::fmt::Debug;
use std::sync::Arc;

use aelita_json::{
    SchemaDialect, is_valid_json, validate_raw_strict_schema, validate_value_strict_schema,
};
use aelita_protocol::anthropic::types::request::AnthropicRequestOptions;
use aelita_protocol::anthropic::types::tools::{CacheControlEphemeral, Tool as AnthropicTool};
use aelita_protocol::openai::completions::request::ChatCompletionRequestOptions;
use aelita_protocol::openai::responses::request::ResponsesRequestOptions;
use aelita_protocol::openai::responses::tools::{Tool as OpenAiResponsesTool, ToolCallerKind};
use aelita_types::basic_types::{ToolChoice, ToolSpec};
use aelita_types::context::{Context, ConversationItem};
use aelita_types::id::{ContainerId, EndpointUrl, MaxOutputTokens, ModelId, ToolName};
use aelita_types::prompt::SystemPrompt;
use aelita_types::protocol::{ApiProtocol, ReasoningEffort, ReasoningSummary};
use nutype::nutype;
use serde::{
    Deserialize, Serialize, Serializer,
    ser::{Error as SerializeError, SerializeSeq, SerializeStruct},
};
use serde_json::Value;

use crate::error::ConfigError;

#[nutype(
    validate(finite, greater_or_equal = 0.0, less_or_equal = 2.0),
    derive(
        Debug,
        Clone,
        Copy,
        PartialEq,
        PartialOrd,
        Display,
        Into,
        Serialize,
        Deserialize
    )
)]
pub struct Temperature(f64);

#[nutype(
    validate(finite, greater_or_equal = 0.0, less_or_equal = 1.0),
    derive(
        Debug,
        Clone,
        Copy,
        PartialEq,
        PartialOrd,
        Display,
        Into,
        Serialize,
        Deserialize
    )
)]
pub struct TopP(f64);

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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(transparent)]
pub struct SchemaName<'a>(&'a str);

impl<'a> SchemaName<'a> {
    pub fn try_new(raw: &'a str) -> Result<Self, ConfigError> {
        let ok = !raw.is_empty()
            && raw.len() <= 64
            && raw
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-');
        ok.then_some(Self(raw))
            .ok_or(ConfigError::InvalidSchemaName)
    }

    #[must_use]
    pub const fn as_str(self) -> &'a str {
        self.0
    }
}

/// 已通过 [`SchemaName::try_new`] 校验的所有权 Schema 名称；借用转换不可失败且免重复校验。
#[derive(Debug, PartialEq, Eq, Hash, Serialize)]
#[serde(transparent)]
pub struct OwnedSchemaName(Arc<str>);

impl OwnedSchemaName {
    pub fn try_new(raw: impl Into<Arc<str>>) -> Result<Self, ConfigError> {
        let arc: Arc<str> = raw.into();
        let _ = SchemaName::try_new(arc.as_ref())?;
        Ok(Self(arc))
    }

    #[must_use]
    pub fn as_borrowed(&self) -> SchemaName<'_> {
        SchemaName(&self.0)
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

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
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EffortReasoning {
    pub effort: ReasoningLevel,
    pub summary: Option<ReasoningSummary>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BudgetReasoning {
    pub budget_tokens: ThinkingBudget,
    pub summary: Option<ReasoningSummary>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReasoningConfig {
    Disabled,
    Effort(EffortReasoning),
    Budget(BudgetReasoning),
}

impl ReasoningConfig {
    #[must_use]
    pub const fn from_effort(effort: ReasoningEffort, summary: Option<ReasoningSummary>) -> Self {
        let level = match effort {
            ReasoningEffort::None => return Self::Disabled,
            ReasoningEffort::Minimal => ReasoningLevel::Minimal,
            ReasoningEffort::Low => ReasoningLevel::Low,
            ReasoningEffort::Medium => ReasoningLevel::Medium,
            ReasoningEffort::High => ReasoningLevel::High,
            ReasoningEffort::Xhigh => ReasoningLevel::Xhigh,
            ReasoningEffort::Max => ReasoningLevel::Max,
        };
        Self::Effort(EffortReasoning {
            effort: level,
            summary,
        })
    }

    #[must_use]
    pub const fn budget(budget_tokens: ThinkingBudget, summary: Option<ReasoningSummary>) -> Self {
        Self::Budget(BudgetReasoning {
            budget_tokens,
            summary,
        })
    }

    #[must_use]
    pub const fn is_active(self) -> bool {
        match self {
            Self::Disabled => false,
            Self::Effort(_) | Self::Budget(_) => true,
        }
    }
}

pub(crate) const RAW_VALUE_TOKEN: &str = "$serde_json::private::RawValue";

#[derive(Debug, Clone, Copy)]
pub enum ToolSchemaRef<'a> {
    Value(&'a Value),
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
            Self::RawJson(r) => Some(r.len()),
        }
    }

    pub(crate) fn validate_strict<E: SerializeError>(
        self,
        dialect: SchemaDialect,
    ) -> Result<(), E> {
        match self {
            Self::Value(v) => validate_value_strict_schema(v, dialect),
            Self::RawJson(raw) => validate_raw_strict_schema(raw, dialect),
        }
        .map_err(E::custom)
    }
}

pub(crate) struct CheckedSchemaRef<'a>(pub(crate) ToolSchemaRef<'a>, pub(crate) bool);

impl Serialize for CheckedSchemaRef<'_> {
    #[inline]
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self.0 {
            ToolSchemaRef::Value(v) => v.serialize(serializer),
            ToolSchemaRef::RawJson(raw) => {
                if !self.1 && !is_valid_json(raw) {
                    return Err(S::Error::custom("raw tool schema is not valid JSON"));
                }
                let mut s = serializer.serialize_struct(RAW_VALUE_TOKEN, 1)?;
                s.serialize_field(RAW_VALUE_TOKEN, raw)?;
                s.end()
            }
        }
    }
}

impl Serialize for ToolSchemaRef<'_> {
    #[inline]
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        CheckedSchemaRef(*self, false).serialize(serializer)
    }
}

macro_rules! opt_with {
    ($($fn_name:ident ($arg:ident : $ty:ty) => $field:ident),* $(,)?) => {
        $(#[must_use] pub const fn $fn_name(mut self, $arg: $ty) -> Self { self.$field = Some($arg); self })*
    };
}

#[derive(Debug, Clone, Copy)]
pub struct ToolDefinition<'a> {
    pub name: &'a ToolName,
    pub description: Option<&'a str>,
    pub parameters: ToolSchemaRef<'a>,
    pub cache_control: Option<&'a CacheControlEphemeral>,
    pub strict: Option<bool>,
    pub defer_loading: Option<bool>,
    pub allowed_callers: Option<&'a [ToolCallerKind]>,
    pub is_async: Option<bool>,
    pub output_schema: Option<ToolSchemaRef<'a>>,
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
            allowed_callers: None,
            is_async: None,
            output_schema: None,
        }
    }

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
            allowed_callers: None,
            is_async: None,
            output_schema: None,
        }
    }

    #[must_use]
    pub fn from_spec(spec: &'a ToolSpec) -> Self {
        Self::new(&spec.name, spec.description.as_deref(), &spec.parameters)
    }

    opt_with!(
        with_cache_control(cc: &'a CacheControlEphemeral) => cache_control,
        with_strict(s: bool) => strict,
        with_defer_loading(d: bool) => defer_loading,
        with_allowed_callers(callers: &'a [ToolCallerKind]) => allowed_callers,
        with_async(is_async: bool) => is_async,
        with_output_schema(schema: ToolSchemaRef<'a>) => output_schema,
    );
}

// 两个协议都支持 allowed_callers，但只有 direct 通用。按目标协议的取值范围借用原列表。
pub(crate) struct AllowedCallersView<'a> {
    callers: &'a [ToolCallerKind],
    supported: &'static [&'static str],
}

impl<'a> AllowedCallersView<'a> {
    pub(crate) fn project<E: SerializeError>(
        callers: Option<&'a [ToolCallerKind]>,
        supported: &'static [&'static str],
    ) -> Result<Option<Self>, E> {
        let Some(callers) = callers else {
            return Ok(None);
        };
        if callers.is_empty() {
            return Err(E::custom("allowed_callers must contain at least 1 caller"));
        }
        // 原列表非空但全部属于其他协议时，省略字段，避免写出空数组。
        let view = Self { callers, supported };
        let has_supported = view.iter().next().is_some();
        Ok(has_supported.then_some(view))
    }

    fn iter(&self) -> impl Iterator<Item = &ToolCallerKind> {
        self.callers
            .iter()
            .filter(|caller| self.supported.contains(&caller.as_str()))
    }
}

impl Serialize for AllowedCallersView<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_seq(self.iter())
    }
}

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
    ($(deref $ty:ty => [$($gen:tt)*]),* $(,)?) => {
        $(impl<$($gen)*> ToolDefSource for $ty {
            fn tool_len(&self) -> usize { (**self).tool_len() }
            fn tool_at(&self, i: usize) -> ToolDefinition<'_> { (**self).tool_at(i) }
        })*
    };
    ($(slice $ty:ty => [$($gen:tt)*]),* $(,)?) => {
        $(impl<$($gen)*> ToolDefSource for $ty {
            fn tool_len(&self) -> usize { self.as_slice().tool_len() }
            fn tool_at(&self, i: usize) -> ToolDefinition<'_> { self.as_slice().tool_at(i) }
        })*
    };
}
impl_tool_source_deref!(deref Vec<ToolDefinition<'a>> => ['a], deref Vec<ToolSpec> => [], deref &T => [T: ToolDefSource + ?Sized], deref Box<T> => [T: ToolDefSource + ?Sized], deref Arc<T> => [T: ToolDefSource + ?Sized]);
impl_tool_source_deref!(slice [ToolDefinition<'_>; N] => [const N: usize], slice [ToolSpec; N] => [const N: usize]);

pub(crate) fn has_function_named(source: Option<&dyn ToolDefSource>, name: &str) -> bool {
    source
        .is_some_and(|tools| (0..tools.tool_len()).any(|i| tools.tool_at(i).name.as_str() == name))
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum HostedTool<'a> {
    WebSearch,
    CodeExecution,
    Anthropic(&'a AnthropicTool),
    OpenAiResponses(&'a OpenAiResponsesTool),
}

const fn is_forced_tool_choice(choice: Option<&ToolChoice>) -> bool {
    match choice {
        Some(ToolChoice::Required | ToolChoice::Function { .. }) => true,
        Some(ToolChoice::Auto | ToolChoice::None) | None => false,
    }
}

#[derive(Debug, Clone, Copy)]
pub struct ToolsConfig<'a> {
    custom: Option<&'a dyn ToolDefSource>,
    hosted: &'a [HostedTool<'a>],
    choice: Option<&'a ToolChoice>,
    parallel: Option<bool>,
}

impl<'a> ToolsConfig<'a> {
    /// 选择策略可独立于共用工具定义。各协议合并原生工具和历史后再检查可用性。
    pub fn try_new(
        custom: Option<&'a dyn ToolDefSource>,
        hosted: &'a [HostedTool<'a>],
        choice: Option<&'a ToolChoice>,
        parallel: Option<bool>,
    ) -> Result<Self, ConfigError> {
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

    // 判断本协议实际会发出的工具，避免只含其他协议配置时发送空列表。
    pub(crate) fn has_tools_for(self, protocol: ApiProtocol) -> bool {
        self.custom_len() > 0
            || self.hosted.iter().any(|tool| match tool {
                HostedTool::Anthropic(_) => protocol == ApiProtocol::AnthropicMessages,
                HostedTool::OpenAiResponses(_) => protocol == ApiProtocol::OpenAiResponses,
                HostedTool::WebSearch | HostedTool::CodeExecution => {
                    protocol != ApiProtocol::OpenAiChatCompletions
                }
            })
    }

    // 以目标协议合并后的可用工具为准。无工具时忽略附属选项，强制选择仍须可执行。
    pub(crate) fn resolve_selection(
        config: Option<Self>,
        has_tools: bool,
    ) -> Result<Option<Self>, ConfigError> {
        if has_tools {
            return Ok(config);
        }
        if config.is_some_and(|tools| tools.has_forced_choice()) {
            return Err(ConfigError::ForcedToolChoiceWithoutTools);
        }
        Ok(None)
    }

    #[must_use]
    pub const fn has_forced_choice(&self) -> bool {
        is_forced_tool_choice(self.choice)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct JsonSchemaFormat<'a> {
    pub name: SchemaName<'a>,
    pub description: Option<&'a str>,
    pub schema: &'a Value,
    pub strict: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutputFormat<'a> {
    Text,
    JsonObject,
    JsonSchema(JsonSchemaFormat<'a>),
}

impl<'a> OutputFormat<'a> {
    #[must_use]
    pub const fn json_schema(name: SchemaName<'a>, schema: &'a Value) -> Self {
        Self::JsonSchema(JsonSchemaFormat {
            name,
            description: None,
            schema,
            strict: true,
        })
    }
}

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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ServiceTier {
    Auto,
    Standard,
    Flex,
    Scale,
    Priority,
    Fast,
    Ultrafast,
}

#[derive(Debug, Clone, Copy)]
pub enum StopSequences<'a> {
    Strs(&'a [&'a str]),
    Strings(&'a [String]),
    Arcs(&'a [Arc<str>]),
}

fn check_stops<T: AsRef<str>>(slice: &[T]) -> Result<(), ConfigError> {
    (!slice.is_empty() && slice.iter().all(|s| !s.as_ref().is_empty()))
        .then_some(())
        .ok_or(ConfigError::EmptyStopSequences)
}

fn ser_stops<S: Serializer, T: AsRef<str>>(serializer: S, slice: &[T]) -> Result<S::Ok, S::Error> {
    // 公开枚举也可以直接构造，不能把空停止符交给服务端。
    check_stops(slice).map_err(S::Error::custom)?;
    let mut seq = serializer.serialize_seq(Some(slice.len()))?;
    for item in slice {
        seq.serialize_element(item.as_ref())?;
    }
    seq.end()
}

impl<'a> StopSequences<'a> {
    pub fn try_from_strs(slice: &'a [&'a str]) -> Result<Self, ConfigError> {
        check_stops(slice)?;
        Ok(Self::Strs(slice))
    }

    pub fn try_from_strings(slice: &'a [String]) -> Result<Self, ConfigError> {
        check_stops(slice)?;
        Ok(Self::Strings(slice))
    }

    pub fn try_from_arcs(slice: &'a [Arc<str>]) -> Result<Self, ConfigError> {
        check_stops(slice)?;
        Ok(Self::Arcs(slice))
    }

    #[must_use]
    pub fn len(self) -> usize {
        match self {
            Self::Strs(s) => s.len(),
            Self::Strings(s) => s.len(),
            Self::Arcs(s) => s.len(),
        }
    }

    #[must_use]
    pub fn is_empty(self) -> bool {
        self.len() == 0
    }

    pub(crate) fn iter(self) -> impl Iterator<Item = &'a str> {
        (0..self.len()).map(move |index| match self {
            Self::Strs(items) => items[index],
            Self::Strings(items) => items[index].as_str(),
            Self::Arcs(items) => items[index].as_ref(),
        })
    }
}

impl Serialize for StopSequences<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match *self {
            Self::Strs(s) => ser_stops(serializer, s),
            Self::Strings(s) => ser_stops(serializer, s),
            Self::Arcs(s) => ser_stops(serializer, s),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct WebSocketMetadata<'a> {
    pub session_id: &'a str,
    pub thread_id: &'a str,
    #[serde(rename = "x-codex-turn-state", skip_serializing_if = "Option::is_none")]
    pub turn_state: Option<&'a str>,
}

#[derive(Debug, Clone, Copy)]
pub struct WebSocketFrame<'a> {
    pub delta_items: &'a [ConversationItem],
    pub previous_response_id: Option<&'a str>,
    pub metadata: Option<WebSocketMetadata<'a>>,
    pub generate: Option<bool>,
    pub stream_id: Option<&'a str>,
}

#[derive(Debug, Clone, Copy, Default)]
pub enum RequestMode<'a> {
    #[default]
    Standard,
    Compact,
    CompactTrigger,
    WebSocket(WebSocketFrame<'a>),
}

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
    pub anthropic: Option<&'a AnthropicRequestOptions>,
    pub openai_chat_completions: Option<&'a ChatCompletionRequestOptions>,
    pub openai_responses: Option<&'a ResponsesRequestOptions>,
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
            anthropic: None,
            openai_chat_completions: None,
            openai_responses: None,
        }
    }

    #[must_use]
    pub const fn with_stream(mut self, stream: bool) -> Self {
        self.stream = stream;
        self
    }

    opt_with! {
        with_system(v: &'a SystemPrompt) => system,
        with_tools(v: ToolsConfig<'a>) => tools,
        with_temperature(v: Temperature) => temperature,
        with_top_p(v: TopP) => top_p,
        with_stop_sequences(v: StopSequences<'a>) => stop_sequences,
        with_reasoning(v: ReasoningConfig) => reasoning,
        with_output_format(v: &'a OutputFormat<'a>) => output_format,
        with_text_verbosity(v: TextVerbosity) => text_verbosity,
        with_service_tier(v: ServiceTier) => service_tier,
        with_prompt_cache_key(v: &'a str) => prompt_cache_key,
        with_store(v: bool) => store,
        with_user_id(v: &'a str) => user_id,
        with_container_id(v: &'a ContainerId) => container_id,
        with_endpoint_url(v: &'a EndpointUrl) => endpoint_url,
        with_anthropic(v: &'a AnthropicRequestOptions) => anthropic,
        with_openai_chat_completions(v: &'a ChatCompletionRequestOptions) => openai_chat_completions,
        with_openai_responses(v: &'a ResponsesRequestOptions) => openai_responses,
    }
}

#[derive(Debug, Clone, Copy)]
pub struct SerializationRequest<'a> {
    pub items: &'a [ConversationItem],
    pub config: &'a InferenceConfig<'a>,
    pub mode: RequestMode<'a>,
}

impl<'a> SerializationRequest<'a> {
    #[must_use]
    pub fn new(context: &'a Context, config: &'a InferenceConfig<'a>) -> Self {
        Self::from_items(context.conversations(), config)
    }

    #[must_use]
    pub const fn from_items(
        items: &'a [ConversationItem],
        config: &'a InferenceConfig<'a>,
    ) -> Self {
        Self {
            items,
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
