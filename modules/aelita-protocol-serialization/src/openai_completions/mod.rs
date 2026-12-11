//! `OpenAI` Chat Completions API (`/v1/chat/completions`) 零拷贝直写视图。

mod assistant;
mod messages;
mod validate;

use std::collections::BTreeMap;

use aelita_protocol::openai::completions::input::ChatCompletionMessageParam;
use aelita_protocol::openai::completions::request::{
    ChatCompletionAudioParam, ChatCompletionPredictionContent, ChatCompletionStreamOptions,
    ChatModality, ChatModerationConfig, ChatPromptCacheOptions, ChatPromptCacheRetention,
    ChatReasoningEffort, ChatServiceTier, ChatVerbosity, CreateChatCompletionRequest,
    MAX_STOP_SEQUENCES, StopParam, WebSearchOptions,
};
use aelita_protocol::openai::utils::WireNumber;
use aelita_protocol::openai::completions::tools::{
    ChatCompletionTool, ChatCompletionToolChoice, ChatResponseFormat, LegacyFunctionCallOption,
    LegacyFunctionDefinition,
};
use aelita_types::basic_types::{ContentBlock, ImageSource, ToolChoice, ToolExecOutput};
use aelita_types::context::ConversationItem;
use aelita_types::id::{EndpointUrl, MaxOutputTokens};
use aelita_types::prompt::PromptContent;
use aelita_types::protocol::ApiProtocol;
use serde::{
    Serialize, Serializer,
    ser::{Error as SerializeError, SerializeSeq},
};

use crate::common::{CompactionResolution, FlatItemIter, non_blank, resolve_compaction};
use crate::config::{
    CheckedSchemaRef, HostedTool, OutputFormat, ReasoningConfig, ReasoningLevel, RequestMode,
    SerializationRequest, ServiceTier, StopSequences, Temperature, TextVerbosity, ToolDefSource,
    ToolDefinition, ToolSchemaRef, TopP,
};
use crate::json_schema::{SchemaDialect, validate_raw_json_object};
use crate::openai_common::{OpenAiJsonSchemaPayload, validate_openai_output_format};

