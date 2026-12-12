//! `OpenAI` Chat Completions API (`/v1/chat/completions`) 零拷贝直写视图。

mod assistant;
mod messages;
mod validate;

use std::collections::BTreeMap;

use aelita_json::{SchemaDialect, validate_raw_json_object};
use aelita_protocol::openai::completions::request::{
    ChatCompletionAudioParam, ChatCompletionPredictionContent, ChatCompletionStreamOptions,
    ChatModality, ChatModerationConfig, ChatPromptCacheOptions, ChatPromptCacheRetention,
    ChatReasoningEffort, ChatServiceTier, ChatVerbosity, CreateChatCompletionRequest,
    MAX_STOP_SEQUENCES, StopParam, WebSearchOptions,
};
use aelita_protocol::openai::completions::tools::{
    ChatCompletionTool, ChatCompletionToolChoice, ChatCompletionToolChoiceObject,
    ChatResponseFormat, LegacyFunctionCallOption, LegacyFunctionDefinition, ToolChoiceMode,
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
    ToolDefSource, ToolDefinition, ToolSchemaRef, ToolsConfig, has_function_named,
};
use crate::openai_common::{
    OpenAiJsonSchemaPayload, validate_openai_output_format, validate_prompt_cache_key,
};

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
        crate::openai_common::serialize_http_request!(
            serializer,
            self.request,
            CreateChatCompletionRequest,
            [messages, model],
            [
                audio,
                frequency_penalty,
                function_call,
                functions,
                logit_bias,
                logprobs,
                max_completion_tokens,
                max_tokens,
                metadata,
                modalities,
                moderation,
                n,
                parallel_tool_calls,
                prediction,
                presence_penalty,
                prompt_cache_key,
                prompt_cache_options,
                prompt_cache_retention,
                reasoning_effort,
                response_format,
                safety_identifier,
                seed,
                service_tier,
                stop,
                store,
                stream,
                temperature,
                tool_choice,
                tools,
                top_logprobs,
                top_p,
                user,
                verbosity,
                web_search_options,
            ]
        )
    }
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
    tools: Option<OpenAIToolSeqView<'a>>,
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

// 统一入口和 Chat 原生入口可以重复声明同一策略，只拒绝语义冲突。
fn same_choice(choice: &ToolChoice, typed: &ChatCompletionToolChoice) -> bool {
    match choice {
        ToolChoice::Auto => *typed == ChatCompletionToolChoice::Mode(ToolChoiceMode::Auto),
        ToolChoice::None => *typed == ChatCompletionToolChoice::Mode(ToolChoiceMode::None),
        ToolChoice::Required => *typed == ChatCompletionToolChoice::Mode(ToolChoiceMode::Required),
        ToolChoice::Function { name } => {
            let ChatCompletionToolChoice::Named(ChatCompletionToolChoiceObject::Function(target)) =
                typed
            else {
                return false;
            };
            name.as_str() == target.function.name
        }
    }
}

