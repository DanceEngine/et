//! `Session` 持久化存储（`spawn_blocking` 非阻塞 I/O、`sync_data` 刷盘、原子替换与 `hard_link` 防覆写）。

use std::fs::{self, File, OpenOptions};
use std::io::{self, ErrorKind, Write};
use std::path::PathBuf;
use std::process;
use std::sync::atomic::{AtomicU64, Ordering};
#[cfg(windows)]
use std::time::Duration;

use aelita_absolute_path::AbsolutePathBuf;
use aelita_types::context::Context;
use serde::Serialize;
use serde::de::DeserializeOwned;
use thiserror::Error;
use tokio::task::spawn_blocking;
#[cfg(windows)]
use tokio::time::sleep;

use crate::data::SessionMeta;
use crate::paths::SessionPaths;

static TMP_SEQ: AtomicU64 = AtomicU64::new(1);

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

fn io_err(op: &'static str, path: &AbsolutePathBuf, source: io::Error) -> SessionStorageError {
    SessionStorageError::Io {
        op,
        path: path.to_path_buf(),
        source,
    }
}

async fn run_blocking<T: Send + 'static>(
    op: &'static str,
    path: &AbsolutePathBuf,
    f: impl FnOnce() -> Result<T, SessionStorageError> + Send + 'static,
) -> Result<T, SessionStorageError> {
    match spawn_blocking(f).await {
        Ok(res) => res,
        Err(err) => Err(io_err(op, path, io::Error::other(err))),
    }
}

pub async fn ensure_session_not_exists(paths: &SessionPaths) -> Result<(), SessionStorageError> {
    let meta = paths.meta.clone();
    let context = paths.context.clone();
    run_blocking("try_exists", &paths.dir, move || {
        for target in [&meta, &context] {
            if target
                .as_path()
                .try_exists()
                .map_err(|e| io_err("try_exists", target, e))?
            {
                return Err(SessionStorageError::AlreadyExists {
                    path: target.to_path_buf(),
                });
            }
        }
        Ok(())
    })
    .await
}

pub async fn save_context_atomic(
    paths: &SessionPaths,
    ctx: &Context,
) -> Result<(), SessionStorageError> {
    write_json_atomic(&paths.dir, &paths.context, "context", ctx).await
}

pub async fn save_meta_atomic(
    paths: &SessionPaths,
    meta: &SessionMeta,
) -> Result<(), SessionStorageError> {
    write_json_atomic(&paths.dir, &paths.meta, "meta", meta).await
}

pub async fn save_session_atomic(
    paths: &SessionPaths,
    meta: &SessionMeta,
    ctx: &Context,
) -> Result<(), SessionStorageError> {
    write_json_atomic(&paths.dir, &paths.context, "context", ctx).await?;
    write_json_atomic(&paths.dir, &paths.meta, "meta", meta).await
}

/// 原子创建全新会话双文件（先 `context.json` 后 `meta.json`，`hard_link` 内核级互斥防并发覆写）。
pub(crate) async fn save_new_session_atomic(
    paths: &SessionPaths,
    meta: &SessionMeta,
    ctx: &Context,
) -> Result<(), SessionStorageError> {
    let ctx_bytes = serde_json::to_vec(ctx).map_err(|source| SessionStorageError::Serialize {
        kind: "context",
        source,
    })?;
    let meta_bytes = serde_json::to_vec(meta).map_err(|source| SessionStorageError::Serialize {
        kind: "meta",
        source,
    })?;
    let owned = paths.clone();
    run_blocking("create_session", &paths.dir, move || {
        let ctx_tmp = next_tmp_path(&owned.dir, "context");
        let meta_tmp = next_tmp_path(&owned.dir, "meta");
        let res = (|| {
            write_synced_tmp(&owned.dir, &ctx_tmp, &ctx_bytes)?;
            write_synced_tmp(&owned.dir, &meta_tmp, &meta_bytes)?;
            commit_new_file(&ctx_tmp, &owned.context)?;
            if let Err(err) = commit_new_file(&meta_tmp, &owned.meta) {
                remove_file_best_effort(&owned.context);
                return Err(err);
            }
            Ok(())
        })();
        remove_file_best_effort(&ctx_tmp);
        remove_file_best_effort(&meta_tmp);
        res
    })
    .await
}

async fn load_json<T: DeserializeOwned>(
    path: &AbsolutePathBuf,
    kind: &'static str,
) -> Result<T, SessionStorageError> {
    let bytes = retry_blocking_io("read", path, true, {
        let p = path.clone();
        move || fs::read(p.as_path())
    })
    .await?;
    serde_json::from_slice(&bytes).map_err(|source| SessionStorageError::Deserialize {
        kind,
        path: path.to_path_buf(),
        source,
    })
}

pub async fn load_meta(paths: &SessionPaths) -> Result<SessionMeta, SessionStorageError> {
    load_json(&paths.meta, "meta").await
}

pub async fn load_context(paths: &SessionPaths) -> Result<Context, SessionStorageError> {
    load_json(&paths.context, "context").await
}

