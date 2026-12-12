//! 共享 HTTP/2 与 HTTP/1.1 传输客户端、有界 LRU 客户端缓存与无锁 origin 预热跟踪器。

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use reqwest::header::{CONNECTION, CONTENT_LENGTH, HeaderValue, TRANSFER_ENCODING};
use reqwest::redirect::Policy;
use reqwest::{Client, ClientBuilder, Response, StatusCode, Version, retry};
use strum::{AsRefStr, IntoStaticStr};
use tokio::time::timeout;
use tracing::field;

use crate::client::configure_proxy;
use crate::endpoint::{Endpoint, MtlsIdentity, error_detail};
use crate::error::TransportError;
use crate::request::DEFAULT_CONNECT_TIMEOUT;
use crate::types::{DurationMs, EndpointUrl};

pub const DEFAULT_POOL_IDLE_TIMEOUT: Duration = Duration::from_secs(90);
pub const DEFAULT_POOL_MAX_IDLE_PER_HOST: usize = 2;
pub const MAX_MTLS_CLIENTS: usize = 16;
pub const PREWARM_TIMEOUT: Duration = Duration::from_secs(15);
pub const PREWARM_DRAIN_CAP_BYTES: usize = 64 * 1024;
pub const MAX_TRACKED_ORIGINS: usize = 32;

const HTTP2_KEEP_ALIVE_INTERVAL: Duration = Duration::from_secs(15);
const HTTP2_KEEP_ALIVE_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_PLAIN_CLIENTS: usize = 16;
const MAX_FIRST_USE_ORIGINS: usize = 32;

static SHARED_H2: OnceLock<Client> = OnceLock::new();
static SHARED_HTTP1: OnceLock<Client> = OnceLock::new();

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

fn build_client(
    mtls: Option<&MtlsIdentity>,
    proxy: Option<&str>,
    force_http1: bool,
    connect_timeout: Duration,
    pool_idle: Duration,
) -> Result<Client, TransportError> {
    let mut b = if force_http1 {
        configure_http1_client(Client::builder(), connect_timeout)
    } else {
        configure_http2_client(Client::builder(), connect_timeout, pool_idle)
    };
    b = configure_proxy(b, proxy)?;
    b = match mtls {
        Some(id) => b.identity(id.to_reqwest_identity()?).https_only(true),
        None => b,
    };
    b.build().map_err(|err| TransportError::InvalidRequest {
        detail: format!("failed to build HTTP client: {}", error_detail(&err)),
    })
}

fn shared_client(force_http1: bool) -> Result<Client, TransportError> {
    let cell = if force_http1 {
        &SHARED_HTTP1
    } else {
        &SHARED_H2
    };
    if let Some(client) = cell.get() {
        return Ok(client.clone());
    }
    let built = build_client(
        None,
        None,
        force_http1,
        DEFAULT_CONNECT_TIMEOUT,
        DEFAULT_POOL_IDLE_TIMEOUT,
    )?;
    Ok(cell.get_or_init(|| built).clone())
}

struct LruClientCache<K> {
    entries: Vec<(K, Client)>,
    cap: usize,
}

impl<K: PartialEq> LruClientCache<K> {
    fn new(cap: usize) -> Self {
        Self {
            entries: Vec::new(),
            cap,
        }
    }

    fn get_or_insert(
        &mut self,
        key: K,
        build: impl FnOnce() -> Result<Client, TransportError>,
    ) -> Result<Client, TransportError> {
        if let Some(pos) = self.entries.iter().position(|(k, _)| *k == key) {
            let entry = self.entries.remove(pos);
            let client = entry.1.clone();
            self.entries.push(entry);
            return Ok(client);
        }
        let client = build()?;
        if self.entries.len() >= self.cap && !self.entries.is_empty() {
            self.entries.remove(0);
        }
        self.entries.push((key, client.clone()));
        Ok(client)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, AsRefStr, IntoStaticStr)]
