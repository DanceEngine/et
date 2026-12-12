//! 纯函数式 HTTP 客户端构造、鉴权与请求公共配置。

use std::fmt::{Debug, Formatter, Result as FmtResult};
use std::time::Duration;

use aelita_types::id::{DurationMs, HttpStatusCode, ModelId};
use aelita_types::protocol::{ApiProtocol, ReasoningEffort};
use bytes::{Bytes, BytesMut};
use reqwest::header::{AUTHORIZATION, HeaderMap, HeaderName, HeaderValue, USER_AGENT};
use reqwest::redirect::Policy as RedirectPolicy;
use reqwest::{Client, ClientBuilder, Proxy, Request, Response, retry};
use serde::Serialize;
use tokio::time::timeout;
use url::Url;

use crate::LlmTarget;
use crate::endpoint::{error_detail, join_endpoint_url};
use crate::error::{
    InvalidProxyUrlError, ProxyError, SentCredentialState, TransportError,
    UnsupportedProxySchemeError, collect_header_pairs, decode_http_error,
};
use crate::event::{ModelMetadata, StreamStarted};
use crate::metadata::{extract_header_metadata, now_timestamp};
use crate::metrics::LatencyTracker;
use crate::outbound::{Operation, insert_header, json_headers, prepare_body, request_json_error};
use crate::request::ResponseMode;
use crate::types::{AttemptNumber, CredentialSuffix};

pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(600);
pub const DEFAULT_CLIENT_CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
pub const DEFAULT_POOL_IDLE_PER_HOST: usize = 40;
pub const DEFAULT_TCP_KEEPALIVE: Duration = Duration::from_secs(60);
pub const DEFAULT_FOLLOW_REDIRECTS: bool = true;
pub const DEFAULT_HTTP1_ONLY: bool = false;
pub const DEFAULT_EMIT_DELTAS: bool = true;
pub const DEFAULT_USER_AGENT: &str = concat!("aelita-sampler/", env!("CARGO_PKG_VERSION"));
pub const DEFAULT_ANTHROPIC_VERSION: &str = "2023-06-01";
pub use aelita_protocol::anthropic::types::request::ANTHROPIC_API_VERSION_2026_10_21 as ANTHROPIC_VERSION_2026_10_21;

/// 自定义请求头鉴权。
#[derive(Clone, Copy)]
pub struct HeaderAuth<'a> {
    pub name: &'a str,
    pub value: &'a str,
}

/// 同时携带 Bearer 与自定义头的复合鉴权。
#[derive(Clone, Copy)]
pub struct BearerAndHeaderAuth<'a> {
    pub bearer: &'a str,
    pub header_name: &'a str,
    pub header_value: &'a str,
}

/// 显式鉴权方案（调试输出自动脱敏）。
#[derive(Clone, Copy)]
pub enum Auth<'a> {
    None,
    Bearer(&'a str),
    Header(HeaderAuth<'a>),
    BearerAndHeader(BearerAndHeaderAuth<'a>),
}

impl Debug for Auth<'_> {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> FmtResult {
        match self {
            Self::None => formatter.write_str("None"),
            Self::Bearer(_) => formatter.write_str("Bearer([REDACTED])"),
            Self::Header(auth) => formatter
                .debug_struct("Header")
                .field("name", &auth.name)
                .field("value", &"[REDACTED]")
                .finish(),
            Self::BearerAndHeader(auth) => formatter
                .debug_struct("BearerAndHeader")
                .field("bearer", &"[REDACTED]")
                .field("header_name", &auth.header_name)
                .field("header_value", &"[REDACTED]")
                .finish(),
        }
    }
}

/// 供应商端点配置；由调用方借用传入，不在采样器内缓存或读取环境变量。
#[derive(Debug, Clone, Copy)]
pub struct ProviderConfig<'a> {
    pub base_url: &'a str,
    pub auth: Auth<'a>,
    pub extra_headers: Option<&'a [(&'a str, &'a str)]>,
    pub timeout: Option<Duration>,
}

impl<'a> ProviderConfig<'a> {
    #[must_use]
    pub const fn bearer(base_url: &'a str, api_key: &'a str) -> Self {
        Self {
            base_url,
            auth: Auth::Bearer(api_key),
            extra_headers: None,
            timeout: None,
        }
    }

    #[must_use]
    pub const fn x_api_key(base_url: &'a str, api_key: &'a str) -> Self {
        Self {
            base_url,
            auth: Auth::Header(HeaderAuth {
                name: "x-api-key",
                value: api_key,
            }),
            extra_headers: None,
            timeout: None,
        }
    }
}

