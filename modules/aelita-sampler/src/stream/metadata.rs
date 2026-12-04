//! HTTP 响应头元数据提取、错误码与流内错误探测及标识构造。

use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use aelita_types::id::{
    ContainerId, ModelFingerprint, ModelId, ProviderMessageId, Timestamp, ToolCallId, ToolName,
};
use serde::Deserialize;
use serde::de::{DeserializeOwned, IgnoredAny};

use crate::error::{
    ApiErrorCode, ResponseModelMetadata, TransportError, is_recoverable_stream_error,
};

/// 获取当前 UTC 毫秒时间戳。
pub(crate) fn now_timestamp() -> Timestamp {
    match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(dur) => Timestamp::from(i64::try_from(dur.as_millis()).unwrap_or(i64::MAX)),
        Err(err) => {
            tracing::debug!(%err, "system clock before UNIX_EPOCH; falling back to 0");
            Timestamp::from(0)
        }
    }
}

/// 过滤并转换服务端上报的正费用刻数（`cost_in_usd_ticks > 0`）。
pub(crate) fn reported_cost_ticks(raw: Option<i64>) -> Option<u64> {
    let value = raw?;
    if value <= 0 {
        return None;
    }
    match u64::try_from(value) {
        Ok(ticks) => Some(ticks),
        Err(err) => {
            tracing::debug!(%err, value, "ignoring invalid negative cost_in_usd_ticks");
            None
        }
    }
}

/// 修剪首尾 ASCII 空白字节（零分配）。
#[inline]
pub(crate) fn trim_ascii_bytes(bytes: &[u8]) -> &[u8] {
    bytes.trim_ascii()
}

/// 在原始字节切片中做零分配子串匹配（用于冷路径扩展字段与错误键前置过滤）。
#[inline]
pub(crate) fn contains_bytes(haystack: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty()
        && haystack
            .windows(needle.len())
            .any(|window| window == needle)
}

/// 从 HTTP 响应头键值对提取模型窗口、最大输出与目录 ETag 元数据。
#[must_use]
pub fn extract_model_metadata(headers: &[(String, String)]) -> Option<ResponseModelMetadata> {
    let mut metadata = ResponseModelMetadata::default();
    for (name, value) in headers {
        let trimmed = value.trim();
        if trimmed.is_empty() {
            continue;
        }
        if name.eq_ignore_ascii_case("x-grok-context-window") {
            match trimmed.parse::<u64>() {
                Ok(window) if window > 0 => metadata.context_window = Some(window),
                Ok(_) => {}
                Err(err) => {
                    tracing::debug!(header = %name, %err, "ignoring invalid x-grok-context-window");
                }
            }
        } else if name.eq_ignore_ascii_case("x-grok-max-completion-tokens") {
            match trimmed.parse::<u32>() {
                Ok(limit) if limit > 0 => metadata.max_completion_tokens = Some(limit),
                Ok(_) => {}
                Err(err) => {
                    tracing::debug!(header = %name, %err, "ignoring invalid x-grok-max-completion-tokens");
                }
            }
        } else if name.eq_ignore_ascii_case("x-models-etag") {
            metadata.models_etag = Some(trimmed.to_owned());
        }
    }
    (!metadata.is_empty()).then_some(metadata)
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
            Self::Text(text) if !text.is_empty() => Some(text),
            Self::Number(num) => Some(num.to_string()),
            Self::Text(_) | Self::Other(_) => None,
        }
    }
}

#[derive(Deserialize)]
struct ErrorDetailsProbe {
    #[serde(default)]
    error_code: Option<String>,
}