#[strum(serialize_all = "snake_case")]
#[non_exhaustive]
pub enum PrewarmOutcome {
    SharingDisabled,
    NoOrigin,
    ClientUnavailable,
    AlreadyClaimed,
    TrackerFull,
    Warmed,
    Truncated,
    Failed,
    TimedOut,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PrewarmReport {
    pub outcome: PrewarmOutcome,
    pub duration_ms: DurationMs,
    pub origin: Option<String>,
}

enum WarmState {
    InFlight,
    Warmed(Instant),
}
pub(crate) enum OriginClaimStatus {
    Claimed,
    AlreadyClaimed,
    TrackerFull,
}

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
            self.origins.retain(|_, st| match st {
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
        let (freshness, age_ms) = match self.origins.get(&origin) {
            Some(WarmState::Warmed(at)) => {
                let age = Instant::now().duration_since(*at);
                (
                    if age < idle_window {
                        "warm_fresh"
                    } else {
                        "warm_stale"
                    },
                    Some(i64::try_from(age.as_millis()).unwrap_or(i64::MAX)),
                )
            }
            Some(WarmState::InFlight) => ("warm_pending", None),
            None => ("warm_absent", None),
        };
        let span = tracing::info_span!(parent: None, "sampler.transport_prewarm_first_use", endpoint = field::Empty, freshness = field::Empty, age_at_first_use_ms = field::Empty);
        span.record("endpoint", origin.as_str());
        span.record("freshness", freshness);
        if let Some(age) = age_ms {
            span.record("age_at_first_use_ms", age);
        }
    }
}

pub(crate) struct ResolvedClients {
    pub(crate) primary: Client,
    http1_fallback: Option<Client>,
    pub(crate) primary_is_http1: bool,
    shared_http_pool: bool,
    mtls: Option<Arc<MtlsIdentity>>,
    proxy: Option<Arc<str>>,
    connect_timeout: Duration,
    pool_idle_timeout: Duration,
}

impl ResolvedClients {
    pub(crate) fn client_for(&mut self, use_http1: bool) -> Result<&Client, TransportError> {
        if !use_http1 || self.primary_is_http1 {
            return Ok(&self.primary);
        }
        Ok(match self.http1_fallback {
            Some(ref client) => client,
            None => {
                let client = if self.mtls.is_none()
                    && self.proxy.is_none()
                    && self.shared_http_pool
                    && self.connect_timeout == DEFAULT_CONNECT_TIMEOUT
                {
                    shared_client(true)?
                } else {
                    build_client(
                        self.mtls.as_deref(),
                        self.proxy.as_deref(),
                        true,
                        self.connect_timeout,
                        self.pool_idle_timeout,
                    )?
                };
                self.http1_fallback.insert(client)
            }
        })
    }
}

/// 缓存按连接配置隔离，避免同一源站切换代理时复用之前的连接。
#[derive(PartialEq, Eq)]
struct ClientKey {
    http1: bool,
    timeout: Duration,
    proxy: Option<Arc<str>>,
}

pub(crate) struct TransportRegistry {
    pub(crate) shared_http_pool: bool,
    pub(crate) pool_idle_timeout: Duration,
    plain_cache: LruClientCache<ClientKey>,
    mtls_cache: LruClientCache<([u8; 32], ClientKey)>,
    pub(crate) prewarm: PrewarmTracker,
}

impl TransportRegistry {
    pub(crate) fn new(shared_http_pool: bool) -> Self {
        Self {
            shared_http_pool,
            pool_idle_timeout: DEFAULT_POOL_IDLE_TIMEOUT,
            plain_cache: LruClientCache::new(MAX_PLAIN_CLIENTS),
            mtls_cache: LruClientCache::new(MAX_MTLS_CLIENTS),
            prewarm: PrewarmTracker::default(),
        }
    }

    pub(crate) fn resolve_clients(
        &mut self,
        endpoint: &Endpoint,
        connect_timeout: Duration,
    ) -> Result<ResolvedClients, TransportError> {
        if endpoint.proxy.is_none() {
            self.prewarm
                .note_first_sampling_use(&endpoint.base_url, self.pool_idle_timeout);
        }
        let proxy: Option<Arc<str>> = endpoint.proxy.as_deref().map(Arc::from);
        let key = ClientKey {
            http1: endpoint.force_http1,
            timeout: connect_timeout,
            proxy: proxy.clone(),
        };
        let pool_idle = self.pool_idle_timeout;
        let build = || {
            build_client(
                endpoint.mtls.as_deref(),
                endpoint.proxy.as_deref(),
                endpoint.force_http1,
                connect_timeout,
                pool_idle,
            )
        };
        let primary = match endpoint.mtls.as_deref() {
            Some(id) => self.mtls_cache.get_or_insert((id.digest, key), build)?,
            None if proxy.is_none()
                && self.shared_http_pool
                && connect_timeout == DEFAULT_CONNECT_TIMEOUT =>
            {
                shared_client(endpoint.force_http1)?
            }
            None => self.plain_cache.get_or_insert(key, build)?,
        };
        Ok(ResolvedClients {
            primary,
            http1_fallback: None,
            primary_is_http1: endpoint.force_http1,
            shared_http_pool: self.shared_http_pool,
            mtls: endpoint.mtls.as_ref().map(Arc::clone),
            proxy,
            connect_timeout,
            pool_idle_timeout: pool_idle,
        })
    }

