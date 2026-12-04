//! `OpenAI` Chat Completions API (`/v1/chat/completions`) 零拷贝直写视图。

mod assistant;
mod messages;

use aelita_types::basic_types::{ContentBlock, ImageSource, ToolChoice, ToolExecOutput};
use aelita_types::context::ConversationItem;
use aelita_types::id::{EndpointUrl, MaxOutputTokens};
use aelita_types::prompt::PromptContent;
use aelita_types::protocol::ApiProtocol;
use serde::{
    Serialize, Serializer,
    ser::{Error as SerializeError, SerializeSeq},
};
use serde_json::Value;

use crate::common::{CompactionResolution, FlatItemIter, non_blank, resolve_compaction};
use crate::config::{
    OutputFormat, ReasoningConfig, RequestMode, SchemaName, SerializationRequest, StopSequences,
    Temperature, TextVerbosity, ToolDefSource, ToolDefinition, ToolSchemaRef, TopP,
};
use crate::json_schema::validate_openai_strict_schema;
use crate::openai_common::{openai_service_tier_wire, validate_openai_output_format};

use messages::{OpenAIMessagesView, chat_user_part_is_sendable};

pub(crate) struct OpenAICompletionView<'a> {
    pub(crate) req: &'a SerializationRequest<'a>,
}

#[derive(Serialize)]
struct OpenAIStreamOptions {
    include_usage: bool,
}

#[derive(Serialize)]
struct ChatCompletionPayload<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    service_tier: Option<&'static str>,
    model: &'a str,
    max_completion_tokens: MaxOutputTokens,
    stream: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    stream_options: Option<OpenAIStreamOptions>,
    messages: OpenAIMessagesView<'a>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tools: Option<OpenAIToolSeqView<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_choice: Option<OpenAIToolChoiceView<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    parallel_tool_calls: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    temperature: Option<Temperature>,
    #[serde(skip_serializing_if = "Option::is_none")]
    top_p: Option<TopP>,
    #[serde(skip_serializing_if = "Option::is_none")]
    stop: Option<StopSequences<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    response_format: Option<ChatResponseFormatView<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    verbosity: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reasoning_effort: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    store: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    prompt_cache_key: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    user: Option<&'a str>,
}

impl Serialize for OpenAICompletionView<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let req = self.req;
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

        let items = req.context.conversations();
        let has_config_system = req
            .config
            .system
            .is_some_and(|sp| sp.segments.iter().any(|seg| non_blank(&seg.content).is_some()));
        let has_item_message =
            validate_and_check_chat_items::<S::Error>(items, req.config.endpoint_url)?;
        if !has_config_system && !has_item_message {
            return Err(S::Error::custom(
                "OpenAI Chat Completions requires at least one message",
            ));
        }

        if let Some(format) = req.config.output_format {
            validate_openai_output_format::<S::Error>(format)?;
        }

        let tools_cfg = req.config.tools;
        let custom_len = tools_cfg.map_or(0, |t| t.custom_len());
        if tools_cfg.is_some_and(|t| t.has_forced_choice()) && custom_len == 0 {
            return Err(S::Error::custom(
                "OpenAI Chat Completions forced tool_choice requires at least one function tool",
            ));
        }

        if let Some(stops) = req.config.stop_sequences
            && stops.len() > 4
        {
            return Err(S::Error::custom(
                "OpenAI Chat Completions supports at most 4 stop sequences",
            ));
        }

        let (system_role, reasoning_effort) = match req.config.reasoning {
            None => ("system", None),
            Some(ReasoningConfig::Disabled) => ("system", Some("none")),
            Some(ReasoningConfig::Effort { effort, .. }) => ("developer", Some(effort.as_str())),
            Some(ReasoningConfig::Budget { .. }) => ("developer", None),
        };

        ChatCompletionPayload {
            service_tier: req.config.service_tier.map(openai_service_tier_wire),
            model: req.config.model.as_str(),
            max_completion_tokens: req.config.max_tokens,
            stream: req.config.stream,
            stream_options: req
                .config
                .stream
                .then_some(OpenAIStreamOptions { include_usage: true }),
            messages: OpenAIMessagesView {
                items,
                system: req.config.system,
                system_role,
                endpoint_url: req.config.endpoint_url,
            },
            tools: tools_cfg
                .and_then(|t| t.custom())
                .filter(|_| custom_len > 0)
                .map(|tools| OpenAIToolSeqView { tools }),
            tool_choice: tools_cfg
                .and_then(|t| t.choice())
                .map(OpenAIToolChoiceView),
            parallel_tool_calls: (custom_len > 0)
                .then(|| tools_cfg.and_then(|t| t.parallel()))
                .flatten(),
            temperature: req.config.temperature,
            top_p: req.config.top_p,
            stop: req.config.stop_sequences,
            response_format: req
                .config
                .output_format
                .map(ChatResponseFormatView::from_format),
            verbosity: req.config.text_verbosity.map(TextVerbosity::as_str),
            reasoning_effort,
            store: req.config.store,
            prompt_cache_key: req.config.prompt_cache_key,
            user: req.config.user_id,
        }
        .serialize(serializer)
    }
}