#[derive(Deserialize)]
struct ErrorInnerProbe {
    #[serde(default)]
    code: Option<RawErrorCode>,
    #[serde(default, rename = "type")]
    error_type: Option<String>,
    #[serde(default)]
    details: Option<ErrorDetailsProbe>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum ErrorFieldProbe {
    Object(ErrorInnerProbe),
    Ignored(IgnoredAny),
}

#[derive(Deserialize)]
struct ErrorCodeEnvelopeProbe {
    #[serde(default)]
    error: Option<ErrorFieldProbe>,
    #[serde(default)]
    code: Option<RawErrorCode>,
}

/// 单趟零 `Value` 从 OpenAI / Anthropic 错误响应体字节中解析结构化 [`ApiErrorCode`]。
#[must_use]
pub fn parse_error_code(bytes: &[u8]) -> Option<ApiErrorCode> {
    if bytes.is_empty() {
        return None;
    }

    let envelope = match serde_json::from_slice::<ErrorCodeEnvelopeProbe>(bytes) {
        Ok(parsed) => parsed,
        Err(err) => {
            tracing::trace!(%err, "non-JSON error body; no structured ApiErrorCode");
            return None;
        }
    };

    let mut fallback_error_type: Option<String> = None;
    if let Some(ErrorFieldProbe::Object(inner)) = envelope.error {
        // Anthropic 细粒度错误码优先位于 `/error/details/error_code`（如 `enforced_spend_limit_reached`）。
        if let Some(detail_code) = inner
            .details
            .and_then(|d| d.error_code)
            .filter(|s| !s.is_empty())
        {
            return Some(ApiErrorCode::parse(&detail_code));
        }
        if let Some(code) = inner.code.and_then(RawErrorCode::into_non_empty) {
            return Some(ApiErrorCode::parse(&code));
        }
        if let Some(err_type) = inner.error_type.filter(|s| !s.is_empty()) {
            let parsed = ApiErrorCode::parse(&err_type);
            if !matches!(parsed, ApiErrorCode::Other(_)) {
                return Some(parsed);
            }
            fallback_error_type = Some(err_type);
        }
    }

    if let Some(top_code) = envelope.code.and_then(RawErrorCode::into_non_empty) {
        return Some(ApiErrorCode::parse(&top_code));
    }

    fallback_error_type.map(|err_type| ApiErrorCode::parse(&err_type))
}

/// 探查错误信封，跳过非错误载荷。
#[derive(Deserialize)]
struct ErrorProbe {
    #[serde(default)]
    error: Option<RemoteError>,
    #[serde(default)]
    message: Option<IgnoredAny>,
}

#[derive(Deserialize)]
struct RemoteError {
    #[serde(default)]
    code: Option<RemoteErrorCode>,
    message: String,
    #[serde(default, rename = "type")]
    kind: Option<String>,
    #[serde(default)]
    metadata: Option<ErrorMetadata>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum RemoteErrorCode {
    Text(String),
    Number(i64),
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

impl RemoteError {
    /// 已收到 `code` 时保持原值；缺席时依次使用 `type`、`metadata.error_type`。
    fn into_transport_error(self) -> TransportError {
        let mut kind = self.kind.filter(|s| !s.is_empty());
        let mut metadata = self.metadata;
        let error_type = kind
            .as_deref()
            .or_else(|| {
                metadata
                    .as_ref()
                    .and_then(|meta| meta.error_type.as_deref())
                    .filter(|s| !s.is_empty())
            })
            .unwrap_or("stream_error")
            .to_owned();
        let raw_code = match self.code {
            Some(RemoteErrorCode::Text(code)) if !code.is_empty() => Some(code),
            Some(RemoteErrorCode::Number(code)) => Some(code.to_string()),
            Some(RemoteErrorCode::Text(_)) | None => kind.take().or_else(|| {
                metadata
                    .as_mut()
                    .and_then(|meta| meta.error_type.take())
                    .filter(|s| !s.is_empty())
            }),
        };
        let mut message = if self.message.is_empty() {
            "Server stream error".to_owned()
        } else {
            self.message
        };
        if let Some(kind) = kind {
            message.push_str(" | type=");
            message.push_str(&kind);
        }
        if let Some(metadata) = metadata {
            for (label, value) in [
                ("error_type", metadata.error_type),
                ("provider", metadata.provider_name),
                ("detail", metadata.detail),
            ] {
                if let Some(value) = value
                    && !value.is_empty()
                {
                    message.push_str(" | ");
                    message.push_str(label);
                    message.push('=');
                    message.push_str(&value);
                }
            }
        }
        let code = raw_code.as_deref().map(ApiErrorCode::parse);
        let retryable = is_recoverable_stream_error(&error_type, code.as_ref());
        TransportError::StreamError {
            error_type,
            message,
            code,
            retryable,
        }
    }
}

/// 探测 HTTP 200 / SSE 载荷中的 OpenAI 兼容错误信封（`{"error":{...}}` 或平铺 `{"message":...}`）。
#[must_use]
pub(crate) fn probe_openai_in_stream_error(data: &[u8]) -> Option<TransportError> {
    let probe: ErrorProbe = serde_json::from_slice(data).ok()?;
    if let Some(error) = probe.error {
        return Some(error.into_transport_error());
    }
    if probe.message.is_some()
        && let Ok(error) = serde_json::from_slice::<RemoteError>(data)
    {
        return Some(error.into_transport_error());
    }
    None
}

fn has_error_object_key(data: &[u8]) -> bool {
    const KEY: &[u8] = b"\"error\"";
    let mut rest = data;
    while let Some(pos) = rest.windows(KEY.len()).position(|w| w == KEY) {
        let after_key = rest.get(pos + KEY.len()..).unwrap_or(&[]);
        let trimmed = after_key.trim_ascii_start();
        if let Some(after_colon) = trimmed.strip_prefix(b":")
            && after_colon.trim_ascii_start().first() == Some(&b'{')
        {
            return true;
        }
        rest = after_key;
    }
    false
}

/// 解码 OpenAI 兼容响应，并识别 HTTP 200 流内错误信封。
pub(crate) fn decode_openai_response<T: DeserializeOwned>(
    data: &[u8],
    type_name: &'static str,
) -> Result<T, TransportError> {
    if has_error_object_key(data)
        && let Ok(probe) = serde_json::from_slice::<ErrorProbe>(data)
        && let Some(error) = probe.error
    {
        return Err(error.into_transport_error());
    }
    match serde_json::from_slice::<T>(data) {
        Ok(value) => Ok(value),
        Err(decode_err) => {
            if let Some(stream_err) = probe_openai_in_stream_error(data) {
                return Err(stream_err);
            }
            Err(TransportError::ProtocolDecode {
                detail: format!("failed to decode {type_name}: {decode_err}"),
            })
        }
    }
}

pub(crate) fn parse_model_id(raw: &str, fallback: &ModelId) -> ModelId {
    match ModelId::try_new(Arc::<str>::from(raw)) {
        Ok(id) => id,
        Err(_) => fallback.clone(),
    }
}

pub(crate) fn parse_provider_message_id(raw: &str) -> Option<ProviderMessageId> {
    if raw.trim().is_empty() {
        return None;
    }
    match ProviderMessageId::try_new(raw.to_owned()) {
        Ok(id) => Some(id),
        Err(err) => {
            tracing::debug!(?err, "ignoring invalid wire provider message id");
            None
        }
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
            tracing::debug!(?err, "ignoring invalid wire model fingerprint");
            None
        }
    }
}

pub(crate) fn parse_container_id(raw: Option<&str>) -> Option<ContainerId> {
    let text = raw?;
    if text.trim().is_empty() {
        return None;
    }
    match ContainerId::try_new(text.to_owned()) {
        Ok(id) => Some(id),
        Err(err) => {
            tracing::debug!(?err, "ignoring invalid wire container id");
            None
        }
    }
}

pub(crate) fn parse_tool_call_id(raw: &str) -> Option<ToolCallId> {
    if raw.trim().is_empty() {
        return None;
    }
    match ToolCallId::try_new(Arc::<str>::from(raw)) {
        Ok(id) => Some(id),
        Err(err) => {
            tracing::debug!(?err, "ignoring invalid wire tool call id");
            None
        }
    }
}

pub(crate) fn parse_tool_name(raw: &str) -> Option<ToolName> {
    if raw.trim().is_empty() {
        return None;
    }
    match ToolName::try_new(Arc::<str>::from(raw)) {
        Ok(name) => Some(name),
        Err(err) => {
            tracing::debug!(?err, "ignoring invalid wire tool name");
            None
        }
    }
}