/// 实时增量事件开关（仅控制 `StreamEvent::Delta`；`ContentBlock` / `Message` / 生命周期事件始终发送）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StreamOptions {
    pub emit_deltas: bool,
}

impl StreamOptions {
    #[must_use]
    pub const fn enabled() -> Self {
        Self { emit_deltas: true }
    }

    #[must_use]
    pub const fn disabled() -> Self {
        Self { emit_deltas: false }
    }
}

impl Default for StreamOptions {
    fn default() -> Self {
        Self {
            emit_deltas: DEFAULT_EMIT_DELTAS,
        }
    }
}

/// 构造 `aelita_types::context::AssistantItem` 所需的显式解码上下文。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecodeContext {
    pub model_id: ModelId,
    pub reasoning_effort: ReasoningEffort,
}

/// 三协议共享的单次请求输入参数（所有权直接移交给流状态机，避免内部克隆）。
pub struct RequestConfig<'a> {
    pub client: &'a Client,
    pub provider: &'a ProviderConfig<'a>,
    pub decode: DecodeContext,
    pub stream_options: StreamOptions,
}

/// 面向用户的 HTTP 客户端外部配置（仅在外部边界提供具名常量默认值）。
#[derive(Clone, PartialEq, Eq)]
pub struct ClientConfig {
    pub timeout: Duration,
    pub connect_timeout: Duration,
    pub pool_idle_per_host: usize,
    pub tcp_keepalive: Duration,
    pub follow_redirects: bool,
    pub http1_only: bool,
    /// 显式出站代理地址；`None` 表示直连，绝不读取进程环境变量。
    pub proxy: Option<String>,
}

impl Debug for ClientConfig {
    fn fmt(&self, f: &mut Formatter<'_>) -> FmtResult {
        f.debug_struct("ClientConfig")
            .field("timeout", &self.timeout)
            .field("connect_timeout", &self.connect_timeout)
            .field("pool_idle_per_host", &self.pool_idle_per_host)
            .field("tcp_keepalive", &self.tcp_keepalive)
            .field("follow_redirects", &self.follow_redirects)
            .field("http1_only", &self.http1_only)
            .field("has_proxy", &self.proxy.is_some())
            .finish()
    }
}

impl Default for ClientConfig {
    fn default() -> Self {
        Self {
            timeout: DEFAULT_TIMEOUT,
            connect_timeout: DEFAULT_CLIENT_CONNECT_TIMEOUT,
            pool_idle_per_host: DEFAULT_POOL_IDLE_PER_HOST,
            tcp_keepalive: DEFAULT_TCP_KEEPALIVE,
            follow_redirects: DEFAULT_FOLLOW_REDIRECTS,
            http1_only: DEFAULT_HTTP1_ONLY,
            proxy: None,
        }
    }
}

/// 校验并解析出站代理地址；仅接受 `http` / `https` / `socks5` / `socks5h`。
pub fn parse_proxy(raw: &str) -> Result<Proxy, ProxyError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(ProxyError::EmptyUrl);
    }
    let parsed = match Url::parse(trimmed) {
        Ok(url) => url,
        Err(err) => {
            tracing::debug!(%err, "failed to parse proxy URL");
            return Err(ProxyError::UnsupportedScheme(UnsupportedProxySchemeError {
                url: trimmed.to_owned(),
            }));
        }
    };
    match parsed.scheme() {
        "http" | "https" | "socks5" | "socks5h" => {}
        _ => {
            return Err(ProxyError::UnsupportedScheme(UnsupportedProxySchemeError {
                url: trimmed.to_owned(),
            }));
        }
    }
    Proxy::all(trimmed).map_err(|source| {
        ProxyError::InvalidUrl(InvalidProxyUrlError {
            url: trimmed.to_owned(),
            source,
        })
    })
}

/// 两种入口均使用同一套出站路由。代理地址无效时直接报错，避免请求意外直连。
pub(crate) fn configure_proxy(
    builder: ClientBuilder,
    address: Option<&str>,
) -> Result<ClientBuilder, ProxyError> {
    let builder = builder.no_proxy();
    match address {
        Some(url) => Ok(builder.proxy(parse_proxy(url)?)),
        None => Ok(builder),
    }
}

/// 按显式配置构造可跨请求复用的 `reqwest::Client`（不读环境代理，不持有全局状态）。
pub fn create_client(config: &ClientConfig) -> Result<Client, TransportError> {
    let mut builder = Client::builder()
        .retry(retry::never())
        .timeout(config.timeout)
        .connect_timeout(config.connect_timeout)
        .pool_max_idle_per_host(config.pool_idle_per_host)
        .tcp_keepalive(config.tcp_keepalive)
        .redirect(if config.follow_redirects {
            RedirectPolicy::limited(10)
        } else {
            RedirectPolicy::none()
        });

    if config.http1_only {
        builder = builder.http1_only();
    }

    Ok(configure_proxy(builder, config.proxy.as_deref())?.build()?)
}

