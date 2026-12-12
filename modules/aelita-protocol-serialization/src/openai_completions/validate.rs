//! `OpenAI` Chat Completions (`/v1/chat/completions`) 请求边界校验。

use std::collections::BTreeMap;

use aelita_json::{SchemaDialect, validate_map_strict_schema};
use aelita_protocol::openai::completions::input::{
    AssistantContentPart, AssistantMessageContent, ChatCompletionMessageParam, FileInput,
    RequestToolCall, StandaloneTextContentPart, TextOrParts, UserContentPart, UserMessageContent,
};
use aelita_protocol::openai::completions::request::{
    AudioOutputFormat, AudioVoice, ChatCompletionAudioParam, ChatCompletionRequestOptions,
    ChatModality, CreateChatCompletionRequest, MAX_CHOICES_N, MAX_FUNCTIONS, MAX_LOGIT_BIAS,
    MAX_METADATA_ENTRIES, MAX_METADATA_KEY_LEN, MAX_METADATA_VALUE_LEN, MAX_PENALTY,
    MAX_SAFETY_IDENTIFIER_LEN, MAX_STOP_SEQUENCES, MAX_TEMPERATURE, MAX_TOOL_NAME_LEN,
    MAX_TOP_LOGPROBS, MAX_TOP_P, MIN_CHOICES_N, MIN_LOGIT_BIAS, MIN_MESSAGES, MIN_PENALTY,
    MIN_TEMPERATURE, MIN_TOP_P, StopParam,
};
use aelita_protocol::openai::completions::tools::{
    AllowedToolRef, ChatCompletionTool, ChatCompletionToolChoice, ChatCompletionToolChoiceObject,
    ChatResponseFormat, CustomToolFormat, LegacyFunctionCallOption, LegacyFunctionDefinition,
    ToolChoiceMode,
};
use aelita_protocol::openai::utils::WireNumber;
use serde::ser::Error as SerializeError;

use super::OpenAIToolSeqView;
use crate::config::SchemaName;
use crate::openai_common::validate_prompt_cache_key;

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

struct WireRange {
    min_int: i64,
    max_int: i64,
    min_float: f64,
    max_float: f64,
}

fn validate_wire_range<E: SerializeError>(
    value: WireNumber,
    range: WireRange,
    field: &str,
) -> Result<(), E> {
    let in_bounds = match value {
        WireNumber::Int(n) => (range.min_int..=range.max_int).contains(&n),
        WireNumber::Uint(n) => {
            let below_max = u64::try_from(range.max_int).is_ok_and(|hi| n <= hi);
            let above_min = match u64::try_from(range.min_int) {
                Ok(lo) => n >= lo,
                Err(_) => true,
            };
            below_max && above_min
        }
        WireNumber::Float(n) => n.is_finite() && (range.min_float..=range.max_float).contains(&n),
    };
    if !in_bounds {
        return Err(E::custom(format!(
            "OpenAI Chat Completions {field} must be finite and within [{}, {}]",
            range.min_float, range.max_float
        )));
    }
    Ok(())
}

fn validate_standalone_parts<E: SerializeError>(
    parts: &[StandaloneTextContentPart],
    field: &str,
) -> Result<(), E> {
    if parts.is_empty() {
        return Err(E::custom(format!(
            "OpenAI Chat Completions {field} must contain at least one item"
        )));
    }
    Ok(())
}

fn validate_text_or_parts<E: SerializeError>(content: &TextOrParts, field: &str) -> Result<(), E> {
    match content {
        TextOrParts::Text(_) => Ok(()),
        TextOrParts::Parts(parts) => validate_standalone_parts(parts, field),
    }
}