/// 单趟前置校验并判定是否存在可发送消息（替代原两趟全上下文遍历）。
fn validate_and_check_chat_items<E: SerializeError>(
    items: &[ConversationItem],
    endpoint_url: Option<&EndpointUrl>,
) -> Result<bool, E> {
    let mut has_message = false;
    let mut iter = FlatItemIter::new(items);
    while let Some((checkpoint, item)) = iter.next_with_checkpoint() {
        match item {
            ConversationItem::System(sys) => {
                if !has_message && non_blank(&sys.content).is_some() {
                    has_message = true;
                }
            }
            ConversationItem::Compaction(compaction) => {
                match resolve_compaction(
                    compaction,
                    ApiProtocol::OpenAiChatCompletions,
                    endpoint_url,
                ) {
                    CompactionResolution::IncompatibleNative => {
                        return Err(E::custom(
                            "OpenAI Chat Completions cannot consume native compaction state without portable summary",
                        ));
                    }
                    CompactionResolution::Summary(_) => has_message = true,
                    CompactionResolution::NativeResponses(_)
                    | CompactionResolution::NativeAnthropic(_)
                    | CompactionResolution::Empty => {}
                }
            }
            ConversationItem::Assistant(assistant) => {
                if assistant
                    .content
                    .iter()
                    .any(|block| matches!(block, ContentBlock::Compaction(_)))
                {
                    return Err(E::custom(
                        "OpenAI Chat Completions cannot consume native compaction block",
                    ));
                }
                if !has_message && assistant::TurnSummary::scan(&checkpoint, 1).is_sendable() {
                    has_message = true;
                }
            }
            ConversationItem::MessagesPause(_) | ConversationItem::BackendToolCall(_) => {
                if !has_message && assistant::TurnSummary::scan(&checkpoint, 1).is_sendable() {
                    has_message = true;
                }
            }
            ConversationItem::ToolResult(tr) => {
                has_message = true;
                for part in &tr.content {
                    if let ToolExecOutput::Image(image) = part
                        && matches!(image.source, ImageSource::FileId(_))
                    {
                        return Err(E::custom(
                            "OpenAI Chat Completions image_url does not support bare file_id",
                        ));
                    }
                }
            }
            ConversationItem::User(user) => {
                for part in &user.prompt.content {
                    match part {
                        PromptContent::Image(image)
                            if matches!(image.source, ImageSource::FileId(_)) =>
                        {
                            return Err(E::custom(
                                "OpenAI Chat Completions image_url does not support bare file_id",
                            ));
                        }
                        PromptContent::Audio(audio)
                            if !matches!(audio.format.as_ref(), "wav" | "mp3") =>
                        {
                            return Err(E::custom(
                                "OpenAI Chat Completions input_audio.format must be \"wav\" or \"mp3\"",
                            ));
                        }
                        other => {
                            if !has_message && chat_user_part_is_sendable(other) {
                                has_message = true;
                            }
                        }
                    }
                }
                if !has_message
                    && user
                        .prompt
                        .content
                        .iter()
                        .any(|p| matches!(p, PromptContent::Image(_) | PromptContent::Audio(_)))
                {
                    has_message = true;
                }
            }
            ConversationItem::Reasoning(_) | ConversationItem::ResponsesOutput(_) => {}
        }
    }
    Ok(has_message)
}

// ── Tools / ToolChoice / ResponseFormat ───────────────────────────────────

struct OpenAIToolSeqView<'a> {
    tools: &'a dyn ToolDefSource,
}

impl Serialize for OpenAIToolSeqView<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let len = self.tools.tool_len();
        let mut seq = serializer.serialize_seq(Some(len))?;
        for index in 0..len {
            seq.serialize_element(&OpenAIToolDefView::new(self.tools.tool_at(index)))?;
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

impl<'a> OpenAIToolDefView<'a> {
    const fn new(def: ToolDefinition<'a>) -> Self {
        Self {
            kind: "function",
            function: OpenAIToolFunctionView(def),
        }
    }
}

struct OpenAIToolFunctionView<'a>(ToolDefinition<'a>);

#[derive(Serialize)]
struct OpenAIToolFunctionPayload<'a> {
    name: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    description: Option<&'a str>,
    parameters: ToolSchemaRef<'a>,
    #[serde(skip_serializing_if = "Option::is_none")]
    strict: Option<bool>,
}

impl Serialize for OpenAIToolFunctionView<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        if self.0.strict == Some(true) {
            self.0
                .parameters
                .validate_with(validate_openai_strict_schema::<S::Error>)?;
        }
        OpenAIToolFunctionPayload {
            name: self.0.name.as_str(),
            description: self.0.description,
            parameters: self.0.parameters,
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
        json_schema: ChatJsonSchemaPayloadView<'a>,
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
                json_schema: ChatJsonSchemaPayloadView {
                    name: *name,
                    description: *description,
                    schema,
                    strict: *strict,
                },
            },
        }
    }
}

#[derive(Serialize)]
struct ChatJsonSchemaPayloadView<'a> {
    name: SchemaName<'a>,
    #[serde(skip_serializing_if = "Option::is_none")]
    description: Option<&'a str>,
    schema: &'a Value,
    strict: bool,
}