pub(crate) const MAX_UNARY_BODY_BYTES: usize = 64 * 1024 * 1024;
pub(crate) const MAX_ERROR_BODY_BYTES: usize = 2 * 1024 * 1024;

/// 单块直接移交所有权。成功响应必须完整读取，错误响应仅截取诊断所需的前缀。
pub(crate) async fn read_response_body(
    mut response: Response,
    max_bytes: usize,
    truncate: bool,
    idle_timeout: Option<Duration>,
) -> Result<Bytes, TransportError> {
    if !truncate
        && response
            .content_length()
            .is_some_and(|len| len > max_bytes as u64)
    {
        return Err(TransportError::BufferOverflow { limit: max_bytes });
    }
    let mut first = Bytes::new();
    let mut combined = BytesMut::new();
    let mut remaining = max_bytes;
    loop {
        // 空闲时间只计算等待下一段有效数据的间隔，不能把整个下载时长算作空闲。
        let next = async {
            loop {
                match response.chunk().await {
                    Ok(Some(chunk)) if chunk.is_empty() => continue,
                    Ok(chunk) => return Ok(chunk),
                    Err(err) => {
                        return Err(TransportError::StreamBroken {
                            frames_delivered: 0,
                            detail: error_detail(&err),
                        });
                    }
                }
            }
        };
        let chunk = match idle_timeout {
            Some(idle) => {
                timeout(idle, next)
                    .await
                    .map_err(|_elapsed| TransportError::IdleTimeout {
                        timeout_ms: DurationMs::from(idle),
                        frames_delivered: 0,
                    })?
            }
            None => next.await,
        }?;
        let Some(mut chunk) = chunk else { break };
        if chunk.len() > remaining {
            if !truncate {
                return Err(TransportError::BufferOverflow { limit: max_bytes });
            }
            chunk.truncate(remaining);
        }
        remaining -= chunk.len();
        if first.is_empty() && combined.is_empty() {
            first = chunk;
        } else {
            if combined.is_empty() {
                combined.reserve(first.len() + chunk.len());
                combined.extend_from_slice(&first);
                first = Bytes::new();
            }
            combined.extend_from_slice(&chunk);
        }
        if truncate && remaining == 0 {
            break;
        }
    }
    if combined.is_empty() {
        Ok(first)
    } else {
        Ok(combined.freeze())
    }
}

// reqwest 调试输出需要同时遮盖标准鉴权头和供应商自定义凭据头。
fn insert_credential(
    headers: &mut HeaderMap,
    name: HeaderName,
    raw: &str,
) -> Result<(), TransportError> {
    let mut value = HeaderValue::from_str(raw)?;
    value.set_sensitive(true);
    headers.insert(name, value);
    Ok(())
}

pub(crate) fn apply_auth_headers(
    headers: &mut HeaderMap,
    auth: Auth<'_>,
) -> Result<SentCredentialState, TransportError> {
    let token = match auth {
        Auth::None => return Ok(SentCredentialState::Missing),
        Auth::Bearer(token) => {
            insert_credential(headers, AUTHORIZATION, &format!("Bearer {token}"))?;
            token
        }
        Auth::Header(header) => {
            insert_credential(
                headers,
                HeaderName::from_bytes(header.name.as_bytes())?,
                header.value,
            )?;
            header.value
        }
        Auth::BearerAndHeader(pair) => {
            let name = HeaderName::from_bytes(pair.header_name.as_bytes())?;
            if name == AUTHORIZATION {
                return Err(TransportError::InvalidRequest {
                    detail: "custom header conflicts with Bearer authorization".to_owned(),
                });
            }
            insert_credential(headers, AUTHORIZATION, &format!("Bearer {}", pair.bearer))?;
            insert_credential(headers, name, pair.header_value)?;
            pair.bearer
        }
    };
    Ok(SentCredentialState::from_present_suffix(
        CredentialSuffix::from_token(token),
    ))
}

/// HTTP 成功建连后移交给流式或非流式解码器的数据。
pub(crate) struct OpenedResponse<'a> {
    pub(crate) operation: Operation,
    pub(crate) base_url: &'a str,
    pub(crate) response: Response,
    pub(crate) started: StreamStarted,
    pub(crate) header_metadata: Option<ModelMetadata>,
    pub(crate) latency: LatencyTracker,
    pub(crate) decode: DecodeContext,
    pub(crate) stream_options: StreamOptions,
    pub(crate) protocol: ApiProtocol,
    pub(crate) reasoning_deltas_cumulative: bool,
}