fn validate_file_input<E: SerializeError>(file: &FileInput) -> Result<(), E> {
    if file.file_id.as_deref() == Some("") {
        return Err(E::custom(
            "OpenAI Chat Completions file.file_id must not be empty when specified",
        ));
    }
    if file.file_data.as_deref() == Some("") {
        return Err(E::custom(
            "OpenAI Chat Completions file.file_data must not be empty when specified",
        ));
    }
    if file.file_id.is_none() && file.file_data.is_none() {
        return Err(E::custom(
            "OpenAI Chat Completions file content part requires non-empty file_id or file_data",
        ));
    }
    Ok(())
}

fn validate_user_content<E: SerializeError>(content: &UserMessageContent) -> Result<(), E> {
    let parts = match content {
        UserMessageContent::Text(_) => return Ok(()),
        UserMessageContent::Parts(parts) => parts,
    };
    if parts.is_empty() {
        return Err(E::custom(
            "OpenAI Chat Completions user message content array must contain at least one item",
        ));
    }
    for part in parts {
        match part {
            UserContentPart::Text(_) => {
                // 文本内容由协议类型直接表达。
            }
            UserContentPart::ImageUrl(p) => require_non_empty(&p.image_url.url, "image_url.url")?,
            UserContentPart::InputAudio(p) => {
                require_non_empty(&p.input_audio.data, "input_audio.data")?
            }
            UserContentPart::File(p) => validate_file_input(&p.file)?,
        }
    }
    Ok(())
}

fn validate_assistant_content<E: SerializeError>(
    content: &AssistantMessageContent,
) -> Result<(), E> {
    let parts = match content {
        AssistantMessageContent::Text(_) => return Ok(()),
        AssistantMessageContent::Parts(parts) => parts,
    };
    if parts.is_empty() {
        return Err(E::custom(
            "OpenAI Chat Completions assistant message content array must contain at least one item",
        ));
    }
    let mut refusal_count = 0usize;
    let mut text_count = 0usize;
    for part in parts {
        match part {
            AssistantContentPart::Text(_) => text_count += 1,
            AssistantContentPart::Refusal(_) => refusal_count += 1,
        }
    }
    if refusal_count > 1 || (refusal_count == 1 && text_count > 0) {
        return Err(E::custom(
            "OpenAI Chat Completions assistant content array must contain either text parts or a single refusal part",
        ));
    }
    Ok(())
}

// Chat 每轮只允许紧随调用的工具回执。并行回执可以换序，不能缺失、重复或冒用其他轮次的 ID。
// 按轮借用原有序列核对，常见的单调用路径不分配集合。
pub(super) fn validate_tool_exchange<'a, E: SerializeError>(
    calls: impl Iterator<Item = &'a str> + Clone,
    results: impl Iterator<Item = &'a str> + Clone,
) -> Result<usize, E> {
    let mut count = 0;
    for id in calls.clone() {
        if id.is_empty() || calls.clone().take(count).any(|prior| prior == id) {
            return Err(E::custom(
                "Chat assistant tool call IDs must be non-empty and unique",
            ));
        }
        if results.clone().filter(|result| *result == id).count() != 1 {
            return Err(E::custom(
                "Chat requires exactly one adjacent tool reply per tool_call_id",
            ));
        }
        count += 1;
    }
    if results.count() != count {
        return Err(E::custom("Chat tool reply has no matching assistant call"));
    }
    Ok(count)
}

