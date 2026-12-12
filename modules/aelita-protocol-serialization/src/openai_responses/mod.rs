//! `OpenAI` Responses API (`/v1/responses`、`/v1/responses/compact` 与 WebSocket 增量帧) 零拷贝直写视图。

mod input;
mod replay;
mod validate;

use std::collections::BTreeMap;

use aelita_protocol::openai::responses::request::{
    BackgroundOptions, ContextManagementEntry, ConversationParam, CreateResponseRequest,
    MAX_METADATA_ENTRIES, MAX_METADATA_VALUE_LEN, MAX_SAFETY_IDENTIFIER_LEN, RequestAccessPrograms,
    RequestImageConfig, RequestModerationConfig, RequestPromptCacheOptions, ResponseIncludable,
    ResponseInput, ResponsesReasoningOptions, StorageRouting, StreamOptions,
};
use aelita_protocol::openai::responses::tools::{Tool as OpenAiResponsesTool, ToolCallerKind};
use aelita_protocol::openai::responses::types::{
    PromptCacheMode, PromptCacheRetention, PromptCacheTtl, ReasoningContext, ReasoningMode,
    ReasoningSummaryMode, ResponsePrompt, SpecificToolChoice,
    ToolChoice as OpenAiResponsesToolChoice, ToolChoiceMode, Truncation,
};
use aelita_types::basic_types::ToolChoice;
use aelita_types::context::ConversationItem;
use aelita_types::id::MaxOutputTokens;
use aelita_types::prompt::{SystemPrompt, SystemPromptSegment};
use aelita_types::protocol::ReasoningSummary;
use serde::{
    Serialize, Serializer,
    ser::{Error as SerializeError, SerializeMap, SerializeSeq},
};

use crate::common::{JoinedText, join_text, non_blank};
use crate::config::{
    BudgetReasoning, CheckedSchemaRef, EffortReasoning, HostedTool, JsonSchemaFormat, OutputFormat,
    ReasoningConfig, RequestMode, SerializationRequest, ServiceTier, Temperature, TextVerbosity,
    ToolDefinition, ToolSchemaRef, ToolsConfig, TopP, WebSocketFrame, WebSocketMetadata,
};
use crate::json_schema::{SchemaDialect, validate_raw_json_object};
use crate::openai_common::{
    OpenAiJsonSchemaPayload, openai_service_tier_wire, validate_openai_output_format,
};

use input::{ResponsesInputView, scan_responses_items};
use validate::{
    validate_allowed_callers, validate_create_request, validate_input, validate_max_output_tokens,
    validate_non_empty_opt, validate_responses_options, validate_tool,
};

pub(crate) struct OpenAIResponsesView<'a> {
    pub(crate) req: &'a SerializationRequest<'a>,
}

#[derive(Clone, Copy)]
pub struct CreateResponseRequestView<'a> {
    request: &'a CreateResponseRequest,
}

impl<'a> CreateResponseRequestView<'a> {
    #[must_use]
    pub const fn new(request: &'a CreateResponseRequest) -> Self {
        Self { request }
    }
}

impl Serialize for CreateResponseRequestView<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        validate_create_request::<S::Error>(self.request)?;
        self.request.serialize(serializer)
    }
}