use assistant::TurnSummary;
use messages::{OpenAIMessagesView, chat_user_part_is_sendable};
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
enum ChatMessagesBody<'a> {
    Projected(OpenAIMessagesView<'a>),
    Override(&'a [ChatCompletionMessageParam]),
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
#[serde(untagged)]
enum ChatTemperatureBody {
    Unified(Temperature),
    Wire(WireNumber),
}

#[derive(Serialize)]
#[serde(untagged)]
enum ChatTopPBody {
    Unified(TopP),
    Wire(WireNumber),
}

#[derive(Serialize)]
struct ChatCompletionPayload<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    service_tier: Option<ChatServiceTier>,
    model: &'a str,
    max_completion_tokens: MaxOutputTokens,
    #[serde(skip_serializing_if = "Option::is_none")]
    max_tokens: Option<u64>,
    stream: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    stream_options: Option<ChatCompletionStreamOptions>,
    messages: ChatMessagesBody<'a>,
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
    temperature: Option<ChatTemperatureBody>,
    #[serde(skip_serializing_if = "Option::is_none")]
    top_logprobs: Option<u8>,
    #[serde(skip_serializing_if = "Option::is_none")]
    top_p: Option<ChatTopPBody>,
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

fn reject_conflict<E: SerializeError>(has_left: bool, has_right: bool, field: &str) -> Result<(), E> {
    if has_left && has_right {
        return Err(E::custom(format!(
            "conflicting {field} between InferenceConfig and openai_chat_completions options"
        )));
    }
    Ok(())
}

impl Serialize for OpenAICompletionView<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let req = self.req;
        let opts = req.config.openai_chat_completions;
        match req.mode {
            RequestMode::Standard => {}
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
        if req.config.anthropic.is_some() {
            return Err(S::Error::custom(
                "anthropic options are only supported for Anthropic Messages protocol",
            ));
        }
        if req.config.openai_responses.is_some() {
            return Err(S::Error::custom(
                "openai_responses options are only supported for OpenAI Responses protocol",
            ));
        }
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
        if req.config.tools.is_some_and(|t| {
            t.hosted().iter().any(|h| {
                matches!(
                    h,
                    HostedTool::OpenAiResponses(_) | HostedTool::Anthropic(_)
                )
            })
        }) {
            return Err(S::Error::custom(
                "OpenAI Chat Completions does not support protocol-specific typed hosted tools",
            ));
        }
        let tools_cfg = req.config.tools;
        let custom_len = tools_cfg.map_or(0, |t| t.custom_len());
        let opt_tools = opts.and_then(|o| o.tools.as_deref());
        reject_conflict(custom_len > 0, opt_tools.is_some(), "tools")?;
        let effective_has_tools = custom_len > 0 || opt_tools.is_some_and(|t| !t.is_empty());
        if let Some(o) = opts {
            validate_request_options::<S::Error>(o, req.config.stream, effective_has_tools)?;
        }
        let items = req.items;
        let has_config_system = req
            .config
            .system
            .is_some_and(|sp| sp.segments.iter().any(|s| non_blank(&s.content).is_some()));
        let (system_role, base_reasoning) = match req.config.reasoning {
            None => ("system", None),
            Some(ReasoningConfig::Disabled) => ("system", Some(ChatReasoningEffort::None)),
            Some(ReasoningConfig::Effort { effort, .. }) => {
                ("developer", Some(map_reasoning_effort(effort)))
            }
            Some(ReasoningConfig::Budget { .. }) => ("developer", None),
        };
        let messages = if let Some(override_msgs) = opts.and_then(|o| o.messages.as_deref()) {
            reject_conflict(has_config_system, true, "system/messages")?;
            ChatMessagesBody::Override(override_msgs)
        } else {
            let has_item_msg =
                validate_and_check_chat_items::<S::Error>(items, req.config.endpoint_url)?;
            if !has_config_system && !has_item_msg {
                return Err(S::Error::custom(
                    "OpenAI Chat Completions requires at least one message",
                ));
            }
            ChatMessagesBody::Projected(OpenAIMessagesView {
                items,
                system: req.config.system,
                system_role,
                endpoint_url: req.config.endpoint_url,
            })
        };
        if let Some(format) = req.config.output_format {
            validate_openai_output_format::<S::Error>(format)?;
        }
        if tools_cfg.is_some_and(|t| t.has_forced_choice()) && !effective_has_tools {
            return Err(S::Error::custom(
                "OpenAI Chat Completions forced tool_choice requires at least one function tool",
            ));
        }
        if let Some(stops) = req.config.stop_sequences
            && stops.len() > MAX_STOP_SEQUENCES
        {
            return Err(S::Error::custom(format!(
                "OpenAI Chat Completions supports at most {MAX_STOP_SEQUENCES} stop sequences"
            )));
        }
        reject_conflict(
            base_tier.is_some(),
            opts.is_some_and(|o| o.service_tier.is_some()),
            "service_tier",
        )?;
        reject_conflict(
            base_reasoning.is_some(),
            opts.is_some_and(|o| o.reasoning_effort.is_some()),
            "reasoning_effort",
        )?;
        reject_conflict(
            req.config.text_verbosity.is_some(),
            opts.is_some_and(|o| o.verbosity.is_some()),
            "verbosity",
        )?;
        reject_conflict(
            req.config.output_format.is_some(),
            opts.is_some_and(|o| o.response_format.is_some()),
            "response_format",
        )?;
        reject_conflict(
            req.config.stop_sequences.is_some(),
            opts.is_some_and(|o| o.stop.is_some()),
            "stop",
        )?;
        reject_conflict(
            req.config.temperature.is_some(),
            opts.is_some_and(|o| o.temperature.is_some()),
            "temperature",
        )?;
        reject_conflict(
            req.config.top_p.is_some(),
            opts.is_some_and(|o| o.top_p.is_some()),
            "top_p",
        )?;
        reject_conflict(
            req.config.store.is_some(),
            opts.is_some_and(|o| o.store.is_some()),
            "store",
        )?;
        reject_conflict(
            req.config.prompt_cache_key.is_some(),
            opts.is_some_and(|o| o.prompt_cache_key.is_some()),
            "prompt_cache_key",
        )?;
        reject_conflict(
            req.config.user_id.is_some(),
            opts.is_some_and(|o| o.user.is_some()),
            "user",
        )?;
        let active = tools_cfg.filter(|_| custom_len > 0);
        let projected_choice = active.and_then(|t| t.choice());
        let opt_choice = opts.and_then(|o| o.tool_choice.as_ref());
        reject_conflict(projected_choice.is_some(), opt_choice.is_some(), "tool_choice")?;
        let projected_parallel = active.and_then(|t| t.parallel());
        let opt_parallel = opts.and_then(|o| o.parallel_tool_calls);
        reject_conflict(
            projected_parallel.is_some(),
            opt_parallel.is_some(),
            "parallel_tool_calls",
        )?;

        let tools = if let Some(typed) = opt_tools {
            Some(ChatToolsBody::Typed(typed))
        } else {
            active
                .and_then(|t| t.custom())
                .map(OpenAIToolSeqView)
                .map(ChatToolsBody::Projected)
        };
        let tool_choice = match (projected_choice, opt_choice) {
            (Some(c), None) => Some(ChatToolChoiceBody::Projected(OpenAIToolChoiceView(c))),
            (None, Some(typed)) => Some(ChatToolChoiceBody::Typed(typed)),
            _ => None,
        };
        let stream_options = match (req.config.stream, opts.and_then(|o| o.stream_options)) {
            (true, Some(custom)) => Some(custom),
            (true, None) => Some(ChatCompletionStreamOptions {
                include_obfuscation: None,
                include_usage: Some(true),
            }),
            (false, _) => None,
        };

        ChatCompletionPayload {
            service_tier: base_tier.or_else(|| opts.and_then(|o| o.service_tier)),
            model: req.config.model.as_str(),
            max_completion_tokens: req.config.max_tokens,
            max_tokens: opts.and_then(|o| o.max_tokens),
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
            parallel_tool_calls: projected_parallel.or(opt_parallel),
            prediction: opts.and_then(|o| o.prediction.as_ref()),
            presence_penalty: opts.and_then(|o| o.presence_penalty),
            temperature: req
                .config
                .temperature
                .map(ChatTemperatureBody::Unified)
                .or_else(|| opts.and_then(|o| o.temperature).map(ChatTemperatureBody::Wire)),
            top_logprobs: opts.and_then(|o| o.top_logprobs),
            top_p: req
                .config
                .top_p
                .map(ChatTopPBody::Unified)
                .or_else(|| opts.and_then(|o| o.top_p).map(ChatTopPBody::Wire)),
            stop: req
                .config
                .stop_sequences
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
            verbosity: req
                .config
                .text_verbosity
                .map(map_verbosity)
                .or_else(|| opts.and_then(|o| o.verbosity)),
            reasoning_effort: base_reasoning.or_else(|| opts.and_then(|o| o.reasoning_effort)),
            store: req.config.store.or_else(|| opts.and_then(|o| o.store)),
            prompt_cache_key: req
                .config
                .prompt_cache_key
                .or_else(|| opts.and_then(|o| o.prompt_cache_key.as_deref())),
            prompt_cache_options: opts.and_then(|o| o.prompt_cache_options),
            prompt_cache_retention: opts.and_then(|o| o.prompt_cache_retention),
            user: req
                .config
                .user_id
                .or_else(|| opts.and_then(|o| o.user.as_deref())),
            web_search_options: opts.and_then(|o| o.web_search_options.as_ref()),
        }
        .serialize(serializer)
    }
}

fn validate_and_check_chat_items<E: SerializeError>(
    items: &[ConversationItem],
    endpoint_url: Option<&EndpointUrl>,
) -> Result<bool, E> {
    let (mut has_msg, mut iter) = (false, FlatItemIter::new(items));
    while let Some((cp, item)) = iter.next_with_checkpoint() {
        match item {
            ConversationItem::System(sys) => {
                if !has_msg && non_blank(&sys.content).is_some() {
                    has_msg = true;
                }
            }
            ConversationItem::Compaction(c) => {
                match resolve_compaction(c, ApiProtocol::OpenAiChatCompletions, endpoint_url) {
                    CompactionResolution::IncompatibleNative => {
                        return Err(E::custom(
                            "OpenAI Chat Completions cannot consume native compaction state without portable summary",
                        ));
                    }
                    CompactionResolution::Summary(_) => has_msg = true,
                    _ => {}
                }
            }
            ConversationItem::Assistant(a) => {
                if a.content
                    .iter()
                    .any(|b| matches!(b, ContentBlock::Compaction(_)))
                {
                    return Err(E::custom(
                        "OpenAI Chat Completions cannot consume native compaction block",
                    ));
                }
                if !has_msg && TurnSummary::scan(&cp, 1).is_sendable() {
                    has_msg = true;
                }
            }
            ConversationItem::MessagesPause(_) | ConversationItem::BackendToolCall(_) => {
                if !has_msg && TurnSummary::scan(&cp, 1).is_sendable() {
                    has_msg = true;
                }
            }
            ConversationItem::ToolResult(tr) => {
                has_msg = true;
                for part in &tr.content {
                    if let ToolExecOutput::Image(img) = part
                        && matches!(img.source, ImageSource::FileId(_))
                    {
                        return Err(E::custom(
                            "OpenAI Chat Completions image_url does not support bare file_id",
                        ));
                    }
                }
            }
            ConversationItem::User(u) => {
                for part in &u.prompt.content {
                    match part {
                        PromptContent::Image(img)
                            if matches!(img.source, ImageSource::FileId(_)) =>
                        {
                            return Err(E::custom(
                                "OpenAI Chat Completions image_url does not support bare file_id",
                            ));
                        }
                        PromptContent::Audio(a) if !matches!(a.format.as_ref(), "wav" | "mp3") => {
                            return Err(E::custom(
                                "OpenAI Chat Completions input_audio.format must be \"wav\" or \"mp3\"",
                            ));
                        }
                        other => {
                            if !has_msg && chat_user_part_is_sendable(other) {
                                has_msg = true;
                            }
                        }
                    }
                }
            }
            ConversationItem::Reasoning(_) | ConversationItem::ResponsesOutput(_) => {}
        }
    }
    Ok(has_msg)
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
        if self.0.defer_loading.is_some()
            || self.0.allowed_callers.is_some()
            || self.0.is_async.is_some()
            || self.0.output_schema.is_some()
        {
            return Err(S::Error::custom(
                "OpenAI Chat Completions function tool definitions do not support defer_loading, allowed_callers, is_async, or output_schema",
            ));
        }
        let strict = self.0.strict == Some(true);
        if strict {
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
                ToolSchemaRef::Value(_) => {}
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
#[serde(tag = "type", rename_all = "snake_case")]
enum ChatResponseFormatView<'a> {
    Text,
    JsonObject,
    JsonSchema {
        json_schema: OpenAiJsonSchemaPayload<'a>,
    },
}

impl<'a> ChatResponseFormatView<'a> {
    const fn from_format(format: &'a OutputFormat<'a>) -> Self {
        match format {
            OutputFormat::Text => Self::Text,
            OutputFormat::JsonObject => Self::JsonObject,
            OutputFormat::JsonSchema {
                name,
                description,
                schema,
                strict,
            } => Self::JsonSchema {
                json_schema: OpenAiJsonSchemaPayload {
                    name: *name,
                    description: *description,
                    schema,
                    strict: *strict,
                },
            },
        }
    }
}
