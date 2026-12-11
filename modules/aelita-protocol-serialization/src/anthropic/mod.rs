//! Anthropic Messages API (`/v1/messages`) 零拷贝直写视图。

mod blocks;
mod messages;
mod validate;

use aelita_protocol::anthropic::types::input::{MessageParam, SystemPromptParam};
use aelita_protocol::anthropic::types::request::{
    BillingPolicy, CompactionConfig, CompactionConfigType, ContainerParam, ContextManagementConfig,
    CreateMessageRequest, DiagnosticsParam, EffortLevel, FallbackCreditTokenParam, FallbacksParam,
    JsonOutputFormat, JsonOutputFormatType, McpServerUrlDefinition, Metadata, RequestServiceTier,
    RequestSpeed, ThinkingConfig, ThinkingDisplay, ThreadParam, TokenTaskBudget,
};
use aelita_protocol::anthropic::types::tools::{
    CacheControlEphemeral, ToolChoice as AnthropicToolChoice,
};
use aelita_types::anthropic::CacheControl;
use aelita_types::basic_types::{ContentBlock, ToolChoice, ToolExecOutput};
use aelita_types::context::{CompactionPayload, ConversationItem};
use aelita_types::id::{ContainerId, EndpointUrl, MaxOutputTokens};
use aelita_types::prompt::{PromptContent, SystemPrompt};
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
    CheckedSchemaRef, HostedTool, OutputFormat, ReasoningConfig, ReasoningLevel, RequestMode,
    SerializationRequest, ServiceTier, StopSequences, ToolDefinition, ToolSchemaRef, ToolsConfig,
};
use crate::json_schema::{
    SchemaDialect, validate_raw_root_object_schema, validate_root_object_schema,
    validate_value_strict_schema,
};

use messages::{AnthropicMessagesView, item_anthropic_role, messages_block_is_sendable};
use validate::{
    validate_cache_control, validate_create_request, validate_json_object,
    validate_native_compaction_block, validate_native_messages_block, validate_request_options,
    validate_thinking, validate_tool, validate_tool_choice,
};

pub(crate) struct AnthropicView<'a> {
    pub(crate) req: &'a SerializationRequest<'a>,
}

#[derive(Clone, Copy)]
pub struct CreateMessageRequestView<'a> {
    request: &'a CreateMessageRequest,
}

impl<'a> CreateMessageRequestView<'a> {
    #[must_use]
    pub const fn new(request: &'a CreateMessageRequest) -> Self {
        Self { request }
    }
}

impl Serialize for CreateMessageRequestView<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        validate_create_request::<S::Error>(self.request)?;
        self.request.serialize(serializer)
    }
}