#[derive(Serialize)]
#[serde(untagged)]
enum ResponsesInputBody<'a> {
    Projected(ResponsesInputView<'a>),
    Override(&'a ResponseInput),
    Trigger(input::TriggeredInput<'a>),
}

// WebSocket 标识与请求元数据共用同一个对象，合并校验在写出任何字节前完成，重复同值键只写一次。
struct ResponsesMetadataView<'a> {
    frame: Option<WebSocketMetadata<'a>>,
    fields: Option<&'a BTreeMap<String, String>>,
    len: usize,
}

fn prepare_responses_metadata<'a, E: SerializeError>(
    frame: Option<WebSocketMetadata<'a>>,
    fields: Option<&'a BTreeMap<String, String>>,
) -> Result<Option<ResponsesMetadataView<'a>>, E> {
    if frame.is_none() && fields.is_none() {
        return Ok(None);
    }
    let mut len = fields.map_or(0, BTreeMap::len);
    match frame {
        Some(meta) => {
            for (key, value) in [
                ("session_id", Some(meta.session_id)),
                ("thread_id", Some(meta.thread_id)),
                ("x-codex-turn-state", meta.turn_state),
            ] {
                let Some(value) = value else {
                    continue;
                };
                if value.chars().count() > MAX_METADATA_VALUE_LEN {
                    return Err(E::custom(format!(
                        "OpenAI Responses metadata value exceeds {MAX_METADATA_VALUE_LEN} characters"
                    )));
                }
                match fields.and_then(|map| map.get(key)) {
                    Some(previous) if previous == value => {
                        // 与 `opts.metadata` 同值，不重复计数与写出。
                    }
                    Some(_) => {
                        return Err(E::custom(format!(
                            "conflicting OpenAI Responses WebSocket metadata for {key}"
                        )));
                    }
                    None => len += 1,
                }
            }
        }
        None => {
            // 仅使用 `opts.metadata`，条目数与键值长度已由前校验保证。
        }
    }
    if len > MAX_METADATA_ENTRIES {
        return Err(E::custom(format!(
            "OpenAI Responses metadata supports at most {MAX_METADATA_ENTRIES} entries"
        )));
    }
    Ok(Some(ResponsesMetadataView { frame, fields, len }))
}

impl Serialize for ResponsesMetadataView<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(Some(self.len))?;
        for (key, value) in self.fields.into_iter().flatten() {
            map.serialize_entry(key, value)?;
        }
        let Some(frame) = self.frame else {
            return map.end();
        };
        for (key, value) in [
            ("session_id", Some(frame.session_id)),
            ("thread_id", Some(frame.thread_id)),
            ("x-codex-turn-state", frame.turn_state),
        ] {
            let Some(value) = value else {
                continue;
            };
            if self.fields.is_none_or(|fields| !fields.contains_key(key)) {
                map.serialize_entry(key, value)?;
            }
        }
        map.end()
    }
}

struct ResponsesIncludeView<'a> {
    extra: &'a [ResponseIncludable],
    include_encrypted: bool,
}

impl Serialize for ResponsesIncludeView<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let already_has_encrypted = self
            .extra
            .contains(&ResponseIncludable::ReasoningEncryptedContent);
        let len = self.extra.len() + usize::from(self.include_encrypted && !already_has_encrypted);
        let mut seq = serializer.serialize_seq(Some(len))?;
        for item in self.extra {
            seq.serialize_element(item)?;
        }
        if self.include_encrypted && !already_has_encrypted {
            seq.serialize_element(&ResponseIncludable::ReasoningEncryptedContent)?;
        }
        seq.end()
    }
}

#[derive(Serialize)]
struct CompactPromptCacheOptionsView<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    mode: Option<&'a PromptCacheMode>,
    #[serde(skip_serializing_if = "Option::is_none")]
    ttl: Option<&'a PromptCacheTtl>,
}

fn project_compact_prompt_cache_options(
    opts: &RequestPromptCacheOptions,
) -> Option<CompactPromptCacheOptionsView<'_>> {
    let mode = opts.mode.as_ref();
    let ttl = match opts.ttl.as_ref() {
        Some(t @ (PromptCacheTtl::Ttl30m | PromptCacheTtl::Unknown(_))) => Some(t),
        Some(PromptCacheTtl::Ttl12h) | None => {
            // `/v1/responses/compact` 仅支持 `30m` 或未来扩展 TTL，不透传标准端点专属的 `12h`。
            None
        }
    };
    (mode.is_some() || ttl.is_some()).then_some(CompactPromptCacheOptionsView { mode, ttl })
}

#[derive(Serialize)]
struct ResponsesCompactPayload<'a> {
    model: &'a str,
    input: ResponsesInputBody<'a>,
    #[serde(skip_serializing_if = "Option::is_none")]
    instructions: Option<JoinedText<'a, InstructionsIter<'a>>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    image: Option<&'a RequestImageConfig>,
    #[serde(skip_serializing_if = "Option::is_none")]
    previous_response_id: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    prompt_cache_key: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    prompt_cache_options: Option<CompactPromptCacheOptionsView<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    prompt_cache_retention: Option<&'a PromptCacheRetention>,
    #[serde(skip_serializing_if = "Option::is_none")]
    safety_identifier: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    service_tier: Option<&'static str>,
}

