//! 共享 HTTP/2 与 HTTP/1.1 传输客户端、Actor 独占 mTLS LRU 缓存与无锁 origin 预热跟踪器。

use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use reqwest::header::{CONNECTION, CONTENT_LENGTH, TRANSFER_ENCODING};
use reqwest::redirect::Policy;
use reqwest::retry;
use reqwest::{Client, ClientBuilder, Response, StatusCode, Version};
use strum::{AsRefStr, IntoStaticStr};
use tokio::time::timeout;
use tracing::field;

use crate::endpoint::{Endpoint, MtlsIdentity, error_detail};
use crate::error::TransportError;
use crate::request::DEFAULT_CONNECT_TIMEOUT;
use crate::types::{DurationMs, EndpointUrl};

/// 共享连接池默认空闲驱逐时间（90s）。
pub const DEFAULT_POOL_IDLE_TIMEOUT: Duration = Duration::from_secs(90);

/// 共享连接池每 host 默认最大空闲连接数。
pub const DEFAULT_POOL_MAX_IDLE_PER_HOST: usize = 2;

/// HTTP/2 keep-alive 探活周期。
const HTTP2_KEEP_ALIVE_INTERVAL: Duration = Duration::from_secs(15);

/// HTTP/2 keep-alive 等待响应超时。
const HTTP2_KEEP_ALIVE_TIMEOUT: Duration = Duration::from_secs(5);

/// Actor 独占 mTLS 客户端 LRU 缓存最大条目数。
pub const MAX_MTLS_CLIENTS: usize = 16;

/// 传输预热单次拨号与排空超时（15s）。
pub const PREWARM_TIMEOUT: Duration = Duration::from_secs(15);

/// 预热响应体最大排空字节数（64 KiB）。
pub const PREWARM_DRAIN_CAP_BYTES: usize = 64 * 1024;

/// 预热跟踪表最多记录的 origin 数。
pub const MAX_TRACKED_ORIGINS: usize = 32;

/// 首次采样新鲜度最多记录的 origin 数。
const MAX_FIRST_USE_ORIGINS: usize = 32;

static SHARED_H2: OnceLock<Client> = OnceLock::new();
static SHARED_HTTP1: OnceLock<Client> = OnceLock::new();

fn build_shared_h2() -> Result<Client, reqwest::Error> {
    configure_http2_client(
        Client::builder(),
        DEFAULT_CONNECT_TIMEOUT,
        DEFAULT_POOL_IDLE_TIMEOUT,
    )
    .build()
}

fn build_shared_http1() -> Result<Client, reqwest::Error> {
    configure_http1_client(Client::builder(), DEFAULT_CONNECT_TIMEOUT).build()
}

/// 为 `SamplerActor` 构造默认 HTTP/2 优先客户端基础配置（禁用自动重定向与底层协议自动重试）。
pub fn configure_http2_client(
    builder: ClientBuilder,
    connect_timeout: Duration,
    pool_idle_timeout: Duration,
) -> ClientBuilder {
    builder
        .pool_max_idle_per_host(DEFAULT_POOL_MAX_IDLE_PER_HOST)
        .pool_idle_timeout(pool_idle_timeout)
        .connect_timeout(connect_timeout)
        .tcp_nodelay(true)
        .redirect(Policy::none())
        .retry(retry::never())
        .http2_keep_alive_interval(HTTP2_KEEP_ALIVE_INTERVAL)
        .http2_keep_alive_timeout(HTTP2_KEEP_ALIVE_TIMEOUT)
        .http2_keep_alive_while_idle(true)
}

/// 为 `SamplerActor` 构造无池 HTTP/1.1 重建回退客户端基础配置（禁用自动重定向与底层协议自动重试）。
pub fn configure_http1_client(builder: ClientBuilder, connect_timeout: Duration) -> ClientBuilder {
    builder
        .http1_only()
        .pool_max_idle_per_host(0)
        .pool_idle_timeout(Duration::from_secs(0))
        .connect_timeout(connect_timeout)
        .tcp_nodelay(true)
        .redirect(Policy::none())
        .retry(retry::never())
}

