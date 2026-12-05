//! Anthropic Messages API (`/v1/messages`) 零拷贝直写视图。

mod blocks;
mod messages;

use aelita_types::anthropic::CacheControl;
use aelita_types::basic_types::{ContentBlock, ToolChoice};
use aelita_types::context::ConversationItem;
use aelita_types::id::{ContainerId, EndpointUrl, MaxOutputTokens};
use aelita_types::prompt::SystemPrompt;
use aelita_types::protocol::{ApiProtocol, ReasoningSummary};
use serde::{
    Serialize, Serializer,
    ser::{Error as SerializeError, SerializeSeq},
};
use serde_json::Value;

use crate::common::{
    CompactionResolution, FlatItemIter, native_compaction_matches_endpoint, non_blank,
    resolve_compaction,
};
use crate::config::{
    CheckedSchemaRef, HostedTool, OutputFormat, ReasoningConfig, RequestMode, SerializationRequest,
    ServiceTier, StopSequences, ToolDefinition, ToolsConfig,
};
use crate::json_schema::{SchemaDialect, validate_value_strict_schema};

use messages::{AnthropicMessagesView, item_anthropic_role};

pub(crate) struct AnthropicView<'a> {
    pub(crate) req: &'a SerializationRequest<'a>,
}

#[derive(Serialize)]
struct AnthropicPayload<'a> {
    model: &'a str,
    max_tokens: MaxOutputTokens,
    stream: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    compaction: Option<CompactionDirective>,
    #[serde(skip_serializing_if = "Option::is_none")]
    container: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    service_tier: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    speed: Option<&'static str>,
    messages: AnthropicMessagesView<'a>,
    #[serde(skip_serializing_if = "Option::is_none")]
    system: Option<AnthropicSystemSeqView<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tools: Option<AnthropicToolSeqView<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_choice: Option<AnthropicToolChoiceView<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    stop_sequences: Option<StopSequences<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    thinking: Option<ThinkLevel>,
    #[serde(skip_serializing_if = "Option::is_none")]
    output_config: Option<OutputConfigView<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    metadata: Option<MetadataView<'a>>,
}

impl Serialize for AnthropicView<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let req = self.req;
        let compact = match req.mode {
            RequestMode::Standard => false,
            RequestMode::Compact => true,
            RequestMode::CompactTrigger => {
                return Err(S::Error::custom(
                    "Anthropic Messages does not support compaction_trigger mode",
                ));
            }
            RequestMode::WebSocket(_) => {
                return Err(S::Error::custom(
                    "Anthropic Messages does not support WebSocket incremental mode",
                ));
            }
        };
        let items = req.context.conversations();
        let scan = scan_anthropic_context::<S::Error>(items, req.config.endpoint_url)?;
        if !scan.has_messages {
            return Err(S::Error::custom(
                "Anthropic Messages requires at least one message",
            ));
        }
        let (thinking, effort) =
            plan_thinking::<S::Error>(req.config.reasoning, req.config.max_tokens)?;
        let active_tools = req.config.tools.filter(|t| t.total_len() > 0);
        if active_tools.is_some_and(|t| t.has_forced_choice())
            && matches!(thinking, Some(ThinkLevel::Enabled { .. }))
        {
            return Err(S::Error::custom(
                "Anthropic forced tool_choice is incompatible with manual budget thinking",
            ));
        }
        let output_schema = match req.config.output_format {
            None | Some(OutputFormat::Text) => None,
            Some(OutputFormat::JsonObject) => {
                return Err(S::Error::custom(
                    "Anthropic Messages does not support schemaless json_object; provide OutputFormat::JsonSchema with an explicit object schema",
                ));
            }
            Some(OutputFormat::JsonSchema { schema, .. }) => {
                validate_value_strict_schema::<S::Error>(schema, SchemaDialect::AnthropicStrict)?;
                Some(*schema)
            }
        };
        let (service_tier, speed) = match req.config.service_tier {
            None => (None, None),
            Some(ServiceTier::Auto | ServiceTier::Flex | ServiceTier::Priority) => {
                (Some("auto"), None)
            }
            Some(ServiceTier::Standard) => (Some("standard_only"), None),
            Some(ServiceTier::Fast) => (None, Some("fast")),
        };
        let has_config_system = req
            .config
            .system
            .is_some_and(|sp| sp.segments.iter().any(|s| non_blank(&s.content).is_some()));

        AnthropicPayload {
            model: req.config.model.as_str(),
            max_tokens: req.config.max_tokens,
            stream: req.config.stream,
            compaction: compact.then_some(CompactionDirective::Summarize),
            container: req
                .config
                .container_id
                .or(scan.latest_pause_container)
                .map(ContainerId::as_str),
            service_tier,
            speed,
            messages: AnthropicMessagesView {
                items,
                endpoint_url: req.config.endpoint_url,
            },
            system: (has_config_system || scan.has_system_items).then_some(
                AnthropicSystemSeqView {
                    system: req.config.system,
                    items: if scan.has_system_items { items } else { &[] },
                },
            ),
            tools: active_tools.map(AnthropicToolSeqView),
            tool_choice: active_tools.and_then(resolve_tool_choice),
            stop_sequences: req.config.stop_sequences,
            thinking,
            output_config: (effort.is_some() || output_schema.is_some()).then_some(
                OutputConfigView {
                    effort,
                    format: output_schema.map(|schema| AnthropicJsonSchemaFormatView {
                        kind: "json_schema",
                        schema,
                    }),
                },
            ),
            metadata: req.config.user_id.map(|user_id| MetadataView { user_id }),
        }
        .serialize(serializer)
    }
}

