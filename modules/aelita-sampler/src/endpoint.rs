//! 模型端点配置、鉴权方案、凭据源与 mTLS 客户端身份加载。

use std::collections::HashSet;
use std::error::Error as StdError;
use std::fmt::{self, Debug, Formatter};
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use bytes::Bytes;
use indexmap::IndexMap;
use reqwest::Identity;
use serde::{Deserialize, Serialize};
use tokio::sync::{mpsc, oneshot};
use url::Url;

use crate::error::{CredentialError, TransportError};
use crate::types::{EndpointUrl, SecretToken};

/// 单个 mTLS 证书或私钥文件允许的最大字节数（1 MiB）。
pub const MAX_MTLS_IDENTITY_FILE_BYTES: u64 = 1024 * 1024;

/// HTTP 鉴权头格式（与具体模型协议正交）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AuthScheme {
    /// `Authorization: Bearer <token>`。
    #[default]
    Bearer,
    /// `x-api-key: <token>`。
    XApiKey,
}

/// 动态凭据索取邮件（Actor-Mail 模式）。
#[derive(Debug)]
pub struct CredentialFetch {
    /// 凭据提供方用于回传本次有效凭据或错误的单次回执通道。
    pub reply: oneshot::Sender<Result<Option<SecretToken>, CredentialError>>,
}

/// 凭据来源：零 `dyn` 扩展口，支持匿名、静态令牌或按次邮箱异步刷新。
#[derive(Debug, Clone)]
pub enum CredentialSource {
    /// 不附带任何认证头（适用于本地或内网免鉴权推理服务）。
    None,
    /// 静态认证令牌。
    Static(SecretToken),
    /// 每次 HTTP 尝试发包前经邮箱通道异步索取最新令牌。
    Dynamic(mpsc::Sender<CredentialFetch>),
}

impl CredentialSource {
    /// 为本次 HTTP 尝试解析有效凭据；`Dynamic` 源每次调用均触发一次异步刷新。
    pub async fn resolve(&self) -> Result<Option<SecretToken>, CredentialError> {
        match self {
            Self::None => Ok(None),
            Self::Static(token) => Ok(Some(token.clone())),
            Self::Dynamic(sender) => {
                let (reply_tx, reply_rx) = oneshot::channel();
                sender
                    .send(CredentialFetch { reply: reply_tx })
                    .await
                    .map_err(|err| {
                        tracing::debug!(%err, "credential provider channel closed");
                        CredentialError::ChannelClosed
                    })?;
                reply_rx.await.map_err(|err| {
                    tracing::debug!(%err, "credential provider dropped reply channel");
                    CredentialError::ReplyDropped
                })?
            }
        }
    }
}

/// 预校验的 mTLS 客户端身份载荷（含 BLAKE3 内容摘要作为无锁缓存键）。
#[derive(Clone, PartialEq, Eq)]
pub struct MtlsIdentity {
    /// 拼接后的证书与私钥 PEM 字节。
    pub identity_pem: Bytes,
    /// 按长度分界计算的 `(cert_pem, key_pem)` BLAKE3-256 摘要。
    pub digest: [u8; 32],
}

impl Debug for MtlsIdentity {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_struct("MtlsIdentity")
            .field("digest_prefix", &hex_prefix(&self.digest))
            .finish_non_exhaustive()
    }
}

impl MtlsIdentity {
    /// 由内存中的 PEM 证书与私钥字节构建并校验 mTLS 身份。
    pub fn from_pem_parts(cert_pem: &[u8], key_pem: &[u8]) -> Result<Self, TransportError> {
        if cert_pem.len() as u64 > MAX_MTLS_IDENTITY_FILE_BYTES
            || key_pem.len() as u64 > MAX_MTLS_IDENTITY_FILE_BYTES
        {
            return Err(TransportError::InvalidRequest {
                detail: format!(
                    "mTLS identity PEM exceeds the {MAX_MTLS_IDENTITY_FILE_BYTES} byte limit"
                ),
            });
        }
        let digest = compute_identity_digest(cert_pem, key_pem);
        let mut combined = Vec::with_capacity(cert_pem.len() + key_pem.len() + 1);
        combined.extend_from_slice(cert_pem);
        if !combined.ends_with(b"\n") {
            combined.push(b'\n');
        }
        combined.extend_from_slice(key_pem);

        let _validated =
            Identity::from_pem(&combined).map_err(|err| TransportError::InvalidRequest {
                detail: format!("invalid mTLS PEM identity: {}", error_detail(&err)),
            })?;

        Ok(Self {
            identity_pem: Bytes::from(combined),
            digest,
        })
    }

    /// 从证书目录加载 `client.crt`/`client.key`（若均不存在则回退 `tls.crt`/`tls.key`）。
    pub fn from_cert_dir(cert_dir: &Path) -> Result<Self, TransportError> {
        let (cert_path, key_path) = identity_paths(cert_dir)?;
        let cert_pem = read_identity_file(&cert_path)?;
        let key_pem = read_identity_file(&key_path)?;
        Self::from_pem_parts(&cert_pem, &key_pem).map_err(|err| TransportError::InvalidRequest {
            detail: format!(
                "invalid mTLS identity from '{}' and '{}': {err}",
                cert_path.display(),
                key_path.display()
            ),
        })
    }

    /// 构造供 `reqwest::ClientBuilder::identity` 使用的 [`Identity`]。
    pub fn to_reqwest_identity(&self) -> Result<Identity, TransportError> {
        Identity::from_pem(&self.identity_pem).map_err(|err| TransportError::InvalidRequest {
            detail: format!("failed to parse mTLS identity PEM: {}", error_detail(&err)),
        })
    }
}

