//! `OpenAI` Chat Completions (`/v1/chat/completions`) 请求边界校验。

use std::collections::BTreeMap;

use aelita_protocol::openai::completions::input::{
    AssistantContentPart, AssistantMessageContent, ChatCompletionMessageParam, FileInput,
    RequestToolCall, StandaloneTextContentPart, TextOrParts, UserContentPart, UserMessageContent,
};
use aelita_protocol::openai::completions::request::{
    AudioVoice, ChatCompletionAudioParam, ChatCompletionRequestOptions,
    ChatCompletionStreamOptions, ChatModality, CreateChatCompletionRequest, MAX_CHOICES_N,
    MAX_FUNCTIONS, MAX_LOGIT_BIAS, MAX_METADATA_ENTRIES, MAX_METADATA_KEY_LEN,
    MAX_METADATA_VALUE_LEN, MAX_PENALTY, MAX_PROMPT_CACHE_BREAKPOINTS_MATCHED,
    MAX_SAFETY_IDENTIFIER_LEN, MAX_STOP_SEQUENCES, MAX_TEMPERATURE, MAX_TOOL_NAME_LEN,
    MAX_TOP_LOGPROBS, MAX_TOP_P, MIN_CHOICES_N, MIN_LOGIT_BIAS, MIN_MESSAGES, MIN_PENALTY,
    MIN_TEMPERATURE, MIN_TOP_P, StopParam, WireNumber,
};
use aelita_protocol::openai::completions::tools::{
    AllowedToolRef, AllowedToolsMode, ChatCompletionTool, ChatCompletionToolChoice,
    ChatCompletionToolChoiceObject, ChatResponseFormat, CustomToolFormat, LegacyFunctionCallOption,
    LegacyFunctionDefinition, ToolChoiceMode,
};
use serde::ser::Error as SerializeError;
use serde_json::Value;

use crate::config::SchemaName;
use crate::json_schema::{
    SchemaDialect, validate_root_object_schema, validate_value_strict_schema,
};

pub(super) fn is_valid_openai_tool_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_TOOL_NAME_LEN
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

fn require_non_empty<E: SerializeError>(value: &str, field: &str) -> Result<(), E> {
    if value.is_empty() {
        return Err(E::custom(format!(
            "OpenAI Chat Completions {field} must not be empty"
        )));
    }
    Ok(())
}

fn require_valid_tool_name<E: SerializeError>(name: &str, field: &str) -> Result<(), E> {
    if !is_valid_openai_tool_name(name) {
        return Err(E::custom(format!(
            "OpenAI Chat Completions {field} must be 1..={MAX_TOOL_NAME_LEN} ASCII characters matching [a-zA-Z0-9_-]"
        )));
    }
    Ok(())
}

#[allow(clippy::cast_precision_loss)]
fn wire_number_as_f64(value: WireNumber) -> f64 {
    match value {
        WireNumber::Int(n) => n as f64,
        WireNumber::Uint(n) => n as f64,
        WireNumber::Float(n) => n,
    }
}

fn validate_wire_range<E: SerializeError>(
    value: WireNumber,
    min: f64,
    max: f64,
    field: &str,
) -> Result<(), E> {
    let num = wire_number_as_f64(value);
    if !num.is_finite() || num < min || num > max {
        return Err(E::custom(format!(
            "OpenAI Chat Completions {field} must be finite and within [{min}, {max}]"
        )));
    }
    Ok(())
}

fn validate_standalone_parts<E: SerializeError>(
    parts: &[StandaloneTextContentPart],
    field: &str,
    breakpoints: &mut usize,
) -> Result<(), E> {
    if parts.is_empty() {
        return Err(E::custom(format!(
            "OpenAI Chat Completions {field} must contain at least one item"
        )));
    }
    for part in parts {
        if part.prompt_cache_breakpoint.is_some() {
            *breakpoints += 1;
        }
    }
    Ok(())
}

fn validate_text_or_parts<E: SerializeError>(
    content: &TextOrParts,
    field: &str,
    breakpoints: &mut usize,
) -> Result<(), E> {
    if let TextOrParts::Parts(parts) = content {
        validate_standalone_parts(parts, field, breakpoints)?;
    }
    Ok(())
}