fn get_or_init_shared(
    cell: &OnceLock<Client>,
    build: fn() -> Result<Client, reqwest::Error>,
) -> Result<Client, TransportError> {
    if let Some(client) = cell.get() {
        return Ok(client.clone());
    }
    let built = build().map_err(|err| TransportError::InvalidRequest {
        detail: format!("failed to build shared HTTP client: {}", error_detail(&err)),
    })?;
    Ok(cell.get_or_init(|| built).clone())
}

#[derive(Clone, PartialEq, Eq, Hash)]
struct MtlsCacheKey {
    identity_digest: [u8; 32],
    force_http1: bool,
    connect_timeout_ms: u64,
}

struct MtlsCacheEntry {
    client: Client,
    last_used: u64,
}

/// 单次传输预热结果状态。
#[derive(Clone, Copy, Debug, PartialEq, Eq, AsRefStr, IntoStaticStr)]
#[strum(serialize_all = "snake_case")]
#[non_exhaustive]
pub enum PrewarmOutcome {
    /// 共享连接池模式已禁用。
    SharingDisabled,
    /// `base_url` 无法解析为可拨号的 HTTP(S) origin。
    NoOrigin,
    /// 共享 HTTP 客户端构建失败。
    ClientUnavailable,
    /// 该 origin 正在预热或在空闲窗口内已预热。
    AlreadyClaimed,
    /// 预热跟踪表已达上限。
    TrackerFull,
    /// 预热完成并成功入池。
    Warmed,
    /// HTTP/1.1 响应体超过排空上限，连接未能复用入池。
    Truncated,
    /// 拨号或读取失败。
    Failed,
    /// 预热超时。
    TimedOut,
}

/// 传输预热执行报告。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PrewarmReport {
    /// 预热结果分类。
    pub outcome: PrewarmOutcome,
    /// 预热总耗时（ms）。
    pub duration_ms: DurationMs,
    /// 目标 ASCII origin。
    pub origin: Option<String>,
}

enum WarmState {
    InFlight,
    Warmed(Instant),
}

/// 预热占坑检查结果。
pub(crate) enum OriginClaimStatus {
    Claimed,
    AlreadyClaimed,
    TrackerFull,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, AsRefStr, IntoStaticStr)]
enum Freshness {
    #[strum(serialize = "warm_fresh")]
    Fresh,
    #[strum(serialize = "warm_stale")]
    Stale,
    #[strum(serialize = "warm_pending")]
    Pending,
    #[strum(serialize = "warm_absent")]
    Absent,
}

/// 无锁 origin 预热状态跟踪器（由 `SamplerActor` 单线程事件循环独占）。
#[derive(Default)]
pub(crate) struct PrewarmTracker {
    origins: HashMap<String, WarmState>,
    first_use_noted: HashSet<String>,
}

impl PrewarmTracker {
    pub(crate) fn claim_origin(
        &mut self,
        origin: &str,
        idle_window: Duration,
    ) -> OriginClaimStatus {
        let now = Instant::now();
        let should_dial = match self.origins.get(origin) {
            Some(WarmState::InFlight) => false,
            Some(WarmState::Warmed(at)) => now.duration_since(*at) >= idle_window,
            None => true,
        };
        if !should_dial {
            return OriginClaimStatus::AlreadyClaimed;
        }
        if self.origins.len() >= MAX_TRACKED_ORIGINS {
            self.origins.retain(|_, state| match state {
                WarmState::InFlight => true,
                WarmState::Warmed(at) => now.duration_since(*at) < idle_window,
            });
            if self.origins.len() >= MAX_TRACKED_ORIGINS {
                return OriginClaimStatus::TrackerFull;
            }
        }
        self.origins.insert(origin.to_owned(), WarmState::InFlight);
        OriginClaimStatus::Claimed
    }

    pub(crate) fn finish_origin(&mut self, origin: &str, warmed: bool) {
        if warmed {
            self.origins
                .insert(origin.to_owned(), WarmState::Warmed(Instant::now()));
        } else {
            self.origins.remove(origin);
        }
    }