fn same_format(format: &OutputFormat<'_>, typed: &ChatResponseFormat) -> bool {
    match format {
        OutputFormat::Text => *typed == ChatResponseFormat::Text,
        OutputFormat::JsonObject => *typed == ChatResponseFormat::JsonObject,
        OutputFormat::JsonSchema(format) => {
            let ChatResponseFormat::JsonSchema(wrapper) = typed else {
                return false;
            };
            let native = &wrapper.json_schema;
            let (Some(schema), Some(map)) = (format.schema.as_object(), native.schema.as_ref())
            else {
                return false;
            };
            format.name.as_str() == native.name
                && format.description == native.description.as_deref()
                && format.strict == (native.strict == Some(true))
                && schema.len() == map.len()
                && map
                    .iter()
                    .all(|(key, value)| schema.get(key) == Some(value))
        }
    }
}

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
        validate_prompt_cache_key(req.config.prompt_cache_key)?;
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
        // Chat 的托管搜索使用独立字段，其他协议的托管工具不进入 tools。
        let base_tier = req.config.service_tier.and_then(map_service_tier);
        let tools_cfg = req.config.tools;
        let tools = OpenAIToolSeqView::new(
            tools_cfg.and_then(|tools| tools.custom()),
            opts.and_then(|opts| opts.tools.as_deref()),
        );
        let effective_has_tools = !tools.is_empty();
        match opts {
            Some(o) => validate_request_options::<S::Error>(o, req.config.stream, &tools)?,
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
        // 同一配置可以由两处传入，保留原生单值 stop 和显式的可选字段。
        let response_format = match (
            req.config.output_format,
            opts.and_then(|o| o.response_format.as_ref()),
        ) {
            (Some(format), Some(native)) if !same_format(format, native) => {
                return Err(S::Error::custom(
                    "conflicting Chat response_format settings",
                ));
            }
            (_, Some(native)) => Some(ChatResponseFormatBody::Typed(native)),
            (Some(format), None) => Some(ChatResponseFormatBody::Projected(
                ChatResponseFormatView::from_format(format),
            )),
            (None, None) => None,
        };
        let stop = match (stops, opts.and_then(|o| o.stop.as_ref())) {
            (Some(stops), Some(native)) => {
                let same = match native {
                    StopParam::Single(text) => stops.iter().eq([text.as_str()]),
                    StopParam::Multiple(list) => stops.iter().eq(list.iter().map(String::as_str)),
                };
                if !same {
                    return Err(S::Error::custom("conflicting Chat stop settings"));
                }
                Some(ChatStopBody::Typed(native))
            }
            (Some(stops), None) => Some(ChatStopBody::Projected(stops)),
            (None, native) => native.map(ChatStopBody::Typed),
        };
        let active_tools_cfg = ToolsConfig::resolve_selection(tools_cfg, effective_has_tools)
            .map_err(S::Error::custom)?;
        let projected_choice = active_tools_cfg.and_then(|t| t.choice());
        // 原生选项已经按工具列表校验。即使没有函数，也保留调用方显式选择的 none、auto 和并行开关。
        let opt_choice = opts.and_then(|o| o.tool_choice.as_ref());
        let projected_parallel = active_tools_cfg.and_then(|t| t.parallel());
        let opt_parallel = opts.and_then(|o| o.parallel_tool_calls);
        let tool_choice = match (projected_choice, opt_choice) {
            (Some(ToolChoice::Function { name }), None) if !tools.has_function(name.as_str()) => {
                return Err(S::Error::custom(
                    "Chat tool_choice names an unavailable function",
                ));
            }
            (Some(c), None) => Some(ChatToolChoiceBody::Projected(OpenAIToolChoiceView(c))),
            (Some(choice), Some(typed)) if !same_choice(choice, typed) => {
                return Err(S::Error::custom("conflicting Chat tool_choice settings"));
            }
            (_, Some(typed)) => Some(ChatToolChoiceBody::Typed(typed)),
            (None, None) => None,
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
            tools: effective_has_tools.then_some(tools),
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
            stop,
            response_format,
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

struct OpenAIToolSeqView<'a> {
    custom: Option<&'a dyn ToolDefSource>,
    typed: &'a [ChatCompletionTool],
}

impl<'a> OpenAIToolSeqView<'a> {
    // 两个来源共用同一份借用视图，校验工具选择时只看最终会发送的定义。
    fn new(custom: Option<&'a dyn ToolDefSource>, typed: Option<&'a [ChatCompletionTool]>) -> Self {
        let typed = match typed {
            Some(tools) => tools,
            None => &[],
        };
        Self { custom, typed }
    }

    fn is_empty(&self) -> bool {
        self.typed.is_empty() && self.custom.is_none_or(|source| source.tool_len() == 0)
    }

    fn has_typed_function(&self, name: &str) -> bool {
        self.typed.iter().any(|tool| match tool {
            ChatCompletionTool::Function(entry) => entry.function.name == name,
            ChatCompletionTool::Custom(_) => false,
        })
    }

    fn has_function(&self, name: &str) -> bool {
        self.has_typed_function(name) || has_function_named(self.custom, name)
    }

    fn has_custom(&self, name: &str) -> bool {
        self.typed.iter().any(|tool| match tool {
            ChatCompletionTool::Custom(entry) => entry.custom.name == name,
            ChatCompletionTool::Function(_) => false,
        })
    }
}

impl Serialize for OpenAIToolSeqView<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        // 统一函数和 Chat 原生 custom 工具共用 tools 数组，同名函数不能覆盖彼此。
        let mut seq = serializer.serialize_seq(None)?;
        match self.custom {
            Some(source) => {
                for index in 0..source.tool_len() {
                    let tool = source.tool_at(index);
                    if self.has_typed_function(tool.name.as_str()) {
                        return Err(S::Error::custom("duplicate Chat function definition"));
                    }
                    seq.serialize_element(&OpenAIToolDefView {
                        kind: "function",
                        function: OpenAIToolFunctionView(tool),
                    })?;
                }
            }
            None => {
                // 请求只使用原生工具。
            }
        }
        for tool in self.typed {
            seq.serialize_element(tool)?;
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
        // Chat 函数只接受名称、描述、参数和 strict，其他协议的扩展属性不参与校验。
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
                ToolSchemaRef::RawJson(raw) => {
                    validate_raw_json_object(raw).map_err(S::Error::custom)?
                }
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