fn validate_file_input<E: SerializeError>(file: &FileInput) -> Result<(), E> {
    let has_id = file.file_id.as_deref().is_some_and(|s| !s.is_empty());
    let has_data = file.file_data.as_deref().is_some_and(|s| !s.is_empty());
    if !has_id && !has_data {
        return Err(E::custom(
            "OpenAI Chat Completions file content part requires non-empty file_id or file_data",
        ));
    }
    Ok(())
}

fn validate_user_content<E: SerializeError>(
    content: &UserMessageContent,
    breakpoints: &mut usize,
) -> Result<(), E> {
    if let UserMessageContent::Parts(parts) = content {
        if parts.is_empty() {
            return Err(E::custom(
                "OpenAI Chat Completions user message content array must contain at least one item",
            ));
        }
        for part in parts {
            let has_bp = match part {
                UserContentPart::Text {
                    prompt_cache_breakpoint,
                    ..
                } => prompt_cache_breakpoint.is_some(),
                UserContentPart::ImageUrl {
                    image_url,
                    prompt_cache_breakpoint,
                } => {
                    require_non_empty(&image_url.url, "image_url.url")?;
                    prompt_cache_breakpoint.is_some()
                }
                UserContentPart::InputAudio {
                    input_audio,
                    prompt_cache_breakpoint,
                } => {
                    require_non_empty(&input_audio.data, "input_audio.data")?;
                    prompt_cache_breakpoint.is_some()
                }
                UserContentPart::File {
                    file,
                    prompt_cache_breakpoint,
                } => {
                    validate_file_input(file)?;
                    prompt_cache_breakpoint.is_some()
                }
            };
            if has_bp {
                *breakpoints += 1;
            }
        }
    }
    Ok(())
}

fn validate_assistant_content<E: SerializeError>(
    content: &AssistantMessageContent,
    breakpoints: &mut usize,
) -> Result<(), E> {
    if let AssistantMessageContent::Parts(parts) = content {
        if parts.is_empty() {
            return Err(E::custom(
                "OpenAI Chat Completions assistant message content array must contain at least one item",
            ));
        }
        let mut refusal_count = 0usize;
        let mut text_count = 0usize;
        for part in parts {
            match part {
                AssistantContentPart::Text {
                    prompt_cache_breakpoint,
                    ..
                } => {
                    text_count += 1;
                    if prompt_cache_breakpoint.is_some() {
                        *breakpoints += 1;
                    }
                }
                AssistantContentPart::Refusal { .. } => {
                    refusal_count += 1;
                }
            }
        }
        if refusal_count > 1 || (refusal_count == 1 && text_count > 0) {
            return Err(E::custom(
                "OpenAI Chat Completions assistant content array must contain either text parts or a single refusal part",
            ));
        }
    }
    Ok(())
}

fn validate_messages<E: SerializeError>(
    messages: &[ChatCompletionMessageParam],
    breakpoints: &mut usize,
) -> Result<(), E> {
    if messages.len() < MIN_MESSAGES {
        return Err(E::custom(
            "OpenAI Chat Completions requires at least one message",
        ));
    }
    for message in messages {
        match message {
            ChatCompletionMessageParam::Developer { content, .. } => {
                validate_text_or_parts(content, "developer message content", breakpoints)?;
            }
            ChatCompletionMessageParam::System { content, .. } => {
                validate_text_or_parts(content, "system message content", breakpoints)?;
            }
            ChatCompletionMessageParam::User { content, .. } => {
                validate_user_content(content, breakpoints)?;
            }
            ChatCompletionMessageParam::Assistant {
                audio,
                content,
                function_call,
                refusal,
                tool_calls,
                ..
            } => {
                if audio.is_none()
                    && content.is_none()
                    && function_call.is_none()
                    && refusal.is_none()
                    && tool_calls.is_none()
                {
                    return Err(E::custom(
                        "OpenAI Chat Completions assistant message requires content, tool_calls, function_call, refusal, or audio",
                    ));
                }
                if let Some(a) = audio.as_ref() {
                    require_non_empty(&a.id, "assistant.audio.id")?;
                }
                if let Some(c) = content.as_ref() {
                    validate_assistant_content(c, breakpoints)?;
                }
                if let Some(fc) = function_call.as_ref() {
                    require_non_empty(&fc.name, "assistant.function_call.name")?;
                }
                if let Some(calls) = tool_calls.as_ref() {
                    for call in calls {
                        match call {
                            RequestToolCall::Function { id, function } => {
                                require_non_empty(id, "assistant.tool_calls[].id")?;
                                require_non_empty(
                                    &function.name,
                                    "assistant.tool_calls[].function.name",
                                )?;
                            }
                            RequestToolCall::Custom { id, custom } => {
                                require_non_empty(id, "assistant.tool_calls[].id")?;
                                require_non_empty(
                                    &custom.name,
                                    "assistant.tool_calls[].custom.name",
                                )?;
                            }
                        }
                    }
                }
            }
            ChatCompletionMessageParam::Tool {
                content,
                tool_call_id,
            } => {
                require_non_empty(tool_call_id, "tool.tool_call_id")?;
                validate_text_or_parts(content, "tool message content", breakpoints)?;
            }
            ChatCompletionMessageParam::Function { name, .. } => {
                require_non_empty(name, "function.name")?;
            }
        }
    }
    Ok(())
}