    pub(crate) fn note_first_sampling_use(
        &mut self,
        base_url: &EndpointUrl,
        idle_window: Duration,
    ) {
        let Some(origin) = base_url.origin() else {
            return;
        };
        if self.first_use_noted.contains(&origin) {
            return;
        }
        if self.first_use_noted.len() >= MAX_FIRST_USE_ORIGINS
            && let Some(victim) = self.first_use_noted.iter().next().cloned()
        {
            self.first_use_noted.remove(&victim);
        }
        self.first_use_noted.insert(origin.clone());

        let now = Instant::now();
        let (freshness, age_ms) = match self.origins.get(&origin) {
            Some(WarmState::Warmed(at)) => {
                let age = now.duration_since(*at);
                let freshness = if age < idle_window {
                    Freshness::Fresh
                } else {
                    Freshness::Stale
                };
                let ms = i64::try_from(age.as_millis()).unwrap_or(i64::MAX);
                (freshness, Some(ms))
            }
            Some(WarmState::InFlight) => (Freshness::Pending, None),
            None => (Freshness::Absent, None),
        };

        let span = tracing::info_span!(
            parent: None,
            "sampler.transport_prewarm_first_use",
            endpoint = field::Empty,
            freshness = field::Empty,
            age_at_first_use_ms = field::Empty,
        );
        span.record("endpoint", origin.as_str());
        span.record("freshness", <&'static str>::from(freshness));
        if let Some(age) = age_ms {
            span.record("age_at_first_use_ms", age);
        }
    }
}

/// 供单请求任务持有的主客户端与 HTTP/1.1 重建客户端对。
#[derive(Clone)]
pub(crate) struct ResolvedClients {
    pub(crate) primary: Client,
    pub(crate) http1_fallback: Client,
    pub(crate) primary_is_http1: bool,
}

/// 由 `SamplerActor` 单线程独占的传输客户端注册表（零锁管理 mTLS LRU 与预热跟踪）。
pub(crate) struct TransportRegistry {
    shared_http_pool: bool,
    pool_idle_timeout: Duration,
    local_h2: Option<Client>,
    local_http1: Option<Client>,
    mtls_tick: u64,
    mtls_cache: HashMap<MtlsCacheKey, MtlsCacheEntry>,
    prewarm: PrewarmTracker,
}

impl TransportRegistry {
    pub(crate) fn new(shared_http_pool: bool) -> Self {
        Self {
            shared_http_pool,
            pool_idle_timeout: DEFAULT_POOL_IDLE_TIMEOUT,
            local_h2: None,
            local_http1: None,
            mtls_tick: 0,
            mtls_cache: HashMap::new(),
            prewarm: PrewarmTracker::default(),
        }
    }

    pub(crate) fn shared_http_pool(&self) -> bool {
        self.shared_http_pool
    }

    pub(crate) fn pool_idle_timeout(&self) -> Duration {
        self.pool_idle_timeout
    }

    pub(crate) fn prewarm_tracker_mut(&mut self) -> &mut PrewarmTracker {
        &mut self.prewarm
    }

    /// 为指定端点与建连超时解析主客户端与无池 HTTP/1.1 重建回退客户端。
    pub(crate) fn resolve_clients(
        &mut self,
        endpoint: &Endpoint,
        connect_timeout: Duration,
    ) -> Result<ResolvedClients, TransportError> {
        self.prewarm
            .note_first_sampling_use(&endpoint.base_url, self.pool_idle_timeout);

        let primary = self.resolve_single(
            endpoint.mtls.as_deref(),
            endpoint.force_http1,
            connect_timeout,
        )?;
        let http1_fallback = if endpoint.force_http1 {
            primary.clone()
        } else {
            self.resolve_single(endpoint.mtls.as_deref(), true, connect_timeout)?
        };

        Ok(ResolvedClients {
            primary,
            http1_fallback,
            primary_is_http1: endpoint.force_http1,
        })
    }

    /// 获取供共享连接池预热使用的默认 HTTP/2 客户端。
    pub(crate) fn pooled_prewarm_client(&mut self) -> Result<Client, TransportError> {
        self.resolve_plain(false, DEFAULT_CONNECT_TIMEOUT)
    }