#[derive(Serialize)]
struct ResponsesRequestPayload<'a> {
    #[serde(rename = "type", skip_serializing_if = "Option::is_none")]
    event_type: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    generate: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    stream_id: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    access_programs: Option<&'a RequestAccessPrograms>,
    #[serde(skip_serializing_if = "Option::is_none")]
    background: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    background_options: Option<&'a BackgroundOptions>,
    #[serde(skip_serializing_if = "Option::is_none")]
    context_management: Option<&'a [ContextManagementEntry]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    conversation: Option<&'a ConversationParam>,
    #[serde(skip_serializing_if = "Option::is_none")]
    image: Option<&'a RequestImageConfig>,
    #[serde(skip_serializing_if = "Option::is_none")]
    previous_response_id: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    prompt: Option<&'a ResponsePrompt>,
    #[serde(skip_serializing_if = "Option::is_none")]
    metadata: Option<ResponsesMetadataView<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    moderation: Option<&'a RequestModerationConfig>,
    #[serde(skip_serializing_if = "Option::is_none")]
    prompt_cache_key: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    prompt_cache_options: Option<&'a RequestPromptCacheOptions>,
    #[serde(skip_serializing_if = "Option::is_none")]
    prompt_cache_retention: Option<&'a PromptCacheRetention>,
    #[serde(skip_serializing_if = "Option::is_none")]
    safety_identifier: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    service_tier: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    storage_routing: Option<&'a StorageRouting>,
    model: &'a str,
    max_output_tokens: MaxOutputTokens,
    #[serde(skip_serializing_if = "Option::is_none")]
    max_tool_calls: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    stream: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    stream_options: Option<&'a StreamOptions>,
    #[serde(skip_serializing_if = "Option::is_none")]
    store: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    include: Option<ResponsesIncludeView<'a>>,
    input: ResponsesInputBody<'a>,
    #[serde(skip_serializing_if = "Option::is_none")]
    instructions: Option<JoinedText<'a, InstructionsIter<'a>>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tools: Option<ResponsesToolSeqView<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_choice: Option<ResponsesToolChoiceBody<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    parallel_tool_calls: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    temperature: Option<Temperature>,
    #[serde(skip_serializing_if = "Option::is_none")]
    top_logprobs: Option<u8>,
    #[serde(skip_serializing_if = "Option::is_none")]
    top_p: Option<TopP>,
    #[serde(skip_serializing_if = "Option::is_none")]
    truncation: Option<&'a Truncation>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reasoning: Option<ReasoningConfigView<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    text: Option<TextConfigView<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    user: Option<&'a str>,
}

impl Serialize for OpenAIResponsesView<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let req = self.req;
        // 统一配置可以同时保存各协议选项，当前请求仅投影 Responses 字段。
        match req.mode {
            RequestMode::Compact => self.serialize_compact(serializer),
            RequestMode::Standard => self.serialize_request(serializer, req.items, None, false),
            RequestMode::CompactTrigger => {
                self.serialize_request(serializer, req.items, None, true)
            }
            RequestMode::WebSocket(frame) => {
                self.serialize_request(serializer, frame.delta_items, Some(frame), false)
            }
        }
    }
}

fn compact_service_tier_wire<E: SerializeError>(
    tier: Option<ServiceTier>,
) -> Result<Option<&'static str>, E> {
    match tier {
        None => Ok(None),
        Some(
            ServiceTier::Auto
            | ServiceTier::Standard
            | ServiceTier::Flex
            | ServiceTier::Priority
            | ServiceTier::Fast,
        ) => Ok(tier.map(openai_service_tier_wire)),
        Some(ServiceTier::Scale | ServiceTier::Ultrafast) => Err(E::custom(
            "OpenAI Responses compact endpoint does not support scale or ultrafast service_tier",
        )),
    }
}

fn system_slice(items: &[ConversationItem], range: Option<(usize, usize)>) -> &[ConversationItem] {
    match range.and_then(|(lo, hi)| items.get(lo..=hi)) {
        Some(slice) => slice,
        None => &[],
    }
}