fn validate_audio<E: SerializeError>(
    audio: Option<&ChatCompletionAudioParam>,
    modalities: Option<&[ChatModality]>,
) -> Result<(), E> {
    if modalities.is_some_and(|m| m.contains(&ChatModality::Audio)) && audio.is_none() {
        return Err(E::custom(
            "OpenAI Chat Completions requires audio parameters when modalities includes \"audio\"",
        ));
    }
    if let Some(cfg) = audio {
        match &cfg.voice {
            AudioVoice::Named(voice) => require_non_empty(voice.as_str(), "audio.voice")?,
            AudioVoice::Custom(custom) => require_non_empty(&custom.id, "audio.voice.id")?,
        }
    }
    Ok(())
}

fn validate_schema_map<E: SerializeError>(
    schema: &BTreeMap<String, Value>,
    strict: bool,
) -> Result<(), E> {
    let val = serde_json::to_value(schema)
        .map_err(|err| E::custom(format!("invalid JSON schema object: {err}")))?;
    if strict {
        validate_value_strict_schema(&val, SchemaDialect::OpenAiStrict)
    } else {
        validate_root_object_schema(&val)
    }
}

fn validate_tools<E: SerializeError>(tools: &[ChatCompletionTool]) -> Result<(), E> {
    for tool in tools {
        match tool {
            ChatCompletionTool::Function { function } => {
                require_valid_tool_name(&function.name, "tools[].function.name")?;
                if function.strict == Some(true) {
                    let Some(params) = function.parameters.as_ref() else {
                        return Err(E::custom(
                            "OpenAI Chat Completions strict function tool requires parameters schema",
                        ));
                    };
                    validate_schema_map(params, true)?;
                }
            }
            ChatCompletionTool::Custom { custom } => {
                require_non_empty(&custom.name, "tools[].custom.name")?;
                if let Some(CustomToolFormat::Grammar { grammar }) = custom.format.as_ref() {
                    require_non_empty(
                        &grammar.definition,
                        "tools[].custom.format.grammar.definition",
                    )?;
                }
            }
        }
    }
    Ok(())
}

fn validate_tool_choice<E: SerializeError>(
    choice: &ChatCompletionToolChoice,
    has_tools: bool,
) -> Result<(), E> {
    let forced = match choice {
        ChatCompletionToolChoice::Mode(ToolChoiceMode::None | ToolChoiceMode::Auto) => false,
        ChatCompletionToolChoice::Mode(ToolChoiceMode::Required) => true,
        ChatCompletionToolChoice::Named(ChatCompletionToolChoiceObject::Function { function }) => {
            require_non_empty(&function.name, "tool_choice.function.name")?;
            true
        }
        ChatCompletionToolChoice::Named(ChatCompletionToolChoiceObject::Custom { custom }) => {
            require_non_empty(&custom.name, "tool_choice.custom.name")?;
            true
        }
        ChatCompletionToolChoice::Named(ChatCompletionToolChoiceObject::AllowedTools {
            allowed_tools,
        }) => {
            if allowed_tools.tools.is_empty() {
                return Err(E::custom(
                    "OpenAI Chat Completions tool_choice.allowed_tools.tools must not be empty",
                ));
            }
            for entry in &allowed_tools.tools {
                match entry {
                    AllowedToolRef::Function { function } => {
                        require_non_empty(&function.name, "allowed_tools.tools[].function.name")?;
                    }
                    AllowedToolRef::Custom { custom } => {
                        require_non_empty(&custom.name, "allowed_tools.tools[].custom.name")?;
                    }
                }
            }
            matches!(allowed_tools.mode, AllowedToolsMode::Required)
        }
    };
    if forced && !has_tools {
        return Err(E::custom(
            "OpenAI Chat Completions forced tool_choice requires at least one tool",
        ));
    }
    Ok(())
}

