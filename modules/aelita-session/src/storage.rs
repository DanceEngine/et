//! 单会话磁盘文件原子读写：`context.json` 与 `meta.json` 双文件存储。

use std::io::{self, ErrorKind};
use std::path::PathBuf;
#[cfg(windows)]
use std::time::Duration;

use aelita_absolute_path::AbsolutePathBuf;
use aelita_types::context::Context;
use thiserror::Error;
use tokio::fs::{self, OpenOptions};
use tokio::io::AsyncWriteExt;
#[cfg(windows)]
use tokio::time::sleep;
use uuid::Uuid;

use crate::data::SessionMeta;
use crate::paths::SessionPaths;

#[cfg(windows)]
const WINDOWS_REPLACE_MAX_ATTEMPTS: usize = 6;
#[cfg(windows)]
const WINDOWS_REPLACE_BASE_DELAY_MS: u64 = 2;

/// 单会话双文件存储错误（C5：`thiserror::Error`）。
#[derive(Debug, Error)]
pub enum SessionStorageError {
    #[error("invalid session storage path `{path}`: {source}")]
    InvalidPath {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("session storage file already exists: `{path}`")]
    AlreadyExists { path: PathBuf },
    #[error("session storage file not found: `{path}`")]
    NotFound { path: PathBuf },
    #[error("session storage I/O failed during {op} on `{path}`: {source}")]
    Io {
        op: &'static str,
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("failed to serialize session {kind}: {source}")]
    Serialize {
        kind: &'static str,
        #[source]
        source: serde_json::Error,
    },
    #[error("failed to deserialize session {kind} from `{path}`: {source}")]
    Deserialize {
        kind: &'static str,
        path: PathBuf,
        #[source]
        source: serde_json::Error,
    },
}

/// 确认目标路径下 `meta.json` 与 `context.json` 均不存在，防止覆盖已有会话。
pub async fn ensure_session_not_exists(paths: &SessionPaths) -> Result<(), SessionStorageError> {
    for target in [&paths.meta, &paths.context] {
        let exists = fs::try_exists(target.as_path()).await.map_err(|source| {
            SessionStorageError::Io {
                op: "try_exists",
                path: target.to_path_buf(),
                source,
            }
        })?;
        if exists {
            return Err(SessionStorageError::AlreadyExists {
                path: target.to_path_buf(),
            });
        }
    }
    Ok(())
}

/// 原子写入 `context.json`（临时文件 → `sync_data` → 原子替换）。
pub async fn save_context_atomic(
    paths: &SessionPaths,
    context: &Context,
) -> Result<(), SessionStorageError> {
    let bytes = serde_json::to_vec(context).map_err(|source| SessionStorageError::Serialize {
        kind: "context",
        source,
    })?;
    write_file_atomic(&paths.dir, &paths.context, "context", &bytes).await
}

/// 原子写入 `meta.json`（临时文件 → `sync_data` → 原子替换）。
pub async fn save_meta_atomic(
    paths: &SessionPaths,
    meta: &SessionMeta,
) -> Result<(), SessionStorageError> {
    let bytes = serde_json::to_vec_pretty(meta).map_err(|source| SessionStorageError::Serialize {
        kind: "meta",
        source,
    })?;
    write_file_atomic(&paths.dir, &paths.meta, "meta", &bytes).await
}

/// 固定顺序原子落盘：先 `context.json`，再 `meta.json`，确保 `meta.json` 永不超前。
pub async fn save_session_atomic(
    paths: &SessionPaths,
    meta: &SessionMeta,
    context: &Context,
) -> Result<(), SessionStorageError> {
    save_context_atomic(paths, context).await?;
    save_meta_atomic(paths, meta).await
}

/// 读取并反序列化 `meta.json`。
pub async fn load_meta(paths: &SessionPaths) -> Result<SessionMeta, SessionStorageError> {
    let bytes = read_file_bytes(&paths.meta).await?;
    serde_json::from_slice(&bytes).map_err(|source| SessionStorageError::Deserialize {
        kind: "meta",
        path: paths.meta.to_path_buf(),
        source,
    })
}

/// 读取并反序列化 `context.json`。
pub async fn load_context(paths: &SessionPaths) -> Result<Context, SessionStorageError> {
    let bytes = read_file_bytes(&paths.context).await?;
    serde_json::from_slice(&bytes).map_err(|source| SessionStorageError::Deserialize {
        kind: "context",
        path: paths.context.to_path_buf(),
        source,
    })
}

/// 读取完整会话双文件（`meta.json` + `context.json`）。
pub async fn load_session(
    paths: &SessionPaths,
) -> Result<(SessionMeta, Context), SessionStorageError> {
    let meta = load_meta(paths).await?;
    let context = load_context(paths).await?;
    Ok((meta, context))
}