fn find_system_slice(items: &[ConversationItem]) -> &[ConversationItem] {
    let mut range: Option<(usize, usize)> = None;
    for (idx, item) in items.iter().enumerate() {
        match item {
            ConversationItem::System(sys) if non_blank(sys.as_str()).is_some() => {
                range = Some(match range {
                    Some((lo, _)) => (lo, idx),
                    None => (idx, idx),
                });
            }
            ConversationItem::System(_)
            | ConversationItem::User(_)
            | ConversationItem::Assistant(_)
            | ConversationItem::ToolResult(_)
            | ConversationItem::Reasoning(_)
            | ConversationItem::Compaction(_)
            | ConversationItem::ResponsesOutput(_)
            | ConversationItem::MessagesPause(_)
            | ConversationItem::BackendToolCall(_) => {
                // 仅定位非空 `System` 条目的包围区间。
            }
        }
    }
    system_slice(items, range)
}

impl OpenAIResponsesView<'_> {
    fn serialize_compact<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let (req, items) = (self.req, self.req.items);
        let opts = req.config.openai_responses;
        let service_tier = compact_service_tier_wire::<S::Error>(req.config.service_tier)?;
        let override_input = opts.and_then(|o| o.input.as_ref());
        match opts {
            Some(o) => {
                validate_non_empty_opt::<S::Error>(
                    o.previous_response_id.as_deref(),
                    "previous_response_id",
                )?;
                match o.input.as_ref() {
                    Some(input) => {
                        validate_input::<S::Error>(input)?;
                    }
                    None => {
                        // 使用统一上下文投影作为 compact 输入。
                    }
                }
                match o.safety_identifier.as_deref() {
                    Some(sid) if sid.chars().count() > MAX_SAFETY_IDENTIFIER_LEN => {
                        return Err(S::Error::custom(
                            "OpenAI Responses safety_identifier exceeds 128 characters",
                        ));
                    }
                    Some(_) | None => {
                        // `safety_identifier` 长度合法或未设置。
                    }
                }
            }
            None => {
                // 未传入 Responses 专属扩展选项。
            }
        }
        let scan = scan_responses_items::<S::Error>(
            items,
            req.config.endpoint_url,
            false,
            override_input.is_some(),
        )?;
        let instructions = join_text(
            InstructionsIter::new(req.config.system, system_slice(items, scan.system_range)),
            "\n\n",
        );
        let input = match override_input {
            Some(override_val) => ResponsesInputBody::Override(override_val),
            None => ResponsesInputBody::Projected(ResponsesInputView {
                items,
                reasoning_replay: req.config.reasoning != Some(ReasoningConfig::Disabled),
                compact_trigger: false,
                endpoint_url: req.config.endpoint_url,
            }),
        };
        ResponsesCompactPayload {
            model: req.config.model.as_str(),
            input,
            instructions: (!instructions.is_empty()).then_some(instructions),
            image: opts.and_then(|o| o.image.as_ref()),
            previous_response_id: opts.and_then(|o| o.previous_response_id.as_deref()),
            prompt_cache_key: req.config.prompt_cache_key,
            prompt_cache_options: opts
                .and_then(|o| o.prompt_cache_options.as_ref())
                .and_then(project_compact_prompt_cache_options),
            prompt_cache_retention: opts.and_then(|o| o.prompt_cache_retention.as_ref()),
            safety_identifier: opts.and_then(|o| o.safety_identifier.as_deref()),
            service_tier,
        }
        .serialize(serializer)
    }

    fn serialize_request<S: Serializer>(
        &self,
        serializer: S,
        items: &[ConversationItem],
        websocket: Option<WebSocketFrame<'_>>,
        compact_trigger: bool,
    ) -> Result<S::Ok, S::Error> {
        let req = self.req;
        let opts = req.config.openai_responses;
        let is_http = websocket.is_none();
        match websocket.and_then(|f| f.stream_id) {
            Some("") => {
                return Err(S::Error::custom(
                    "OpenAI Responses WebSocket stream_id must not be empty",
                ));
            }
            Some(_) | None => {
                // `stream_id` 非空或未指定。
            }
        }
        validate_max_output_tokens::<S::Error>(req.config.max_tokens.into_inner())?;
        let service_tier = req.config.service_tier.map(openai_service_tier_wire);
        let stream = is_http.then_some(req.config.stream);
        match opts {
            Some(o) => validate_responses_options::<S::Error>(o, is_http, stream, service_tier)?,
            None => {
                // 未传入 Responses 专属扩展选项。
            }
        }
        let ws_prev = websocket.and_then(|f| f.previous_response_id);
        validate_non_empty_opt::<S::Error>(ws_prev, "previous_response_id")?;
        let opt_prev = opts.and_then(|o| o.previous_response_id.as_deref());
        let previous_response_id = match (ws_prev, opt_prev) {
            (Some(a), Some(b)) if a != b => {
                return Err(S::Error::custom(
                    "conflicting previous_response_id between WebSocketFrame and openai_responses options",
                ));
            }
            (Some(a), _) => Some(a),
            (None, b) => b,
        };
        let conversation = opts.and_then(|o| o.conversation.as_ref());
        if previous_response_id.is_some() && conversation.is_some() {
            return Err(S::Error::custom(
                "OpenAI Responses previous_response_id cannot be used in conjunction with conversation",
            ));
        }
        let ws_meta = websocket.and_then(|f| f.metadata);
        let opt_meta = opts.and_then(|o| o.metadata.as_ref());
        let metadata = prepare_responses_metadata::<S::Error>(ws_meta, opt_meta)?;
        let override_input = opts.and_then(|o| o.input.as_ref());
        let scan = scan_responses_items::<S::Error>(
            items,
            req.config.endpoint_url,
            req.config.reasoning.is_none(),
            override_input.is_some(),
        )?;
        match req.config.output_format {
            Some(format) => validate_openai_output_format::<S::Error>(format)?,
            None => {
                // 未设置结构化输出格式。
            }
        }
        let (include_encrypted, reasoning_replay, base_reasoning) =
            resolve_responses_reasoning(req.config.reasoning, scan.has_reasoning);
        let reasoning =
            merge_reasoning_options(base_reasoning, opts.and_then(|o| o.reasoning.as_ref()));
        let instr_items = if is_http {
            system_slice(items, scan.system_range)
        } else {
            find_system_slice(req.items)
        };
        let instructions = join_text(
            InstructionsIter::new(req.config.system, instr_items),
            "\n\n",
        );
        let extra_tools = opts.and_then(|o| o.tools.as_deref());
        let base_tools = req.config.tools.filter(|tools| tools.total_len() > 0);
        // 无可用工具时忽略统一配置中的占位策略，显式的协议列表仍按原值写出。
        let available_tools = req
            .config
            .tools
            .filter(|_| base_tools.is_some() || extra_tools.is_some_and(|tools| !tools.is_empty()));
        let base_choice = available_tools.and_then(|tools| tools.choice());
        let opt_choice = opts.and_then(|o| o.tool_choice.as_ref());
        let tool_choice = match (base_choice, opt_choice) {
            (Some(choice), Some(typed)) if same_tool_choice(choice, typed) => {
                Some(ResponsesToolChoiceBody::Typed(typed))
            }
            (Some(_), Some(_)) => {
                return Err(S::Error::custom(
                    "conflicting tool_choice between ToolsConfig and openai_responses options",
                ));
            }
            (Some(tc), None) => Some(ResponsesToolChoiceBody::Unified(ResponsesToolChoiceView(
                tc,
            ))),
            (None, Some(tc)) => Some(ResponsesToolChoiceBody::Typed(tc)),
            (None, None) => None,
        };
        let extra_include = opts.and_then(|o| o.include.as_deref());
        let include = match extra_include {
            Some(extra) => Some(ResponsesIncludeView {
                extra,
                include_encrypted,
            }),
            None if include_encrypted => Some(ResponsesIncludeView {
                extra: &[],
                include_encrypted,
            }),
            None => None,
        };
        let input = match override_input {
            Some(value) if compact_trigger => {
                ResponsesInputBody::Trigger(input::TriggeredInput(value))
            }
            Some(override_val) => ResponsesInputBody::Override(override_val),
            None => ResponsesInputBody::Projected(ResponsesInputView {
                items,
                reasoning_replay,
                compact_trigger,
                endpoint_url: req.config.endpoint_url,
            }),
        };

        ResponsesRequestPayload {
            event_type: websocket.map(|_| "response.create"),
            generate: websocket.and_then(|f| f.generate),
            stream_id: websocket.and_then(|f| f.stream_id),
            access_programs: opts.and_then(|o| o.access_programs.as_ref()),
            // WebSocket `response.create` 帧不包含 HTTP 传输专属字段 `stream`、`background` 与 `background_options`。
            background: is_http.then(|| opts.and_then(|o| o.background)).flatten(),
            background_options: is_http
                .then(|| opts.and_then(|o| o.background_options.as_ref()))
                .flatten(),
            context_management: opts.and_then(|o| o.context_management.as_deref()),
            conversation,
            image: opts.and_then(|o| o.image.as_ref()),
            previous_response_id,
            prompt: opts.and_then(|o| o.prompt.as_ref()),
            metadata,
            moderation: opts.and_then(|o| o.moderation.as_ref()),
            prompt_cache_key: req.config.prompt_cache_key,
            prompt_cache_options: opts.and_then(|o| o.prompt_cache_options.as_ref()),
            prompt_cache_retention: opts.and_then(|o| o.prompt_cache_retention.as_ref()),
            safety_identifier: opts.and_then(|o| o.safety_identifier.as_deref()),
            service_tier,
            storage_routing: opts.and_then(|o| o.storage_routing.as_ref()),
            model: req.config.model.as_str(),
            max_output_tokens: req.config.max_tokens,
            max_tool_calls: opts.and_then(|o| o.max_tool_calls),
            stream,
            // 流式选项只属于 HTTP SSE，WebSocket 和普通 HTTP 都不发送。
            stream_options: opts
                .and_then(|o| o.stream_options.as_ref())
                .filter(|_| stream == Some(true)),
            store: req.config.store,
            include,
            input,
            instructions: (!instructions.is_empty()).then_some(instructions),
            tools: match (base_tools, extra_tools) {
                (None, None) => None,
                (base, Some(extra)) => Some(ResponsesToolSeqView { base, extra }),
                (Some(base), None) => Some(ResponsesToolSeqView {
                    base: Some(base),
                    extra: &[],
                }),
            },
            tool_choice,
            parallel_tool_calls: available_tools.and_then(|tools| tools.parallel()),
            temperature: req.config.temperature,
            top_logprobs: opts.and_then(|o| o.top_logprobs),
            top_p: req.config.top_p,
            truncation: opts.and_then(|o| o.truncation.as_ref()),
            reasoning,
            text: (req.config.output_format.is_some() || req.config.text_verbosity.is_some())
                .then_some(TextConfigView {
                    format: req
                        .config
                        .output_format
                        .map(TextFormatPayloadView::from_format),
                    verbosity: req.config.text_verbosity.map(TextVerbosity::as_str),
                }),
            user: req.config.user_id,
        }
        .serialize(serializer)
    }
}