fn validate_messages<E: SerializeError>(messages: &[ChatCompletionMessageParam]) -> Result<(), E> {
    if messages.len() < MIN_MESSAGES {
        return Err(E::custom(
            "OpenAI Chat Completions requires at least one message",
        ));
    }
    // 依据 `completion.md`，服务端自动仅考察最近 80 个 `prompt_cache_breakpoint` 并忽略更早断点，不因超过 80 个而报错。
    let mut replies_left = 0;
    for (index, message) in messages.iter().enumerate() {
        match message {
            ChatCompletionMessageParam::Developer(msg) => {
                validate_text_or_parts(&msg.content, "developer message content")?;
            }
            ChatCompletionMessageParam::System(msg) => {
                validate_text_or_parts(&msg.content, "system message content")?;
            }
            ChatCompletionMessageParam::User(msg) => validate_user_content(&msg.content)?,
            ChatCompletionMessageParam::Assistant(msg) => {
                if msg.audio.is_none()
                    && msg.content.is_none()
                    && msg.function_call.is_none()
                    && msg.refusal.is_none()
                    && msg.tool_calls.as_ref().is_none_or(Vec::is_empty)
                {
                    return Err(E::custom(
                        "OpenAI Chat Completions assistant message requires content, tool_calls, function_call, refusal, or audio",
                    ));
                }
                match msg.audio.as_ref() {
                    Some(a) => require_non_empty(&a.id, "assistant.audio.id")?,
                    None => {
                        // 未携带历史音频引用。
                    }
                }
                match msg.content.as_ref() {
                    Some(c) => validate_assistant_content(c)?,
                    None => {
                        // 未携带 content 字段。
                    }
                }
                match msg.function_call.as_ref() {
                    Some(fc) => require_non_empty(&fc.name, "assistant.function_call.name")?,
                    None => {
                        // 未携带旧版 function_call。
                    }
                }
                match msg.tool_calls.as_ref() {
                    Some(calls) => {
                        let ids = calls.iter().map(|call| match call {
                            RequestToolCall::Function(call) => call.id.as_str(),
                            RequestToolCall::Custom(call) => call.id.as_str(),
                        });
                        let replies = messages[index + 1..].iter().map_while(|next| match next {
                            ChatCompletionMessageParam::Tool(tool) => {
                                Some(tool.tool_call_id.as_str())
                            }
                            ChatCompletionMessageParam::Developer(_)
                            | ChatCompletionMessageParam::System(_)
                            | ChatCompletionMessageParam::User(_)
                            | ChatCompletionMessageParam::Assistant(_)
                            | ChatCompletionMessageParam::Function(_) => None,
                        });
                        replies_left = validate_tool_exchange::<E>(ids, replies)?;
                        for call in calls {
                            match call {
                                RequestToolCall::Function(fc) => {
                                    require_non_empty(
                                        &fc.function.name,
                                        "assistant.tool_calls[].function.name",
                                    )?;
                                }
                                RequestToolCall::Custom(cc) => {
                                    require_non_empty(
                                        &cc.custom.name,
                                        "assistant.tool_calls[].custom.name",
                                    )?;
                                }
                            }
                        }
                    }
                    None => {
                        // 未携带 tool_calls。
                    }
                }
            }
            ChatCompletionMessageParam::Tool(msg) => {
                replies_left = replies_left
                    .checked_sub(1)
                    .ok_or_else(|| E::custom("Chat tool reply has no preceding assistant call"))?;
                validate_text_or_parts(&msg.content, "tool message content")?;
            }
            ChatCompletionMessageParam::Function(msg) => {
                require_non_empty(&msg.name, "function.name")?;
            }
        }
    }
    Ok(())
}

fn validate_audio<E: SerializeError>(
    audio: Option<&ChatCompletionAudioParam>,
    modalities: Option<&[ChatModality]>,
    effective_stream: bool,
) -> Result<(), E> {
    let wants_audio = modalities.is_some_and(|m| m.contains(&ChatModality::Audio));
    if wants_audio && audio.is_none() {
        return Err(E::custom(
            "OpenAI Chat Completions requires audio parameters when modalities includes \"audio\"",
        ));
    }
    match audio {
        Some(cfg) => {
            if effective_stream && wants_audio && cfg.format != AudioOutputFormat::Pcm16 {
                return Err(E::custom(
                    "OpenAI Chat Completions streaming audio output requires audio.format \"pcm16\"",
                ));
            }
            match &cfg.voice {
                AudioVoice::Named(voice) => require_non_empty(voice.as_str(), "audio.voice"),
                AudioVoice::Custom(custom) => require_non_empty(&custom.id, "audio.voice.id"),
            }
        }
        None => Ok(()),
    }
}