fn validate_legacy_functions<E: SerializeError>(
    functions: Option<&[LegacyFunctionDefinition]>,
    function_call: Option<&LegacyFunctionCallOption>,
) -> Result<(), E> {
    if let Some(list) = functions {
        if list.is_empty() || list.len() > MAX_FUNCTIONS {
            return Err(E::custom(format!(
                "OpenAI Chat Completions functions length must be within 1..={MAX_FUNCTIONS}"
            )));
        }
        for func in list {
            require_valid_tool_name(&func.name, "functions[].name")?;
        }
    }
    if let Some(LegacyFunctionCallOption::Function(target)) = function_call {
        require_non_empty(&target.name, "function_call.name")?;
        if functions.is_none_or(<[LegacyFunctionDefinition]>::is_empty) {
            return Err(E::custom(
                "OpenAI Chat Completions forced function_call requires functions",
            ));
        }
    }
    Ok(())
}

fn validate_metadata<E: SerializeError>(metadata: &BTreeMap<String, String>) -> Result<(), E> {
    if metadata.len() > MAX_METADATA_ENTRIES {
        return Err(E::custom(format!(
            "OpenAI Chat Completions metadata supports at most {MAX_METADATA_ENTRIES} entries"
        )));
    }
    for (k, v) in metadata {
        if k.chars().count() > MAX_METADATA_KEY_LEN {
            return Err(E::custom(format!(
                "OpenAI Chat Completions metadata key exceeds {MAX_METADATA_KEY_LEN} characters"
            )));
        }
        if v.chars().count() > MAX_METADATA_VALUE_LEN {
            return Err(E::custom(format!(
                "OpenAI Chat Completions metadata value exceeds {MAX_METADATA_VALUE_LEN} characters"
            )));
        }
    }
    Ok(())
}

fn validate_stop<E: SerializeError>(stop: &StopParam) -> Result<(), E> {
    match stop {
        StopParam::Single(s) => require_non_empty(s, "stop"),
        StopParam::Multiple(list) => {
            if list.is_empty() || list.len() > MAX_STOP_SEQUENCES {
                return Err(E::custom(format!(
                    "OpenAI Chat Completions stop array must contain 1..={MAX_STOP_SEQUENCES} sequences"
                )));
            }
            for item in list {
                require_non_empty(item, "stop[]")?;
            }
            Ok(())
        }
    }
}

fn validate_response_format<E: SerializeError>(format: &ChatResponseFormat) -> Result<(), E> {
    if let ChatResponseFormat::JsonSchema { json_schema } = format {
        let _ = SchemaName::try_new(&json_schema.name).map_err(|err| {
            E::custom(format!(
                "OpenAI Chat Completions response_format.json_schema.name invalid: {err}"
            ))
        })?;
        let strict = json_schema.strict == Some(true);
        if let Some(schema) = json_schema.schema.as_ref() {
            validate_schema_map(schema, strict)?;
        } else if strict {
            return Err(E::custom(
                "OpenAI Chat Completions strict response_format.json_schema requires schema",
            ));
        }
    }
    Ok(())
}

fn validate_stream_and_logprobs<E: SerializeError>(
    stream_options: Option<ChatCompletionStreamOptions>,
    effective_stream: bool,
    top_logprobs: Option<u8>,
    effective_logprobs: bool,
) -> Result<(), E> {
    if stream_options.is_some() && !effective_stream {
        return Err(E::custom(
            "OpenAI Chat Completions stream_options is only allowed when stream is true",
        ));
    }
    if let Some(top) = top_logprobs {
        if top > MAX_TOP_LOGPROBS {
            return Err(E::custom(format!(
                "OpenAI Chat Completions top_logprobs must be within 0..={MAX_TOP_LOGPROBS}"
            )));
        }
        if !effective_logprobs {
            return Err(E::custom(
                "OpenAI Chat Completions top_logprobs requires logprobs: true",
            ));
        }
    }
    Ok(())
}