fn wire_summary(summary: Option<ReasoningSummary>) -> Option<&'static str> {
    summary
        .filter(|s| *s != ReasoningSummary::None)
        .map(ReasoningSummary::as_str)
}

fn resolve_responses_reasoning(
    reasoning: Option<ReasoningConfig>,
    items_have_reasoning: bool,
) -> (bool, bool, Option<ReasoningConfigView<'static>>) {
    match reasoning {
        None => (items_have_reasoning, true, None),
        Some(ReasoningConfig::Disabled) => (
            false,
            false,
            Some(ReasoningConfigView {
                context: None,
                effort: Some("none"),
                generate_summary: None,
                mode: None,
                summary: None,
            }),
        ),
        Some(ReasoningConfig::Effort(EffortReasoning { effort, summary })) => (
            true,
            true,
            Some(ReasoningConfigView {
                context: None,
                effort: Some(effort.as_str()),
                generate_summary: None,
                mode: None,
                summary: wire_summary(summary),
            }),
        ),
        Some(ReasoningConfig::Budget(BudgetReasoning { summary, .. })) => (
            true,
            true,
            wire_summary(summary).map(|s| ReasoningConfigView {
                context: None,
                effort: None,
                generate_summary: None,
                mode: None,
                summary: Some(s),
            }),
        ),
    }
}

