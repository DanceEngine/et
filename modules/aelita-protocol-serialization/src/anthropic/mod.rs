//! Anthropic Messages API (`/v1/messages`) 零拷贝直写视图。

mod blocks;
mod messages;
mod thinking;

use aelita_types::anthropic::CacheControl;
use aelita_types::basic_types::{ContentBlock, ToolChoice};
use aelita_types::context::ConversationItem;
use aelita_types::id::{ContainerId, EndpointUrl, MaxOutputTokens};
use aelita_types::prompt::SystemPrompt;
use aelita_types::protocol::ApiProtocol;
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
    HostedTool, OutputFormat, RequestMode, SerializationRequest, ServiceTier, StopSequences,
    ToolDefinition, ToolSchemaRef, ToolsConfig,
};
use crate::json_schema::validate_anthropic_strict_schema;

use messages::{AnthropicMessagesView, item_produces_anthropic_message};
use thinking::{ThinkLevel, plan_thinking};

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

        let thinking = plan_thinking::<S::Error>(req.config.reasoning, req.config.max_tokens)?;
        let tools_cfg = req.config.tools;
        if tools_cfg.is_some_and(|t| t.has_forced_choice())
            && matches!(thinking.thinking, Some(ThinkLevel::Enabled { .. }))
        {
            return Err(S::Error::custom(
                "Anthropic forced tool_choice is incompatible with manual budget thinking",
            ));
        }

        let output_schema = validate_output_format::<S::Error>(req.config.output_format)?;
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
            .is_some_and(|sp| sp.segments.iter().any(|seg| non_blank(&seg.content).is_some()));
        let system_view = (has_config_system || scan.has_system_items).then_some(
            AnthropicSystemSeqView {
                system: req.config.system,
                items: if scan.has_system_items { items } else { &[] },
            },
        );
        let tool_choice = tools_cfg.and_then(resolve_tool_choice);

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
            system: system_view,
            tools: tools_cfg
                .filter(|t| t.total_len() > 0)
                .map(AnthropicToolSeqView),
            tool_choice,
            stop_sequences: req.config.stop_sequences,
            thinking: thinking.thinking,
            output_config: (thinking.effort.is_some() || output_schema.is_some()).then_some(
                OutputConfigView {
                    effort: thinking.effort,
                    format: output_schema.map(AnthropicJsonSchemaFormatView::new),
                },
            ),
            metadata: req.config.user_id.map(|user_id| MetadataView { user_id }),
        }
        .serialize(serializer)
    }
}

fn resolve_tool_choice(tools: ToolsConfig<'_>) -> Option<AnthropicToolChoiceView<'_>> {
    let disable_parallel = tools.parallel() == Some(false);
    match tools.choice() {
        Some(choice) => Some(AnthropicToolChoiceView::from_choice(
            choice,
            disable_parallel,
        )),
        None if disable_parallel && tools.total_len() > 0 => {
            Some(AnthropicToolChoiceView::from_choice(&ToolChoice::Auto, true))
        }
        None => None,
    }
}

fn validate_output_format<'a, E: SerializeError>(
    format: Option<&'a OutputFormat<'a>>,
) -> Result<Option<&'a Value>, E> {
    match format {
        None | Some(OutputFormat::Text) => Ok(None),
        Some(OutputFormat::JsonObject) => Err(E::custom(
            "Anthropic Messages does not support schemaless json_object; provide OutputFormat::JsonSchema with an explicit object schema",
        )),
        Some(OutputFormat::JsonSchema { schema, .. }) => {
            validate_anthropic_strict_schema::<E>(schema)?;
            Ok(Some(*schema))
        }
    }
}

struct AnthropicContextScan<'a> {
    has_messages: bool,
    has_system_items: bool,
    latest_pause_container: Option<&'a ContainerId>,
}

