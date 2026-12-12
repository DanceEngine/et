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
use aelita_types::basic_types::{ContentBlock, ToolChoice};
use aelita_types::context::{CompactionPayload, ConversationItem};
use aelita_types::id::{ContainerId, EndpointUrl};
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
    BudgetReasoning, CheckedSchemaRef, EffortReasoning, HostedTool, JsonSchemaFormat, OutputFormat,
    ReasoningConfig, ReasoningLevel, RequestMode, SerializationRequest, ServiceTier, StopSequences,
    ToolDefinition, ToolSchemaRef, ToolsConfig,
};
use crate::json_schema::{
    SchemaDialect, validate_raw_root_object_schema, validate_root_object_schema,
    validate_value_strict_schema,
};

use messages::{AnthropicMessagesView, item_anthropic_role, messages_block_is_sendable};
use validate::{
    is_continuation, validate_create_request, validate_json_object,
    validate_native_compaction_block, validate_native_messages_block, validate_request_options,
    validate_thinking, validate_thread, validate_tool, validate_tool_choice,
};

pub(crate) struct AnthropicView<'a> {
    pub(crate) req: &'a SerializationRequest<'a>,
}

/// 只序列化 HTTP 正文。调用方将 betas、user_profile_id 和 workspace_id 写入对应请求头。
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
        let req = self.request;
        validate_create_request::<S::Error>(req)?;
        AnthropicPayload {
            model: &req.model,
            max_tokens: req.max_tokens,
            stream: req.stream,
            billing_policy: req.billing_policy,
            cache_control: req.cache_control,
            compaction: req.compaction.as_ref().map(AnthropicCompactionBody::Typed),
            container: req.container.as_ref().map(AnthropicContainerBody::Typed),
            context_management: req.context_management.as_ref(),
            diagnostics: req.diagnostics.as_ref(),
            fallback_credit_token: req.fallback_credit_token.as_ref(),
            fallbacks: req.fallbacks.as_ref(),
            inference_geo: req.inference_geo.as_deref(),
            mcp_servers: req.mcp_servers.as_deref(),
            service_tier: req.service_tier,
            speed: req.speed,
            messages: AnthropicMessagesBody::Override(&req.messages),
            system: req.system.as_ref().map(AnthropicSystemBody::Override),
            tools: req.tools.as_deref(),
            tool_choice: req.tool_choice.as_ref(),
            stop_sequences: req.stop_sequences.as_deref().map(StopSequences::Strings),
            thinking: req.thinking,
            thread: req.thread.as_ref(),
            output_config: req.output_config.as_ref().map(|output| OutputConfigView {
                effort: output.effort,
                format: output
                    .format
                    .as_ref()
                    .map(AnthropicJsonSchemaFormatBody::Typed),
                task_budget: output.task_budget,
            }),
            output_format: req.output_format.as_ref(),
            metadata: req.metadata.as_ref().map(AnthropicMetadataBody::Typed),
        }
        .serialize(serializer)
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
struct SummarizeCompactionBody {
    #[serde(rename = "type")]
    ty: CompactionConfigType,
}

#[derive(Serialize)]
#[serde(untagged)]
enum AnthropicCompactionBody<'a> {
    Summarize(SummarizeCompactionBody),
    Typed(&'a CompactionConfig),
}

#[derive(Serialize)]
struct BorrowedJsonSchemaFormat<'a> {
    #[serde(rename = "type")]
    ty: JsonOutputFormatType,
    schema: &'a Value,
}

#[derive(Serialize)]
#[serde(untagged)]
enum AnthropicJsonSchemaFormatBody<'a> {
    Borrowed(BorrowedJsonSchemaFormat<'a>),
    Typed(&'a JsonOutputFormat),
}

#[derive(Serialize)]
struct AnthropicPayload<'a, Tools, Choice> {
    model: &'a str,
    max_tokens: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    stream: Option<bool>,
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
    tools: Option<Tools>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_choice: Option<Choice>,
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
}

