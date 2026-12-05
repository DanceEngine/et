//! HTTP 响应头元数据提取、错误码与流内错误探测及标识构造。

use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use aelita_types::basic_types::ToolInput;
use aelita_types::id::{
    ContainerId, ModelFingerprint, ModelId, ProviderMessageId, Timestamp, ToolCallId, ToolName,
};
use serde::Deserialize;
use serde::de::{DeserializeOwned, IgnoredAny};
use serde_json::{Map, Value};

use crate::error::{
    ApiErrorCode, ResponseModelMetadata, TransportError, is_recoverable_stream_error,
};

pub(crate) fn protocol_err(detail: impl Into<String>) -> TransportError {
    TransportError::ProtocolDecode {
        detail: detail.into(),
    }
}

pub(crate) fn parse_tool_arguments_object(
    raw: &str,
    allow_empty: bool,
) -> Result<ToolInput, Arc<str>> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return if allow_empty {
            Ok(ToolInput::new(Value::Object(Map::new())))
        } else {
            Err(Arc::from("empty tool arguments JSON"))
        };
    }
    match serde_json::from_str::<Value>(trimmed) {
        Ok(val) if val.is_object() => Ok(ToolInput::new(val)),
        Ok(_) => Err(Arc::from("tool arguments JSON must be an object")),
        Err(err) => Err(Arc::from(err.to_string())),
    }
}

pub(crate) fn now_timestamp() -> Timestamp {
    match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(dur) => Timestamp::from(i64::try_from(dur.as_millis()).unwrap_or(i64::MAX)),
        Err(err) => {
            tracing::debug!(%err, "system clock before UNIX_EPOCH; falling back to 0");
            Timestamp::from(0)
        }
    }
}

pub(crate) fn reported_cost_ticks(raw: Option<i64>) -> Option<u64> {
    let val = raw.filter(|&v| v > 0)?;
    u64::try_from(val).map_or_else(
        |err| {
            tracing::debug!(%err, val, "invalid cost_in_usd_ticks");
            None
        },
        Some,
    )
}

#[inline]
pub(crate) fn trim_ascii_bytes(bytes: &[u8]) -> &[u8] {
    bytes.trim_ascii()
}
#[inline]
pub(crate) fn contains_bytes(haystack: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty() && haystack.windows(needle.len()).any(|w| w == needle)
}

#[must_use]
pub fn extract_model_metadata(headers: &[(String, String)]) -> Option<ResponseModelMetadata> {
    let mut meta = ResponseModelMetadata::default();
    for (name, value) in headers {
        let trimmed = value.trim();
        if trimmed.is_empty() {
            continue;
        }
        if name.eq_ignore_ascii_case("x-grok-context-window") {
            match trimmed.parse::<u64>() {
                Ok(v) if v > 0 => meta.context_window = Some(v),
                Ok(_) => {}
                Err(err) => {
                    tracing::debug!(header = %name, %err, "ignoring invalid x-grok-context-window")
                }
            }
        } else if name.eq_ignore_ascii_case("x-grok-max-completion-tokens") {
            match trimmed.parse::<u32>() {
                Ok(v) if v > 0 => meta.max_completion_tokens = Some(v),
                Ok(_) => {}
                Err(err) => {
                    tracing::debug!(header = %name, %err, "ignoring invalid x-grok-max-completion-tokens")
                }
            }
        } else if name.eq_ignore_ascii_case("x-models-etag") {
            meta.models_etag = Some(trimmed.to_owned());
        }
    }
    (!meta.is_empty()).then_some(meta)
}

#[derive(Deserialize)]
#[serde(untagged)]
enum RawErrorCode {
    Text(String),
    Number(i64),
    Other(IgnoredAny),
}
impl RawErrorCode {
    fn into_non_empty(self) -> Option<String> {
        match self {
            Self::Text(s) if !s.is_empty() => Some(s),
            Self::Number(n) => Some(n.to_string()),
            _ => None,
        }
    }
}

#[derive(Deserialize)]
#[serde(untagged)]
enum RawText {
    Text(String),
    Other(IgnoredAny),
}
impl RawText {
    fn into_string(self) -> Option<String> {
        match self {
            Self::Text(s) => Some(s),
            Self::Other(_) => None,
        }
    }
}