fn merge_reasoning_options<'a>(
    base: Option<ReasoningConfigView<'a>>,
    extra: Option<&'a ResponsesReasoningOptions>,
) -> Option<ReasoningConfigView<'a>> {
    let Some(extra) = extra else {
        return base;
    };
    let mut merged = match base {
        Some(view) => view,
        None => ReasoningConfigView {
            context: None,
            effort: None,
            generate_summary: None,
            mode: None,
            summary: None,
        },
    };
    merged.context = extra.context.as_ref();
    merged.generate_summary = extra.generate_summary.as_ref();
    merged.mode = extra.mode.as_ref();
    Some(merged)
}

#[derive(Clone)]
struct InstructionsIter<'a> {
    segments: &'a [SystemPromptSegment],
    seg_idx: usize,
    items: &'a [ConversationItem],
    item_idx: usize,
}

impl<'a> InstructionsIter<'a> {
    fn new(system: Option<&'a SystemPrompt>, items: &'a [ConversationItem]) -> Self {
        let segments = match system {
            Some(s) => s.segments.as_ref(),
            None => &[],
        };
        Self {
            segments,
            seg_idx: 0,
            items,
            item_idx: 0,
        }
    }
}

impl<'a> Iterator for InstructionsIter<'a> {
    type Item = &'a str;

