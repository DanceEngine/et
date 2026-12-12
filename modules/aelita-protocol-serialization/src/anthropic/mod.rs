//! Anthropic Messages API (`/v1/messages`) 零拷贝直写视图。

mod blocks;
mod cache;
mod document;
mod messages;
mod validate;

use aelita_json::{
    SchemaDialect, validate_raw_root_object_schema, validate_root_object_schema,
    validate_value_strict_schema,
};
use aelita_protocol::anthropic::types::content::ContentBlock as MessagesContentBlock;
use aelita_protocol::anthropic::types::input::{
    InputContentBlock, MessageContent, MessageParam, SystemPromptParam,
};
use aelita_protocol::anthropic::types::request::{
    BillingPolicy, CompactionConfig, CompactionConfigType, ContainerParam, ContextManagementConfig,
    ContextManagementEdit, CreateMessageRequest, DiagnosticsParam, EffortLevel,
    FallbackCreditTokenParam, FallbacksParam, JsonOutputFormat, JsonOutputFormatType,
    KeepThinkingTurns, McpServerUrlDefinition, Metadata, OutputConfig, RequestServiceTier,
    RequestSpeed, SkillParam, ThinkingConfig, ThinkingDisplay, ThreadParam, TokenTaskBudget,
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
    AllowedCallersView, BudgetReasoning, CheckedSchemaRef, EffortReasoning, HostedTool,
    JsonSchemaFormat, OutputFormat, ReasoningConfig, ReasoningLevel, RequestMode,
    SerializationRequest, ServiceTier, StopSequences, ToolDefinition, ToolSchemaRef, ToolsConfig,
    has_function_named,
};