pub async fn load_session(
    paths: &SessionPaths,
) -> Result<(SessionMeta, Context), SessionStorageError> {
    Ok((load_meta(paths).await?, load_context(paths).await?))
}

fn next_tmp_path(dir: &AbsolutePathBuf, kind: &'static str) -> AbsolutePathBuf {
    dir.join(format!(
        ".{kind}.{}.{}.tmp",
        process::id(),
        TMP_SEQ.fetch_add(1, Ordering::Relaxed)
    ))
}

fn remove_file_best_effort(path: &AbsolutePathBuf) {
    if let Err(e) = fs::remove_file(path.as_path())
        && e.kind() != ErrorKind::NotFound
    {
        tracing::warn!(path = %path.display(), error = %e, "failed to remove temporary session file");
    }
}

fn create_tmp(dir: &AbsolutePathBuf, tmp: &AbsolutePathBuf) -> Result<File, SessionStorageError> {
    let open = || {
        OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(tmp.as_path())
    };
    match open() {
        Ok(f) => Ok(f),
        Err(e) if e.kind() == ErrorKind::NotFound => {
            fs::create_dir_all(dir.as_path()).map_err(|err| io_err("create_dir_all", dir, err))?;
            open().map_err(|err| io_err("create_tmp", tmp, err))
        }
        Err(e) => Err(io_err("create_tmp", tmp, e)),
    }
}

fn write_synced_tmp(
    dir: &AbsolutePathBuf,
    tmp: &AbsolutePathBuf,
    bytes: &[u8],
) -> Result<(), SessionStorageError> {
    let mut file = create_tmp(dir, tmp)?;
    file.write_all(bytes)
        .map_err(|e| io_err("write_tmp", tmp, e))?;
    file.sync_data().map_err(|e| io_err("sync_tmp", tmp, e))
}

fn commit_new_file(
    tmp: &AbsolutePathBuf,
    dest: &AbsolutePathBuf,
) -> Result<(), SessionStorageError> {
    match fs::hard_link(tmp.as_path(), dest.as_path()) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == ErrorKind::AlreadyExists => Err(SessionStorageError::AlreadyExists {
            path: dest.to_path_buf(),
        }),
        Err(e) if e.kind() == ErrorKind::Unsupported => {
            if dest
                .as_path()
                .try_exists()
                .map_err(|err| io_err("try_exists", dest, err))?
            {
                return Err(SessionStorageError::AlreadyExists {
                    path: dest.to_path_buf(),
                });
            }
            fs::rename(tmp.as_path(), dest.as_path()).map_err(|err| io_err("rename", dest, err))
        }
        Err(e) => Err(io_err("hard_link", dest, e)),
    }
}

async fn retry_blocking_io<T: Send + 'static>(
    op: &'static str,
    path: &AbsolutePathBuf,
    not_found_err: bool,
    f: impl Fn() -> io::Result<T> + Send + Sync + Clone + 'static,
) -> Result<T, SessionStorageError> {
    #[cfg(windows)]
    let mut attempt = 0_usize;
    loop {
        let task = f.clone();
        let res = match spawn_blocking(task).await {
            Ok(r) => r,
            Err(err) => return Err(io_err(op, path, io::Error::other(err))),
        };
        match res {
            Ok(val) => return Ok(val),
            Err(e) if not_found_err && e.kind() == ErrorKind::NotFound => {
                return Err(SessionStorageError::NotFound {
                    path: path.to_path_buf(),
                });
            }
            #[cfg(windows)]
            Err(e) if is_win_transient(&e) && attempt < 5 => {
                sleep(Duration::from_millis(2_u64 << attempt.min(4))).await;
                attempt += 1;
            }
            Err(e) => return Err(io_err(op, path, e)),
        }
    }
}

async fn write_json_atomic<T: Serialize>(
    dir: &AbsolutePathBuf,
    dest: &AbsolutePathBuf,
    kind: &'static str,
    value: &T,
) -> Result<(), SessionStorageError> {
    let bytes = serde_json::to_vec(value)
        .map_err(|source| SessionStorageError::Serialize { kind, source })?;
    let tmp = next_tmp_path(dir, kind);
    let write_res = run_blocking("write_tmp", &tmp, {
        let dir = dir.clone();
        let tmp = tmp.clone();
        move || write_synced_tmp(&dir, &tmp, &bytes)
    })
    .await;
    let res = match write_res {
        Ok(()) => {
            retry_blocking_io("rename", dest, false, {
                let tmp = tmp.clone();
                let dest = dest.clone();
                move || fs::rename(tmp.as_path(), dest.as_path())
            })
            .await
        }
        Err(err) => Err(err),
    };
    if res.is_err() {
        let tmp_cleanup = tmp.clone();
        if let Err(err) = spawn_blocking(move || remove_file_best_effort(&tmp_cleanup)).await {
            tracing::warn!(%err, "failed to join temporary session cleanup task");
        }
    }
    res
}

#[cfg(windows)]
fn is_win_transient(err: &io::Error) -> bool {
    matches!(
        err.kind(),
        ErrorKind::PermissionDenied | ErrorKind::AlreadyExists
    ) || matches!(err.raw_os_error(), Some(5 | 32 | 33 | 183))
}
