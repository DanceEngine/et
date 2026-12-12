//! `OpenAI` Responses API (`/v1/responses`、`/v1/responses/compact` 与 WebSocket 增量帧) 零拷贝直写视图。

mod input;
mod replay;
mod validate;

use std::collections::BTreeMap;

use aelita_json::{SchemaDialect, validate_raw_json_object};
use aelita_protocol::openai::responses::request::{
    BackgroundOptions, ContextManagementEntry, ConversationParam, CreateResponseRequest,
    MAX_METADATA_ENTRIES, MAX_METADATA_VALUE_LEN, MAX_SAFETY_IDENTIFIER_LEN, RequestAccessPrograms,
    RequestImageConfig, RequestModerationConfig, RequestPromptCacheOptions, ResponseIncludable,
    ResponsesReasoningOptions, StorageRouting, StreamOptions,
};
use aelita_protocol::openai::responses::tools::{NamespaceTool, Tool as OpenAiResponsesTool};
use aelita_protocol::openai::responses::types::{
    PromptCacheMode, PromptCacheRetention, PromptCacheTtl, ReasoningContext, ReasoningMode,
    ReasoningSummaryMode, ResponsePrompt, SpecificToolChoice,
    ToolChoice as OpenAiResponsesToolChoice, ToolChoiceMode, Truncation,
};
use aelita_types::basic_types::ToolChoice;
use aelita_types::context::ConversationItem;
use aelita_types::id::{ContainerId, MaxOutputTokens};
use aelita_types::prompt::{SystemPrompt, SystemPromptSegment};
use aelita_types::protocol::{ApiProtocol, ReasoningSummary};
use serde::{
    Serialize, Serializer,
    ser::{Error as SerializeError, SerializeMap, SerializeSeq},
};

use crate::common::{join_text, non_blank};
use crate::config::{
    AllowedCallersView, BudgetReasoning, CheckedSchemaRef, EffortReasoning, HostedTool,
    JsonSchemaFormat, OutputFormat, ReasoningConfig, RequestMode, SerializationRequest,
    ServiceTier, Temperature, TextVerbosity, ToolDefinition, ToolSchemaRef, ToolsConfig, TopP,
    WebSocketFrame, WebSocketMetadata, has_function_named,
};
use crate::openai_common::{
    OpenAiJsonSchemaPayload, OpenAiTextPart, openai_service_tier_wire,
    validate_openai_output_format, validate_prompt_cache_key,
};

use input::{ResponsesInputView, scan_responses_items};
use validate::{
    validate_create_request, validate_max_output_tokens, validate_non_empty_opt,
    validate_responses_options, validate_tool,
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
        crate::openai_common::serialize_http_request!(
            serializer,
            self.request,
            CreateResponseRequest,
            [],
            [
                access_programs,
                background,
                background_options,
                context_management,
                conversation,
                image,
                include,
                input,
                instructions,
                max_output_tokens,
                max_tool_calls,
                metadata,
                model,
                moderation,
                parallel_tool_calls,
                previous_response_id,
                prompt,
                prompt_cache_key,
                prompt_cache_options,
                prompt_cache_retention,
                reasoning,
                safety_identifier,
                service_tier,
                storage_routing,
                store,
                stream,
                temperature,
                text,
                tool_choice,
                tools,
                top_logprobs,
                top_p,
                truncation,
                user,
            ]
        )
    }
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
    input: ResponsesInputView<'a>,
    #[serde(skip_serializing_if = "Option::is_none")]
    instructions: Option<InstructionsIter<'a>>,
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
    input: ResponsesInputView<'a>,
    #[serde(skip_serializing_if = "Option::is_none")]
    instructions: Option<InstructionsIter<'a>>,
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
        validate_prompt_cache_key(req.config.prompt_cache_key)?;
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