    fn next(&mut self) -> Option<Self::Item> {
        while let Some(seg) = self.segments.get(self.seg_idx) {
            self.seg_idx += 1;
            match non_blank(&seg.content) {
                Some(t) => return Some(t),
                None => {
                    // 忽略空白系统提示段。
                }
            }
        }
        while let Some(item) = self.items.get(self.item_idx) {
            self.item_idx += 1;
            match item {
                ConversationItem::System(s) => match non_blank(s.as_str()) {
                    Some(t) => return Some(t),
                    None => {
                        // 忽略空白系统消息条目。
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
                    // 非系统条目不并入 instructions。
                }
            }
        }
        None
    }
}

#[derive(Serialize)]
struct TextConfigView<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    format: Option<TextFormatPayloadView<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    verbosity: Option<&'static str>,
}

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum TextFormatPayloadView<'a> {
    Text,
    JsonObject,
    JsonSchema(OpenAiJsonSchemaPayload<'a>),
}

impl<'a> TextFormatPayloadView<'a> {
    const fn from_format(format: &'a OutputFormat<'a>) -> Self {
        match format {
            OutputFormat::Text => Self::Text,
            OutputFormat::JsonObject => Self::JsonObject,
            OutputFormat::JsonSchema(JsonSchemaFormat {
                name,
                description,
                schema,
                strict,
            }) => Self::JsonSchema(OpenAiJsonSchemaPayload {
                name: *name,
                description: *description,
                schema,
                strict: *strict,
            }),
        }
    }
}

#[derive(Serialize)]
struct ReasoningConfigView<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    context: Option<&'a ReasoningContext>,
    #[serde(skip_serializing_if = "Option::is_none")]
    effort: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    generate_summary: Option<&'a ReasoningSummaryMode>,
    #[serde(skip_serializing_if = "Option::is_none")]
    mode: Option<&'a ReasoningMode>,
    #[serde(skip_serializing_if = "Option::is_none")]
    summary: Option<&'static str>,
}

struct ResponsesToolSeqView<'a> {
    base: Option<ToolsConfig<'a>>,
    extra: &'a [OpenAiResponsesTool],
}

impl Serialize for ResponsesToolSeqView<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let total = self.base.map_or(0, |b| b.total_len()) + self.extra.len();
        let mut seq = serializer.serialize_seq(Some(total))?;
        match self.base {
            Some(base) => {
                match base.custom() {
                    Some(custom) => {
                        for i in 0..custom.tool_len() {
                            seq.serialize_element(&ResponsesToolDefView(custom.tool_at(i)))?;
                        }
                    }
                    None => {
                        // 无自定义函数工具。
                    }
                }
                for tool in base.hosted() {
                    seq.serialize_element(&ResponsesHostedToolView(*tool))?;
                }
            }
            None => {
                // 未配置统一工具列表。
            }
        }
        for tool in self.extra {
            seq.serialize_element(tool)?;
        }
        seq.end()
    }
}

#[derive(Serialize)]
struct AutoContainer {
    #[serde(rename = "type")]
    kind: &'static str,
}

#[derive(Serialize)]
struct CodeInterpreterBuiltin {
    container: AutoContainer,
}

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum ResponsesHostedBuiltin {
    WebSearch,
    CodeInterpreter(CodeInterpreterBuiltin),
}

struct ResponsesHostedToolView<'a>(HostedTool<'a>);