    fn resolve_single(
        &mut self,
        mtls: Option<&MtlsIdentity>,
        force_http1: bool,
        connect_timeout: Duration,
    ) -> Result<Client, TransportError> {
        match mtls {
            Some(identity) => self.resolve_mtls(identity, force_http1, connect_timeout),
            None => self.resolve_plain(force_http1, connect_timeout),
        }
    }

    fn resolve_plain(
        &mut self,
        force_http1: bool,
        connect_timeout: Duration,
    ) -> Result<Client, TransportError> {
        if connect_timeout != DEFAULT_CONNECT_TIMEOUT {
            let builder = if force_http1 {
                configure_http1_client(Client::builder(), connect_timeout)
            } else {
                configure_http2_client(Client::builder(), connect_timeout, self.pool_idle_timeout)
            };
            return builder
                .build()
                .map_err(|err| TransportError::InvalidRequest {
                    detail: format!("failed to build HTTP client: {}", error_detail(&err)),
                });
        }

        if self.shared_http_pool {
            return if force_http1 {
                get_or_init_shared(&SHARED_HTTP1, build_shared_http1)
            } else {
                get_or_init_shared(&SHARED_H2, build_shared_h2)
            };
        }

        if force_http1 {
            if let Some(client) = &self.local_http1 {
                return Ok(client.clone());
            }
            let built = build_shared_http1().map_err(|err| TransportError::InvalidRequest {
                detail: format!(
                    "failed to build isolated HTTP/1.1 client: {}",
                    error_detail(&err)
                ),
            })?;
            self.local_http1 = Some(built.clone());
            Ok(built)
        } else {
            if let Some(client) = &self.local_h2 {
                return Ok(client.clone());
            }
            let built = build_shared_h2().map_err(|err| TransportError::InvalidRequest {
                detail: format!(
                    "failed to build isolated HTTP/2 client: {}",
                    error_detail(&err)
                ),
            })?;
            self.local_h2 = Some(built.clone());
            Ok(built)
        }
    }

