//! `OpenAI` Responses API (`/v1/responses`、`/v1/responses/compact` 与 WebSocket 增量帧) 零拷贝直写视图。

mod input;
mod replay;

use aelita_types::basic_types::ToolChoice;
use aelita_types::context::ConversationItem;
use aelita_types::id::MaxOutputTokens;
use aelita_types::prompt::{SystemPrompt, SystemPromptSegment};
use aelita_types::protocol::ReasoningSummary;
use serde::{Serialize, Serializer, ser::SerializeSeq};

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

pub(crate) struct OpenAIResponsesView<'a> {
    pub(crate) req: &'a SerializationRequest<'a>,
}

#[derive(Serialize)]
struct ResponsesCompactPayload<'a> {
    model: &'a str,
    input: ResponsesInputView<'a>,
    #[serde(skip_serializing_if = "Option::is_none")]
    instructions: Option<JoinedText<'a, InstructionsIter<'a>>>,
}

#[derive(Serialize)]
struct ResponsesRequestPayload<'a> {
    #[serde(rename = "type", skip_serializing_if = "Option::is_none")]
    event_type: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    previous_response_id: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    metadata: Option<WebSocketMetadata<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    prompt_cache_key: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    service_tier: Option<&'static str>,
    model: &'a str,
    max_output_tokens: MaxOutputTokens,
    #[serde(skip_serializing_if = "Option::is_none")]
    stream: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    store: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    include: Option<[&'static str; 1]>,
    input: ResponsesInputView<'a>,
    #[serde(skip_serializing_if = "Option::is_none")]
    instructions: Option<JoinedText<'a, InstructionsIter<'a>>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tools: Option<ResponsesToolSeqView<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_choice: Option<ResponsesToolChoiceView<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    parallel_tool_calls: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    temperature: Option<Temperature>,
    #[serde(skip_serializing_if = "Option::is_none")]
    top_p: Option<TopP>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reasoning: Option<ReasoningConfigView>,
    #[serde(skip_serializing_if = "Option::is_none")]
    text: Option<TextConfigView<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    user: Option<&'a str>,
}

impl Serialize for OpenAIResponsesView<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let req = self.req;
        match req.mode {
            RequestMode::Compact => self.serialize_compact(serializer),
            RequestMode::Standard => {
                self.serialize_request(serializer, req.context.conversations(), None, false)
            }
            RequestMode::CompactTrigger => {
                self.serialize_request(serializer, req.context.conversations(), None, true)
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
        let (req, items) = (self.req, self.req.context.conversations());
        let scan = scan_responses_items::<S::Error>(items, req.config.endpoint_url, false)?;
        let instructions = join_text(
            InstructionsIter::new(req.config.system, system_slice(items, scan.system_range)),
            "\n\n",
        );
        ResponsesCompactPayload {
            model: req.config.model.as_str(),
            input: ResponsesInputView {
                items,
                reasoning_replay: req.config.reasoning != Some(ReasoningConfig::Disabled),
                compact_trigger: false,
                endpoint_url: req.config.endpoint_url,
            },
            instructions: (!instructions.is_empty()).then_some(instructions),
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
        let scan = scan_responses_items::<S::Error>(
            items,
            req.config.endpoint_url,
            req.config.reasoning.is_none(),
        )?;
        if let Some(format) = req.config.output_format {
            validate_openai_output_format::<S::Error>(format)?;
        }
        let (include_encrypted, reasoning_replay, reasoning) =
            resolve_responses_reasoning(req.config.reasoning, scan.has_reasoning);
        let instr_items = if websocket.is_some() {
            find_system_slice(req.context.conversations())
        } else {
            system_slice(items, scan.system_range)
        };
        let instructions = join_text(
            InstructionsIter::new(req.config.system, instr_items),
            "\n\n",
        );
        let active_tools = req.config.tools.filter(|t| t.total_len() > 0);

        ResponsesRequestPayload {
            event_type: websocket.map(|_| "response.create"),
            previous_response_id: websocket.and_then(|(id, _)| id),
            metadata: websocket.and_then(|(_, meta)| meta),
            prompt_cache_key: req.config.prompt_cache_key,
            service_tier: req.config.service_tier.map(openai_service_tier_wire),
            model: req.config.model.as_str(),
            max_output_tokens: req.config.max_tokens,
            stream: websocket.is_none().then_some(req.config.stream),
            store: req.config.store,
            include: include_encrypted.then_some(["reasoning.encrypted_content"]),
            input: ResponsesInputView {
                items,
                reasoning_replay,
                compact_trigger,
                endpoint_url: req.config.endpoint_url,
            },
            instructions: (!instructions.is_empty()).then_some(instructions),
            tools: active_tools.map(ResponsesToolSeqView),
            tool_choice: active_tools
                .and_then(|t| t.choice())
                .map(ResponsesToolChoiceView),
            parallel_tool_calls: active_tools.and_then(|t| t.parallel()),
            temperature: req.config.temperature,
            top_p: req.config.top_p,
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
) -> (bool, bool, Option<ReasoningConfigView>) {
    match reasoning {
        None => (items_have_reasoning, true, None),
        Some(ReasoningConfig::Disabled) => (
            false,
            false,
            Some(ReasoningConfigView {
                effort: Some("none"),
                summary: None,
            }),
        ),
        Some(ReasoningConfig::Effort { effort, summary }) => (
            true,
            true,
            Some(ReasoningConfigView {
                effort: Some(effort.as_str()),
                summary: wire_summary(summary),
            }),
        ),
        Some(ReasoningConfig::Budget { summary, .. }) => (
            true,
            true,
            wire_summary(summary).map(|s| ReasoningConfigView {
                effort: None,
                summary: Some(s),
            }),
        ),
    }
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
struct ReasoningConfigView {
    #[serde(skip_serializing_if = "Option::is_none")]
    effort: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    summary: Option<&'static str>,
}

struct ResponsesToolSeqView<'a>(ToolsConfig<'a>);

impl Serialize for ResponsesToolSeqView<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut seq = serializer.serialize_seq(Some(self.0.total_len()))?;
        if let Some(custom) = self.0.custom() {
            for i in 0..custom.tool_len() {
                seq.serialize_element(&ResponsesToolDefView(custom.tool_at(i)))?;
            }
        }
        for tool in self.0.hosted() {
            seq.serialize_element(&ResponsesHostedToolView(*tool))?;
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
            HostedTool::Custom(value) => value.serialize(serializer),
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
    defer_loading: Option<bool>,
}

impl Serialize for ResponsesToolDefView<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let strict = self.0.strict.unwrap_or(false);
        if strict {
            self.0
                .parameters
                .validate_strict::<S::Error>(SchemaDialect::OpenAiStrict)?;
        }
        ResponsesToolDefPayload {
            kind: "function",
            name: self.0.name.as_str(),
            description: self.0.description,
            parameters: CheckedSchemaRef(self.0.parameters, strict),
            strict,
            defer_loading: self.0.defer_loading.filter(|v| *v),
        }
        .serialize(serializer)
    }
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