#[derive(Debug, Clone, Copy, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum ThinkLevel {
    Enabled {
        budget_tokens: u32,
        #[serde(skip_serializing_if = "Option::is_none")]
        display: Option<&'static str>,
    },
    Disabled,
    Adaptive {
        #[serde(skip_serializing_if = "Option::is_none")]
        display: Option<&'static str>,
    },
}

const fn summary_to_display(summary: Option<ReasoningSummary>) -> Option<&'static str> {
    match summary {
        None => None,
        Some(ReasoningSummary::None) => Some("omitted"),
        Some(ReasoningSummary::Auto | ReasoningSummary::Concise | ReasoningSummary::Detailed) => {
            Some("summarized")
        }
    }
}

fn plan_thinking<E: SerializeError>(
    reasoning: Option<ReasoningConfig>,
    max_tokens: MaxOutputTokens,
) -> Result<(Option<ThinkLevel>, Option<&'static str>), E> {
    match reasoning {
        None => Ok((None, None)),
        Some(ReasoningConfig::Disabled) => Ok((Some(ThinkLevel::Disabled), None)),
        Some(ReasoningConfig::Effort { effort, summary }) => Ok((
            Some(ThinkLevel::Adaptive {
                display: summary_to_display(summary),
            }),
            effort.to_anthropic_effort(),
        )),
        Some(ReasoningConfig::Budget {
            budget_tokens,
            summary,
        }) => {
            let (budget, max) = (budget_tokens.into_inner(), max_tokens.into_inner());
            if budget >= max {
                return Err(E::custom(format!(
                    "Anthropic thinking budget {budget} must be < max_tokens {max}"
                )));
            }
            Ok((
                Some(ThinkLevel::Enabled {
                    budget_tokens: budget,
                    display: summary_to_display(summary),
                }),
                None,
            ))
        }
    }
}

struct AnthropicContextScan<'a> {
    has_messages: bool,
    has_system_items: bool,
    latest_pause_container: Option<&'a ContainerId>,
}

fn scan_anthropic_context<'a, E: SerializeError>(
    items: &'a [ConversationItem],
    endpoint_url: Option<&EndpointUrl>,
) -> Result<AnthropicContextScan<'a>, E> {
    let mut scan = AnthropicContextScan {
        has_messages: false,
        has_system_items: false,
        latest_pause_container: None,
    };
    let (mut iter, mut reasoning_covered) = (FlatItemIter::new(items), None);
    while let Some(item) = iter.next() {
        match item {
            ConversationItem::System(sys) => {
                if !scan.has_system_items && non_blank(&sys.content).is_some() {
                    scan.has_system_items = true;
                }
            }
            ConversationItem::Compaction(c) => {
                if matches!(
                    resolve_compaction(c, ApiProtocol::AnthropicMessages, endpoint_url),
                    CompactionResolution::IncompatibleNative
                ) {
                    return Err(E::custom(
                        "Anthropic cannot consume native compaction state from another protocol without fallback summary",
                    ));
                }
            }
            ConversationItem::Assistant(a) => {
                for block in &a.content {
                    if let ContentBlock::Compaction(n) = block
                        && !native_compaction_matches_endpoint(
                            n,
                            ApiProtocol::AnthropicMessages,
                            endpoint_url,
                        )
                    {
                        return Err(E::custom(
                            "Anthropic cannot consume native compaction block from another protocol or endpoint",
                        ));
                    }
                }
            }
            ConversationItem::MessagesPause(p) => {
                if let Some(cid) = p.container_id.as_ref() {
                    scan.latest_pause_container = Some(cid);
                }
            }
            _ => {}
        }
        if !scan.has_messages
            && item_anthropic_role(item, &iter, endpoint_url, &mut reasoning_covered).is_some()
        {
            scan.has_messages = true;
        }
    }
    Ok(scan)
}

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum CompactionDirective {
    Summarize,
}

struct AnthropicSystemSeqView<'a> {
    system: Option<&'a SystemPrompt>,
    items: &'a [ConversationItem],
}