use messages::{AnthropicMessagesView, item_anthropic_role, messages_block_is_sendable};
use validate::{
    has_inline_tools, is_continuation, tool_provides_name, validate_create_request,
    validate_json_object, validate_native_compaction_block, validate_native_messages_block,
    validate_request_options, validate_thinking_options, validate_thread, validate_tool,
    validate_tool_choice,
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
        let compaction = req.compaction.as_ref().filter(|_| req.thread.is_none());
        let mode = CompactionMode::new(
            compaction.is_some(),
            starts_with_signed_summary(&req.messages),
        );
        let choice = mode.tool_choice(req.tool_choice.as_ref());
        validate_create_request::<S::Error>(req, mode, choice)?;
        let messages = AnthropicMessagesBody::Override(&req.messages);
        let system = req.system.as_ref().map(AnthropicSystemBody::Override);
        cache::validate::<S::Error>(
            req.tools.as_deref().map(cache::CacheTools::Native),
            system.as_ref(),
            &messages,
            req.cache_control,
        )?;
        AnthropicPayload {
            model: &req.model,
            max_tokens: req.max_tokens,
            stream: req.stream,
            billing_policy: req.billing_policy,
            cache_control: req.cache_control,
            compaction: compaction.map(AnthropicCompactionBody::Typed),
            container: req.container.as_ref().map(AnthropicContainerBody::Typed),
            context_management: context_management(
                req.context_management.as_ref(),
                req.thread.as_ref(),
                mode,
            ),
            diagnostics: req.diagnostics.as_ref(),
            fallback_credit_token: req.fallback_credit_token.as_ref(),
            fallbacks: req.fallbacks.as_ref(),
            inference_geo: req.inference_geo.as_deref(),
            mcp_servers: req.mcp_servers.as_deref(),
            service_tier: req.service_tier,
            speed: req.speed,
            messages,
            system,
            tools: req.tools.as_deref(),
            tool_choice: choice,
            stop_sequences: req
                .stop_sequences
                .as_deref()
                .filter(|stops| !mode.summarize && !stops.is_empty())
                .map(StopSequences::Strings),
            thinking: req.thinking,
            thread: req.thread.as_ref(),
            output_config: req.output_config.as_ref().and_then(|output| {
                let format = output
                    .format
                    .as_ref()
                    .filter(|_| !mode.summarize)
                    .map(AnthropicJsonSchemaFormatBody::Typed);
                let task_budget = mode.task_budget(output);
                (!mode.summarize || output.effort.is_some() || task_budget.is_some()).then_some(
                    OutputConfigView {
                        effort: output.effort,
                        format,
                        task_budget,
                    },
                )
            }),
            output_format: req.output_format.as_ref().filter(|_| !mode.summarize),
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
    Reused(ReusedContainer<'a>),
}

// Skills 可与已有容器一起使用，直接借用原生技能列表和共用容器 ID。
#[derive(Serialize)]
struct ReusedContainer<'a> {
    id: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    skills: Option<&'a [SkillParam]>,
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

// 生成摘要和携带签名摘要续轮是两种不同操作。只有前者排除普通回复的格式及强制工具选择。
#[derive(Clone, Copy)]
struct CompactionMode {
    summarize: bool,
    signed_history: bool,
}

impl CompactionMode {
    const fn new(summarize: bool, signed_history: bool) -> Self {
        Self {
            summarize,
            signed_history,
        }
    }

    fn task_budget(self, output: &OutputConfig) -> Option<TokenTaskBudget> {
        let mut budget = output.task_budget?;
        if self.summarize || self.signed_history {
            budget.remaining = None;
        }
        Some(budget)
    }

    fn tool_choice(self, choice: Option<&AnthropicToolChoice>) -> Option<&AnthropicToolChoice> {
        match choice? {
            AnthropicToolChoice::Any { .. } | AnthropicToolChoice::Tool { .. } => {
                choice.filter(|_| !self.summarize)
            }
            AnthropicToolChoice::Auto { .. } | AnthropicToolChoice::None => choice,
        }
    }
}

fn message_blocks(message: &MessageParam) -> &[InputContentBlock] {
    match message {
        MessageParam::User { content } | MessageParam::Assistant { content } => match content {
            MessageContent::Blocks(blocks) => blocks,
            MessageContent::Text(_) => &[],
        },
        MessageParam::System { .. } => &[],
    }
}

// 按需压缩块替换已总结的历史，续轮从该块开始。无签名的阈值摘要不改变任务预算。
fn starts_with_signed_summary(messages: &[MessageParam]) -> bool {
    let Some(InputContentBlock::Compaction(block)) =
        messages.first().and_then(|m| message_blocks(m).first())
    else {
        return false;
    };
    block.signature.is_some()
}

// 线程只支持保留全部思考和在阈值压缩后暂停。其他编辑仅在普通请求中生效。
fn thread_edit_supported(edit: &ContextManagementEdit) -> bool {
    match edit {
        ContextManagementEdit::ClearThinking20251015 { keep } => match keep {
            Some(KeepThinkingTurns::AllKeyword(_) | KeepThinkingTurns::AllObject(_)) => true,
            Some(KeepThinkingTurns::Turns(_)) | None => false,
        },
        ContextManagementEdit::Compact20260112 {
            instructions,
            pause_after_compaction,
            ..
        } => *pause_after_compaction == Some(true) && instructions.is_none(),
        ContextManagementEdit::ClearToolUses20250919 { .. } => false,
    }
}

#[derive(Serialize)]
#[serde(untagged)]
enum ContextManagementBody<'a> {
    Full(&'a ContextManagementConfig),
    Filtered(FilteredContext<'a>),
}

#[derive(Serialize)]
struct FilteredContext<'a> {
    edits: ContextEdits<'a>,
}

struct ContextEdits<'a> {
    edits: &'a [ContextManagementEdit],
    thread: bool,
}

impl ContextEdits<'_> {
    fn supported(&self) -> impl Iterator<Item = &ContextManagementEdit> {
        self.edits.iter().filter(|edit| {
            if self.thread {
                return thread_edit_supported(edit);
            }
            // 签名摘要后仍允许清理工具和思考，只排除再次触发的阈值压缩。
            match edit {
                ContextManagementEdit::Compact20260112 { .. } => false,
                ContextManagementEdit::ClearThinking20251015 { .. }
                | ContextManagementEdit::ClearToolUses20250919 { .. } => true,
            }
        })
    }
}

