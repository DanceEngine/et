//! `OpenAI` Chat Completions API (`/v1/chat/completions`) 零拷贝直写视图。

mod assistant;
mod messages;
mod validate;

use std::collections::BTreeMap;

use aelita_protocol::openai::completions::request::{
    ChatCompletionAudioParam, ChatCompletionPredictionContent, ChatCompletionStreamOptions,
    ChatModality, ChatModerationConfig, ChatPromptCacheOptions, ChatPromptCacheRetention,
    ChatReasoningEffort, ChatServiceTier, ChatVerbosity, CreateChatCompletionRequest,
    MAX_STOP_SEQUENCES, StopParam, WebSearchOptions,
};
use aelita_protocol::openai::completions::tools::{
    ChatCompletionTool, ChatCompletionToolChoice, ChatResponseFormat, LegacyFunctionCallOption,
    LegacyFunctionDefinition,
};
use aelita_protocol::openai::utils::WireNumber;
use aelita_types::basic_types::ToolChoice;
use aelita_types::id::MaxOutputTokens;
use serde::{
    Serialize, Serializer,
    ser::{Error as SerializeError, SerializeSeq},
};

use crate::common::non_blank;
use crate::config::{
    CheckedSchemaRef, EffortReasoning, HostedTool, JsonSchemaFormat, OutputFormat, ReasoningConfig,
    ReasoningLevel, RequestMode, SerializationRequest, ServiceTier, StopSequences, TextVerbosity,
    ToolDefSource, ToolDefinition, ToolSchemaRef,
};
use crate::json_schema::{SchemaDialect, validate_raw_json_object};
use crate::openai_common::{OpenAiJsonSchemaPayload, validate_openai_output_format};

use messages::{ChatMessagesBody, OpenAIMessagesView, validate_and_check_chat_items};
use validate::{is_valid_openai_tool_name, validate_create_request, validate_request_options};

pub(crate) struct OpenAICompletionView<'a> {
    pub(crate) req: &'a SerializationRequest<'a>,
}

#[derive(Clone, Copy)]
pub struct CreateChatCompletionRequestView<'a> {
    request: &'a CreateChatCompletionRequest,
}

impl<'a> CreateChatCompletionRequestView<'a> {
    #[must_use]
    pub const fn new(request: &'a CreateChatCompletionRequest) -> Self {
        Self { request }
    }
}

impl Serialize for CreateChatCompletionRequestView<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        validate_create_request::<S::Error>(self.request)?;
        self.request.serialize(serializer)
    }
}