fn compact_service_tier_wire(tier: ServiceTier) -> Option<&'static str> {
    match tier {
        ServiceTier::Auto
        | ServiceTier::Standard
        | ServiceTier::Flex
        | ServiceTier::Priority
        | ServiceTier::Fast => Some(openai_service_tier_wire(tier)),
        ServiceTier::Scale | ServiceTier::Ultrafast => None,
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
        let service_tier = req.config.service_tier.and_then(compact_service_tier_wire);
        let override_input = opts.and_then(|o| o.input.as_ref());
        match opts {
            Some(o) => {
                validate_non_empty_opt::<S::Error>(
                    o.previous_response_id.as_deref(),
                    "previous_response_id",
                )?;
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
            override_input,
        )?;
        let system_items = system_slice(items, scan.system_range);
        let (instructions, developer) =
            InstructionsIter::project(req.config.system, system_items, system_items);
        let input = ResponsesInputView {
            items,
            developer,
            override_input,
            compact_trigger: false,
            endpoint_url: req.config.endpoint_url,
        };
        ResponsesCompactPayload {
            model: req.config.model.as_str(),
            input,
            instructions,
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
        let scan =
            scan_responses_items::<S::Error>(items, req.config.endpoint_url, true, override_input)?;
        match req.config.output_format {
            Some(format) => validate_openai_output_format::<S::Error>(format)?,
            None => {
                // 未设置结构化输出格式。
            }
        }
        let extra_reasoning = opts
            .and_then(|o| o.reasoning.as_ref())
            .filter(|o| o.context.is_some() || o.generate_summary.is_some() || o.mode.is_some());
        // 无状态首轮和原生 input 覆写都可能没有可扫描的历史推理项。
        let need_encrypted =
            req.config.store == Some(false) || scan.has_reasoning || extra_reasoning.is_some();
        let (include_encrypted, reasoning) =
            resolve_responses_reasoning(req.config.reasoning, extra_reasoning, need_encrypted);
        let input_system = system_slice(items, scan.system_range);
        let instr_items = if is_http || req.items.is_empty() {
            input_system
        } else {
            find_system_slice(req.items)
        };
        // WebSocket 续轮重传当轮指令，已进入历史的 developer 只从增量里取新增内容。
        let developer_items = if websocket.is_some() && previous_response_id.is_some() {
            input_system
        } else {
            instr_items
        };
        let (instructions, developer) =
            InstructionsIter::project(req.config.system, instr_items, developer_items);
        let extra_tools = opts
            .and_then(|o| o.tools.as_deref())
            .filter(|tools| !tools.is_empty());
        let base_tools = req
            .config
            .tools
            .filter(|tools| tools.has_tools_for(ApiProtocol::OpenAiResponses));
        // 服务端续传、模板与中段追加工具均可在没有顶层 tools 时提供可调用定义。
        let external_tools = scan.has_input_tools
            || previous_response_id.is_some()
            || conversation.is_some()
            || opts.is_some_and(|o| o.prompt.is_some());
        let has_tools = base_tools.is_some() || extra_tools.is_some() || external_tools;
        let available_tools = ToolsConfig::resolve_selection(req.config.tools, has_tools)
            .map_err(S::Error::custom)?;
        let base_choice = available_tools.and_then(|tools| tools.choice());
        let opt_choice = opts.and_then(|o| o.tool_choice.as_ref());
        if !external_tools {
            validate_function_choice::<S::Error>(base_choice, opt_choice, base_tools, extra_tools)?;
        }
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
        let input = ResponsesInputView {
            items,
            developer,
            override_input,
            compact_trigger,
            endpoint_url: req.config.endpoint_url,
        };

        // 预热优先于显式生成开关。HTTP 不携带 WebSocket 的 generate 字段。
        let cache_options = opts.and_then(|o| o.prompt_cache_options.as_ref());
        let generate = websocket.and_then(|frame| {
            if cache_options.is_some_and(|cache| cache.prewarm == Some(true)) {
                Some(false)
            } else {
                frame.generate
            }
        });
        ResponsesRequestPayload {
            event_type: websocket.map(|_| "response.create"),
            generate,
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
            prompt_cache_options: cache_options,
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
            instructions,
            tools: match (base_tools, extra_tools) {
                (None, None) => None,
                (base, extra) => Some(ResponsesToolSeqView {
                    base,
                    extra,
                    container_id: req.config.container_id,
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

// effort 只控制本轮生成。上一轮与工具调用一同返回的推理项仍属于 input。
fn resolve_responses_reasoning(
    reasoning: Option<ReasoningConfig>,
    extra: Option<&ResponsesReasoningOptions>,
    need_encrypted: bool,
) -> (bool, Option<ReasoningConfigView<'_>>) {
    let (include, effort, summary) = match reasoning {
        None => (need_encrypted, None, None),
        Some(ReasoningConfig::Disabled) => (need_encrypted, Some("none"), None),
        Some(ReasoningConfig::Effort(EffortReasoning { effort, summary })) => {
            (true, Some(effort.as_str()), wire_summary(summary))
        }
        // 手动预算不属于 Responses。仅有预算时不额外请求加密推理内容。
        Some(ReasoningConfig::Budget(BudgetReasoning { summary, .. })) => {
            let summary = wire_summary(summary);
            (need_encrypted || summary.is_some(), None, summary)
        }
    };
    if effort.is_none() && summary.is_none() && extra.is_none() {
        return (include, None);
    }
    (
        include,
        Some(ReasoningConfigView {
            context: extra.and_then(|opts| opts.context.as_ref()),
            effort,
            generate_summary: extra.and_then(|opts| opts.generate_summary.as_ref()),
            mode: extra.and_then(|opts| opts.mode.as_ref()),
            summary,
        }),
    )
}

#[derive(Clone)]
struct InstructionsIter<'a> {
    segments: &'a [SystemPromptSegment],
    seg_idx: usize,
    items: &'a [ConversationItem],
    item_idx: usize,
    marked: bool,
}

impl<'a> InstructionsIter<'a> {
    // 请求指令仅本轮生效。只有显式标记的系统段进入可随 previous_response_id 继承的 developer 历史。
    fn project(
        system: Option<&'a SystemPrompt>,
        instructions: &'a [ConversationItem],
        developer: &'a [ConversationItem],
    ) -> (Option<Self>, Option<input::TextParts<Self>>) {
        let segments = match system {
            Some(s) => s.segments.as_ref(),
            None => &[],
        };
        let current = Self {
            segments,
            seg_idx: 0,
            items: instructions,
            item_idx: 0,
            marked: false,
        };
        let reusable = Self {
            items: developer,
            marked: true,
            ..current
        };
        (
            current.clone().next().map(|_| current),
            reusable.clone().next().map(|_| input::TextParts(reusable)),
        )
    }
}

impl Serialize for InstructionsIter<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        join_text(self.clone().map(|part| part.text), "\n\n").serialize(serializer)
    }
}

impl<'a> Iterator for InstructionsIter<'a> {
    type Item = OpenAiTextPart<'a>;

    fn next(&mut self) -> Option<Self::Item> {
        while let Some(seg) = self.segments.get(self.seg_idx) {
            self.seg_idx += 1;
            if seg.cache_control.is_some() != self.marked {
                continue;
            }
            match non_blank(&seg.content) {
                Some(t) => return Some(OpenAiTextPart::input(t, self.marked)),
                None => {
                    // 忽略空白系统提示段。
                }
            }
        }
        while let Some(item) = self.items.get(self.item_idx) {
            self.item_idx += 1;
            match item {
                ConversationItem::System(s) if s.cache_control.is_some() == self.marked => {
                    match non_blank(s.as_str()) {
                        Some(t) => return Some(OpenAiTextPart::input(t, self.marked)),
                        None => {
                            // 忽略空白系统消息条目。
                        }
                    }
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

// 当工具表完全由本轮提供时，指定函数必须能从投影后的定义中找到。
fn validate_function_choice<E: SerializeError>(
    common: Option<&ToolChoice>,
    native: Option<&OpenAiResponsesToolChoice>,
    base: Option<ToolsConfig<'_>>,
    extra: Option<&[OpenAiResponsesTool]>,
) -> Result<(), E> {
    let name = match common {
        Some(ToolChoice::Function { name }) => name.as_str(),
        Some(ToolChoice::None | ToolChoice::Auto | ToolChoice::Required) | None => {
            let Some(OpenAiResponsesToolChoice::Specific(SpecificToolChoice::Function { name })) =
                native
            else {
                return Ok(());
            };
            name.as_str()
        }
    };
    if has_function_named(base.and_then(|tools| tools.custom()), name) {
        return Ok(());
    }
    let hosted = base
        .into_iter()
        .flat_map(|tools| tools.hosted())
        .filter_map(|tool| {
            let HostedTool::OpenAiResponses(definition) = tool else {
                return None;
            };
            Some(*definition)
        });
    for tool in hosted.chain(extra.into_iter().flatten()) {
        match tool {
            OpenAiResponsesTool::Function(function) if function.name == name => return Ok(()),
            OpenAiResponsesTool::Namespace(namespace) => {
                if namespace.tools.iter().any(|tool| match tool {
                    NamespaceTool::Function(function) => function.name == name,
                    NamespaceTool::Custom(_) | NamespaceTool::Unknown => false,
                }) {
                    return Ok(());
                }
            }
            OpenAiResponsesTool::Function(_)
            | OpenAiResponsesTool::Custom(_)
            | OpenAiResponsesTool::FileSearch(_)
            | OpenAiResponsesTool::Computer
            | OpenAiResponsesTool::ComputerUsePreview(_)
            | OpenAiResponsesTool::WebSearch(_)
            | OpenAiResponsesTool::WebSearch20250826(_)
            | OpenAiResponsesTool::Mcp(_)
            | OpenAiResponsesTool::CodeInterpreter(_)
            | OpenAiResponsesTool::ProgrammaticToolCalling
            | OpenAiResponsesTool::ImageGeneration(_)
            | OpenAiResponsesTool::Shell(_)
            | OpenAiResponsesTool::ToolSearch(_)
            | OpenAiResponsesTool::WebSearchPreview(_)
            | OpenAiResponsesTool::WebSearchPreview20250311(_)
            | OpenAiResponsesTool::ApplyPatch(_)
            | OpenAiResponsesTool::Unknown => continue,
        }
    }
    Err(E::custom(
        "Responses tool_choice names an unavailable function",
    ))
}

struct ResponsesToolSeqView<'a> {
    base: Option<ToolsConfig<'a>>,
    extra: Option<&'a [OpenAiResponsesTool]>,
    container_id: Option<&'a ContainerId>,
}

impl Serialize for ResponsesToolSeqView<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut seq = serializer.serialize_seq(None)?;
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
                    match tool {
                        HostedTool::WebSearch => {
                            seq.serialize_element(&ResponsesHostedBuiltin::WebSearch)?
                        }
                        HostedTool::CodeExecution => {
                            // 仅通用代码执行工具借用会话容器，原生工具保留自己的容器配置。
                            let container = match self.container_id {
                                Some(id) => InterpreterContainer::Id(id),
                                None => InterpreterContainer::Auto(AutoContainer { kind: "auto" }),
                            };
                            seq.serialize_element(&ResponsesHostedBuiltin::CodeInterpreter(
                                CodeInterpreterBuiltin { container },
                            ))?;
                        }
                        HostedTool::OpenAiResponses(tool) => {
                            validate_tool::<S::Error>(tool)?;
                            seq.serialize_element(tool)?;
                        }
                        HostedTool::Anthropic(_) => continue,
                    }
                }
            }
            None => {
                // 未配置统一工具列表。
            }
        }
        for tool in self.extra.into_iter().flatten() {
            seq.serialize_element(tool)?;
        }
        seq.end()
    }
}

#[derive(Serialize)]
#[serde(untagged)]
enum InterpreterContainer<'a> {
    Id(&'a ContainerId),
    Auto(AutoContainer),
}

#[derive(Serialize)]
struct AutoContainer {
    #[serde(rename = "type")]
    kind: &'static str,
}

#[derive(Serialize)]
struct CodeInterpreterBuiltin<'a> {
    container: InterpreterContainer<'a>,
}

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum ResponsesHostedBuiltin<'a> {
    WebSearch,
    CodeInterpreter(CodeInterpreterBuiltin<'a>),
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
        ToolSchemaRef::RawJson(raw) => validate_raw_json_object(raw).map_err(E::custom),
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
    allowed_callers: Option<AllowedCallersView<'a>>,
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
            allowed_callers: AllowedCallersView::project(
                self.0.allowed_callers,
                &["direct", "programmatic"],
            )?,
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