#[derive(Serialize)]
#[serde(untagged)]
enum AnthropicMetadataBody<'a> {
    UserId(MetadataView<'a>),
    Typed(&'a Metadata),
}

const fn is_manual_thinking(thinking: Option<ThinkingConfig>) -> bool {
    match thinking {
        Some(ThinkingConfig::Enabled { .. }) => true,
        Some(
            ThinkingConfig::Adaptive { .. }
            | ThinkingConfig::BetweenTools
            | ThinkingConfig::Disabled,
        )
        | None => false,
    }
}

// 统一配置与协议配置可以重复声明同一值；只有两者都指定且含义不同才会丢失信息。
fn merge_setting<T: PartialEq, E: SerializeError>(
    common: Option<T>,
    typed: Option<T>,
    field: &str,
) -> Result<Option<T>, E> {
    match (common, typed) {
        (Some(a), Some(b)) if a != b => Err(E::custom(format!(
            "conflicting {field} between InferenceConfig and Anthropic options"
        ))),
        (Some(value), _) | (None, Some(value)) => Ok(Some(value)),
        (None, None) => Ok(None),
    }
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
        // 统一配置可同时携带不同供应商的选项，只读取本协议的部分。
        let items = req.items;
        let output_schema = match req.config.output_format {
            None | Some(OutputFormat::Text) => None,
            Some(OutputFormat::JsonObject) => {
                return Err(S::Error::custom(
                    "Anthropic Messages does not support schemaless json_object; provide OutputFormat::JsonSchema with an explicit object schema",
                ));
            }
            Some(OutputFormat::JsonSchema(JsonSchemaFormat { schema, .. })) => {
                validate_value_strict_schema::<S::Error>(schema, SchemaDialect::AnthropicStrict)?;
                Some(*schema)
            }
        };
        let legacy_output_format = opts.and_then(|o| o.output_format.as_ref());
        let has_output_format = output_schema.is_some()
            || opts.is_some_and(|o| o.output_config.as_ref().is_some_and(|c| c.format.is_some()))
            || legacy_output_format.is_some();
        let active_tools = req.config.tools.filter(|t| t.total_len() > 0);
        let thread = opts.and_then(|o| o.thread.as_ref());
        let continuing = is_continuation(thread);
        // 续传沿用服务端保存的工具，不能重复发送顶层 tools。
        let has_tools = continuing || active_tools.is_some();
        match opts {
            Some(o) => validate_request_options::<S::Error>(
                o,
                req.config.max_tokens.into_inner(),
                has_output_format,
            )?,
            None => {
                // 未传入 Anthropic 专属扩展选项。
            }
        }
        let has_config_system = req.config.system.is_some_and(|sp| {
            sp.segments
                .iter()
                .any(|seg| non_blank(&seg.content).is_some())
        });
        let override_messages = opts.and_then(|o| o.messages.as_deref());
        let scan = scan_anthropic_context::<S::Error>(
            items,
            req.config.endpoint_url,
            override_messages.is_some(),
        )?;
        let messages = match override_messages {
            Some(override_msgs) => AnthropicMessagesBody::Override(override_msgs),
            None => {
                if !scan.has_messages && !(continuing && items.is_empty()) {
                    return Err(S::Error::custom(
                        "Anthropic Messages requires at least one message",
                    ));
                }
                AnthropicMessagesBody::Projected(AnthropicMessagesView {
                    items,
                    endpoint_url: req.config.endpoint_url,
                })
            }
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
        let (base_thinking, base_effort) = plan_thinking(req.config.reasoning);
        let thinking = merge_setting(base_thinking, opts.and_then(|o| o.thinking), "thinking")?;
        let opt_output = opts.and_then(|o| o.output_config.as_ref());
        let effort = merge_setting(
            base_effort,
            opt_output.and_then(|c| c.effort),
            "output_config.effort",
        )?;
        let format = match (output_schema, opt_output.and_then(|c| c.format.as_ref())) {
            (Some(schema), Some(typed)) => {
                let equal = schema.as_object().is_some_and(|map| {
                    map.len() == typed.schema.len()
                        && typed
                            .schema
                            .iter()
                            .all(|(key, value)| map.get(key) == Some(value))
                });
                if !equal {
                    return Err(S::Error::custom(
                        "conflicting output_config.format between OutputFormat and anthropic options",
                    ));
                }
                Some(AnthropicJsonSchemaFormatBody::Typed(typed))
            }
            (Some(schema), None) => Some(AnthropicJsonSchemaFormatBody::Borrowed(
                BorrowedJsonSchemaFormat {
                    ty: JsonOutputFormatType::JsonSchema,
                    schema,
                },
            )),
            (None, Some(typed)) => Some(AnthropicJsonSchemaFormatBody::Typed(typed)),
            (None, None) => None,
        };
        if format.is_some() && legacy_output_format.is_some() {
            return Err(S::Error::custom(
                "Anthropic output_config.format cannot be combined with deprecated output_format",
            ));
        }
        let task_budget = opt_output.and_then(|c| c.task_budget);
        match thinking {
            Some(config) => validate_thinking(config, req.config.max_tokens.into_inner())?,
            None => {
                // 未设置思考预算。
            }
        }
        match thread {
            Some(t) => validate_thread::<S::Error>(t, system.is_some(), active_tools.is_some())?,
            None => {
                // 未启用服务端 thread 续传。
            }
        }
        let tool_choice = resolve_tool_choice(
            req.config.tools.filter(|_| has_tools),
            opts.and_then(|o| o.tool_choice.as_ref()),
            has_tools,
            thinking,
        )?;
        let (base_tier, base_speed) = match req.config.service_tier {
            Some(ServiceTier::Auto) => (Some(RequestServiceTier::Auto), None),
            Some(ServiceTier::Standard) => (Some(RequestServiceTier::StandardOnly), None),
            Some(ServiceTier::Fast) => (None, Some(RequestSpeed::Fast)),
            // OpenAI 专属服务档位没有对应的 Messages 字段。
            Some(ServiceTier::Flex | ServiceTier::Priority) | None => (None, None),
            Some(ServiceTier::Scale | ServiceTier::Ultrafast) => {
                return Err(S::Error::custom(
                    "Anthropic Messages does not support scale or ultrafast service_tier",
                ));
            }
        };
        let service_tier =
            merge_setting(base_tier, opts.and_then(|o| o.service_tier), "service_tier")?;
        let speed = merge_setting(base_speed, opts.and_then(|o| o.speed), "speed")?;
        let compaction = match (compact, opts.and_then(|o| o.compaction.as_ref())) {
            (_, Some(cfg)) => Some(AnthropicCompactionBody::Typed(cfg)),
            (true, None) => Some(AnthropicCompactionBody::Summarize(
                SummarizeCompactionBody {
                    ty: CompactionConfigType::Summarize,
                },
            )),
            (false, None) => None,
        };
        let container = match (
            req.config.container_id,
            opts.and_then(|o| o.container.as_ref()),
        ) {
            (Some(id), Some(typed)) => {
                let typed_id = match typed {
                    ContainerParam::Id(value) => Some(value.as_str()),
                    ContainerParam::Config(cfg) => cfg.id.as_deref(),
                };
                if typed_id != Some(id.as_str()) {
                    return Err(S::Error::custom(
                        "conflicting container between InferenceConfig::container_id and anthropic options",
                    ));
                }
                Some(AnthropicContainerBody::Typed(typed))
            }
            (None, Some(typed)) => Some(AnthropicContainerBody::Typed(typed)),
            (base_id, None) => base_id
                .or(scan.latest_pause_container)
                .map(ContainerId::as_str)
                .map(AnthropicContainerBody::Id),
        };
        let typed_metadata = opts.and_then(|o| o.metadata.as_ref());
        let user_id = merge_setting(
            req.config.user_id,
            typed_metadata.and_then(|meta| meta.user_id.as_deref()),
            "metadata.user_id",
        )?;
        let metadata = match user_id {
            Some(user_id) => Some(AnthropicMetadataBody::UserId(MetadataView { user_id })),
            None => typed_metadata.map(AnthropicMetadataBody::Typed),
        };

        AnthropicPayload {
            model: req.config.model.as_str(),
            max_tokens: req.config.max_tokens.into_inner(),
            stream: Some(req.config.stream),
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
            stop_sequences: req.config.stop_sequences.filter(|s| !s.is_empty()),
            thinking,
            thread,
            output_config: (effort.is_some() || format.is_some() || task_budget.is_some())
                .then_some(OutputConfigView {
                    effort,
                    format,
                    task_budget,
                }),
            output_format: legacy_output_format,
            metadata,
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

fn plan_thinking(
    reasoning: Option<ReasoningConfig>,
) -> (Option<ThinkingConfig>, Option<EffortLevel>) {
    match reasoning {
        None => (None, None),
        Some(ReasoningConfig::Disabled) => (Some(ThinkingConfig::Disabled), None),
        Some(ReasoningConfig::Effort(EffortReasoning { effort, summary })) => (
            Some(ThinkingConfig::Adaptive {
                block_binding: None,
                display: summary_to_display(summary),
            }),
            level_to_effort(effort),
        ),
        Some(ReasoningConfig::Budget(BudgetReasoning {
            budget_tokens,
            summary,
        })) => {
            let thinking = ThinkingConfig::Enabled {
                budget_tokens: budget_tokens.into_inner(),
                block_binding: None,
                display: summary_to_display(summary),
            };
            (Some(thinking), None)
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
                    scan.has_system_items = true;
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
                    CompactionResolution::NativeResponses(_)
                    | CompactionResolution::Summary(_)
                    | CompactionResolution::Empty => {
                        // 仅校验将实际序列化为 Anthropic 原生压缩块的条目。
                    }
                }
            }
            ConversationItem::Assistant(a) if !messages_overridden => {
                let sendable_native = a
                    .messages_content
                    .as_deref()
                    .filter(|blocks| blocks.iter().any(messages_block_is_sendable));
                match sendable_native {
                    Some(native_blocks) => {
                        // 实际发送原生 `messages_content`，不因未使用的回退 `a.content` 中止。
                        for block in native_blocks {
                            if messages_block_is_sendable(block) {
                                validate_native_messages_block(block)?;
                            }
                        }
                    }
                    None => {
                        for block in &a.content {
                            match block {
                                ContentBlock::ToolUse(tu) => {
                                    validate_json_object(tu.input.as_value(), "tool_use.input")?;
                                }
                                ContentBlock::Compaction(n) => {
                                    if !native_compaction_matches_endpoint(
                                        n,
                                        ApiProtocol::AnthropicMessages,
                                        endpoint_url,
                                    ) {
                                        return Err(E::custom(
                                            "Anthropic cannot consume native compaction block from another protocol or endpoint",
                                        ));
                                    }
                                    match &n.payload {
                                        CompactionPayload::Anthropic(b) => {
                                            validate_native_compaction_block(b)?;
                                        }
                                        CompactionPayload::Responses { .. } => {
                                            // 上方端点与协议匹配已排除 Responses 载荷。
                                        }
                                    }
                                }
                                ContentBlock::Text(_)
                                | ContentBlock::Image(_)
                                | ContentBlock::Audio(_)
                                | ContentBlock::Video(_)
                                | ContentBlock::File(_)
                                | ContentBlock::Thinking(_)
                                | ContentBlock::RedactedThinking(_)
                                | ContentBlock::ToolResult(_)
                                | ContentBlock::Refusal(_) => {
                                    // 其余内容块在投影阶段已按类型安全映射或忽略。
                                }
                            }
                        }
                    }
                }
            }
            ConversationItem::MessagesPause(p) if !messages_overridden => {
                match p.container_id.as_ref() {
                    Some(cid) => scan.latest_pause_container = Some(cid),
                    None => {
                        // 无容器 ID 时沿用先前记录。
                    }
                }
                for block in p.content.iter() {
                    if messages_block_is_sendable(block) {
                        validate_native_messages_block(block)?;
                    }
                }
            }
            ConversationItem::User(_)
            | ConversationItem::ToolResult(_)
            | ConversationItem::Reasoning(_)
            | ConversationItem::BackendToolCall(_)
            | ConversationItem::ResponsesOutput(_)
            | ConversationItem::Compaction(_)
            | ConversationItem::Assistant(_)
            | ConversationItem::MessagesPause(_) => {
                // 消息被 `opts.messages` 覆写或条目无需额外前扫校验。
            }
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
        match self.system {
            Some(sp) => {
                for seg in sp.segments.iter() {
                    match non_blank(&seg.content) {
                        Some(text) => {
                            seq.serialize_element(&SystemTextBlockView {
                                kind: "text",
                                text,
                                cache_control: seg.cache_control.as_ref(),
                            })?;
                        }
                        None => {
                            // Anthropic 拒绝空白 system 文本块，按协议忽略。
                        }
                    }
                }
            }
            None => {
                // 未设置顶层 system prompt。
            }
        }
        for item in FlatItemIter::new(self.items) {
            match item {
                ConversationItem::System(sys) => match non_blank(&sys.content) {
                    Some(text) => {
                        seq.serialize_element(&SystemTextBlockView {
                            kind: "text",
                            text,
                            cache_control: sys.cache_control.as_ref(),
                        })?;
                    }
                    None => {
                        // 忽略空白 system 条目。
                    }
                },
                ConversationItem::User(_)
                | ConversationItem::Assistant(_)
                | ConversationItem::ToolResult(_)
                | ConversationItem::Reasoning(_)
                | ConversationItem::Compaction(_)
                | ConversationItem::ResponsesOutput(_)
                | ConversationItem::MessagesPause(_)
                | ConversationItem::BackendToolCall(_) => {
                    // 非 system 条目归入 messages 序列化。
                }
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
    cache_control: Option<&'a CacheControlEphemeral>,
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

// 显式工具选择与并行开关独立合并。续传时工具定义由服务端保存，选择仍随请求发送。
fn resolve_tool_choice<'a, E: SerializeError>(
    tools: Option<ToolsConfig<'a>>,
    typed: Option<&'a AnthropicToolChoice>,
    has_tools: bool,
    thinking: Option<ThinkingConfig>,
) -> Result<Option<AnthropicToolChoiceView<'a>>, E> {
    let native_parallel = match typed {
        Some(choice) => {
            validate_tool_choice(choice, has_tools, thinking)?;
            match choice {
                AnthropicToolChoice::Auto {
                    disable_parallel_tool_use,
                }
                | AnthropicToolChoice::Any {
                    disable_parallel_tool_use,
                }
                | AnthropicToolChoice::Tool {
                    disable_parallel_tool_use,
                    ..
                } => *disable_parallel_tool_use,
                AnthropicToolChoice::None => None,
            }
        }
        None => None,
    };
    if tools.is_some_and(|t| t.has_forced_choice()) && is_manual_thinking(thinking) {
        return Err(E::custom(
            "Anthropic forced tool_choice is incompatible with manual budget thinking",
        ));
    }
    let disable = merge_setting(
        tools.and_then(|t| t.parallel()).map(|allow| !allow),
        native_parallel,
        "tool_choice.disable_parallel_tool_use",
    )?;
    let native = typed.map(|choice| AnthropicToolChoiceView::from_typed(choice, disable));
    let common = match tools.and_then(|t| t.choice()) {
        Some(choice) => Some(AnthropicToolChoiceView::from_choice(choice, disable)),
        None if native.is_none() && disable == Some(true) => {
            Some(AnthropicToolChoiceView::Auto(ToolChoiceDisableParallel {
                disable_parallel_tool_use: disable,
            }))
        }
        None => None,
    };
    merge_setting(common, native, "tool_choice")
}

#[derive(Serialize, PartialEq)]
struct ToolChoiceDisableParallel {
    #[serde(skip_serializing_if = "Option::is_none")]
    disable_parallel_tool_use: Option<bool>,
}

#[derive(Serialize, PartialEq)]
struct ToolChoiceNamedView<'a> {
    name: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    disable_parallel_tool_use: Option<bool>,
}

#[derive(Serialize, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case")]
enum AnthropicToolChoiceView<'a> {
    Auto(ToolChoiceDisableParallel),
    Any(ToolChoiceDisableParallel),
    None,
    Tool(ToolChoiceNamedView<'a>),
}

impl<'a> AnthropicToolChoiceView<'a> {
    fn from_typed(
        choice: &'a AnthropicToolChoice,
        disable_parallel_tool_use: Option<bool>,
    ) -> Self {
        match choice {
            AnthropicToolChoice::Auto { .. } => Self::Auto(ToolChoiceDisableParallel {
                disable_parallel_tool_use,
            }),
            AnthropicToolChoice::Any { .. } => Self::Any(ToolChoiceDisableParallel {
                disable_parallel_tool_use,
            }),
            AnthropicToolChoice::None => Self::None,
            AnthropicToolChoice::Tool { name, .. } => Self::Tool(ToolChoiceNamedView {
                name,
                disable_parallel_tool_use,
            }),
        }
    }

    fn from_choice(choice: &'a ToolChoice, disable_parallel_tool_use: Option<bool>) -> Self {
        match choice {
            ToolChoice::Auto => Self::Auto(ToolChoiceDisableParallel {
                disable_parallel_tool_use,
            }),
            ToolChoice::Required => Self::Any(ToolChoiceDisableParallel {
                disable_parallel_tool_use,
            }),
            ToolChoice::None => Self::None,
            ToolChoice::Function { name } => Self::Tool(ToolChoiceNamedView {
                name: name.as_str(),
                disable_parallel_tool_use,
            }),
        }
    }
}

struct AnthropicToolSeqView<'a>(ToolsConfig<'a>);

impl Serialize for AnthropicToolSeqView<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut seq = serializer.serialize_seq(Some(self.0.total_len()))?;
        match self.0.custom() {
            Some(custom) => {
                for i in 0..custom.tool_len() {
                    seq.serialize_element(&AnthropicToolDefView(custom.tool_at(i)))?;
                }
            }
            None => {
                // 无自定义工具。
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
    allowed_callers: Option<&'a [crate::ToolCallerKind]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    description: Option<&'a str>,
    input_schema: CheckedSchemaRef<'a>,
    #[serde(skip_serializing_if = "Option::is_none")]
    strict: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    defer_loading: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    cache_control: Option<&'a CacheControlEphemeral>,
}

impl Serialize for AnthropicToolDefView<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self.0.allowed_callers {
            Some([]) => {
                return Err(S::Error::custom(
                    "Anthropic tool allowed_callers must contain at least 1 caller",
                ));
            }
            Some(callers)
                if callers.iter().any(|caller| {
                    ![
                        "direct",
                        "code_execution_20250825",
                        "code_execution_20260120",
                        "code_execution_20260521",
                    ]
                    .contains(&caller.as_str())
                }) =>
            {
                return Err(S::Error::custom(
                    "Anthropic programmatic tool callers require a versioned code_execution caller",
                ));
            }
            Some(_) | None => {
                // 合法的调用方列表或未限定调用方。
            }
        }
        if self.0.is_async == Some(true) || self.0.output_schema.is_some() {
            return Err(S::Error::custom(
                "Anthropic tool definitions do not support is_async or output_schema",
            ));
        }
        if self.0.strict == Some(true) {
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
            allowed_callers: self.0.allowed_callers,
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