#[derive(Serialize)]
#[serde(untagged)]
enum ChatToolsBody<'a> {
    Projected(OpenAIToolSeqView<'a>),
    Typed(&'a [ChatCompletionTool]),
}

#[derive(Serialize)]
#[serde(untagged)]
enum ChatToolChoiceBody<'a> {
    Projected(OpenAIToolChoiceView<'a>),
    Typed(&'a ChatCompletionToolChoice),
}

#[derive(Serialize)]
#[serde(untagged)]
enum ChatStopBody<'a> {
    Projected(StopSequences<'a>),
    Typed(&'a StopParam),
}

#[derive(Serialize)]
#[serde(untagged)]
enum ChatResponseFormatBody<'a> {
    Projected(ChatResponseFormatView<'a>),
    Typed(&'a ChatResponseFormat),
}

#[derive(Serialize)]
struct ChatCompletionPayload<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    service_tier: Option<ChatServiceTier>,
    model: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    max_completion_tokens: Option<MaxOutputTokens>,
    #[serde(skip_serializing_if = "Option::is_none")]
    max_tokens: Option<u64>,
    stream: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    stream_options: Option<ChatCompletionStreamOptions>,
    messages: OpenAIMessagesView<'a>,
    #[serde(skip_serializing_if = "Option::is_none")]
    audio: Option<&'a ChatCompletionAudioParam>,
    #[serde(skip_serializing_if = "Option::is_none")]
    frequency_penalty: Option<WireNumber>,
    #[serde(skip_serializing_if = "Option::is_none")]
    function_call: Option<&'a LegacyFunctionCallOption>,
    #[serde(skip_serializing_if = "Option::is_none")]
    functions: Option<&'a [LegacyFunctionDefinition]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    logit_bias: Option<&'a BTreeMap<String, WireNumber>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    logprobs: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    metadata: Option<&'a BTreeMap<String, String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    modalities: Option<&'a [ChatModality]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    moderation: Option<&'a ChatModerationConfig>,
    #[serde(skip_serializing_if = "Option::is_none")]
    n: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tools: Option<ChatToolsBody<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_choice: Option<ChatToolChoiceBody<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    parallel_tool_calls: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    prediction: Option<&'a ChatCompletionPredictionContent>,
    #[serde(skip_serializing_if = "Option::is_none")]
    presence_penalty: Option<WireNumber>,
    #[serde(skip_serializing_if = "Option::is_none")]
    temperature: Option<WireNumber>,
    #[serde(skip_serializing_if = "Option::is_none")]
    top_logprobs: Option<u8>,
    #[serde(skip_serializing_if = "Option::is_none")]
    top_p: Option<WireNumber>,
    #[serde(skip_serializing_if = "Option::is_none")]
    stop: Option<ChatStopBody<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    response_format: Option<ChatResponseFormatBody<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    safety_identifier: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    seed: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    verbosity: Option<ChatVerbosity>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reasoning_effort: Option<ChatReasoningEffort>,
    #[serde(skip_serializing_if = "Option::is_none")]
    store: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    prompt_cache_key: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    prompt_cache_options: Option<ChatPromptCacheOptions>,
    #[serde(skip_serializing_if = "Option::is_none")]
    prompt_cache_retention: Option<ChatPromptCacheRetention>,
    #[serde(skip_serializing_if = "Option::is_none")]
    user: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    web_search_options: Option<&'a WebSearchOptions>,
}

const fn map_service_tier(tier: ServiceTier) -> Option<ChatServiceTier> {
    match tier {
        ServiceTier::Auto => Some(ChatServiceTier::Auto),
        ServiceTier::Standard => Some(ChatServiceTier::Default),
        ServiceTier::Flex => Some(ChatServiceTier::Flex),
        ServiceTier::Scale => Some(ChatServiceTier::Scale),
        ServiceTier::Priority => Some(ChatServiceTier::Priority),
        ServiceTier::Fast => Some(ChatServiceTier::Fast),
        ServiceTier::Ultrafast => None,
    }
}

const fn map_reasoning_effort(level: ReasoningLevel) -> ChatReasoningEffort {
    match level {
        ReasoningLevel::Minimal => ChatReasoningEffort::Minimal,
        ReasoningLevel::Low => ChatReasoningEffort::Low,
        ReasoningLevel::Medium => ChatReasoningEffort::Medium,
        ReasoningLevel::High => ChatReasoningEffort::High,
        ReasoningLevel::Xhigh => ChatReasoningEffort::Xhigh,
        ReasoningLevel::Max => ChatReasoningEffort::Max,
    }
}

const fn map_verbosity(verbosity: TextVerbosity) -> ChatVerbosity {
    match verbosity {
        TextVerbosity::Low => ChatVerbosity::Low,
        TextVerbosity::Medium => ChatVerbosity::Medium,
        TextVerbosity::High => ChatVerbosity::High,
    }
}

const fn is_typed_foreign_hosted_tool(tool: &HostedTool<'_>) -> bool {
    match tool {
        HostedTool::OpenAiResponses(_) | HostedTool::Anthropic(_) => true,
        // 通用搜索经顶层 web_search_options 投影，代码执行没有对应的工具条目。
        HostedTool::WebSearch | HostedTool::CodeExecution => false,
    }
}

const fn is_active_chat_reasoning(effort: Option<ChatReasoningEffort>) -> bool {
    match effort {
        Some(
            ChatReasoningEffort::Minimal
            | ChatReasoningEffort::Low
            | ChatReasoningEffort::Medium
            | ChatReasoningEffort::High
            | ChatReasoningEffort::Xhigh
            | ChatReasoningEffort::Max,
        ) => true,
        Some(ChatReasoningEffort::None) | None => false,
    }
}

fn reject_conflict<E: SerializeError>(
    has_left: bool,
    has_right: bool,
    field: &str,
) -> Result<(), E> {
    if has_left && has_right {
        return Err(E::custom(format!(
            "conflicting {field} between InferenceConfig and openai_chat_completions options"
        )));
    }
    Ok(())
}

/// 同一个标量允许在通用配置和协议选项中重复指定，取值相异时拒绝覆盖。
fn merge_scalar<T: PartialEq, E: SerializeError>(
    unified: Option<T>,
    typed: Option<T>,
    field: &str,
) -> Result<Option<T>, E> {
    match (unified, typed) {
        (Some(a), Some(b)) if a != b => Err(E::custom(format!(
            "conflicting {field} between InferenceConfig and openai_chat_completions options"
        ))),
        (Some(a), _) => Ok(Some(a)),
        (None, b) => Ok(b),
    }
}

/// 两种入口可能分别写入 1.0 和 1。数值已经过采样范围校验，保留原生请求的数字表示。
fn merge_sampling<E: SerializeError>(
    unified: Option<f64>,
    typed: Option<WireNumber>,
    field: &str,
) -> Result<Option<WireNumber>, E> {
    let (Some(value), Some(option)) = (unified, typed) else {
        return Ok(typed.or_else(|| unified.map(WireNumber::Float)));
    };
    let number = match option {
        WireNumber::Float(n) => n,
        WireNumber::Int(n) => f64::from(i32::try_from(n).map_err(E::custom)?),
        WireNumber::Uint(n) => f64::from(u32::try_from(n).map_err(E::custom)?),
    };
    merge_scalar::<_, E>(Some(value), Some(number), field)?;
    Ok(typed)
}

impl Serialize for OpenAICompletionView<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let req = self.req;
        let opts = req.config.openai_chat_completions;
        match req.mode {
            RequestMode::Standard => {
                // Chat Completions 仅支持标准请求模式。
            }
            RequestMode::Compact => {
                return Err(S::Error::custom(
                    "OpenAI Chat Completions does not support native compaction mode",
                ));
            }
            RequestMode::CompactTrigger => {
                return Err(S::Error::custom(
                    "OpenAI Chat Completions does not support compaction_trigger mode",
                ));
            }
            RequestMode::WebSocket(_) => {
                return Err(S::Error::custom(
                    "OpenAI Chat Completions does not support WebSocket incremental mode",
                ));
            }
        }
        // 统一配置可携带多个端点的选项，只读取目标端点的配置。
        let base_tier = match req.config.service_tier {
            None => None,
            Some(tier) => match map_service_tier(tier) {
                Some(mapped) => Some(mapped),
                None => {
                    return Err(S::Error::custom(
                        "OpenAI Chat Completions does not support ultrafast service_tier",
                    ));
                }
            },
        };
        if req
            .config
            .tools
            .is_some_and(|t| t.hosted().iter().any(is_typed_foreign_hosted_tool))
        {
            return Err(S::Error::custom(
                "OpenAI Chat Completions does not support protocol-specific typed hosted tools",
            ));
        }
        let tools_cfg = req.config.tools;
        let custom_len = tools_cfg.map_or(0, |t| t.custom_len());
        let opt_tools = opts
            .and_then(|o| o.tools.as_deref())
            .filter(|tools| !tools.is_empty());
        reject_conflict(custom_len > 0, opt_tools.is_some(), "tools")?;
        let tools = match opt_tools {
            Some(typed) => Some(ChatToolsBody::Typed(typed)),
            None => tools_cfg
                .filter(|_| custom_len > 0)
                .and_then(|t| t.custom())
                .map(OpenAIToolSeqView)
                .map(ChatToolsBody::Projected),
        };
        let effective_has_tools = tools.is_some();
        match opts {
            Some(o) => {
                validate_request_options::<S::Error>(o, req.config.stream, effective_has_tools)?
            }
            None => {
                // 未传入 Chat Completions 专属扩展选项。
            }
        }
        let items = req.items;
        let has_config_system = req
            .config
            .system
            .is_some_and(|sp| sp.segments.iter().any(|s| non_blank(&s.content).is_some()));
        let base_reasoning = match req.config.reasoning {
            None | Some(ReasoningConfig::Budget(_)) => None,
            Some(ReasoningConfig::Disabled) => Some(ChatReasoningEffort::None),
            Some(ReasoningConfig::Effort(EffortReasoning { effort, .. })) => {
                Some(map_reasoning_effort(effort))
            }
        };
        let opt_reasoning = opts.and_then(|o| o.reasoning_effort);
        let reasoning_effort = merge_scalar(base_reasoning, opt_reasoning, "reasoning_effort")?;
        let system_role = if is_active_chat_reasoning(reasoning_effort) {
            "developer"
        } else {
            "system"
        };
        // 覆写 messages 只替换历史，仍将调用方独立提供的系统指令置于前缀。
        let body = match opts.and_then(|o| o.messages.as_deref()) {
            Some(override_msgs) => ChatMessagesBody::Override(override_msgs),
            None => {
                let has_message =
                    validate_and_check_chat_items::<S::Error>(items, req.config.endpoint_url)?;
                if !has_config_system && !has_message {
                    return Err(S::Error::custom(
                        "OpenAI Chat Completions requires at least one message",
                    ));
                }
                ChatMessagesBody::Projected(items)
            }
        };
        let messages = OpenAIMessagesView {
            body,
            system: req.config.system,
            system_role,
            endpoint_url: req.config.endpoint_url,
        };
        match req.config.output_format {
            Some(format) => validate_openai_output_format::<S::Error>(format)?,
            None => {
                // 未设置结构化输出格式。
            }
        }
        if tools_cfg.is_some_and(|t| t.has_forced_choice()) && !effective_has_tools {
            return Err(S::Error::custom(
                "OpenAI Chat Completions forced tool_choice requires at least one function tool",
            ));
        }
        let stops = req.config.stop_sequences.filter(|s| !s.is_empty());
        match stops {
            Some(stops) if stops.len() > MAX_STOP_SEQUENCES => {
                return Err(S::Error::custom(format!(
                    "OpenAI Chat Completions supports at most {MAX_STOP_SEQUENCES} stop sequences"
                )));
            }
            Some(_) | None => {
                // 停止序列数量符合上限或未设置。
            }
        }
        reject_conflict(
            req.config.output_format.is_some(),
            opts.is_some_and(|o| o.response_format.is_some()),
            "response_format",
        )?;
        reject_conflict(
            stops.is_some(),
            opts.is_some_and(|o| o.stop.is_some()),
            "stop",
        )?;
        let active_tools_cfg = tools_cfg.filter(|_| effective_has_tools);
        let projected_choice = active_tools_cfg.and_then(|t| t.choice());
        let opt_choice = opts
            .and_then(|o| o.tool_choice.as_ref())
            .filter(|_| effective_has_tools);
        reject_conflict(
            projected_choice.is_some(),
            opt_choice.is_some(),
            "tool_choice",
        )?;
        let projected_parallel = active_tools_cfg.and_then(|t| t.parallel());
        let opt_parallel = opts
            .and_then(|o| o.parallel_tool_calls)
            .filter(|_| effective_has_tools);
        let tool_choice = match (projected_choice, opt_choice) {
            (Some(c), None) => Some(ChatToolChoiceBody::Projected(OpenAIToolChoiceView(c))),
            (None, Some(typed)) => Some(ChatToolChoiceBody::Typed(typed)),
            (Some(_), Some(_)) | (None, None) => None,
        };
        let stream_options = match (req.config.stream, opts.and_then(|o| o.stream_options)) {
            (true, Some(custom)) => Some(custom),
            (true, None) => Some(ChatCompletionStreamOptions {
                include_obfuscation: None,
                include_usage: Some(true),
            }),
            (false, _) => None,
        };
        // 显式启用搜索但未指定地区或上下文大小时，发送空的搜索配置对象。
        let search = WebSearchOptions {
            search_context_size: None,
            user_location: None,
        };
        let web_search_options = opts
            .and_then(|o| o.web_search_options.as_ref())
            .or_else(|| {
                tools_cfg
                    .filter(|tools| tools.hosted().contains(&HostedTool::WebSearch))
                    .map(|_| &search)
            });
        let legacy_max_tokens = opts.and_then(|o| o.max_tokens);
        // 调用方显式指定旧版 `max_tokens` 时省略 `max_completion_tokens`，避免两字段并存被 API 拒绝。
        let max_completion_tokens = legacy_max_tokens.is_none().then_some(req.config.max_tokens);

        ChatCompletionPayload {
            service_tier: merge_scalar(
                base_tier,
                opts.and_then(|o| o.service_tier),
                "service_tier",
            )?,
            model: req.config.model.as_str(),
            max_completion_tokens,
            max_tokens: legacy_max_tokens,
            stream: req.config.stream,
            stream_options,
            messages,
            audio: opts.and_then(|o| o.audio.as_ref()),
            frequency_penalty: opts.and_then(|o| o.frequency_penalty),
            function_call: opts.and_then(|o| o.function_call.as_ref()),
            functions: opts.and_then(|o| o.functions.as_deref()),
            logit_bias: opts.and_then(|o| o.logit_bias.as_ref()),
            logprobs: opts.and_then(|o| o.logprobs),
            metadata: opts.and_then(|o| o.metadata.as_ref()),
            modalities: opts.and_then(|o| o.modalities.as_deref()),
            moderation: opts.and_then(|o| o.moderation.as_ref()),
            n: opts.and_then(|o| o.n),
            tools,
            tool_choice,
            parallel_tool_calls: merge_scalar(
                projected_parallel,
                opt_parallel,
                "parallel_tool_calls",
            )?,
            prediction: opts.and_then(|o| o.prediction.as_ref()),
            presence_penalty: opts.and_then(|o| o.presence_penalty),
            temperature: merge_sampling(
                req.config.temperature.map(Into::into),
                opts.and_then(|o| o.temperature),
                "temperature",
            )?,
            top_logprobs: opts.and_then(|o| o.top_logprobs),
            top_p: merge_sampling(
                req.config.top_p.map(Into::into),
                opts.and_then(|o| o.top_p),
                "top_p",
            )?,
            stop: stops
                .map(ChatStopBody::Projected)
                .or_else(|| opts.and_then(|o| o.stop.as_ref()).map(ChatStopBody::Typed)),
            response_format: req
                .config
                .output_format
                .map(ChatResponseFormatView::from_format)
                .map(ChatResponseFormatBody::Projected)
                .or_else(|| {
                    opts.and_then(|o| o.response_format.as_ref())
                        .map(ChatResponseFormatBody::Typed)
                }),
            safety_identifier: opts.and_then(|o| o.safety_identifier.as_deref()),
            seed: opts.and_then(|o| o.seed),
            verbosity: merge_scalar(
                req.config.text_verbosity.map(map_verbosity),
                opts.and_then(|o| o.verbosity),
                "verbosity",
            )?,
            reasoning_effort,
            store: merge_scalar(req.config.store, opts.and_then(|o| o.store), "store")?,
            prompt_cache_key: merge_scalar(
                req.config.prompt_cache_key,
                opts.and_then(|o| o.prompt_cache_key.as_deref()),
                "prompt_cache_key",
            )?,
            prompt_cache_options: opts.and_then(|o| o.prompt_cache_options),
            prompt_cache_retention: opts.and_then(|o| o.prompt_cache_retention),
            user: merge_scalar(
                req.config.user_id,
                opts.and_then(|o| o.user.as_deref()),
                "user",
            )?,
            web_search_options,
        }
        .serialize(serializer)
    }
}

struct OpenAIToolSeqView<'a>(&'a dyn ToolDefSource);

