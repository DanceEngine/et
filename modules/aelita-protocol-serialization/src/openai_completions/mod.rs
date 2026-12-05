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

use crate::common::{CompactionResolution, FlatItemIter, non_blank, resolve_compaction};
use crate::config::{
    CheckedSchemaRef, OutputFormat, ReasoningConfig, RequestMode, SerializationRequest,
    StopSequences, Temperature, TextVerbosity, ToolDefSource, ToolDefinition, TopP,
};
use crate::json_schema::SchemaDialect;
use crate::openai_common::{
    OpenAiJsonSchemaPayload, openai_service_tier_wire, validate_openai_output_format,
};

use assistant::TurnSummary;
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
            .is_some_and(|sp| sp.segments.iter().any(|s| non_blank(&s.content).is_some()));
        let has_item_msg =
            validate_and_check_chat_items::<S::Error>(items, req.config.endpoint_url)?;
        if !has_config_system && !has_item_msg {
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
        let active = tools_cfg.filter(|_| custom_len > 0);

        ChatCompletionPayload {
            service_tier: req.config.service_tier.map(openai_service_tier_wire),
            model: req.config.model.as_str(),
            max_completion_tokens: req.config.max_tokens,
            stream: req.config.stream,
            stream_options: req.config.stream.then_some(OpenAIStreamOptions {
                include_usage: true,
            }),
            messages: OpenAIMessagesView {
                items,
                system: req.config.system,
                system_role,
                endpoint_url: req.config.endpoint_url,
            },
            tools: active.and_then(|t| t.custom()).map(OpenAIToolSeqView),
            tool_choice: active.and_then(|t| t.choice()).map(OpenAIToolChoiceView),
            parallel_tool_calls: active.and_then(|t| t.parallel()),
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
        let strict = self.0.strict == Some(true);
        if strict {
            self.0
                .parameters
                .validate_strict::<S::Error>(SchemaDialect::OpenAiStrict)?;
        }
        OpenAIToolFunctionPayload {
            name: self.0.name.as_str(),
            description: self.0.description,
            parameters: CheckedSchemaRef(self.0.parameters, strict),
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