pub(super) struct CommonParams<'a> {
    pub(super) audio: Option<&'a ChatCompletionAudioParam>,
    pub(super) frequency_penalty: Option<WireNumber>,
    pub(super) function_call: Option<&'a LegacyFunctionCallOption>,
    pub(super) functions: Option<&'a [LegacyFunctionDefinition]>,
    pub(super) logit_bias: Option<&'a BTreeMap<String, WireNumber>>,
    pub(super) max_completion_tokens: Option<u64>,
    pub(super) max_tokens: Option<u64>,
    pub(super) metadata: Option<&'a BTreeMap<String, String>>,
    pub(super) modalities: Option<&'a [ChatModality]>,
    pub(super) moderation_model: Option<&'a str>,
    pub(super) n: Option<u16>,
    pub(super) prediction_content: Option<&'a TextOrParts>,
    pub(super) presence_penalty: Option<WireNumber>,
    pub(super) response_format: Option<&'a ChatResponseFormat>,
    pub(super) safety_identifier: Option<&'a str>,
    pub(super) stop: Option<&'a StopParam>,
    pub(super) stream_options: Option<ChatCompletionStreamOptions>,
    pub(super) effective_stream: bool,
    pub(super) temperature: Option<WireNumber>,
    pub(super) tool_choice: Option<&'a ChatCompletionToolChoice>,
    pub(super) tools: Option<&'a [ChatCompletionTool]>,
    pub(super) effective_has_tools: bool,
    pub(super) top_logprobs: Option<u8>,
    pub(super) effective_logprobs: bool,
    pub(super) top_p: Option<WireNumber>,
}

fn validate_common_params<E: SerializeError>(
    params: &CommonParams<'_>,
    breakpoints: &mut usize,
) -> Result<(), E> {
    validate_audio(params.audio, params.modalities)?;
    if let Some(fp) = params.frequency_penalty {
        validate_wire_range(fp, MIN_PENALTY, MAX_PENALTY, "frequency_penalty")?;
    }
    if let Some(pp) = params.presence_penalty {
        validate_wire_range(pp, MIN_PENALTY, MAX_PENALTY, "presence_penalty")?;
    }
    if let Some(temp) = params.temperature {
        validate_wire_range(temp, MIN_TEMPERATURE, MAX_TEMPERATURE, "temperature")?;
    }
    if let Some(tp) = params.top_p {
        validate_wire_range(tp, MIN_TOP_P, MAX_TOP_P, "top_p")?;
    }
    if let Some(bias) = params.logit_bias {
        for value in bias.values() {
            validate_wire_range(*value, MIN_LOGIT_BIAS, MAX_LOGIT_BIAS, "logit_bias entry")?;
        }
    }
    if params.max_completion_tokens == Some(0) {
        return Err(E::custom(
            "OpenAI Chat Completions max_completion_tokens must be >= 1",
        ));
    }
    if params.max_tokens == Some(0) {
        return Err(E::custom("OpenAI Chat Completions max_tokens must be >= 1"));
    }
    if let Some(meta) = params.metadata {
        validate_metadata(meta)?;
    }
    if let Some(model) = params.moderation_model {
        require_non_empty(model, "moderation.model")?;
    }
    if let Some(n) = params.n
        && !(MIN_CHOICES_N..=MAX_CHOICES_N).contains(&n)
    {
        return Err(E::custom(format!(
            "OpenAI Chat Completions n must be within {MIN_CHOICES_N}..={MAX_CHOICES_N}"
        )));
    }
    if let Some(pred) = params.prediction_content {
        validate_text_or_parts(pred, "prediction.content", breakpoints)?;
    }
    if *breakpoints > MAX_PROMPT_CACHE_BREAKPOINTS_MATCHED {
        return Err(E::custom(format!(
            "OpenAI Chat Completions supports at most {MAX_PROMPT_CACHE_BREAKPOINTS_MATCHED} prompt_cache_breakpoint entries"
        )));
    }
    if let Some(sid) = params.safety_identifier
        && sid.chars().count() > MAX_SAFETY_IDENTIFIER_LEN
    {
        return Err(E::custom(format!(
            "OpenAI Chat Completions safety_identifier exceeds {MAX_SAFETY_IDENTIFIER_LEN} characters"
        )));
    }
    if let Some(stop) = params.stop {
        validate_stop(stop)?;
    }
    if let Some(fmt) = params.response_format {
        validate_response_format(fmt)?;
    }
    validate_legacy_functions(params.functions, params.function_call)?;
    if let Some(tools) = params.tools {
        validate_tools(tools)?;
    }
    if let Some(choice) = params.tool_choice {
        validate_tool_choice(choice, params.effective_has_tools)?;
    }
    validate_stream_and_logprobs(
        params.stream_options,
        params.effective_stream,
        params.top_logprobs,
        params.effective_logprobs,
    )
}