    fn resolve_mtls(
        &mut self,
        identity: &MtlsIdentity,
        force_http1: bool,
        connect_timeout: Duration,
    ) -> Result<Client, TransportError> {
        let timeout_ms = u64::try_from(connect_timeout.as_millis()).unwrap_or(u64::MAX);
        let key = MtlsCacheKey {
            identity_digest: identity.digest,
            force_http1,
            connect_timeout_ms: timeout_ms,
        };

        self.mtls_tick = self.mtls_tick.wrapping_add(1);
        let tick = self.mtls_tick;
        if let Some(entry) = self.mtls_cache.get_mut(&key) {
            entry.last_used = tick;
            return Ok(entry.client.clone());
        }

        let reqwest_identity = identity.to_reqwest_identity()?;
        let builder = if force_http1 {
            configure_http1_client(Client::builder(), connect_timeout)
        } else {
            configure_http2_client(Client::builder(), connect_timeout, self.pool_idle_timeout)
        };
        let client = builder
            .identity(reqwest_identity)
            .https_only(true)
            .redirect(Policy::none())
            .build()
            .map_err(|err| TransportError::InvalidRequest {
                detail: format!("failed to build mTLS HTTP client: {}", error_detail(&err)),
            })?;

        if self.mtls_cache.len() >= MAX_MTLS_CLIENTS
            && let Some(lru_key) = self
                .mtls_cache
                .iter()
                .min_by_key(|(_, entry)| entry.last_used)
                .map(|(k, _)| k.clone())
        {
            self.mtls_cache.remove(&lru_key);
        }

        self.mtls_cache.insert(
            key,
            MtlsCacheEntry {
                client: client.clone(),
                last_used: tick,
            },
        );
        Ok(client)
    }
}

enum DrainOutcome {
    Pooled,
    CappedUnpooled,
    ConnectionClosed,
}

fn http1_has_self_defined_length(response: &Response) -> bool {
    let status = response.status();
    if status.is_informational()
        || status == StatusCode::NO_CONTENT
        || status == StatusCode::NOT_MODIFIED
    {
        return true;
    }

    let mut transfer_encodings = response
        .headers()
        .get_all(TRANSFER_ENCODING)
        .iter()
        .peekable();
    if transfer_encodings.peek().is_some() {
        let mut last_coding: Option<&str> = None;
        for value in transfer_encodings {
            let text = match value.to_str() {
                Ok(text) => text,
                Err(err) => {
                    tracing::debug!(%err, "non-ASCII Transfer-Encoding header in prewarm response");
                    return false;
                }
            };
            for token in text.split(',').map(str::trim).filter(|s| !s.is_empty()) {
                last_coding = Some(token);
            }
        }
        return last_coding.is_some_and(|coding| coding.eq_ignore_ascii_case("chunked"));
    }

    response.headers().contains_key(CONTENT_LENGTH)
}

fn http1_connection_is_reusable(response: &Response) -> bool {
    if !http1_has_self_defined_length(response) {
        return false;
    }

    let mut has_keep_alive = false;
    for value in response.headers().get_all(CONNECTION) {
        let text = match value.to_str() {
            Ok(text) => text,
            Err(err) => {
                tracing::debug!(%err, "non-ASCII Connection header in prewarm response");
                continue;
            }
        };
        for token in text.split(',').map(str::trim) {
            if token.eq_ignore_ascii_case("close") {
                return false;
            }
            if token.eq_ignore_ascii_case("keep-alive") {
                has_keep_alive = true;
            }
        }
    }
    if response.version() == Version::HTTP_10 {
        has_keep_alive
    } else {
        true
    }
}

async fn dial_and_drain(
    client: &Client,
    origin: &str,
) -> reqwest::Result<(StatusCode, DrainOutcome)> {
    let mut response = client.get(origin).send().await?;
    let status = response.status();
    let pools_at_handshake = response.version() >= Version::HTTP_2;
    if !pools_at_handshake && !http1_connection_is_reusable(&response) {
        return Ok((status, DrainOutcome::ConnectionClosed));
    }
    let mut drained = 0usize;
    while let Some(chunk) = response.chunk().await? {
        drained += chunk.len();
        if drained > PREWARM_DRAIN_CAP_BYTES {
            let outcome = if pools_at_handshake {
                DrainOutcome::Pooled
            } else {
                DrainOutcome::CappedUnpooled
            };
            return Ok((status, outcome));
        }
    }
    Ok((status, DrainOutcome::Pooled))
}

/// 在后台异步任务中执行单次无凭据连接预热并返回结果报告。
pub(crate) async fn run_prewarm_dial(client: Client, origin: String) -> PrewarmReport {
    let started = Instant::now();
    let result = timeout(PREWARM_TIMEOUT, dial_and_drain(&client, &origin)).await;
    let duration_ms =
        DurationMs::from(u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX));
    let outcome = match result {
        Ok(Ok((status, DrainOutcome::Pooled))) => {
            tracing::info!(%origin, %status, elapsed_ms = duration_ms.into_inner(), "sampler transport prewarmed");
            PrewarmOutcome::Warmed
        }
        Ok(Ok((status, DrainOutcome::CappedUnpooled))) => {
            tracing::info!(%origin, %status, elapsed_ms = duration_ms.into_inner(), "sampler transport prewarm truncated");
            PrewarmOutcome::Truncated
        }
        Ok(Ok((status, DrainOutcome::ConnectionClosed))) => {
            tracing::info!(%origin, %status, elapsed_ms = duration_ms.into_inner(), "sampler transport prewarm connection closed (not reusable)");
            PrewarmOutcome::Failed
        }
        Ok(Err(error)) => {
            tracing::info!(%origin, %error, elapsed_ms = duration_ms.into_inner(), "sampler transport prewarm failed");
            PrewarmOutcome::Failed
        }
        Err(_elapsed) => {
            tracing::info!(
                %origin,
                timeout_secs = PREWARM_TIMEOUT.as_secs(),
                elapsed_ms = duration_ms.into_inner(),
                "sampler transport prewarm timed out"
            );
            PrewarmOutcome::TimedOut
        }
    };
    PrewarmReport {
        outcome,
        duration_ms,
        origin: Some(origin),
    }
}