impl Serialize for OpenAIToolSeqView<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let len = self.0.tool_len();
        let mut seq = serializer.serialize_seq(Some(len))?;
        for i in 0..len {
            seq.serialize_element(&OpenAIToolDefView {
                kind: "function",
                function: OpenAIToolFunctionView(self.0.tool_at(i)),
            })?;
        }
        seq.end()
    }
}

#[derive(Serialize)]
struct OpenAIToolDefView<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    function: OpenAIToolFunctionView<'a>,
}

struct OpenAIToolFunctionView<'a>(ToolDefinition<'a>);

#[derive(Serialize)]
struct OpenAIToolFunctionPayload<'a> {
    name: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    description: Option<&'a str>,
    parameters: CheckedSchemaRef<'a>,
    #[serde(skip_serializing_if = "Option::is_none")]
    strict: Option<bool>,
}

impl Serialize for OpenAIToolFunctionView<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        if !is_valid_openai_tool_name(self.0.name.as_str()) {
            return Err(S::Error::custom(
                "OpenAI Chat Completions function tool name must be 1..=64 ASCII characters matching [a-zA-Z0-9_-]",
            ));
        }
        // 关闭延迟加载或异步执行与 Chat 的直接调用语义一致，无需写入扩展字段。
        if self.0.defer_loading == Some(true)
            || self
                .0
                .allowed_callers
                .is_some_and(|callers| callers != [crate::ToolCallerKind::Direct])
            || self.0.is_async == Some(true)
            || self.0.output_schema.is_some()
        {
            return Err(S::Error::custom(
                "OpenAI Chat Completions function tool definitions do not support defer_loading, allowed_callers, is_async, or output_schema",
            ));
        }
        if self.0.strict == Some(true) {
            self.0
                .parameters
                .validate_strict::<S::Error>(SchemaDialect::OpenAiStrict)?;
        } else {
            match self.0.parameters {
                ToolSchemaRef::Value(v) if !v.is_object() => {
                    return Err(S::Error::custom(
                        "OpenAI Chat Completions function tool parameters must be a JSON object",
                    ));
                }
                ToolSchemaRef::Value(_) => {
                    // 非 strict 模式仅要求参数 Schema 为 JSON 对象。
                }
                ToolSchemaRef::RawJson(raw) => validate_raw_json_object::<S::Error>(raw)?,
            }
        }
        OpenAIToolFunctionPayload {
            name: self.0.name.as_str(),
            description: self.0.description,
            parameters: CheckedSchemaRef(self.0.parameters, true),
            strict: self.0.strict,
        }
        .serialize(serializer)
    }
}