async fn read_file_bytes(path: &AbsolutePathBuf) -> Result<Vec<u8>, SessionStorageError> {
    #[cfg(windows)]
    {
        let mut attempt = 0_usize;
        loop {
            match fs::read(path.as_path()).await {
                Ok(bytes) => return Ok(bytes),
                Err(source) if source.kind() == ErrorKind::NotFound => {
                    return Err(SessionStorageError::NotFound {
                        path: path.to_path_buf(),
                    });
                }
                Err(source)
                    if is_windows_sharing_transient(&source)
                        && attempt + 1 < WINDOWS_REPLACE_MAX_ATTEMPTS =>
                {
                    let delay_ms = WINDOWS_REPLACE_BASE_DELAY_MS
                        .saturating_mul(1_u64 << attempt.min(4));
                    sleep(Duration::from_millis(delay_ms)).await;
                    attempt += 1;
                }
                Err(source) => {
                    return Err(SessionStorageError::Io {
                        op: "read",
                        path: path.to_path_buf(),
                        source,
                    });
                }
            }
        }
    }

    #[cfg(not(windows))]
    {
        fs::read(path.as_path()).await.map_err(|source| {
            if source.kind() == ErrorKind::NotFound {
                SessionStorageError::NotFound {
                    path: path.to_path_buf(),
                }
            } else {
                SessionStorageError::Io {
                    op: "read",
                    path: path.to_path_buf(),
                    source,
                }
            }
        })
    }
}

async fn write_file_atomic(
    dir: &AbsolutePathBuf,
    dest: &AbsolutePathBuf,
    prefix: &'static str,
    bytes: &[u8],
) -> Result<(), SessionStorageError> {
    fs::create_dir_all(dir.as_path())
        .await
        .map_err(|source| SessionStorageError::Io {
            op: "create_dir_all",
            path: dir.to_path_buf(),
            source,
        })?;

    let tmp_name = format!(".{prefix}.{}.tmp", Uuid::new_v4().simple());
    let tmp = dir.join(tmp_name);

    let write_res: Result<(), SessionStorageError> = async {
        let mut file = OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(tmp.as_path())
            .await
            .map_err(|source| SessionStorageError::Io {
                op: "create_tmp",
                path: tmp.to_path_buf(),
                source,
            })?;
        file.write_all(bytes)
            .await
            .map_err(|source| SessionStorageError::Io {
                op: "write_tmp",
                path: tmp.to_path_buf(),
                source,
            })?;
        file.sync_data()
            .await
            .map_err(|source| SessionStorageError::Io {
                op: "sync_tmp",
                path: tmp.to_path_buf(),
                source,
            })?;
        // 显式关闭句柄，确保 Windows 上重命名不冲突。
        drop(file);
        replace_file(&tmp, dest).await
    }
    .await;

    if write_res.is_err()
        && let Err(cleanup_err) = fs::remove_file(tmp.as_path()).await
        && cleanup_err.kind() != ErrorKind::NotFound
    {
        tracing::warn!(
            path = %tmp.display(),
            error = %cleanup_err,
            "failed to remove temporary session file after atomic write error"
        );
    }
    write_res
}

async fn replace_file(
    tmp: &AbsolutePathBuf,
    dest: &AbsolutePathBuf,
) -> Result<(), SessionStorageError> {
    #[cfg(windows)]
    {
        let mut attempt = 0_usize;
        loop {
            match fs::rename(tmp.as_path(), dest.as_path()).await {
                Ok(()) => return Ok(()),
                Err(source)
                    if is_windows_sharing_transient(&source)
                        && attempt + 1 < WINDOWS_REPLACE_MAX_ATTEMPTS =>
                {
                    let delay_ms = WINDOWS_REPLACE_BASE_DELAY_MS
                        .saturating_mul(1_u64 << attempt.min(4));
                    sleep(Duration::from_millis(delay_ms)).await;
                    attempt += 1;
                }
                Err(source) => {
                    return Err(SessionStorageError::Io {
                        op: "rename",
                        path: dest.to_path_buf(),
                        source,
                    });
                }
            }
        }
    }

    #[cfg(not(windows))]
    {
        fs::rename(tmp.as_path(), dest.as_path())
            .await
            .map_err(|source| SessionStorageError::Io {
                op: "rename",
                path: dest.to_path_buf(),
                source,
            })
    }
}

#[cfg(windows)]
fn is_windows_sharing_transient(err: &io::Error) -> bool {
    matches!(
        err.kind(),
        ErrorKind::PermissionDenied | ErrorKind::AlreadyExists
    ) || matches!(err.raw_os_error(), Some(5 | 32 | 33 | 183))
}