pub(super) fn validate_create_request<E: SerializeError>(
    req: &CreateChatCompletionRequest,
) -> Result<(), E> {
    require_non_empty(&req.model, "model")?;
    let mut breakpoints = 0usize;
    validate_messages(&req.messages, &mut breakpoints)?;
    let has_tools = req.tools.as_ref().is_some_and(|t| !t.is_empty());
    validate_common_params(
        &CommonParams {
            audio: req.audio.as_ref(),
            frequency_penalty: req.frequency_penalty,
            function_call: req.function_call.as_ref(),
            functions: req.functions.as_deref(),
            logit_bias: req.logit_bias.as_ref(),
            max_completion_tokens: req.max_completion_tokens,
            max_tokens: req.max_tokens,
            metadata: req.metadata.as_ref(),
            modalities: req.modalities.as_deref(),
            moderation_model: req.moderation.as_ref().map(|m| m.model.as_str()),
            n: req.n,
            prediction_content: req.prediction.as_ref().map(|p| &p.content),
            presence_penalty: req.presence_penalty,
            response_format: req.response_format.as_ref(),
            safety_identifier: req.safety_identifier.as_deref(),
            stop: req.stop.as_ref(),
            stream_options: req.stream_options,
            effective_stream: req.stream == Some(true),
            temperature: req.temperature,
            tool_choice: req.tool_choice.as_ref(),
            tools: req.tools.as_deref(),
            effective_has_tools: has_tools,
            top_logprobs: req.top_logprobs,
            effective_logprobs: req.logprobs == Some(true),
            top_p: req.top_p,
        },
        &mut breakpoints,
    )
}

pub(super) fn validate_request_options<E: SerializeError>(
    opts: &ChatCompletionRequestOptions,
    effective_stream: bool,
    effective_has_tools: bool,
) -> Result<(), E> {
    let mut breakpoints = 0usize;
    if let Some(messages) = opts.messages.as_deref() {
        validate_messages(messages, &mut breakpoints)?;
    }
    validate_common_params(
        &CommonParams {
            audio: opts.audio.as_ref(),
            frequency_penalty: opts.frequency_penalty,
            function_call: opts.function_call.as_ref(),
            functions: opts.functions.as_deref(),
            logit_bias: opts.logit_bias.as_ref(),
            max_completion_tokens: None,
            max_tokens: opts.max_tokens,
            metadata: opts.metadata.as_ref(),
            modalities: opts.modalities.as_deref(),
            moderation_model: opts.moderation.as_ref().map(|m| m.model.as_str()),
            n: opts.n,
            prediction_content: opts.prediction.as_ref().map(|p| &p.content),
            presence_penalty: opts.presence_penalty,
            response_format: opts.response_format.as_ref(),
            safety_identifier: opts.safety_identifier.as_deref(),
            stop: opts.stop.as_ref(),
            stream_options: opts.stream_options,
            effective_stream,
            temperature: opts.temperature,
            tool_choice: opts.tool_choice.as_ref(),
            tools: opts.tools.as_deref(),
            effective_has_tools,
            top_logprobs: opts.top_logprobs,
            effective_logprobs: opts.logprobs == Some(true),
            top_p: opts.top_p,
        },
        &mut breakpoints,
    )
}
