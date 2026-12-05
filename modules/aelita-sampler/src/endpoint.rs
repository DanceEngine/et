//! 模型端点配置、鉴权方案、凭据源与 mTLS 客户端身份加载。

use std::collections::HashSet;
use std::error::Error as StdError;
use std::fmt::{self, Debug, Formatter};
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use blake3::Hasher;
use bytes::Bytes;
use indexmap::IndexMap;
use reqwest::Identity;
use serde::{Deserialize, Serialize};
use tokio::sync::{mpsc, oneshot};
use url::Url;

use crate::error::{CredentialError, TransportError};
use crate::types::{EndpointUrl, SecretToken};

pub const MAX_MTLS_IDENTITY_FILE_BYTES: u64 = 1024 * 1024;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AuthScheme {
    #[default]
    Bearer,
    XApiKey,
}

#[derive(Debug)]
pub struct CredentialFetch {
    pub reply: oneshot::Sender<Result<Option<SecretToken>, CredentialError>>,
}

#[derive(Debug, Clone)]
pub enum CredentialSource {
    None,
    Static(SecretToken),
    Dynamic(mpsc::Sender<CredentialFetch>),
}

impl CredentialSource {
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

#[derive(Clone, PartialEq, Eq)]
pub struct MtlsIdentity {
    pub identity_pem: Bytes,
    pub digest: [u8; 32],
}

impl Debug for MtlsIdentity {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_struct("MtlsIdentity")
            .field("digest_prefix", &hex_prefix(&self.digest))
            .finish_non_exhaustive()
    }
}

fn invalid_req(detail: String) -> TransportError {
    TransportError::InvalidRequest { detail }
}

impl MtlsIdentity {
    pub fn from_pem_parts(cert_pem: &[u8], key_pem: &[u8]) -> Result<Self, TransportError> {
        if cert_pem.len() as u64 > MAX_MTLS_IDENTITY_FILE_BYTES
            || key_pem.len() as u64 > MAX_MTLS_IDENTITY_FILE_BYTES
        {
            return Err(invalid_req(format!(
                "mTLS identity PEM exceeds the {MAX_MTLS_IDENTITY_FILE_BYTES} byte limit"
            )));
        }
        let mut hasher = Hasher::new();
        for part in [cert_pem, key_pem] {
            hasher.update(&(part.len() as u64).to_le_bytes());
            hasher.update(part);
        }
        let digest = *hasher.finalize().as_bytes();
        let mut combined = Vec::with_capacity(cert_pem.len() + key_pem.len() + 1);
        combined.extend_from_slice(cert_pem);
        if !combined.ends_with(b"\n") {
            combined.push(b'\n');
        }
        combined.extend_from_slice(key_pem);
        let _validated = Identity::from_pem(&combined)
            .map_err(|e| invalid_req(format!("invalid mTLS PEM identity: {}", error_detail(&e))))?;
        Ok(Self {
            identity_pem: Bytes::from(combined),
            digest,
        })
    }

    pub fn from_cert_dir(cert_dir: &Path) -> Result<Self, TransportError> {
        let (cert_path, key_path) = identity_paths(cert_dir)?;
        let cert_pem = read_identity_file(&cert_path)?;
        let key_pem = read_identity_file(&key_path)?;
        Self::from_pem_parts(&cert_pem, &key_pem).map_err(|e| {
            invalid_req(format!(
                "invalid mTLS identity from '{}' and '{}': {e}",
                cert_path.display(),
                key_path.display()
            ))
        })
    }

    pub fn to_reqwest_identity(&self) -> Result<Identity, TransportError> {
        Identity::from_pem(&self.identity_pem).map_err(|e| {
            invalid_req(format!(
                "failed to parse mTLS identity PEM: {}",
                error_detail(&e)
            ))
        })
    }
}

#[derive(Debug, Clone)]
pub struct Endpoint {
    pub base_url: EndpointUrl,
    pub query_params: IndexMap<String, String>,
    pub auth_scheme: AuthScheme,
    pub credential: CredentialSource,
    pub mtls: Option<Arc<MtlsIdentity>>,
    pub force_http1: bool,
    pub default_headers: Vec<(String, String)>,
}

impl Endpoint {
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

    pub fn resolve_url(&self, relative_path: &str) -> Result<String, TransportError> {
        let trimmed_base = self.base_url.as_str().trim_end_matches('/');
        let suffix = if relative_path.is_empty() {
            String::new()
        } else if relative_path.starts_with('/') {
            relative_path.to_owned()
        } else {
            format!("/{relative_path}")
        };
        if self.query_params.is_empty() && !trimmed_base.contains('?') {
            return Ok(format!("{trimmed_base}{suffix}"));
        }
        let mut url = Url::parse(trimmed_base)
            .map_err(|e| invalid_req(format!("invalid base_url '{trimmed_base}': {e}")))?;
        let overridden: HashSet<&str> = self.query_params.keys().map(String::as_str).collect();
        let kept: Vec<(String, String)> = url
            .query_pairs()
            .filter(|(k, _)| !overridden.contains(k.as_ref()))
            .map(|(k, v)| (k.into_owned(), v.into_owned()))
            .collect();
        let prefix = trimmed_base
            .split_once('?')
            .map_or(trimmed_base, |(b, _)| b)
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
        Ok(match url.query() {
            Some(q) => format!("{prefix}{suffix}?{q}"),
            None => format!("{prefix}{suffix}"),
        })
    }
}

fn hex_prefix(digest: &[u8; 32]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(16);
    for &byte in digest.iter().take(8) {
        if let (Some(&hi), Some(&lo)) = (
            HEX.get(usize::from(byte >> 4)),
            HEX.get(usize::from(byte & 0x0f)),
        ) {
            out.push(char::from(hi));
            out.push(char::from(lo));
        }
    }
    out
}

fn identity_paths(cert_dir: &Path) -> Result<(PathBuf, PathBuf), TransportError> {
    let (client_cert, client_key) = (cert_dir.join("client.crt"), cert_dir.join("client.key"));
    let inspect = |p: &Path| {
        p.try_exists().map_err(|e| {
            invalid_req(format!(
                "failed to inspect mTLS identity file '{}': {}",
                p.display(),
                error_detail(&e)
            ))
        })
    };
    if inspect(&client_cert)? || inspect(&client_key)? {
        Ok((client_cert, client_key))
    } else {
        Ok((cert_dir.join("tls.crt"), cert_dir.join("tls.key")))
    }
}

fn read_identity_file(path: &Path) -> Result<Vec<u8>, TransportError> {
    let file = File::open(path).map_err(|e| {
        invalid_req(format!(
            "failed to open mTLS identity file '{}': {}",
            path.display(),
            error_detail(&e)
        ))
    })?;
    let mut bytes = Vec::new();
    file.take(MAX_MTLS_IDENTITY_FILE_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| {
            invalid_req(format!(
                "failed to read mTLS identity file '{}': {}",
                path.display(),
                error_detail(&e)
            ))
        })?;
    if bytes.len() as u64 > MAX_MTLS_IDENTITY_FILE_BYTES {
        return Err(invalid_req(format!(
            "mTLS identity file '{}' exceeds the {MAX_MTLS_IDENTITY_FILE_BYTES} byte limit",
            path.display()
        )));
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