fn validate_tools<E: SerializeError>(tools: &[ChatCompletionTool]) -> Result<(), E> {
    for tool in tools {
        match tool {
            ChatCompletionTool::Function(entry) => {
                let function = &entry.function;
                require_valid_tool_name(&function.name, "tools[].function.name")?;
                match function.parameters.as_ref() {
                    Some(params) if function.strict == Some(true) => {
                        validate_map_strict_schema(params, SchemaDialect::OpenAiStrict)
                            .map_err(E::custom)?;
                    }
                    Some(_) | None => {
                        // parameters 可省略，表示无参数函数。非严格模式只需对象类型。
                    }
                }
            }
            ChatCompletionTool::Custom(entry) => {
                let custom = &entry.custom;
                require_non_empty(&custom.name, "tools[].custom.name")?;
                match custom.format.as_ref() {
                    Some(CustomToolFormat::Grammar(fmt)) => {
                        require_non_empty(
                            &fmt.grammar.definition,
                            "tools[].custom.format.grammar.definition",
                        )?;
                    }
                    Some(CustomToolFormat::Text) | None => {
                        // 纯文本或省略格式的 custom 工具无需校验 grammar。
                    }
                }
            }
        }
    }
    Ok(())
}

fn validate_tool_choice<E: SerializeError>(
    choice: &ChatCompletionToolChoice,
    tools: &OpenAIToolSeqView<'_>,
) -> Result<(), E> {
    // 按工具类型核对名称，避免把同名的自定义工具当作函数使用。
    let available = match choice {
        ChatCompletionToolChoice::Mode(ToolChoiceMode::None | ToolChoiceMode::Auto) => true,
        ChatCompletionToolChoice::Mode(ToolChoiceMode::Required) => !tools.is_empty(),
        ChatCompletionToolChoice::Named(ChatCompletionToolChoiceObject::Function(entry)) => {
            tools.has_function(&entry.function.name)
        }
        ChatCompletionToolChoice::Named(ChatCompletionToolChoiceObject::Custom(entry)) => {
            tools.has_custom(&entry.custom.name)
        }
        ChatCompletionToolChoice::Named(ChatCompletionToolChoiceObject::AllowedTools(entry)) => {
            let allowed = &entry.allowed_tools.tools;
            if allowed.is_empty() {
                return Err(E::custom(
                    "Chat tool_choice.allowed_tools.tools must not be empty",
                ));
            }
            allowed.iter().all(|item| match item {
                AllowedToolRef::Function(entry) => tools.has_function(&entry.function.name),
                AllowedToolRef::Custom(entry) => tools.has_custom(&entry.custom.name),
            })
        }
    };
    if !available {
        return Err(E::custom(
            "Chat tool_choice requires a matching tool definition",
        ));
    }
    Ok(())
}

fn validate_legacy_functions<E: SerializeError>(
    functions: Option<&[LegacyFunctionDefinition]>,
    function_call: Option<&LegacyFunctionCallOption>,
) -> Result<(), E> {
    match functions {
        Some(list) => {
            if list.is_empty() || list.len() > MAX_FUNCTIONS {
                return Err(E::custom(format!(
                    "OpenAI Chat Completions functions length must be within 1..={MAX_FUNCTIONS}"
                )));
            }
            for func in list {
                require_valid_tool_name(&func.name, "functions[].name")?;
            }
        }
        None => {
            // 未传入旧版 functions 列表。
        }
    }
    match function_call {
        Some(LegacyFunctionCallOption::Function(target)) => {
            require_non_empty(&target.name, "function_call.name")?;
            if functions.is_none_or(|list| !list.iter().any(|func| func.name == target.name)) {
                return Err(E::custom(
                    "OpenAI Chat Completions forced function_call requires a matching function",
                ));
            }
            Ok(())
        }
        Some(LegacyFunctionCallOption::Mode(_)) | None => Ok(()),
    }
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
    match format {
        ChatResponseFormat::JsonSchema(wrapper) => {
            let json_schema = &wrapper.json_schema;
            let _ = SchemaName::try_new(&json_schema.name).map_err(|err| {
                E::custom(format!(
                    "OpenAI Chat Completions response_format.json_schema.name invalid: {err}"
                ))
            })?;
            if json_schema.strict == Some(true) {
                let Some(schema) = json_schema.schema.as_ref() else {
                    return Err(E::custom(
                        "OpenAI Chat Completions strict response_format.json_schema requires schema",
                    ));
                };
                validate_map_strict_schema(schema, SchemaDialect::OpenAiStrict)
                    .map_err(E::custom)?;
            }
            // 非 strict 模式下 `BTreeMap<String, Value>` 已保证为 JSON 对象，不强行要求根部 `"type": "object"`。
            Ok(())
        }
        ChatResponseFormat::Text | ChatResponseFormat::JsonObject => Ok(()),
    }
}

