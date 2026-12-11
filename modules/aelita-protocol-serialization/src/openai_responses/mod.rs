//! `OpenAI` Responses API (`/v1/responses`、`/v1/responses/compact` 与 WebSocket 增量帧) 零拷贝直写视图。

mod input;
mod replay;
mod validate;

use std::collections::BTreeMap;

use aelita_protocol::openai::responses::request::{
    BackgroundOptions, ContextManagementEntry, ConversationParam, CreateResponseRequest,
    MAX_SAFETY_IDENTIFIER_LEN, RequestAccessPrograms, RequestImageConfig, RequestModerationConfig,
    RequestPromptCacheOptions, ResponseIncludable, ResponseInput, ResponsesReasoningOptions,
    StorageRouting, StreamOptions,
};
use aelita_protocol::openai::responses::tools::{Tool as OpenAiResponsesTool, ToolCallerKind};
use aelita_protocol::openai::responses::types::{
    PromptCacheRetention, ReasoningContext, ReasoningMode, ReasoningSummaryMode, ResponsePrompt,
    ToolChoice as OpenAiResponsesToolChoice, Truncation,
};
use aelita_types::basic_types::ToolChoice;
use aelita_types::context::ConversationItem;
use aelita_types::id::MaxOutputTokens;
use aelita_types::prompt::{SystemPrompt, SystemPromptSegment};
use aelita_types::protocol::ReasoningSummary;
use serde::{
    Serialize, Serializer,
    ser::{Error as SerializeError, SerializeSeq},
};

use crate::common::{JoinedText, join_text, non_blank};
use crate::config::{
    CheckedSchemaRef, HostedTool, OutputFormat, ReasoningConfig, RequestMode, SerializationRequest,
    Temperature, TextVerbosity, ToolDefinition, ToolsConfig, TopP, WebSocketMetadata,
};
use crate::json_schema::SchemaDialect;
use crate::openai_common::{
    OpenAiJsonSchemaPayload, openai_service_tier_wire, validate_openai_output_format,
};

use input::{ResponsesInputView, scan_responses_items};
use validate::{
    validate_allowed_callers, validate_create_request, validate_input, validate_max_output_tokens,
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
        self.request.serialize(serializer)
    }
}

#[derive(Serialize)]
#[serde(untagged)]
enum ResponsesInputBody<'a> {
    Projected(ResponsesInputView<'a>),
    Override(&'a ResponseInput),
}

#[derive(Serialize)]
#[serde(untagged)]
enum ResponsesMetadataView<'a> {
    WebSocket(WebSocketMetadata<'a>),
    Map(&'a BTreeMap<String, String>),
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
    prompt_cache_options: Option<&'a RequestPromptCacheOptions>,
    #[serde(skip_serializing_if = "Option::is_none")]
    prompt_cache_retention: Option<&'a PromptCacheRetention>,
    #[serde(skip_serializing_if = "Option::is_none")]
    safety_identifier: Option<&'a str>,
}

#[derive(Serialize)]
struct ResponsesRequestPayload<'a> {
    #[serde(rename = "type", skip_serializing_if = "Option::is_none")]
    event_type: Option<&'static str>,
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
        if req.config.anthropic.is_some() {
            return Err(S::Error::custom(
                "anthropic options are only supported for Anthropic Messages protocol",
            ));
        }
        if req.config.openai_chat_completions.is_some() {
            return Err(S::Error::custom(
                "openai_chat_completions options are only supported for OpenAI Chat Completions protocol",
            ));
        }
        match req.mode {
            RequestMode::Compact => self.serialize_compact(serializer),
            RequestMode::Standard => self.serialize_request(serializer, req.items, None, false),
            RequestMode::CompactTrigger => {
                self.serialize_request(serializer, req.items, None, true)
            }
            RequestMode::WebSocket(f) => self.serialize_request(
                serializer,
                f.delta_items,
                Some((f.previous_response_id, f.metadata)),
                false,
            ),
        }
    }
}

fn system_slice(items: &[ConversationItem], range: Option<(usize, usize)>) -> &[ConversationItem] {
    range.and_then(|(lo, hi)| items.get(lo..=hi)).unwrap_or(&[])
}