#[derive(Serialize)]
#[serde(untagged)]
enum AnthropicMessagesBody<'a> {
    Projected(AnthropicMessagesView<'a>),
    Override(&'a [MessageParam]),
}

#[derive(Serialize)]
#[serde(untagged)]
enum AnthropicSystemBody<'a> {
    Projected(AnthropicSystemSeqView<'a>),
    Override(&'a SystemPromptParam),
}

#[derive(Serialize)]
#[serde(untagged)]
enum AnthropicContainerBody<'a> {
    Id(&'a str),
    Typed(&'a ContainerParam),
}

#[derive(Serialize)]
#[serde(untagged)]
enum AnthropicCompactionBody<'a> {
    Summarize {
        #[serde(rename = "type")]
        ty: CompactionConfigType,
    },
    Typed(&'a CompactionConfig),
}

#[derive(Serialize)]
#[serde(untagged)]
enum AnthropicToolChoiceBody<'a> {
    Projected(AnthropicToolChoiceView<'a>),
    Typed(&'a AnthropicToolChoice),
}

#[derive(Serialize)]
#[serde(untagged)]
enum AnthropicJsonSchemaFormatBody<'a> {
    Borrowed {
        #[serde(rename = "type")]
        ty: JsonOutputFormatType,
        schema: &'a Value,
    },
    Typed(&'a JsonOutputFormat),
}

#[derive(Serialize)]
struct AnthropicPayload<'a> {
    model: &'a str,
    max_tokens: MaxOutputTokens,
    stream: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    betas: Option<&'a [String]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    billing_policy: Option<BillingPolicy>,
    #[serde(skip_serializing_if = "Option::is_none")]
    cache_control: Option<CacheControlEphemeral>,
    #[serde(skip_serializing_if = "Option::is_none")]
    compaction: Option<AnthropicCompactionBody<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    container: Option<AnthropicContainerBody<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    context_management: Option<&'a ContextManagementConfig>,
    #[serde(skip_serializing_if = "Option::is_none")]
    diagnostics: Option<&'a DiagnosticsParam>,
    #[serde(skip_serializing_if = "Option::is_none")]
    fallback_credit_token: Option<&'a FallbackCreditTokenParam>,
    #[serde(skip_serializing_if = "Option::is_none")]
    fallbacks: Option<&'a FallbacksParam>,
    #[serde(skip_serializing_if = "Option::is_none")]
    inference_geo: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    mcp_servers: Option<&'a [McpServerUrlDefinition]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    service_tier: Option<RequestServiceTier>,
    #[serde(skip_serializing_if = "Option::is_none")]
    speed: Option<RequestSpeed>,
    messages: AnthropicMessagesBody<'a>,
    #[serde(skip_serializing_if = "Option::is_none")]
    system: Option<AnthropicSystemBody<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tools: Option<AnthropicToolSeqView<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_choice: Option<AnthropicToolChoiceBody<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    stop_sequences: Option<StopSequences<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    thinking: Option<ThinkingConfig>,
    #[serde(skip_serializing_if = "Option::is_none")]
    thread: Option<&'a ThreadParam>,
    #[serde(skip_serializing_if = "Option::is_none")]
    output_config: Option<OutputConfigView<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    output_format: Option<&'a JsonOutputFormat>,
    #[serde(skip_serializing_if = "Option::is_none")]
    metadata: Option<AnthropicMetadataBody<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    user_profile_id: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    workspace_id: Option<&'a str>,
}

#[derive(Serialize)]
#[serde(untagged)]
enum AnthropicMetadataBody<'a> {
    UserId(MetadataView<'a>),
    Typed(&'a Metadata),
}

impl Serialize for AnthropicView<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let req = self.req;
        let opts = req.config.anthropic;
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
        if req.config.openai_chat_completions.is_some() {
            return Err(S::Error::custom(
                "openai_chat_completions options are only supported for OpenAI Chat Completions protocol",
            ));
        }
        if req.config.openai_responses.is_some() {
            return Err(S::Error::custom(
                "openai_responses options are only supported for OpenAI Responses protocol",
            ));
        }
        let items = req.items;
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
        let has_output_format = output_schema.is_some()
            || opts.is_some_and(|o| {
                o.output_config.as_ref().is_some_and(|c| c.format.is_some())
                    || o.output_format.is_some()
            });
        if let Some(o) = opts {
            validate_request_options::<S::Error>(
                o,
                req.config.max_tokens.into_inner(),
                has_output_format,
            )?;
        }
        let has_config_system = if let Some(sp) = req.config.system {
            let mut any = false;
            for seg in sp.segments.iter() {
                if non_blank(&seg.content).is_some() {
                    validate_cache_control::<S::Error>(seg.cache_control.as_ref())?;
                    any = true;
                }
            }
            any
        } else {
            false
        };
        let scan = scan_anthropic_context::<S::Error>(
            items,
            req.config.endpoint_url,
            opts.and_then(|o| o.messages.as_deref()).is_some(),
        )?;
        let messages = if let Some(override_msgs) = opts.and_then(|o| o.messages.as_deref()) {
            AnthropicMessagesBody::Override(override_msgs)
        } else {
            if !scan.has_messages {
                return Err(S::Error::custom(
                    "Anthropic Messages requires at least one message",
                ));
            }
            AnthropicMessagesBody::Projected(AnthropicMessagesView {
                items,
                endpoint_url: req.config.endpoint_url,
            })
        };
        let system = match (
            has_config_system || scan.has_system_items,
            opts.and_then(|o| o.system.as_ref()),
        ) {
            (true, Some(_)) => {
                return Err(S::Error::custom(
                    "conflicting system prompt between InferenceConfig/context and anthropic options",
                ));
            }
            (false, Some(override_sys)) => Some(AnthropicSystemBody::Override(override_sys)),
            (true, None) => Some(AnthropicSystemBody::Projected(AnthropicSystemSeqView {
                system: req.config.system,
                items: if scan.has_system_items { items } else { &[] },
            })),
            (false, None) => None,
        };
        let (base_thinking, base_effort) =
            plan_thinking::<S::Error>(req.config.reasoning, req.config.max_tokens)?;
        let thinking = match (base_thinking, opts.and_then(|o| o.thinking)) {
            (Some(_), Some(_)) => {
                return Err(S::Error::custom(
                    "conflicting thinking between ReasoningConfig and anthropic options",
                ));
            }
            (Some(t), None) | (None, Some(t)) => Some(t),
            (None, None) => None,
        };
        let opt_output = opts.and_then(|o| o.output_config.as_ref());
        let effort = match (base_effort, opt_output.and_then(|c| c.effort)) {
            (Some(_), Some(_)) => {
                return Err(S::Error::custom(
                    "conflicting output_config.effort between ReasoningConfig and anthropic options",
                ));
            }
            (Some(e), None) | (None, Some(e)) => Some(e),
            (None, None) => None,
        };
        let format = match (output_schema, opt_output.and_then(|c| c.format.as_ref())) {
            (Some(_), Some(_)) => {
                return Err(S::Error::custom(
                    "conflicting output_config.format between OutputFormat and anthropic options",
                ));
            }
            (Some(schema), None) => Some(AnthropicJsonSchemaFormatBody::Borrowed {
                ty: JsonOutputFormatType::JsonSchema,
                schema,
            }),
            (None, Some(typed)) => Some(AnthropicJsonSchemaFormatBody::Typed(typed)),
            (None, None) => None,
        };
        let task_budget = opt_output.and_then(|c| c.task_budget);
        let active_tools = req.config.tools.filter(|t| t.total_len() > 0);
        let projected_choice = active_tools.and_then(resolve_tool_choice);
        let tool_choice = match (projected_choice, opts.and_then(|o| o.tool_choice.as_ref())) {
            (Some(_), Some(_)) => {
                return Err(S::Error::custom(
                    "conflicting tool_choice between ToolsConfig and anthropic options",
                ));
            }
            (None, Some(typed)) => {
                validate_tool_choice::<S::Error>(typed, active_tools.is_some(), thinking)?;
                Some(AnthropicToolChoiceBody::Typed(typed))
            }
            (Some(view), None) => {
                if active_tools.is_some_and(|t| t.has_forced_choice())
                    && matches!(thinking, Some(ThinkingConfig::Enabled { .. }))
                {
                    return Err(S::Error::custom(
                        "Anthropic forced tool_choice is incompatible with manual budget thinking",
                    ));
                }
                Some(AnthropicToolChoiceBody::Projected(view))
            }
            (None, None) => None,
        };
        let (base_tier, base_speed) = match req.config.service_tier {
            None => (None, None),
            Some(ServiceTier::Auto | ServiceTier::Flex | ServiceTier::Priority) => {
                (Some(RequestServiceTier::Auto), None)
            }
            Some(ServiceTier::Standard) => (Some(RequestServiceTier::StandardOnly), None),
            Some(ServiceTier::Fast) => (None, Some(RequestSpeed::Fast)),
            Some(ServiceTier::Scale | ServiceTier::Ultrafast) => {
                return Err(S::Error::custom(
                    "Anthropic Messages does not support scale or ultrafast service_tier",
                ));
            }
        };
        if req.config.service_tier.is_some()
            && opts.is_some_and(|o| o.service_tier.is_some() || o.speed.is_some())
        {
            return Err(S::Error::custom(
                "conflicting service_tier or speed between InferenceConfig and anthropic options",
            ));
        }
        let service_tier = base_tier.or_else(|| opts.and_then(|o| o.service_tier));
        let speed = base_speed.or_else(|| opts.and_then(|o| o.speed));
        let compaction = match (compact, opts.and_then(|o| o.compaction.as_ref())) {
            (true, Some(_)) => {
                return Err(S::Error::custom(
                    "conflicting compaction between RequestMode::Compact and anthropic options",
                ));
            }
            (true, None) => Some(AnthropicCompactionBody::Summarize {
                ty: CompactionConfigType::Summarize,
            }),
            (false, Some(cfg)) => Some(AnthropicCompactionBody::Typed(cfg)),
            (false, None) => None,
        };
        let container = match (
            req.config.container_id,
            opts.and_then(|o| o.container.as_ref()),
        ) {
            (Some(_), Some(_)) => {
                return Err(S::Error::custom(
                    "conflicting container between InferenceConfig::container_id and anthropic options",
                ));
            }
            (None, Some(typed)) => Some(AnthropicContainerBody::Typed(typed)),
            (base_id, None) => base_id
                .or(scan.latest_pause_container)
                .map(ContainerId::as_str)
                .map(AnthropicContainerBody::Id),
        };
        let metadata = match (req.config.user_id, opts.and_then(|o| o.metadata.as_ref())) {
            (Some(_), Some(_)) => {
                return Err(S::Error::custom(
                    "conflicting metadata between InferenceConfig::user_id and anthropic options",
                ));
            }
            (Some(user_id), None) => Some(AnthropicMetadataBody::UserId(MetadataView { user_id })),
            (None, Some(typed)) => Some(AnthropicMetadataBody::Typed(typed)),
            (None, None) => None,
        };

        AnthropicPayload {
            model: req.config.model.as_str(),
            max_tokens: req.config.max_tokens,
            stream: req.config.stream,
            betas: opts.and_then(|o| o.betas.as_deref()),
            billing_policy: opts.and_then(|o| o.billing_policy),
            cache_control: opts.and_then(|o| o.cache_control),
            compaction,
            container,
            context_management: opts.and_then(|o| o.context_management.as_ref()),
            diagnostics: opts.and_then(|o| o.diagnostics.as_ref()),
            fallback_credit_token: opts.and_then(|o| o.fallback_credit_token.as_ref()),
            fallbacks: opts.and_then(|o| o.fallbacks.as_ref()),
            inference_geo: opts.and_then(|o| o.inference_geo.as_deref()),
            mcp_servers: opts.and_then(|o| o.mcp_servers.as_deref()),
            service_tier,
            speed,
            messages,
            system,
            tools: active_tools.map(AnthropicToolSeqView),
            tool_choice,
            stop_sequences: req.config.stop_sequences,
            thinking,
            thread: opts.and_then(|o| o.thread.as_ref()),
            output_config: (effort.is_some() || format.is_some() || task_budget.is_some())
                .then_some(OutputConfigView {
                    effort,
                    format,
                    task_budget,
                }),
            output_format: opts.and_then(|o| o.output_format.as_ref()),
            metadata,
            user_profile_id: opts.and_then(|o| o.user_profile_id.as_deref()),
            workspace_id: opts.and_then(|o| o.workspace_id.as_deref()),
        }
        .serialize(serializer)
    }
}

const fn summary_to_display(summary: Option<ReasoningSummary>) -> Option<ThinkingDisplay> {
    match summary {
        None => None,
        Some(ReasoningSummary::None) => Some(ThinkingDisplay::Omitted),
        Some(ReasoningSummary::Auto | ReasoningSummary::Concise | ReasoningSummary::Detailed) => {
            Some(ThinkingDisplay::Summarized)
        }
    }
}

const fn level_to_effort(level: ReasoningLevel) -> Option<EffortLevel> {
    match level {
        ReasoningLevel::Minimal => None,
        ReasoningLevel::Low => Some(EffortLevel::Low),
        ReasoningLevel::Medium => Some(EffortLevel::Medium),
        ReasoningLevel::High => Some(EffortLevel::High),
        ReasoningLevel::Xhigh => Some(EffortLevel::Xhigh),
        ReasoningLevel::Max => Some(EffortLevel::Max),
    }
}

fn plan_thinking<E: SerializeError>(
    reasoning: Option<ReasoningConfig>,
    max_tokens: MaxOutputTokens,
) -> Result<(Option<ThinkingConfig>, Option<EffortLevel>), E> {
    match reasoning {
        None => Ok((None, None)),
        Some(ReasoningConfig::Disabled) => Ok((Some(ThinkingConfig::Disabled), None)),
        Some(ReasoningConfig::Effort { effort, summary }) => Ok((
            Some(ThinkingConfig::Adaptive {
                block_binding: None,
                display: summary_to_display(summary),
            }),
            level_to_effort(effort),
        )),
        Some(ReasoningConfig::Budget {
            budget_tokens,
            summary,
        }) => {
            let thinking = ThinkingConfig::Enabled {
                budget_tokens: budget_tokens.into_inner(),
                block_binding: None,
                display: summary_to_display(summary),
            };
            validate_thinking(thinking, max_tokens.into_inner())?;
            Ok((Some(thinking), None))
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
    messages_overridden: bool,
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
                if non_blank(&sys.content).is_some() {
                    validate_cache_control(sys.cache_control.as_ref())?;
                    scan.has_system_items = true;
                }
            }
            ConversationItem::User(u) if !messages_overridden => {
                for part in &u.prompt.content {
                    match part {
                        PromptContent::Text(t) if non_blank(&t.text).is_some() => {
                            validate_cache_control(t.cache_control.as_ref())?;
                        }
                        PromptContent::Image(img) => {
                            validate_cache_control(img.cache_control.as_ref())?;
                        }
                        _ => {}
                    }
                }
            }
            ConversationItem::ToolResult(tr) if !messages_overridden => {
                validate_cache_control(tr.cache_control.as_ref())?;
                if tr.is_error {
                    for out in &tr.content {
                        if let ToolExecOutput::Image(img) = out {
                            validate_cache_control(img.cache_control.as_ref())?;
                        }
                    }
                }
            }
            ConversationItem::Compaction(c) if !messages_overridden => {
                match resolve_compaction(c, ApiProtocol::AnthropicMessages, endpoint_url) {
                    CompactionResolution::IncompatibleNative => {
                        return Err(E::custom(
                            "Anthropic cannot consume native compaction state from another protocol without fallback summary",
                        ));
                    }
                    CompactionResolution::NativeAnthropic(block) => {
                        validate_native_compaction_block(block)?;
                    }
                    _ => {}
                }
            }
            ConversationItem::Assistant(a) if !messages_overridden => {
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
                if let Some(native_blocks) = a.messages_content.as_ref()
                    && native_blocks.iter().any(messages_block_is_sendable)
                {
                    for block in native_blocks.iter() {
                        if messages_block_is_sendable(block) {
                            validate_native_messages_block(block)?;
                        }
                    }
                } else {
                    for block in &a.content {
                        match block {
                            ContentBlock::Text(t) if non_blank(&t.text).is_some() => {
                                validate_cache_control(t.cache_control.as_ref())?;
                            }
                            ContentBlock::ToolUse(tu) => {
                                validate_cache_control(tu.cache_control.as_ref())?;
                                validate_json_object(tu.input.as_value(), "tool_use.input")?;
                            }
                            ContentBlock::Compaction(n) => {
                                if let CompactionPayload::Anthropic(b) = &n.payload {
                                    validate_native_compaction_block(b)?;
                                }
                            }
                            _ => {}
                        }
                    }
                }
            }
            ConversationItem::MessagesPause(p) if !messages_overridden => {
                if let Some(cid) = p.container_id.as_ref() {
                    scan.latest_pause_container = Some(cid);
                }
                for block in p.content.iter() {
                    if messages_block_is_sendable(block) {
                        validate_native_messages_block(block)?;
                    }
                }
            }
            _ => {}
        }
        if !messages_overridden
            && !scan.has_messages
            && item_anthropic_role(item, &iter, endpoint_url, &mut reasoning_covered).is_some()
        {
            scan.has_messages = true;
        }
    }
    Ok(scan)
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
    effort: Option<EffortLevel>,
    #[serde(skip_serializing_if = "Option::is_none")]
    format: Option<AnthropicJsonSchemaFormatBody<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    task_budget: Option<TokenTaskBudget>,
}

#[derive(Serialize)]
struct MetadataView<'a> {
    user_id: &'a str,
}

