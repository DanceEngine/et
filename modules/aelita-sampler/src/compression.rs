//! 请求体按需 Zstd 压缩（大载荷卸载阻塞线程池，失败回退明文）。

use std::io::{self, Error as IoError};
use std::time::Instant;

use bytes::Bytes;
use tokio::task::spawn_blocking;

use crate::request::RequestCompression;

pub const MIN_COMPRESS_BYTES: usize = 64 * 1024;
const ZSTD_LEVEL: i32 = 3;
const OFFLOAD_COMPRESS_BYTES: usize = 1024 * 1024;

#[must_use]
pub fn should_compress(config: RequestCompression, body_len: usize) -> bool {
    config == RequestCompression::Zstd && body_len >= MIN_COMPRESS_BYTES
}

pub async fn maybe_compress_bytes(config: RequestCompression, body: Bytes) -> (Bytes, bool) {
    if !should_compress(config, body.len()) {
        return (body, false);
    }
    let result = if body.len() >= OFFLOAD_COMPRESS_BYTES {
        let shared = body.clone();
        spawn_blocking(move || zstd_compress(&shared))
            .await
            .unwrap_or_else(|e| Err(IoError::other(e)))
    } else {
        zstd_compress(&body)
    };
    match result {
        Ok(compressed) => (Bytes::from(compressed), true),
        Err(error) => {
            tracing::warn!(%error, "zstd request compression failed; sending plain payload");
            (body, false)
        }
    }
}

fn zstd_compress(raw: &[u8]) -> io::Result<Vec<u8>> {
    let started = Instant::now();
    let compressed = zstd::encode_all(raw, ZSTD_LEVEL)?;
    tracing::info!(
        pre_compression_bytes = raw.len(),
        post_compression_bytes = compressed.len(),
        compression_duration_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
        "compressed request body with zstd"
    );
    Ok(compressed)
}
