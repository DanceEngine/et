//! 响应头元数据提取、强类型标识解析与工具参数 JSON 安全解析。

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use aelita_types::basic_types::ToolInput;
use aelita_types::id::{
    ModelFingerprint, ModelId, ProviderMessageId, Timestamp, ToolCallId, ToolName,
};
use aelita_types::protocol::Usage;
use aelita_types::truncate_bytes;
use reqwest::header::HeaderMap;
use serde::de::DeserializeOwned;
use serde_json::{Map, Value};

use crate::error::{
    InvalidToolArgumentsError, ResponseModelMetadata, TransportError, protocol_error,
};
use crate::event::ModelMetadata;

pub(crate) const JSON_RAW_PREVIEW_MAX: usize = 2_048;

pub(crate) fn now_timestamp() -> Timestamp {
    match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(dur) => Timestamp::from(i64::try_from(dur.as_millis()).unwrap_or(i64::MAX)),
        Err(err) => {
            tracing::debug!(%err, "system clock before UNIX_EPOCH; recording timestamp 0");
            Timestamp::from(0)
        }
    }
}

/// 从响应头键值对提取服务端上报的模型能力元数据（`x-grok-context-window` / `x-grok-max-completion-tokens` / `x-models-etag`）。
#[must_use]
pub fn extract_model_metadata(headers: &[(String, String)]) -> Option<ResponseModelMetadata> {
    extract_response_model_metadata(headers)
}

pub(crate) fn extract_response_model_metadata(
    headers: &[(String, String)],
) -> Option<ResponseModelMetadata> {
    let mut context_window: Option<u64> = None;
    let mut max_completion_tokens: Option<u32> = None;
    let mut models_etag: Option<String> = None;

    for (name, value) in headers {
        let raw = value.trim();
        if raw.is_empty() {
            continue;
        }
        if name.eq_ignore_ascii_case("x-grok-context-window") {
            match raw.parse::<u64>() {
                Ok(v) if v > 0 => context_window = Some(v),
                Ok(_) => {
                    tracing::debug!(header = %name, raw, "ignoring non-positive context window header");
                }
                Err(err) => {
                    tracing::debug!(header = %name, %err, "ignoring invalid context window header");
                }
            }
        } else if name.eq_ignore_ascii_case("x-grok-max-completion-tokens") {
            match raw.parse::<u32>() {
                Ok(v) if v > 0 => max_completion_tokens = Some(v),
                Ok(_) => {
                    tracing::debug!(header = %name, raw, "ignoring non-positive max completion tokens header");
                }
                Err(err) => {
                    tracing::debug!(header = %name, %err, "ignoring invalid max completion tokens header");
                }
            }
        } else if name.eq_ignore_ascii_case("x-models-etag") {
            models_etag = Some(raw.to_owned());
        }
    }

    let meta = ResponseModelMetadata {
        context_window,
        max_completion_tokens,
        models_etag,
    };
    if meta.is_empty() { None } else { Some(meta) }
}

pub(crate) fn extract_header_metadata(headers: &HeaderMap) -> Option<ModelMetadata> {
    let mut context_window: Option<u64> = None;
    let mut max_completion_tokens: Option<u32> = None;
    let mut models_etag: Option<String> = None;

    for (name, value) in headers {
        let raw = match value.to_str() {
            Ok(text) => text.trim(),
            Err(err) => {
                tracing::trace!(header = %name, %err, "ignoring non-ASCII metadata response header");
                continue;
            }
        };
        if raw.is_empty() {
            continue;
        }
        let key = name.as_str();
        if key.eq_ignore_ascii_case("x-grok-context-window") {
            match raw.parse::<u64>() {
                Ok(v) if v > 0 => context_window = Some(v),
                Ok(_) => {
                    tracing::debug!(
                        header = key,
                        raw,
                        "ignoring non-positive context window header"
                    );
                }
                Err(err) => {
                    tracing::debug!(header = key, %err, "ignoring invalid context window header");
                }
            }
        } else if key.eq_ignore_ascii_case("x-grok-max-completion-tokens") {
            match raw.parse::<u32>() {
                Ok(v) if v > 0 => max_completion_tokens = Some(v),
                Ok(_) => {
                    tracing::debug!(
                        header = key,
                        raw,
                        "ignoring non-positive max completion tokens header"
                    );
                }
                Err(err) => {
                    tracing::debug!(header = key, %err, "ignoring invalid max completion tokens header");
                }
            }
        } else if key.eq_ignore_ascii_case("x-models-etag") {
            models_etag = Some(raw.to_owned());
        }
    }

    let meta = ModelMetadata {
        model_id: None,
        model_fingerprint: None,
        context_window,
        max_completion_tokens,
        models_etag,
    };
    if meta.is_empty() { None } else { Some(meta) }
}