fn resolve_tool_choice(tools: ToolsConfig<'_>) -> Option<AnthropicToolChoiceView<'_>> {
    let disable = tools.parallel() == Some(false);
    match tools.choice() {
        Some(c) => Some(AnthropicToolChoiceView::from_choice(c, disable)),
        None if disable => Some(AnthropicToolChoiceView::Auto {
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
        let disable = disable_parallel.then_some(true);
        match choice {
            ToolChoice::Auto => Self::Auto {
                disable_parallel_tool_use: disable,
            },
            ToolChoice::Required => Self::Any {
                disable_parallel_tool_use: disable,
            },
            ToolChoice::None => Self::None,
            ToolChoice::Function { name } => Self::Tool {
                name: name.as_str(),
                disable_parallel_tool_use: disable,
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
        validate_cache_control(self.0.cache_control)?;
        if self.0.allowed_callers.is_some() {
            return Err(S::Error::custom(
                "Anthropic ToolDefinition does not accept OpenAI ToolCallerKind; pass HostedTool::Anthropic(Tool::Custom(...)) with Anthropic AllowedCaller",
            ));
        }
        if self.0.is_async.is_some() || self.0.output_schema.is_some() {
            return Err(S::Error::custom(
                "Anthropic tool definitions do not support is_async or output_schema",
            ));
        }
        let strict = self.0.strict == Some(true);
        if strict {
            self.0
                .parameters
                .validate_strict::<S::Error>(SchemaDialect::AnthropicStrict)?;
        } else {
            match self.0.parameters {
                ToolSchemaRef::Value(v) => validate_root_object_schema::<S::Error>(v)?,
                ToolSchemaRef::RawJson(raw) => validate_raw_root_object_schema::<S::Error>(raw)?,
            }
        }
        AnthropicToolDefPayload {
            name: self.0.name.as_str(),
            description: self.0.description,
            input_schema: CheckedSchemaRef(self.0.parameters, true),
            strict: self.0.strict,
            defer_loading: self.0.defer_loading,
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
            HostedTool::Anthropic(tool) => {
                validate_tool::<S::Error>(tool)?;
                tool.serialize(serializer)
            }
            HostedTool::OpenAiResponses(_) => Err(S::Error::custom(
                "Anthropic Messages does not support OpenAI Responses typed hosted tools",
            )),
        }
    }
}