    pub(crate) fn pooled_prewarm_client(&mut self) -> Result<Client, TransportError> {
        if self.shared_http_pool {
            return shared_client(false);
        }
        let key = ClientKey {
            http1: false,
            timeout: DEFAULT_CONNECT_TIMEOUT,
            proxy: None,
        };
        let pool_idle = self.pool_idle_timeout;
        self.plain_cache.get_or_insert(key, || {
            build_client(None, None, false, DEFAULT_CONNECT_TIMEOUT, pool_idle)
        })
    }
}

fn header_ascii<'a>(val: &'a HeaderValue, label: &str) -> Option<&'a str> {
    match val.to_str() {
        Ok(s) => Some(s),
        Err(err) => {
            tracing::debug!(header = label, %err, "non-ASCII prewarm response header");
            None
        }
    }
}

fn http1_connection_is_reusable(response: &Response) -> bool {
    let status = response.status();
    let self_defined = if status.is_informational()
        || matches!(status, StatusCode::NO_CONTENT | StatusCode::NOT_MODIFIED)
    {
        true
    } else {
        let mut te = response
            .headers()
            .get_all(TRANSFER_ENCODING)
            .iter()
            .peekable();
        if te.peek().is_some() {
            let mut last: Option<&str> = None;
            for val in te {
                let Some(text) = header_ascii(val, "transfer-encoding") else {
                    return false;
                };
                for tok in text.split(',').map(str::trim).filter(|s| !s.is_empty()) {
                    last = Some(tok);
                }
            }
            last.is_some_and(|c| c.eq_ignore_ascii_case("chunked"))
        } else {
            response.headers().contains_key(CONTENT_LENGTH)
        }
    };
    if !self_defined {
        return false;
    }
    let mut keep_alive = false;
    for val in response.headers().get_all(CONNECTION) {
        if let Some(text) = header_ascii(val, "connection") {
            for tok in text.split(',').map(str::trim) {
                if tok.eq_ignore_ascii_case("close") {
                    return false;
                }
                if tok.eq_ignore_ascii_case("keep-alive") {
                    keep_alive = true;
                }
            }
        }
    }
    response.version() != Version::HTTP_10 || keep_alive
}

async fn dial_and_drain(
    client: &Client,
    origin: &str,
) -> reqwest::Result<(StatusCode, PrewarmOutcome)> {
    let mut resp = client.get(origin).send().await?;
    let status = resp.status();
    let h2 = resp.version() >= Version::HTTP_2;
    if !h2 && !http1_connection_is_reusable(&resp) {
        return Ok((status, PrewarmOutcome::Failed));
    }
    let mut drained = 0usize;
    while let Some(chunk) = resp.chunk().await? {
        drained += chunk.len();
        if drained > PREWARM_DRAIN_CAP_BYTES {
            return Ok((
                status,
                if h2 {
                    PrewarmOutcome::Warmed
                } else {
                    PrewarmOutcome::Truncated
                },
            ));
        }
    }
    Ok((status, PrewarmOutcome::Warmed))
}

pub(crate) async fn run_prewarm_dial(client: Client, origin: String) -> PrewarmReport {
    let started = Instant::now();
    let result = timeout(PREWARM_TIMEOUT, dial_and_drain(&client, &origin)).await;
    let duration_ms =
        DurationMs::from(u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX));
    let outcome = match result {
        Ok(Ok((status, outcome))) => {
            tracing::info!(%origin, %status, outcome = outcome.as_ref(), elapsed_ms = duration_ms.into_inner(), "sampler transport prewarm finished");
            outcome
        }
        Ok(Err(error)) => {
            tracing::info!(%origin, %error, elapsed_ms = duration_ms.into_inner(), "sampler transport prewarm failed");
            PrewarmOutcome::Failed
        }
        Err(_elapsed) => {
            tracing::info!(%origin, timeout_secs = PREWARM_TIMEOUT.as_secs(), elapsed_ms = duration_ms.into_inner(), "sampler transport prewarm timed out");
            PrewarmOutcome::TimedOut
        }
    };
    PrewarmReport {
        outcome,
        duration_ms,
        origin: Some(origin),
    }
}