/// 单趟前置扫描：合并压缩归属校验、空消息判定、系统条目探测与最新 pause 容器提取。
fn scan_anthropic_context<'a, E: SerializeError>(
    items: &'a [ConversationItem],
    endpoint_url: Option<&EndpointUrl>,
) -> Result<AnthropicContextScan<'a>, E> {
    let mut scan = AnthropicContextScan {
        has_messages: false,
        has_system_items: false,
        latest_pause_container: None,
    };
    for item in FlatItemIter::new(items) {
        match item {
            ConversationItem::System(sys) => {
                if !scan.has_system_items && non_blank(&sys.content).is_some() {
                    scan.has_system_items = true;
                }
            }
            ConversationItem::Compaction(compaction) => {
                match resolve_compaction(compaction, ApiProtocol::AnthropicMessages, endpoint_url) {
                    CompactionResolution::IncompatibleNative => {
                        return Err(E::custom(
                            "Anthropic cannot consume native compaction state from another protocol without fallback summary",
                        ));
                    }
                    CompactionResolution::NativeAnthropic(_) | CompactionResolution::Summary(_) => {
                        scan.has_messages = true;
                    }
                    CompactionResolution::NativeResponses(_) | CompactionResolution::Empty => {}
                }
            }
            ConversationItem::Assistant(assistant) => {
                for block in &assistant.content {
                    if let ContentBlock::Compaction(native) = block
                        && !native_compaction_matches_endpoint(
                            native,
                            ApiProtocol::AnthropicMessages,
                            endpoint_url,
                        )
                    {
                        return Err(E::custom(
                            "Anthropic cannot consume native compaction block from another protocol or endpoint",
                        ));
                    }
                }
                if !scan.has_messages && item_produces_anthropic_message(item, endpoint_url) {
                    scan.has_messages = true;
                }
            }
            ConversationItem::MessagesPause(pause) => {
                if let Some(cid) = pause.container_id.as_ref() {
                    scan.latest_pause_container = Some(cid);
                }
                if !scan.has_messages && item_produces_anthropic_message(item, endpoint_url) {
                    scan.has_messages = true;
                }
            }
            _ => {
                if !scan.has_messages && item_produces_anthropic_message(item, endpoint_url) {
                    scan.has_messages = true;
                }
            }
        }
    }
    Ok(scan)
}

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum CompactionDirective {
    Summarize,
}

// ── System 序列视图 ───────────────────────────────────────────────────────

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
                    seq.serialize_element(&SystemTextBlockView::new(
                        text,
                        seg.cache_control.as_ref(),
                    ))?;
                }
            }
        }
        for item in FlatItemIter::new(self.items) {
            if let ConversationItem::System(sys) = item
                && let Some(text) = non_blank(&sys.content)
            {
                seq.serialize_element(&SystemTextBlockView::new(
                    text,
                    sys.cache_control.as_ref(),
                ))?;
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

impl<'a> SystemTextBlockView<'a> {
    const fn new(text: &'a str, cache_control: Option<&'a CacheControl>) -> Self {
        Self {
            kind: "text",
            text,
            cache_control,
        }
    }
}

// ── OutputConfig / Metadata / ToolChoice / Tools ──────────────────────────

#[derive(Serialize)]
struct OutputConfigView<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    effort: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    format: Option<AnthropicJsonSchemaFormatView<'a>>,
}

#[derive(Serialize)]
struct AnthropicJsonSchemaFormatView<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    schema: &'a Value,
}

impl<'a> AnthropicJsonSchemaFormatView<'a> {
    const fn new(schema: &'a Value) -> Self {
        Self {
            kind: "json_schema",
            schema,
        }
    }
}

#[derive(Serialize)]
struct MetadataView<'a> {
    user_id: &'a str,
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
        let disable_parallel_tool_use = disable_parallel.then_some(true);
        match choice {
            ToolChoice::Auto => Self::Auto {
                disable_parallel_tool_use,
            },
            ToolChoice::Required => Self::Any {
                disable_parallel_tool_use,
            },
            ToolChoice::None => Self::None,
            ToolChoice::Function { name } => Self::Tool {
                name: name.as_str(),
                disable_parallel_tool_use,
            },
        }
    }
}

struct AnthropicToolSeqView<'a>(ToolsConfig<'a>);

impl Serialize for AnthropicToolSeqView<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut seq = serializer.serialize_seq(Some(self.0.total_len()))?;
        if let Some(custom) = self.0.custom() {
            for index in 0..custom.tool_len() {
                seq.serialize_element(&AnthropicToolDefView(custom.tool_at(index)))?;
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
    input_schema: ToolSchemaRef<'a>,
    #[serde(skip_serializing_if = "Option::is_none")]
    strict: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    defer_loading: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    cache_control: Option<&'a CacheControl>,
}

impl Serialize for AnthropicToolDefView<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        if self.0.strict == Some(true) {
            self.0
                .parameters
                .validate_with(validate_anthropic_strict_schema::<S::Error>)?;
        }
        AnthropicToolDefPayload {
            name: self.0.name.as_str(),
            description: self.0.description,
            input_schema: self.0.parameters,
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