impl Serialize for AnthropicSystemSeqView<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut seq = serializer.serialize_seq(None)?;
        if let Some(sp) = self.system {
            for seg in sp.segments.iter() {
                if let Some(text) = non_blank(&seg.content) {
                    seq.serialize_element(&SystemTextBlockView {
                        kind: "text",
                        text,
                        cache_control: seg.cache_control.as_ref(),
                    })?;
                }
            }
        }
        for item in FlatItemIter::new(self.items) {
            if let ConversationItem::System(sys) = item
                && let Some(text) = non_blank(&sys.content)
            {
                seq.serialize_element(&SystemTextBlockView {
                    kind: "text",
                    text,
                    cache_control: sys.cache_control.as_ref(),
                })?;
            }
        }
        seq.end()
    }
}

#[derive(Serialize)]
struct SystemTextBlockView<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    text: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    cache_control: Option<&'a CacheControl>,
}

#[derive(Serialize)]
struct OutputConfigView<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    effort: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    format: Option<AnthropicJsonSchemaFormatView<'a>>,
}

#[derive(Serialize)]
struct AnthropicJsonSchemaFormatView<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    schema: &'a Value,
}

#[derive(Serialize)]
struct MetadataView<'a> {
    user_id: &'a str,
}

fn resolve_tool_choice(tools: ToolsConfig<'_>) -> Option<AnthropicToolChoiceView<'_>> {
    let d = tools.parallel() == Some(false);
    match tools.choice() {
        Some(c) => Some(AnthropicToolChoiceView::from_choice(c, d)),
        None if d => Some(AnthropicToolChoiceView::Auto {
            disable_parallel_tool_use: Some(true),
        }),
        None => None,
    }
}

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum AnthropicToolChoiceView<'a> {
    Auto {
        #[serde(skip_serializing_if = "Option::is_none")]
        disable_parallel_tool_use: Option<bool>,
    },
    Any {
        #[serde(skip_serializing_if = "Option::is_none")]
        disable_parallel_tool_use: Option<bool>,
    },
    None,
    Tool {
        name: &'a str,
        #[serde(skip_serializing_if = "Option::is_none")]
        disable_parallel_tool_use: Option<bool>,
    },
}

impl<'a> AnthropicToolChoiceView<'a> {
    fn from_choice(choice: &'a ToolChoice, disable_parallel: bool) -> Self {
        let d = disable_parallel.then_some(true);
        match choice {
            ToolChoice::Auto => Self::Auto {
                disable_parallel_tool_use: d,
            },
            ToolChoice::Required => Self::Any {
                disable_parallel_tool_use: d,
            },
            ToolChoice::None => Self::None,
            ToolChoice::Function { name } => Self::Tool {
                name: name.as_str(),
                disable_parallel_tool_use: d,
            },
        }
    }
}

struct AnthropicToolSeqView<'a>(ToolsConfig<'a>);

impl Serialize for AnthropicToolSeqView<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut seq = serializer.serialize_seq(Some(self.0.total_len()))?;
        if let Some(custom) = self.0.custom() {
            for i in 0..custom.tool_len() {
                seq.serialize_element(&AnthropicToolDefView(custom.tool_at(i)))?;
            }
        }
        for tool in self.0.hosted() {
            seq.serialize_element(&AnthropicHostedToolView(*tool))?;
        }
        seq.end()
    }
}

struct AnthropicToolDefView<'a>(ToolDefinition<'a>);

#[derive(Serialize)]
struct AnthropicToolDefPayload<'a> {
    name: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    description: Option<&'a str>,
    input_schema: CheckedSchemaRef<'a>,
    #[serde(skip_serializing_if = "Option::is_none")]
    strict: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    defer_loading: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    cache_control: Option<&'a CacheControl>,
}

impl Serialize for AnthropicToolDefView<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let strict = self.0.strict == Some(true);
        if strict {
            self.0
                .parameters
                .validate_strict::<S::Error>(SchemaDialect::AnthropicStrict)?;
        }
        AnthropicToolDefPayload {
            name: self.0.name.as_str(),
            description: self.0.description,
            input_schema: CheckedSchemaRef(self.0.parameters, strict),
            strict: self.0.strict,
            defer_loading: self.0.defer_loading.filter(|v| *v),
            cache_control: self.0.cache_control,
        }
        .serialize(serializer)
    }
}

#[derive(Serialize)]
struct BuiltinHostedTool {
    #[serde(rename = "type")]
    kind: &'static str,
    name: &'static str,
}

struct AnthropicHostedToolView<'a>(HostedTool<'a>);

impl Serialize for AnthropicHostedToolView<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self.0 {
            HostedTool::WebSearch => BuiltinHostedTool {
                kind: "web_search_20250305",
                name: "web_search",
            }
            .serialize(serializer),
            HostedTool::CodeExecution => BuiltinHostedTool {
                kind: "code_execution_20250825",
                name: "code_execution",
            }
            .serialize(serializer),
            HostedTool::Custom(value) => value.serialize(serializer),
        }
    }
}