struct OpenAIToolChoiceView<'a>(&'a ToolChoice);

#[derive(Serialize)]
struct SpecificToolChoiceView<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    function: SpecificFunctionView<'a>,
}

#[derive(Serialize)]
struct SpecificFunctionView<'a> {
    name: &'a str,
}

impl Serialize for OpenAIToolChoiceView<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self.0 {
            ToolChoice::Auto => serializer.serialize_str("auto"),
            ToolChoice::Required => serializer.serialize_str("required"),
            ToolChoice::None => serializer.serialize_str("none"),
            ToolChoice::Function { name } => SpecificToolChoiceView {
                kind: "function",
                function: SpecificFunctionView {
                    name: name.as_str(),
                },
            }
            .serialize(serializer),
        }
    }
}

#[derive(Serialize)]
struct ChatJsonSchemaWrapper<'a> {
    json_schema: OpenAiJsonSchemaPayload<'a>,
}

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum ChatResponseFormatView<'a> {
    Text,
    JsonObject,
    JsonSchema(ChatJsonSchemaWrapper<'a>),
}

impl<'a> ChatResponseFormatView<'a> {
    const fn from_format(format: &'a OutputFormat<'a>) -> Self {
        match format {
            OutputFormat::Text => Self::Text,
            OutputFormat::JsonObject => Self::JsonObject,
            OutputFormat::JsonSchema(JsonSchemaFormat {
                name,
                description,
                schema,
                strict,
            }) => Self::JsonSchema(ChatJsonSchemaWrapper {
                json_schema: OpenAiJsonSchemaPayload {
                    name: *name,
                    description: *description,
                    schema,
                    strict: *strict,
                },
            }),
        }
    }
}