fn find_system_slice(items: &[ConversationItem]) -> &[ConversationItem] {
    let mut range: Option<(usize, usize)> = None;
    for (idx, item) in items.iter().enumerate() {
        if let ConversationItem::System(sys) = item
            && non_blank(sys.as_str()).is_some()
        {
            range = Some(match range {
                Some((lo, _)) => (lo, idx),
                None => (idx, idx),
            });
        }
    }
    system_slice(items, range)
}

impl OpenAIResponsesView<'_> {
    fn serialize_compact<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let (req, items) = (self.req, self.req.items);
        let opts = req.config.openai_responses;
        if let Some(o) = opts {
            if let Some(input) = o.input.as_ref() {
                validate_input::<S::Error>(input)?;
            }
            if let Some(sid) = o.safety_identifier.as_deref()
                && sid.chars().count() > MAX_SAFETY_IDENTIFIER_LEN
            {
                return Err(S::Error::custom(
                    "OpenAI Responses safety_identifier exceeds 128 characters",
                ));
            }
        }
        let scan = scan_responses_items::<S::Error>(items, req.config.endpoint_url, false)?;
        let instructions = join_text(
            InstructionsIter::new(req.config.system, system_slice(items, scan.system_range)),
            "\n\n",
        );
        let input = match opts.and_then(|o| o.input.as_ref()) {
            Some(override_input) => ResponsesInputBody::Override(override_input),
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
            prompt_cache_options: opts.and_then(|o| o.prompt_cache_options.as_ref()),
            prompt_cache_retention: opts.and_then(|o| o.prompt_cache_retention.as_ref()),
            safety_identifier: opts.and_then(|o| o.safety_identifier.as_deref()),
        }
        .serialize(serializer)
    }

    fn serialize_request<S: Serializer>(
        &self,
        serializer: S,
        items: &[ConversationItem],
        websocket: Option<(Option<&str>, Option<WebSocketMetadata<'_>>)>,
        compact_trigger: bool,
    ) -> Result<S::Ok, S::Error> {
        let req = self.req;
        let opts = req.config.openai_responses;
        validate_max_output_tokens::<S::Error>(req.config.max_tokens.into_inner())?;
        let service_tier = req.config.service_tier.map(openai_service_tier_wire);
        let stream = websocket.is_none().then_some(req.config.stream);
        if let Some(o) = opts {
            validate_responses_options::<S::Error>(o, websocket.is_none(), stream, service_tier)?;
        }
        let ws_prev = websocket.and_then(|(id, _)| id);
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
        let ws_meta = websocket.and_then(|(_, meta)| meta);
        let opt_meta = opts.and_then(|o| o.metadata.as_ref());
        let metadata = match (ws_meta, opt_meta) {
            (Some(_), Some(_)) => {
                return Err(S::Error::custom(
                    "conflicting metadata between WebSocketFrame and openai_responses options",
                ));
            }
            (Some(ws), None) => Some(ResponsesMetadataView::WebSocket(ws)),
            (None, Some(map)) => Some(ResponsesMetadataView::Map(map)),
            (None, None) => None,
        };
        let scan = scan_responses_items::<S::Error>(
            items,
            req.config.endpoint_url,
            req.config.reasoning.is_none(),
        )?;
        if let Some(format) = req.config.output_format {
            validate_openai_output_format::<S::Error>(format)?;
        }
        let (include_encrypted, reasoning_replay, base_reasoning) =
            resolve_responses_reasoning(req.config.reasoning, scan.has_reasoning);
        let reasoning = merge_reasoning_options(base_reasoning, opts.and_then(|o| o.reasoning.as_ref()));
        let instr_items = if websocket.is_some() {
            find_system_slice(req.items)
        } else {
            system_slice(items, scan.system_range)
        };
        let instructions = join_text(
            InstructionsIter::new(req.config.system, instr_items),
            "\n\n",
        );
        let extra_tools = opts.and_then(|o| o.tools.as_deref()).unwrap_or(&[]);
        let base_tools = req.config.tools.filter(|t| t.total_len() > 0);
        let has_tools = base_tools.is_some() || !extra_tools.is_empty();
        let base_choice = has_tools.then(|| req.config.tools.and_then(|t| t.choice())).flatten();
        let opt_choice = opts.and_then(|o| o.tool_choice.as_ref());
        let tool_choice = match (base_choice, opt_choice) {
            (Some(_), Some(_)) => {
                return Err(S::Error::custom(
                    "conflicting tool_choice between ToolsConfig and openai_responses options",
                ));
            }
            (Some(tc), None) => Some(ResponsesToolChoiceBody::Unified(ResponsesToolChoiceView(tc))),
            (None, Some(tc)) => Some(ResponsesToolChoiceBody::Typed(tc)),
            (None, None) => None,
        };
        let extra_include = opts.and_then(|o| o.include.as_deref()).unwrap_or(&[]);
        let include = (include_encrypted || !extra_include.is_empty()).then_some(
            ResponsesIncludeView {
                extra: extra_include,
                include_encrypted,
            },
        );
        let input = match opts.and_then(|o| o.input.as_ref()) {
            Some(override_input) => ResponsesInputBody::Override(override_input),
            None => ResponsesInputBody::Projected(ResponsesInputView {
                items,
                reasoning_replay,
                compact_trigger,
                endpoint_url: req.config.endpoint_url,
            }),
        };

        ResponsesRequestPayload {
            event_type: websocket.map(|_| "response.create"),
            access_programs: opts.and_then(|o| o.access_programs.as_ref()),
            background: opts.and_then(|o| o.background),
            background_options: opts.and_then(|o| o.background_options.as_ref()),
            context_management: opts.and_then(|o| o.context_management.as_deref()),
            conversation: opts.and_then(|o| o.conversation.as_ref()),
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
            stream_options: opts.and_then(|o| o.stream_options.as_ref()),
            store: req.config.store,
            include,
            input,
            instructions: (!instructions.is_empty()).then_some(instructions),
            tools: has_tools.then_some(ResponsesToolSeqView {
                base: base_tools,
                extra: extra_tools,
            }),
            tool_choice,
            parallel_tool_calls: has_tools
                .then(|| req.config.tools.and_then(|t| t.parallel()))
                .flatten(),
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
        Some(ReasoningConfig::Effort { effort, summary }) => (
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
        Some(ReasoningConfig::Budget { summary, .. }) => (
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
    if extra.context.is_none() && extra.generate_summary.is_none() && extra.mode.is_none() {
        return base;
    }
    let mut merged = base.unwrap_or(ReasoningConfigView {
        context: None,
        effort: None,
        generate_summary: None,
        mode: None,
        summary: None,
    });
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
        Self {
            segments: system.map_or(&[], |s| s.segments.as_ref()),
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
            if let Some(t) = non_blank(&seg.content) {
                return Some(t);
            }
        }
        while let Some(item) = self.items.get(self.item_idx) {
            self.item_idx += 1;
            if let ConversationItem::System(s) = item
                && let Some(t) = non_blank(s.as_str())
            {
                return Some(t);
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
            OutputFormat::JsonSchema {
                name,
                description,
                schema,
                strict,
            } => Self::JsonSchema(OpenAiJsonSchemaPayload {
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
        if let Some(base) = self.base {
            if let Some(custom) = base.custom() {
                for i in 0..custom.tool_len() {
                    seq.serialize_element(&ResponsesToolDefView(custom.tool_at(i)))?;
                }
            }
            for tool in base.hosted() {
                seq.serialize_element(&ResponsesHostedToolView(*tool))?;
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
#[serde(tag = "type", rename_all = "snake_case")]
enum ResponsesHostedBuiltin {
    WebSearchPreview,
    CodeInterpreter { container: AutoContainer },
}

struct ResponsesHostedToolView<'a>(HostedTool<'a>);

impl Serialize for ResponsesHostedToolView<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self.0 {
            HostedTool::WebSearch => ResponsesHostedBuiltin::WebSearchPreview.serialize(serializer),
            HostedTool::CodeExecution => ResponsesHostedBuiltin::CodeInterpreter {
                container: AutoContainer { kind: "auto" },
            }
            .serialize(serializer),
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
        let strict = self.0.strict.unwrap_or(false);
        if strict {
            self.0
                .parameters
                .validate_strict::<S::Error>(SchemaDialect::OpenAiStrict)?;
        }
        if let Some(callers) = self.0.allowed_callers {
            validate_allowed_callers::<S::Error>(callers)?;
        }
        ResponsesToolDefPayload {
            kind: "function",
            name: self.0.name.as_str(),
            description: self.0.description,
            parameters: CheckedSchemaRef(self.0.parameters, strict),
            strict,
            allowed_callers: self.0.allowed_callers,
            is_async: self.0.is_async,
            defer_loading: self.0.defer_loading,
            output_schema: self
                .0
                .output_schema
                .map(|schema| CheckedSchemaRef(schema, false)),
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