impl<'a> LlmTarget<'a> {
    /// 构建可直接交给 reqwest 发送的 POST 请求，同时返回错误归因所需的凭据状态。
    pub fn build_request(
        &self,
        mode: ResponseMode,
        body: &impl Serialize,
    ) -> Result<(Request, SentCredentialState), TransportError> {
        let (request, sent, _) = self.build_post(Operation::Generate, mode, body)?;
        Ok((request, sent))
    }

    fn build_post(
        &self,
        operation: Operation,
        mode: ResponseMode,
        body: &impl Serialize,
    ) -> Result<(Request, SentCredentialState, Operation), TransportError> {
        let mut headers = json_headers(mode);
        let (request, protocol, path, user_agent) = match self {
            Self::Anthropic(config) => {
                insert_header(&mut headers, "anthropic-version", config.api_version)?;
                for beta in config.beta_features.into_iter().flatten() {
                    insert_header(&mut headers, "anthropic-beta", beta)?;
                }
                (
                    &config.request,
                    ApiProtocol::AnthropicMessages,
                    "/v1/messages",
                    config.user_agent,
                )
            }
            Self::OpenAiChat(config) => (
                &config.request,
                ApiProtocol::OpenAiChatCompletions,
                "/chat/completions",
                config.user_agent,
            ),
            Self::OpenAiResponses(config) => (
                &config.request,
                ApiProtocol::OpenAiResponses,
                if operation == Operation::ResponsesCompact {
                    "/responses/compact"
                } else {
                    "/responses"
                },
                config.user_agent,
            ),
        };
        let provider = request.provider;
        let url = join_endpoint_url(provider.base_url, path)?;
        headers.insert(USER_AGENT, HeaderValue::from_str(user_agent)?);
        for &(name, value) in provider.extra_headers.into_iter().flatten() {
            insert_header(&mut headers, name, value)?;
        }
        let bytes = Bytes::from(serde_json::to_vec(body).map_err(request_json_error)?);
        let prepared = prepare_body(protocol, operation, mode, &mut headers, bytes)?;
        let sent = apply_auth_headers(&mut headers, provider.auth)?;
        let builder = request
            .client
            .post(url)
            .headers(headers)
            .body(prepared.bytes);
        let builder = match provider.timeout {
            Some(timeout) => builder.timeout(timeout),
            None => builder,
        };
        Ok((builder.build()?, sent, prepared.operation))
    }

    /// 直调只发起一次请求。Actor 独立管理凭据刷新、重试与取消。
    pub(crate) async fn send(
        self,
        operation: Operation,
        mode: ResponseMode,
        body: &(impl Serialize + Sync),
    ) -> Result<OpenedResponse<'a>, TransportError> {
        let queue_wait_ms = DurationMs::from(0);
        let mut latency = LatencyTracker::new(queue_wait_ms);
        latency.begin_attempt();
        let (http_request, sent, operation) = self.build_post(operation, mode, body)?;
        latency.mark_request_built();
        let (request, protocol, reasoning_deltas_cumulative) = match self {
            Self::Anthropic(config) => (config.request, ApiProtocol::AnthropicMessages, false),
            Self::OpenAiChat(config) => (
                config.request,
                ApiProtocol::OpenAiChatCompletions,
                config.reasoning_deltas_cumulative,
            ),
            Self::OpenAiResponses(config) => (config.request, ApiProtocol::OpenAiResponses, false),
        };
        let response = request.client.execute(http_request).await?;
        if !response.status().is_success() {
            return Err(decode_http_error(response, sent).await?);
        }
        let started = StreamStarted {
            status: parse_http_status(response.status().as_u16())?,
            response_headers_ms: latency.mark_headers_received(),
            headers: collect_header_pairs(response.headers()),
            started_at: now_timestamp(),
            queue_wait_ms,
            attempt: AttemptNumber::first(),
        };
        Ok(OpenedResponse {
            operation,
            base_url: request.provider.base_url,
            header_metadata: extract_header_metadata(response.headers()),
            response,
            started,
            latency,
            decode: request.decode,
            stream_options: request.stream_options,
            protocol,
            reasoning_deltas_cumulative,
        })
    }
}

fn parse_http_status(raw_status: u16) -> Result<HttpStatusCode, TransportError> {
    match HttpStatusCode::try_new(raw_status) {
        Ok(status) => Ok(status),
        Err(err) => Err(TransportError::InvalidRequest {
            detail: format!("invalid HTTP status {raw_status}: {err}"),
        }),
    }
}