#[derive(Deserialize)]
struct ErrorDetailsProbe {
    #[serde(default)]
    error_code: Option<String>,
}
#[derive(Deserialize)]
struct ErrorMetadata {
    #[serde(default)]
    error_type: Option<String>,
    #[serde(default)]
    provider_name: Option<String>,
    #[serde(default)]
    detail: Option<String>,
}
#[derive(Deserialize)]
struct ErrorBodyProbe {
    #[serde(default)]
    code: Option<RawErrorCode>,
    #[serde(default)]
    message: Option<RawText>,
    #[serde(default, rename = "type")]
    kind: Option<String>,
    #[serde(default)]
    details: Option<ErrorDetailsProbe>,
    #[serde(default)]
    metadata: Option<ErrorMetadata>,
}
#[derive(Deserialize)]
#[serde(untagged)]
enum ErrorFieldProbe {
    Object(ErrorBodyProbe),
    Ignored(IgnoredAny),
}
#[derive(Deserialize)]
struct ErrorEnvelopeProbe {
    #[serde(default)]
    error: Option<ErrorFieldProbe>,
    #[serde(default)]
    code: Option<RawErrorCode>,
    #[serde(default)]
    message: Option<RawText>,
    #[serde(default, rename = "type")]
    kind: Option<String>,
    #[serde(default)]
    metadata: Option<ErrorMetadata>,
}

fn build_stream_error(
    code: Option<RawErrorCode>,
    message: String,
    kind: Option<String>,
    mut metadata: Option<ErrorMetadata>,
) -> TransportError {
    let mut kind = kind.filter(|s| !s.is_empty());
    let error_type = kind
        .as_deref()
        .or_else(|| {
            metadata
                .as_ref()
                .and_then(|m| m.error_type.as_deref())
                .filter(|s| !s.is_empty())
        })
        .unwrap_or("stream_error")
        .to_owned();
    let raw_code = code.and_then(RawErrorCode::into_non_empty).or_else(|| {
        kind.take().or_else(|| {
            metadata
                .as_mut()
                .and_then(|m| m.error_type.take())
                .filter(|s| !s.is_empty())
        })
    });
    let mut msg = if message.is_empty() {
        "Server stream error".to_owned()
    } else {
        message
    };
    if let Some(k) = kind {
        msg.push_str(" | type=");
        msg.push_str(&k);
    }
    if let Some(meta) = metadata {
        for (label, val) in [
            ("error_type", meta.error_type),
            ("provider", meta.provider_name),
            ("detail", meta.detail),
        ] {
            if let Some(v) = val
                && !v.is_empty()
            {
                msg.push_str(" | ");
                msg.push_str(label);
                msg.push('=');
                msg.push_str(&v);
            }
        }
    }
    let parsed_code = raw_code.as_deref().map(ApiErrorCode::parse);
    let retryable = is_recoverable_stream_error(&error_type, parsed_code.as_ref());
    TransportError::StreamError {
        error_type,
        message: msg,
        code: parsed_code,
        retryable,
    }
}

#[must_use]
pub fn parse_error_code(bytes: &[u8]) -> Option<ApiErrorCode> {
    if bytes.is_empty() {
        return None;
    }
    let env = match serde_json::from_slice::<ErrorEnvelopeProbe>(bytes) {
        Ok(p) => p,
        Err(err) => {
            tracing::trace!(%err, "non-JSON error body");
            return None;
        }
    };
    let mut fallback: Option<String> = None;
    if let Some(ErrorFieldProbe::Object(inner)) = env.error {
        if let Some(c) = inner
            .details
            .and_then(|d| d.error_code)
            .filter(|s| !s.is_empty())
        {
            return Some(ApiErrorCode::parse(&c));
        }
        if let Some(c) = inner.code.and_then(RawErrorCode::into_non_empty) {
            return Some(ApiErrorCode::parse(&c));
        }
        if let Some(t) = inner.kind.filter(|s| !s.is_empty()) {
            let parsed = ApiErrorCode::parse(&t);
            if !matches!(parsed, ApiErrorCode::Other(_)) {
                return Some(parsed);
            }
            fallback = Some(t);
        }
    }
    if let Some(c) = env.code.and_then(RawErrorCode::into_non_empty) {
        return Some(ApiErrorCode::parse(&c));
    }
    fallback.map(|t| ApiErrorCode::parse(&t))
}