pub(crate) fn parse_provider_message_id(raw: &str) -> Option<ProviderMessageId> {
    if raw.trim().is_empty() {
        return None;
    }
    match ProviderMessageId::try_new(raw.to_owned()) {
        Ok(id) => Some(id),
        Err(err) => {
            tracing::debug!(%err, "ignoring invalid provider message id");
            None
        }
    }
}

pub(crate) fn parse_model_id_opt(raw: &str) -> Option<ModelId> {
    if raw.trim().is_empty() {
        return None;
    }
    match ModelId::try_new(Arc::<str>::from(raw)) {
        Ok(id) => Some(id),
        Err(err) => {
            tracing::debug!(%err, raw, "ignoring invalid wire model id");
            None
        }
    }
}

pub(crate) fn parse_model_id_or(raw: Option<&str>, fallback: &ModelId) -> ModelId {
    match raw.and_then(parse_model_id_opt) {
        Some(id) => id,
        None => fallback.clone(),
    }
}

pub(crate) fn parse_model_fingerprint(raw: Option<&str>) -> Option<ModelFingerprint> {
    let text = raw?;
    if text.trim().is_empty() {
        return None;
    }
    match ModelFingerprint::try_new(text.to_owned()) {
        Ok(fp) => Some(fp),
        Err(err) => {
            tracing::debug!(%err, "ignoring invalid model fingerprint");
            None
        }
    }
}

pub(crate) fn parse_tool_call_id(
    raw: &str,
    provider: &'static str,
    field: &'static str,
) -> Result<ToolCallId, TransportError> {
    match ToolCallId::try_new(Arc::<str>::from(raw)) {
        Ok(id) => Ok(id),
        Err(err) => Err(protocol_error(
            provider,
            format!("invalid {field} `{raw}`: {err}"),
        )),
    }
}

pub(crate) fn parse_tool_name(
    raw: &str,
    provider: &'static str,
    field: &'static str,
) -> Result<ToolName, TransportError> {
    match ToolName::try_new(Arc::<str>::from(raw)) {
        Ok(name) => Ok(name),
        Err(err) => Err(protocol_error(
            provider,
            format!("invalid {field} `{raw}`: {err}"),
        )),
    }
}

pub(crate) fn parse_tool_call_id_opt(raw: &str) -> Option<ToolCallId> {
    if raw.trim().is_empty() {
        return None;
    }
    match ToolCallId::try_new(Arc::<str>::from(raw)) {
        Ok(id) => Some(id),
        Err(err) => {
            tracing::debug!(%err, raw, "ignoring incomplete tool call id");
            None
        }
    }
}

pub(crate) fn parse_tool_name_opt(raw: &str) -> Option<ToolName> {
    if raw.trim().is_empty() {
        return None;
    }
    match ToolName::try_new(Arc::<str>::from(raw)) {
        Ok(name) => Some(name),
        Err(err) => {
            tracing::debug!(%err, raw, "ignoring incomplete tool name");
            None
        }
    }
}

pub(crate) fn map_to_tool_input(map: &BTreeMap<String, Value>) -> ToolInput {
    let mut obj = Map::with_capacity(map.len());
    for (key, value) in map {
        obj.insert(key.clone(), value.clone());
    }
    ToolInput::new(Value::Object(obj))
}

/// 将工具参数 JSON 字符串解析为 JSON 对象；空字符串视作无参工具 `{}`，
/// 对字符串字面量中未转义引号做最小修复，不补全被截断的括号。
pub(crate) fn parse_tool_arguments_object(
    raw: &str,
    usage: Option<Usage>,
) -> Result<ToolInput, TransportError> {
    if raw.trim().is_empty() {
        return Ok(ToolInput::new(Value::Object(Map::new())));
    }
    let sanitized = sanitize_curly_quotes(raw);
    let parsed: BTreeMap<String, Value> =
        parse_json_with_preview(&sanitized, JSON_RAW_PREVIEW_MAX, |source, raw_preview| {
            TransportError::InvalidToolArguments(InvalidToolArgumentsError {
                source,
                raw_preview,
                usage,
            })
        })?;
    let mut map = Map::with_capacity(parsed.len());
    for (k, v) in parsed {
        map.insert(k, v);
    }
    Ok(ToolInput::new(Value::Object(map)))
}

/// 解析 `custom` 工具（自由文本 / Lark / Regex 语法）的原始入参：
/// 若本身是合法 JSON 对象则直接解析，否则保留原始文本并封装为 `{"input": raw}`。
pub(crate) fn parse_custom_tool_input(raw: &str) -> ToolInput {
    if raw.trim().is_empty() {
        return ToolInput::new(Value::Object(Map::new()));
    }
    match serde_json::from_str::<Map<String, Value>>(raw) {
        Ok(obj) => ToolInput::new(Value::Object(obj)),
        Err(_) => {
            let mut obj = Map::with_capacity(1);
            obj.insert("input".to_owned(), Value::String(raw.to_owned()));
            ToolInput::new(Value::Object(obj))
        }
    }
}