impl Serialize for ContextEdits<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_seq(self.supported())
    }
}

fn context_management<'a>(
    config: Option<&'a ContextManagementConfig>,
    thread: Option<&ThreadParam>,
    mode: CompactionMode,
) -> Option<ContextManagementBody<'a>> {
    let config = config?;
    if mode.summarize {
        return None;
    }
    if thread.is_none() && !mode.signed_history {
        return Some(ContextManagementBody::Full(config));
    }
    let edits = ContextEdits {
        edits: config.edits.as_deref()?,
        thread: thread.is_some(),
    };
    edits.supported().next()?;
    Some(ContextManagementBody::Filtered(FilteredContext { edits }))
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
    context_management: Option<ContextManagementBody<'a>>,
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

// 共用配置只决定模式、手动预算和可选的显示方式。原生选项可独立补充显示方式和块绑定。
fn merge_thinking<E: SerializeError>(
    common: Option<ThinkingConfig>,
    typed: Option<ThinkingConfig>,
) -> Result<Option<ThinkingConfig>, E> {
    match (common, typed) {
        (
            Some(ThinkingConfig::Adaptive { display, .. }),
            Some(ThinkingConfig::Adaptive {
                block_binding,
                display: native,
            }),
        ) => Ok(Some(ThinkingConfig::Adaptive {
            block_binding,
            display: merge_setting(display, native, "thinking.display")?,
        })),
        (
            Some(ThinkingConfig::Enabled {
                budget_tokens,
                display,
                ..
            }),
            Some(ThinkingConfig::Enabled {
                budget_tokens: requested,
                block_binding,
                display: native,
            }),
        ) if budget_tokens == requested => Ok(Some(ThinkingConfig::Enabled {
            budget_tokens,
            block_binding,
            display: merge_setting(display, native, "thinking.display")?,
        })),
        _ => merge_setting(common, typed, "thinking"),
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
        let thread = opts.and_then(|o| o.thread.as_ref());
        if compact && thread.is_some() {
            return Err(S::Error::custom(
                "Anthropic thread cannot perform on-demand compaction",
            ));
        }
        let optional_compaction = opts
            .and_then(|o| o.compaction.as_ref())
            .filter(|_| thread.is_none());
        let summarize = compact || optional_compaction.is_some();
        let override_messages = opts.and_then(|o| o.messages.as_deref());
        let scan = scan_anthropic_context::<S::Error>(
            items,
            req.config.endpoint_url,
            override_messages.is_some(),
            thread,
            summarize,
        )?;
        let signed_history = match override_messages {
            Some(messages) => starts_with_signed_summary(messages),
            None => scan.signed_history,
        };
        let mode = CompactionMode::new(summarize, signed_history);
        let output_schema = match req.config.output_format.filter(|_| !summarize) {
            // Messages 只支持带显式 Schema 的结构化输出。
            None | Some(OutputFormat::Text | OutputFormat::JsonObject) => None,
            Some(OutputFormat::JsonSchema(JsonSchemaFormat { schema, .. })) => {
                validate_value_strict_schema(schema, SchemaDialect::AnthropicStrict)
                    .map_err(S::Error::custom)?;
                Some(*schema)
            }
        };
        let legacy_output_format = opts
            .and_then(|o| o.output_format.as_ref())
            .filter(|_| !summarize);
        let opt_output = opts.and_then(|o| o.output_config.as_ref());
        let native_format = opt_output
            .and_then(|o| o.format.as_ref())
            .filter(|_| !summarize);
        let has_output_format =
            output_schema.is_some() || native_format.is_some() || legacy_output_format.is_some();
        let continuing = is_continuation(thread);
        // 续传沿用服务端保存的工具，不能重复发送顶层 tools。
        let active_tools = req
            .config
            .tools
            .filter(|tools| !continuing && tools.has_tools_for(ApiProtocol::AnthropicMessages));
        let dynamic_tools = continuing || override_messages.is_some_and(has_inline_tools);
        let has_tools = dynamic_tools || active_tools.is_some();
        let choice_tools = req
            .config
            .tools
            .filter(|tools| !summarize || !tools.has_forced_choice());
        let choice_tools =
            ToolsConfig::resolve_selection(choice_tools, has_tools).map_err(S::Error::custom)?;
        match opts {
            Some(o) => validate_request_options::<S::Error>(o, has_output_format, mode)?,
            None => {
                // 未传入 Anthropic 专属扩展选项。
            }
        }
        let has_config_system = req.config.system.is_some_and(|sp| {
            sp.segments
                .iter()
                .any(|seg| non_blank(&seg.content).is_some())
        });
        let messages = match override_messages {
            Some(override_msgs) => AnthropicMessagesBody::Override(override_msgs),
            None => {
                // pause_turn 续传按投影后的增量判空，观测条目不会变成消息。
                if !scan.has_messages && !continuing {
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
            !continuing && (has_config_system || scan.has_system_items),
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
        let thinking = merge_thinking::<S::Error>(base_thinking, opts.and_then(|o| o.thinking))?;
        let effort = merge_setting(
            base_effort,
            opt_output.and_then(|c| c.effort),
            "output_config.effort",
        )?;
        let format = match (output_schema, native_format) {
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
        let task_budget = opt_output.and_then(|c| mode.task_budget(c));
        validate_thinking_options::<S::Error>(
            thinking,
            req.config.max_tokens.into_inner(),
            opts.and_then(|o| o.fallbacks.as_ref()),
            opts.and_then(|o| o.betas.as_deref()),
            has_tools,
        )?;
        match thread {
            Some(t) => validate_thread::<S::Error>(t, system.is_some(), active_tools.is_some())?,
            None => {
                // 未启用服务端 thread 续传。
            }
        }
        let tool_choice = resolve_tool_choice(
            choice_tools,
            mode.tool_choice(opts.and_then(|o| o.tool_choice.as_ref())),
            has_tools,
            thinking,
        )?;
        if !dynamic_tools && !anthropic_choice_is_available(tool_choice.as_ref(), active_tools) {
            return Err(S::Error::custom(
                "Anthropic tool_choice names an unavailable tool",
            ));
        }
        let (base_tier, base_speed) = match req.config.service_tier {
            Some(ServiceTier::Auto) => (Some(RequestServiceTier::Auto), None),
            Some(ServiceTier::Standard) => (Some(RequestServiceTier::StandardOnly), None),
            Some(ServiceTier::Fast) => (None, Some(RequestSpeed::Fast)),
            // OpenAI 专属服务档位没有对应的 Messages 字段。
            Some(
                ServiceTier::Flex
                | ServiceTier::Priority
                | ServiceTier::Scale
                | ServiceTier::Ultrafast,
            )
            | None => (None, None),
        };
        let service_tier =
            merge_setting(base_tier, opts.and_then(|o| o.service_tier), "service_tier")?;
        let speed = merge_setting(base_speed, opts.and_then(|o| o.speed), "speed")?;
        let compaction = match (compact, optional_compaction) {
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
            (common, Some(typed @ ContainerParam::Config(cfg))) if cfg.id.is_none() => {
                match common.or(scan.latest_pause_container) {
                    Some(id) => Some(AnthropicContainerBody::Reused(ReusedContainer {
                        id: id.as_str(),
                        skills: cfg.skills.as_deref(),
                    })),
                    None => Some(AnthropicContainerBody::Typed(typed)),
                }
            }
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

        let cache_control = opts.and_then(|o| o.cache_control);
        cache::validate::<S::Error>(
            active_tools.map(cache::CacheTools::Projected),
            system.as_ref(),
            &messages,
            cache_control,
        )?;
        AnthropicPayload {
            model: req.config.model.as_str(),
            max_tokens: req.config.max_tokens.into_inner(),
            stream: Some(req.config.stream),
            billing_policy: opts.and_then(|o| o.billing_policy),
            cache_control,
            compaction,
            container,
            context_management: context_management(
                opts.and_then(|o| o.context_management.as_ref()),
                thread,
                mode,
            ),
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
            stop_sequences: req
                .config
                .stop_sequences
                .filter(|s| !summarize && !s.is_empty()),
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
        Some(ReasoningConfig::Effort(EffortReasoning { effort, summary })) => {
            let effort = level_to_effort(effort);
            let display = summary_to_display(summary);
            // 单独传入不支持的档位时，不能因此开启自适应推理。
            let thinking =
                (effort.is_some() || display.is_some()).then_some(ThinkingConfig::Adaptive {
                    block_binding: None,
                    display,
                });
            (thinking, effort)
        }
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
    signed_history: bool,
    latest_pause_container: Option<&'a ContainerId>,
}

// 按实际发送的块检查位置。已被过滤的附件或空文本不占用历史前缀。
fn check_summary_position<E: SerializeError>(
    signed: bool,
    first: bool,
    signed_history: bool,
) -> Result<(), E> {
    if !first && (signed || signed_history) {
        return Err(E::custom(
            "Messages signed compaction must be the first and only compaction block",
        ));
    }
    Ok(())
}

// 助手原生内容和暂停续传使用相同的筛选顺序。返回最后一个可发送块是否在等待客户端回执。
fn scan_native_history<E: SerializeError>(
    blocks: &[MessagesContentBlock],
    thread: Option<&ThreadParam>,
    scan: &mut AnthropicContextScan<'_>,
    mut pending_tool: bool,
) -> Result<bool, E> {
    for (position, block) in blocks
        .iter()
        .filter(|b| messages_block_is_sendable(b))
        .enumerate()
    {
        validate_native_messages_block(block, thread)?;
        pending_tool = match block {
            MessagesContentBlock::Compaction(summary) => {
                let signed = summary.signature.is_some();
                check_summary_position(
                    signed,
                    !scan.has_messages && position == 0,
                    scan.signed_history,
                )?;
                scan.signed_history |= signed;
                false
            }
            MessagesContentBlock::ToolUse(_) => true,
            // 其余块不要求客户端接续工具结果。
            _ => false,
        };
    }
    Ok(pending_tool)
}

fn scan_anthropic_context<'a, E: SerializeError>(
    items: &'a [ConversationItem],
    endpoint_url: Option<&EndpointUrl>,
    messages_overridden: bool,
    thread: Option<&ThreadParam>,
    summarize: bool,
) -> Result<AnthropicContextScan<'a>, E> {
    let mut scan = AnthropicContextScan {
        has_messages: false,
        has_system_items: false,
        signed_history: false,
        latest_pause_container: None,
    };
    let (mut iter, mut reasoning_covered) = (FlatItemIter::new(items), None);
    let mut pending_tool = false;
    while let Some(item) = iter.next() {
        let sendable = !messages_overridden
            && (summarize || !scan.has_messages)
            && item_anthropic_role(item, &iter, endpoint_url, &mut reasoning_covered).is_some();
        if sendable {
            pending_tool = false;
        }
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
                        validate_native_compaction_block(block, thread)?;
                        let signed = block.signature.is_some();
                        check_summary_position(signed, !scan.has_messages, scan.signed_history)?;
                        scan.signed_history |= signed;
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
                        pending_tool =
                            scan_native_history(native_blocks, thread, &mut scan, pending_tool)?;
                    }
                    None => {
                        // 只按实际写出的内容计算摘要位置和末尾工具调用。
                        let mut first = !scan.has_messages;
                        for block in &a.content {
                            match block {
                                ContentBlock::ToolUse(tu) => {
                                    validate_json_object(tu.input.as_value(), "tool_use.input")?;
                                    pending_tool = true;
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
                                            validate_native_compaction_block(b, thread)?;
                                            let signed = b.signature.is_some();
                                            check_summary_position(
                                                signed,
                                                first,
                                                scan.signed_history,
                                            )?;
                                            scan.signed_history |= signed;
                                            pending_tool = false;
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
                                    if (first || pending_tool)
                                        && blocks::assistant_text_block(block).is_none()
                                        && blocks::ContentBlockView::from_non_text(
                                            block,
                                            endpoint_url,
                                        )
                                        .is_none()
                                    {
                                        continue;
                                    }
                                    pending_tool = false;
                                }
                            }
                            first = false;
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
                pending_tool = scan_native_history(&p.content, thread, &mut scan, pending_tool)?;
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
        scan.has_messages |= sendable;
    }
    if summarize && pending_tool {
        return Err(E::custom(
            "Messages compaction requires the pending tool result",
        ));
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
// 合并选择策略后按实际发出的定义核对，不能用已过滤的跨协议工具满足指定名称。
fn anthropic_choice_is_available(
    choice: Option<&AnthropicToolChoiceView<'_>>,
    tools: Option<ToolsConfig<'_>>,
) -> bool {
    let Some(AnthropicToolChoiceView::Tool(target)) = choice else {
        return true;
    };
    let Some(tools) = tools else {
        return false;
    };
    has_function_named(tools.custom(), target.name)
        || tools.hosted().iter().any(|tool| match tool {
            HostedTool::WebSearch => target.name == "web_search",
            HostedTool::CodeExecution => target.name == "code_execution",
            HostedTool::Anthropic(tool) => tool_provides_name(tool, target.name),
            HostedTool::OpenAiResponses(_) => false,
        })
}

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
        None if native.is_none() && disable.is_some() => {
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
        let mut seq = serializer.serialize_seq(None)?;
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
            match tool {
                HostedTool::WebSearch => seq.serialize_element(&BuiltinHostedTool {
                    kind: "web_search_20250305",
                    name: "web_search",
                })?,
                HostedTool::CodeExecution => seq.serialize_element(&BuiltinHostedTool {
                    kind: "code_execution_20250825",
                    name: "code_execution",
                })?,
                HostedTool::Anthropic(tool) => {
                    validate_tool::<S::Error>(tool)?;
                    seq.serialize_element(tool)?;
                }
                HostedTool::OpenAiResponses(_) => continue,
            }
        }
        seq.end()
    }
}

struct AnthropicToolDefView<'a>(ToolDefinition<'a>);

#[derive(Serialize)]
struct AnthropicToolDefPayload<'a> {
    name: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    allowed_callers: Option<AllowedCallersView<'a>>,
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
        // async 和 output_schema 只参与 Responses 工具定义。
        if self.0.strict == Some(true) {
            self.0
                .parameters
                .validate_strict::<S::Error>(SchemaDialect::AnthropicStrict)?;
        } else {
            match self.0.parameters {
                ToolSchemaRef::Value(v) => {
                    validate_root_object_schema(v).map_err(S::Error::custom)?
                }
                ToolSchemaRef::RawJson(raw) => {
                    validate_raw_root_object_schema(raw).map_err(S::Error::custom)?
                }
            }
        }
        AnthropicToolDefPayload {
            name: self.0.name.as_str(),
            description: self.0.description,
            input_schema: CheckedSchemaRef(self.0.parameters, true),
            strict: self.0.strict,
            defer_loading: self.0.defer_loading,
            cache_control: self.0.cache_control,
            allowed_callers: AllowedCallersView::project(
                self.0.allowed_callers,
                &[
                    "direct",
                    "code_execution_20250825",
                    "code_execution_20260120",
                    "code_execution_20260521",
                ],
            )?,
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