fn validate_logprobs<E: SerializeError>(
    top_logprobs: Option<u8>,
    effective_logprobs: bool,
) -> Result<(), E> {
    match top_logprobs {
        Some(top) => {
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
            Ok(())
        }
        None => Ok(()),
    }
}

const PENALTY_RANGE: WireRange = WireRange {
    min_int: -2,
    max_int: 2,
    min_float: MIN_PENALTY,
    max_float: MAX_PENALTY,
};
const TEMPERATURE_RANGE: WireRange = WireRange {
    min_int: 0,
    max_int: 2,
    min_float: MIN_TEMPERATURE,
    max_float: MAX_TEMPERATURE,
};
const TOP_P_RANGE: WireRange = WireRange {
    min_int: 0,
    max_int: 1,
    min_float: MIN_TOP_P,
    max_float: MAX_TOP_P,
};
const LOGIT_BIAS_RANGE: WireRange = WireRange {
    min_int: -100,
    max_int: 100,
    min_float: MIN_LOGIT_BIAS,
    max_float: MAX_LOGIT_BIAS,
};

struct CommonParams<'a> {
    audio: Option<&'a ChatCompletionAudioParam>,
    frequency_penalty: Option<WireNumber>,
    function_call: Option<&'a LegacyFunctionCallOption>,
    functions: Option<&'a [LegacyFunctionDefinition]>,
    logit_bias: Option<&'a BTreeMap<String, WireNumber>>,
    max_completion_tokens: Option<u64>,
    max_tokens: Option<u64>,
    metadata: Option<&'a BTreeMap<String, String>>,
    modalities: Option<&'a [ChatModality]>,
    moderation_model: Option<&'a str>,
    n: Option<u16>,
    prediction_content: Option<&'a TextOrParts>,
    presence_penalty: Option<WireNumber>,
    response_format: Option<&'a ChatResponseFormat>,
    safety_identifier: Option<&'a str>,
    stop: Option<&'a StopParam>,
    effective_stream: bool,
    temperature: Option<WireNumber>,
    tool_choice: Option<&'a ChatCompletionToolChoice>,
    tools: &'a OpenAIToolSeqView<'a>,
    top_logprobs: Option<u8>,
    effective_logprobs: bool,
    top_p: Option<WireNumber>,
}