/// 合并流式工具名称：容忍网关每帧重复回显完整名称、累积前缀快照与增量分片三种形态。
pub(crate) fn merge_tool_name(slot: &mut Option<String>, incoming: String) {
    match slot {
        None => *slot = Some(incoming),
        Some(existing) => {
            if incoming == *existing {
                return;
            }
            if incoming.starts_with(existing.as_str()) {
                *existing = incoming;
            } else {
                existing.push_str(&incoming);
            }
        }
    }
}

pub(crate) fn parse_tool_arguments_map(
    raw: &str,
    usage: Option<Usage>,
) -> Result<BTreeMap<String, Value>, TransportError> {
    if raw.trim().is_empty() {
        return Ok(BTreeMap::new());
    }
    let sanitized = sanitize_curly_quotes(raw);
    parse_json_with_preview(&sanitized, JSON_RAW_PREVIEW_MAX, |source, raw_preview| {
        TransportError::InvalidToolArguments(InvalidToolArgumentsError {
            source,
            raw_preview,
            usage,
        })
    })
}

fn sanitize_curly_quotes(raw: &str) -> Cow<'_, str> {
    if raw.contains('\u{201C}') || raw.contains('\u{201D}') {
        Cow::Owned(raw.replace(['\u{201C}', '\u{201D}'], "'"))
    } else {
        Cow::Borrowed(raw)
    }
}

fn parse_json_with_preview<T, E, F>(
    raw: &str,
    max_preview_bytes: usize,
    map_error: F,
) -> Result<T, E>
where
    T: DeserializeOwned,
    F: FnOnce(serde_json::Error, String) -> E,
{
    from_str_repaired(raw)
        .map_err(|source| map_error(source, preview_json_raw(raw, max_preview_bytes)))
}

fn from_str_repaired<T: DeserializeOwned>(raw: &str) -> Result<T, serde_json::Error> {
    match serde_json::from_str(raw) {
        Ok(value) => Ok(value),
        Err(original_error) => match repair_json_strings(raw) {
            Some(repaired) => match serde_json::from_str(&repaired) {
                Ok(value) => Ok(value),
                Err(repaired_error) => {
                    tracing::debug!(
                        error = %repaired_error,
                        "repaired tool JSON still invalid; returning original parse error"
                    );
                    Err(original_error)
                }
            },
            None => Err(original_error),
        },
    }
}

fn preview_json_raw(raw: &str, max_preview_bytes: usize) -> String {
    if raw.len() <= max_preview_bytes {
        return raw.to_owned();
    }
    let prefix = truncate_bytes(raw, max_preview_bytes);
    format!("{prefix}… ({} bytes total)", raw.len())
}

fn repair_json_strings(raw: &str) -> Option<String> {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len().saturating_add(8));
    let mut index = 0;
    let mut in_string = false;
    let mut escaped = false;
    let mut empty = true;
    let mut changed = false;

    while let Some(&byte) = bytes.get(index) {
        if escaped {
            out.push(byte);
            escaped = false;
            empty = false;
            index += 1;
            continue;
        }
        if in_string {
            if byte == b'\\' {
                out.push(byte);
                escaped = true;
                empty = false;
                index += 1;
                continue;
            }
            if byte == b'"' {
                if empty || is_string_end(bytes, index + 1) {
                    in_string = false;
                    out.push(byte);
                    index += 1;
                    continue;
                }
                out.push(b'\\');
                out.push(b'"');
                changed = true;
                index += 1;
                continue;
            }
            if byte < 0x20 {
                match byte {
                    b'\n' => out.extend_from_slice(br"\n"),
                    b'\r' => out.extend_from_slice(br"\r"),
                    b'\t' => out.extend_from_slice(br"\t"),
                    _ => {
                        let hex = format!("\\u{byte:04x}");
                        out.extend_from_slice(hex.as_bytes());
                    }
                }
                changed = true;
                empty = false;
                index += 1;
                continue;
            }
            out.push(byte);
            empty = false;
            index += 1;
            continue;
        }
        if byte == b'"' {
            in_string = true;
            empty = true;
            escaped = false;
        }
        out.push(byte);
        index += 1;
    }

    if !changed {
        return None;
    }
    match String::from_utf8(out) {
        Ok(repaired) => Some(repaired),
        Err(err) => {
            tracing::debug!(%err, "repaired JSON buffer was not valid UTF-8");
            None
        }
    }
}

fn is_string_end(bytes: &[u8], from: usize) -> bool {
    let mut index = from;
    while let Some(&b) = bytes.get(index) {
        if b == b' ' || b == b'\t' || b == b'\n' || b == b'\r' {
            index += 1;
        } else {
            break;
        }
    }
    match bytes.get(index) {
        None => true,
        Some(b',' | b'}' | b']' | b':') => true,
        Some(_) => false,
    }
}