/// 模型端点配置：`AgentLoop` 仅以 `Arc<Endpoint>` 持有，不接触内部凭据。
#[derive(Debug, Clone)]
pub struct Endpoint {
    /// 端点基础 URL（如 `https://api.openai.com/v1`）。
    pub base_url: EndpointUrl,
    /// 折叠至每次请求 URL 的查询参数（覆盖 base_url 中同名参数）。
    pub query_params: IndexMap<String, String>,
    /// 鉴权请求头格式。
    pub auth_scheme: AuthScheme,
    /// 凭据来源。
    pub credential: CredentialSource,
    /// 可选 mTLS 客户端身份。
    pub mtls: Option<Arc<MtlsIdentity>>,
    /// 是否强制使用无池 HTTP/1.1 客户端。
    pub force_http1: bool,
    /// 端点级静态默认请求头（不含认证头）。
    pub default_headers: Vec<(String, String)>,
}

impl Endpoint {
    /// 构造最小可用的端点配置。
    #[must_use]
    pub fn new(
        base_url: EndpointUrl,
        auth_scheme: AuthScheme,
        credential: CredentialSource,
    ) -> Self {
        Self {
            base_url,
            query_params: IndexMap::new(),
            auth_scheme,
            credential,
            mtls: None,
            force_http1: false,
            default_headers: Vec::new(),
        }
    }

    /// 将相对路径与 `query_params` 折叠为完整请求 URL。
    pub fn resolve_url(&self, relative_path: &str) -> Result<String, TransportError> {
        let trimmed_base = self.base_url.as_str().trim_end_matches('/');
        let normalized_suffix = if relative_path.is_empty() {
            String::new()
        } else if relative_path.starts_with('/') {
            relative_path.to_owned()
        } else {
            format!("/{relative_path}")
        };

        if self.query_params.is_empty() && !trimmed_base.contains('?') {
            return Ok(format!("{trimmed_base}{normalized_suffix}"));
        }

        let mut url = Url::parse(trimmed_base).map_err(|err| TransportError::InvalidRequest {
            detail: format!("invalid base_url '{trimmed_base}': {err}"),
        })?;
        let overridden: HashSet<&str> = self.query_params.keys().map(String::as_str).collect();
        let kept: Vec<(String, String)> = url
            .query_pairs()
            .filter(|(k, _)| !overridden.contains(k.as_ref()))
            .map(|(k, v)| (k.into_owned(), v.into_owned()))
            .collect();
        let prefix = trimmed_base
            .split_once('?')
            .map_or(trimmed_base, |(base, _)| base)
            .trim_end_matches('/');
        {
            let mut pairs = url.query_pairs_mut();
            pairs.clear();
            for (k, v) in &kept {
                pairs.append_pair(k, v);
            }
            for (k, v) in &self.query_params {
                pairs.append_pair(k, v);
            }
        }
        match url.query() {
            Some(query) => Ok(format!("{prefix}{normalized_suffix}?{query}")),
            None => Ok(format!("{prefix}{normalized_suffix}")),
        }
    }
}

fn compute_identity_digest(cert_pem: &[u8], key_pem: &[u8]) -> [u8; 32] {
    let mut hasher = blake3::Hasher::new();
    hasher.update(&(cert_pem.len() as u64).to_le_bytes());
    hasher.update(cert_pem);
    hasher.update(&(key_pem.len() as u64).to_le_bytes());
    hasher.update(key_pem);
    *hasher.finalize().as_bytes()
}

fn hex_prefix(digest: &[u8; 32]) -> String {
    let mut out = String::with_capacity(16);
    for byte in digest.iter().take(8) {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

fn identity_paths(cert_dir: &Path) -> Result<(PathBuf, PathBuf), TransportError> {
    let client_cert = cert_dir.join("client.crt");
    let client_key = cert_dir.join("client.key");
    let has_client_cert = try_path_exists(&client_cert)?;
    let has_client_key = try_path_exists(&client_key)?;
    if has_client_cert || has_client_key {
        Ok((client_cert, client_key))
    } else {
        Ok((cert_dir.join("tls.crt"), cert_dir.join("tls.key")))
    }
}

fn try_path_exists(path: &Path) -> Result<bool, TransportError> {
    path.try_exists()
        .map_err(|err| TransportError::InvalidRequest {
            detail: format!(
                "failed to inspect mTLS identity file '{}': {}",
                path.display(),
                error_detail(&err)
            ),
        })
}

fn read_identity_file(path: &Path) -> Result<Vec<u8>, TransportError> {
    let file = File::open(path).map_err(|err| TransportError::InvalidRequest {
        detail: format!(
            "failed to open mTLS identity file '{}': {}",
            path.display(),
            error_detail(&err)
        ),
    })?;
    let mut bytes = Vec::new();
    file.take(MAX_MTLS_IDENTITY_FILE_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|err| TransportError::InvalidRequest {
            detail: format!(
                "failed to read mTLS identity file '{}': {}",
                path.display(),
                error_detail(&err)
            ),
        })?;
    if bytes.len() as u64 > MAX_MTLS_IDENTITY_FILE_BYTES {
        return Err(TransportError::InvalidRequest {
            detail: format!(
                "mTLS identity file '{}' exceeds the {MAX_MTLS_IDENTITY_FILE_BYTES} byte limit",
                path.display()
            ),
        });
    }
    Ok(bytes)
}

pub(crate) fn error_detail(error: &dyn StdError) -> String {
    let mut detail = error.to_string();
    let mut source = error.source();
    while let Some(cause) = source {
        detail.push_str(": ");
        detail.push_str(&cause.to_string());
        source = cause.source();
    }
    detail
}