impl Serialize for ResponsesHostedToolView<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self.0 {
            HostedTool::WebSearch => ResponsesHostedBuiltin::WebSearch.serialize(serializer),
            HostedTool::CodeExecution => {
                ResponsesHostedBuiltin::CodeInterpreter(CodeInterpreterBuiltin {
                    container: AutoContainer { kind: "auto" },
                })
                .serialize(serializer)
            }
            HostedTool::OpenAiResponses(tool) => {
                validate_tool::<S::Error>(tool)?;
                tool.serialize(serializer)
            }
            HostedTool::Anthropic(_) => Err(S::Error::custom(
                "OpenAI Responses does not support Anthropic typed hosted tools",
            )),
        }
    }
}

fn validate_schema_ref_is_object<E: SerializeError>(
    schema: ToolSchemaRef<'_>,
    field: &str,
) -> Result<(), E> {
    match schema {
        ToolSchemaRef::Value(v) if !v.is_object() => Err(E::custom(format!(
            "OpenAI Responses function tool {field} must be a JSON object"
        ))),
        ToolSchemaRef::Value(_) => Ok(()),
        ToolSchemaRef::RawJson(raw) => validate_raw_json_object::<E>(raw),
    }
}

struct ResponsesToolDefView<'a>(ToolDefinition<'a>);

#[derive(Serialize)]
struct ResponsesToolDefPayload<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    name: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    description: Option<&'a str>,
    parameters: CheckedSchemaRef<'a>,
    strict: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    allowed_callers: Option<&'a [ToolCallerKind]>,
    #[serde(rename = "async", skip_serializing_if = "Option::is_none")]
    is_async: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    defer_loading: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    output_schema: Option<CheckedSchemaRef<'a>>,
}

impl Serialize for ResponsesToolDefView<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let strict = self.0.strict == Some(true);
        if strict {
            self.0
                .parameters
                .validate_strict::<S::Error>(SchemaDialect::OpenAiStrict)?;
        } else {
            validate_schema_ref_is_object::<S::Error>(self.0.parameters, "parameters")?;
        }
        match self.0.allowed_callers {
            Some(callers) => validate_allowed_callers::<S::Error>(callers)?,
            None => {
                // 未限定调用方类别。
            }
        }
        match self.0.output_schema {
            Some(schema) => validate_schema_ref_is_object::<S::Error>(schema, "output_schema")?,
            None => {
                // 未声明输出 Schema。
            }
        }
        ResponsesToolDefPayload {
            kind: "function",
            name: self.0.name.as_str(),
            description: self.0.description,
            parameters: CheckedSchemaRef(self.0.parameters, true),
            strict,
            allowed_callers: self.0.allowed_callers,
            is_async: self.0.is_async,
            defer_loading: self.0.defer_loading,
            output_schema: self
                .0
                .output_schema
                .map(|schema| CheckedSchemaRef(schema, true)),
        }
        .serialize(serializer)
    }
}

#[derive(Serialize)]
#[serde(untagged)]
enum ResponsesToolChoiceBody<'a> {
    Unified(ResponsesToolChoiceView<'a>),
    Typed(&'a OpenAiResponsesToolChoice),
}

struct ResponsesToolChoiceView<'a>(&'a ToolChoice);

// 两种配置入口可能指定相同的工具策略；只有实际含义不同时才冲突。
fn same_tool_choice(choice: &ToolChoice, typed: &OpenAiResponsesToolChoice) -> bool {
    match choice {
        ToolChoice::Auto => *typed == OpenAiResponsesToolChoice::Mode(ToolChoiceMode::Auto),
        ToolChoice::Required => *typed == OpenAiResponsesToolChoice::Mode(ToolChoiceMode::Required),
        ToolChoice::None => *typed == OpenAiResponsesToolChoice::Mode(ToolChoiceMode::None),
        ToolChoice::Function { name } => {
            let OpenAiResponsesToolChoice::Specific(SpecificToolChoice::Function {
                name: typed_name,
            }) = typed
            else {
                return false;
            };
            name.as_str() == typed_name
        }
    }
}

#[derive(Serialize)]
struct ResponsesFunctionToolChoice<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    name: &'a str,
}

impl Serialize for ResponsesToolChoiceView<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self.0 {
            ToolChoice::Auto => serializer.serialize_str("auto"),
            ToolChoice::Required => serializer.serialize_str("required"),
            ToolChoice::None => serializer.serialize_str("none"),
            ToolChoice::Function { name } => ResponsesFunctionToolChoice {
                kind: "function",
                name: name.as_str(),
            }
            .serialize(serializer),
        }
    }
}