#[must_use]
pub(crate) fn probe_openai_in_stream_error(data: &[u8]) -> Option<TransportError> {
    let env = match serde_json::from_slice::<ErrorEnvelopeProbe>(data) {
        Ok(p) => p,
        Err(err) => {
            tracing::trace!(%err, "non-error payload skipped");
            return None;
        }
    };
    if let Some(ErrorFieldProbe::Object(inner)) = env.error
        && let Some(msg) = inner.message.and_then(RawText::into_string)
    {
        return Some(build_stream_error(
            inner.code,
            msg,
            inner.kind,
            inner.metadata,
        ));
    }
    env.message
        .and_then(RawText::into_string)
        .map(|msg| build_stream_error(env.code, msg, env.kind, env.metadata))
}

fn has_error_object_key(data: &[u8]) -> bool {
    const KEY: &[u8] = b"\"error\"";
    let mut rest = data;
    while let Some(pos) = rest.windows(KEY.len()).position(|w| w == KEY) {
        let after = rest.get(pos + KEY.len()..).unwrap_or(&[]);
        if let Some(colon) = after.trim_ascii_start().strip_prefix(b":")
            && colon.trim_ascii_start().first() == Some(&b'{')
        {
            return true;
        }
        rest = after;
    }
    false
}

pub(crate) fn decode_openai_response<T: DeserializeOwned>(
    data: &[u8],
    type_name: &'static str,
) -> Result<T, TransportError> {
    if has_error_object_key(data)
        && let Ok(env) = serde_json::from_slice::<ErrorEnvelopeProbe>(data)
        && let Some(ErrorFieldProbe::Object(inner)) = env.error
        && let Some(msg) = inner.message.and_then(RawText::into_string)
    {
        return Err(build_stream_error(
            inner.code,
            msg,
            inner.kind,
            inner.metadata,
        ));
    }
    match serde_json::from_slice::<T>(data) {
        Ok(val) => Ok(val),
        Err(err) => Err(probe_openai_in_stream_error(data)
            .unwrap_or_else(|| protocol_err(format!("failed to decode {type_name}: {err}")))),
    }
}

pub(crate) fn parse_model_id(raw: &str, fallback: &ModelId) -> ModelId {
    match ModelId::try_new(Arc::<str>::from(raw)) {
        Ok(id) => id,
        Err(err) => {
            tracing::trace!(?err, raw, "ignoring invalid wire model id");
            fallback.clone()
        }
    }
}

macro_rules! wire_id_parsers {
    ($(($fn_name:ident, $ty:ident, $mode:ident, $label:literal)),+ $(,)?) => { $(wire_id_parsers!(@one $fn_name, $ty, $mode, $label);)+ };
    (@one $fn_name:ident, $ty:ident, owned, $label:literal) => {
        pub(crate) fn $fn_name(raw: &str) -> Option<$ty> {
            if raw.trim().is_empty() { return None; }
            $ty::try_new(raw.to_owned()).map_or_else(|e| { tracing::debug!(?e, kind = $label, "invalid wire identifier"); None }, Some)
        }
    };
    (@one $fn_name:ident, $ty:ident, opt_owned, $label:literal) => {
        pub(crate) fn $fn_name(raw: Option<&str>) -> Option<$ty> {
            let t = raw?;
            if t.trim().is_empty() { return None; }
            $ty::try_new(t.to_owned()).map_or_else(|e| { tracing::debug!(?e, kind = $label, "invalid wire identifier"); None }, Some)
        }
    };
    (@one $fn_name:ident, $ty:ident, arc, $label:literal) => {
        pub(crate) fn $fn_name(raw: &str) -> Option<$ty> {
            if raw.trim().is_empty() { return None; }
            $ty::try_new(Arc::<str>::from(raw)).map_or_else(|e| { tracing::debug!(?e, kind = $label, "invalid wire identifier"); None }, Some)
        }
    };
}

wire_id_parsers!(
    (
        parse_provider_message_id,
        ProviderMessageId,
        owned,
        "provider message id"
    ),
    (
        parse_model_fingerprint,
        ModelFingerprint,
        opt_owned,
        "model fingerprint"
    ),
    (parse_container_id, ContainerId, opt_owned, "container id"),
    (parse_tool_call_id, ToolCallId, arc, "tool call id"),
    (parse_tool_name, ToolName, arc, "tool name"),
);
