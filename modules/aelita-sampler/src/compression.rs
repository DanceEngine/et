//! 请求体按需 Zstd 压缩（基于 `Bytes` 零拷贝共享卸载至阻塞线程池，失败回退原始明文）。

use std::io;
use std::time::Instant;

use bytes::Bytes;
use tokio::task::spawn_blocking;

use crate::request::RequestCompression;

/// 触发 Zstd 压缩的最小请求体字节数（64 KiB）。
pub const MIN_COMPRESS_BYTES: usize = 64 * 1024;

/// 压缩级别 3：兼顾压缩比与编码延迟。
const ZSTD_LEVEL: i32 = 3;

/// 达到 1 MiB 以上时卸载至 `spawn_blocking` 避免阻塞异步工作线程。
const OFFLOAD_COMPRESS_BYTES: usize = 1024 * 1024;

/// 判定给定配置与请求体大小是否需要执行 Zstd 压缩。
#[must_use]
pub fn should_compress(config: RequestCompression, body_len: usize) -> bool {
    config == RequestCompression::Zstd && body_len >= MIN_COMPRESS_BYTES
}

/// 按需对请求体 `Bytes` 执行 Zstd 压缩；未达阈值或压缩失败时原样归还原始 `Bytes`。
pub async fn maybe_compress_bytes(config: RequestCompression, body: Bytes) -> (Bytes, bool) {
    if !should_compress(config, body.len()) {
        return (body, false);
    }

    let result = if body.len() >= OFFLOAD_COMPRESS_BYTES {
        let shared = body.clone();
        match spawn_blocking(move || zstd_compress(&shared)).await {
            Ok(res) => res,
            Err(join_err) => Err(io::Error::other(join_err)),
        }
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