fn validate_common_params<E: SerializeError>(params: &CommonParams<'_>) -> Result<(), E> {
    validate_audio(params.audio, params.modalities, params.effective_stream)?;
    match params.frequency_penalty {
        Some(fp) => validate_wire_range(fp, PENALTY_RANGE, "frequency_penalty")?,
        None => {
            // 未设置 frequency_penalty。
        }
    }
    match params.presence_penalty {
        Some(pp) => validate_wire_range(pp, PENALTY_RANGE, "presence_penalty")?,
        None => {
            // 未设置 presence_penalty。
        }
    }
    match params.temperature {
        Some(temp) => validate_wire_range(temp, TEMPERATURE_RANGE, "temperature")?,
        None => {
            // 未设置 temperature。
        }
    }
    match params.top_p {
        Some(tp) => validate_wire_range(tp, TOP_P_RANGE, "top_p")?,
        None => {
            // 未设置 top_p。
        }
    }
    match params.logit_bias {
        Some(bias) => {
            for value in bias.values() {
                validate_wire_range(*value, LOGIT_BIAS_RANGE, "logit_bias entry")?;
            }
        }
        None => {
            // 未设置 logit_bias。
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
    if params.max_completion_tokens.is_some() && params.max_tokens.is_some() {
        return Err(E::custom(
            "OpenAI Chat Completions cannot specify both max_completion_tokens and deprecated max_tokens",
        ));
    }
    match params.metadata {
        Some(meta) => validate_metadata(meta)?,
        None => {
            // 未设置 metadata。
        }
    }
    match params.moderation_model {
        Some(model) => require_non_empty(model, "moderation.model")?,
        None => {
            // 未设置 moderation。
        }
    }
    match params.n {
        Some(n) if !(MIN_CHOICES_N..=MAX_CHOICES_N).contains(&n) => {
            return Err(E::custom(format!(
                "OpenAI Chat Completions n must be within {MIN_CHOICES_N}..={MAX_CHOICES_N}"
            )));
        }
        Some(_) | None => {
            // 候选条数在合法范围内或未设置。
        }
    }
    match params.prediction_content {
        Some(pred) => validate_text_or_parts(pred, "prediction.content")?,
        None => {
            // 未设置 prediction。
        }
    }
    match params.safety_identifier {
        Some(sid) if sid.chars().count() > MAX_SAFETY_IDENTIFIER_LEN => {
            return Err(E::custom(format!(
                "OpenAI Chat Completions safety_identifier exceeds {MAX_SAFETY_IDENTIFIER_LEN} characters"
            )));
        }
        Some(_) | None => {
            // `safety_identifier` 长度合法或未设置。
        }
    }
    match params.stop {
        Some(stop) => validate_stop(stop)?,
        None => {
            // 未设置停止序列。
        }
    }
    match params.response_format {
        Some(fmt) => validate_response_format(fmt)?,
        None => {
            // 未设置 response_format。
        }
    }
    validate_legacy_functions(params.functions, params.function_call)?;
    validate_tools(params.tools.typed)?;
    match params.tool_choice {
        Some(choice) => validate_tool_choice(choice, params.tools)?,
        None => {
            // 未设置 tool_choice。
        }
    }
    validate_logprobs(params.top_logprobs, params.effective_logprobs)
}

pub(super) fn validate_create_request<E: SerializeError>(
    req: &CreateChatCompletionRequest,
) -> Result<(), E> {
    validate_prompt_cache_key(req.prompt_cache_key.as_deref())?;
    require_non_empty(&req.model, "model")?;
    validate_messages(&req.messages)?;
    validate_common_params(&CommonParams {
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
        effective_stream: req.stream == Some(true),
        temperature: req.temperature,
        tool_choice: req.tool_choice.as_ref(),
        tools: &OpenAIToolSeqView::new(None, req.tools.as_deref()),
        top_logprobs: req.top_logprobs,
        effective_logprobs: req.logprobs == Some(true),
        top_p: req.top_p,
    })
}

pub(super) fn validate_request_options<E: SerializeError>(
    opts: &ChatCompletionRequestOptions,
    effective_stream: bool,
    tools: &OpenAIToolSeqView<'_>,
) -> Result<(), E> {
    validate_prompt_cache_key(opts.prompt_cache_key.as_deref())?;
    match opts.messages.as_deref() {
        Some(messages) => validate_messages(messages)?,
        None => {
            // 未覆写消息列表。
        }
    }
    validate_common_params(&CommonParams {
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
        effective_stream,
        temperature: opts.temperature,
        tool_choice: opts.tool_choice.as_ref(),
        tools,
        top_logprobs: opts.top_logprobs,
        effective_logprobs: opts.logprobs == Some(true),
        top_p: opts.top_p,
    })
}
