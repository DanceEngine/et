//! 纯函数式 HTTP 客户端构造、鉴权与请求公共配置。

use std::fmt::{Debug, Formatter, Result as FmtResult};
use std::time::Duration;

use aelita_types::id::{HttpStatusCode, ModelId};
use aelita_types::protocol::ReasoningEffort;
use reqwest::header::{
    ACCEPT, AUTHORIZATION, CONTENT_TYPE, HeaderMap, HeaderName, HeaderValue, USER_AGENT,
};
use reqwest::redirect::Policy as RedirectPolicy;
use reqwest::{Client, Proxy, Request};
use url::Url;

use crate::error::{
    InvalidProxyUrlError, ProxyError, SentCredentialState, TransportError,
    UnsupportedProxySchemeError,
};
use crate::types::CredentialSuffix;

pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(600);
pub const DEFAULT_CLIENT_CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
pub const DEFAULT_POOL_IDLE_PER_HOST: usize = 40;
pub const DEFAULT_TCP_KEEPALIVE: Duration = Duration::from_secs(60);
pub const DEFAULT_FOLLOW_REDIRECTS: bool = true;
pub const DEFAULT_HTTP1_ONLY: bool = false;
pub const DEFAULT_EMIT_DELTAS: bool = true;
pub const DEFAULT_USER_AGENT: &str = concat!("aelita-sampler/", env!("CARGO_PKG_VERSION"));
pub const DEFAULT_ANTHROPIC_VERSION: &str = "2023-06-01";
pub const ANTHROPIC_VERSION_2026_10_21: &str = "2026-10-21";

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
#[derive(Debug, Clone, PartialEq, Eq)]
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
            tracing::debug!(%err, url = trimmed, "failed to parse proxy URL");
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

/// 按显式配置构造可跨请求复用的 `reqwest::Client`（不读环境代理，不持有全局状态）。
pub fn create_client(config: &ClientConfig) -> Result<Client, TransportError> {
    let mut builder = Client::builder()
        .timeout(config.timeout)
        .connect_timeout(config.connect_timeout)
        .pool_max_idle_per_host(config.pool_idle_per_host)
        .tcp_keepalive(config.tcp_keepalive)
        .redirect(if config.follow_redirects {
            RedirectPolicy::limited(10)
        } else {
            RedirectPolicy::none()
        })
        .no_proxy();

    if config.http1_only {
        builder = builder.http1_only();
    }

    match config.proxy.as_deref() {
        Some(url) => {
            builder = builder.proxy(parse_proxy(url)?);
        }
        None => {
            // 显式直连模式，不设置出站代理。
        }
    }

    Ok(builder.build()?)
}

pub(crate) fn join_endpoint_url(base_url: &str, path: &str) -> String {
    format!("{}{path}", base_url.trim_end_matches('/'))
}

pub(crate) fn insert_extra_headers(
    headers: &mut HeaderMap,
    extra: Option<&[(&str, &str)]>,
) -> Result<(), TransportError> {
    match extra {
        Some(pairs) => {
            for &(name, value) in pairs {
                headers.insert(
                    HeaderName::from_bytes(name.as_bytes())?,
                    HeaderValue::from_str(value)?,
                );
            }
            Ok(())
        }
        None => Ok(()),
    }
}

pub(crate) fn apply_auth_headers(
    headers: &mut HeaderMap,
    auth: Auth<'_>,
) -> Result<SentCredentialState, TransportError> {
    match auth {
        Auth::None => Ok(SentCredentialState::Missing),
        Auth::Bearer(token) => {
            let value = format!("Bearer {token}");
            headers.insert(AUTHORIZATION, HeaderValue::from_str(&value)?);
            Ok(SentCredentialState::from_present_suffix(
                CredentialSuffix::from_token(token),
            ))
        }
        Auth::Header(auth) => {
            headers.insert(
                HeaderName::from_bytes(auth.name.as_bytes())?,
                HeaderValue::from_str(auth.value)?,
            );
            Ok(SentCredentialState::from_present_suffix(
                CredentialSuffix::from_token(auth.value),
            ))
        }
        Auth::BearerAndHeader(auth) => {
            let value = format!("Bearer {}", auth.bearer);
            headers.insert(AUTHORIZATION, HeaderValue::from_str(&value)?);
            headers.insert(
                HeaderName::from_bytes(auth.header_name.as_bytes())?,
                HeaderValue::from_str(auth.header_value)?,
            );
            Ok(SentCredentialState::from_present_suffix(
                CredentialSuffix::from_token(auth.bearer),
            ))
        }
    }
}

pub(crate) fn build_openai_headers(
    provider: &ProviderConfig<'_>,
    user_agent: &str,
    streaming: bool,
) -> Result<(HeaderMap, SentCredentialState), TransportError> {
    let mut headers = HeaderMap::with_capacity(6);
    headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    if streaming {
        headers.insert(ACCEPT, HeaderValue::from_static("text/event-stream"));
    } else {
        headers.insert(ACCEPT, HeaderValue::from_static("application/json"));
    }
    headers.insert(USER_AGENT, HeaderValue::from_str(user_agent)?);
    // 扩展头先写入，鉴权头后写入覆盖同名项，防止自定义头篡改凭据。
    insert_extra_headers(&mut headers, provider.extra_headers)?;
    let sent_credential = apply_auth_headers(&mut headers, provider.auth)?;
    Ok((headers, sent_credential))
}

pub(crate) fn build_post_request(
    client: &Client,
    url: &str,
    headers: HeaderMap,
    body: Vec<u8>,
    timeout: Option<Duration>,
) -> Result<Request, TransportError> {
    let mut builder = client.post(url).headers(headers).body(body);
    match timeout {
        Some(duration) => {
            builder = builder.timeout(duration);
        }
        None => {
            // 沿用 Client 级别超时配置。
        }
    }
    Ok(builder.build()?)
}

pub(crate) fn parse_http_status(raw_status: u16) -> Result<HttpStatusCode, TransportError> {
    match HttpStatusCode::try_new(raw_status) {
        Ok(status) => Ok(status),
        Err(err) => Err(TransportError::InvalidRequest {
            detail: format!("invalid HTTP status {raw_status}: {err}"),
        }),
    }
}
