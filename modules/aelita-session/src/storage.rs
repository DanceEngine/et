//! `Session` 持久化存储（原子双文件读写、复用缓冲、无锁临时命名）。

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

pub async fn ensure_session_not_exists(paths: &SessionPaths) -> Result<(), SessionStorageError> {
    for target in [&paths.meta, &paths.context] {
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
}

pub(crate) async fn save_context_atomic_with_buf(
    paths: &SessionPaths,
    ctx: &Context,
    buf: &mut Vec<u8>,
) -> Result<(), SessionStorageError> {
    write_json_atomic(&paths.dir, &paths.context, "context", ctx, buf).await
}

pub(crate) async fn save_session_atomic_with_buf(
    paths: &SessionPaths,
    meta: &SessionMeta,
    ctx: &Context,
    buf: &mut Vec<u8>,
) -> Result<(), SessionStorageError> {
    write_json_atomic(&paths.dir, &paths.context, "context", ctx, buf).await?;
    write_json_atomic(&paths.dir, &paths.meta, "meta", meta, buf).await
}

pub async fn save_context_atomic(
    paths: &SessionPaths,
    ctx: &Context,
) -> Result<(), SessionStorageError> {
    save_context_atomic_with_buf(paths, ctx, &mut Vec::with_capacity(4096)).await
}
pub async fn save_meta_atomic(
    paths: &SessionPaths,
    meta: &SessionMeta,
) -> Result<(), SessionStorageError> {
    write_json_atomic(
        &paths.dir,
        &paths.meta,
        "meta",
        meta,
        &mut Vec::with_capacity(512),
    )
    .await
}
pub async fn save_session_atomic(
    paths: &SessionPaths,
    meta: &SessionMeta,
    ctx: &Context,
) -> Result<(), SessionStorageError> {
    save_session_atomic_with_buf(paths, meta, ctx, &mut Vec::with_capacity(4096)).await
}

async fn load_json<T: DeserializeOwned>(
    path: &AbsolutePathBuf,
    kind: &'static str,
) -> Result<T, SessionStorageError> {
    let bytes = retry_io("read", path, true, || fs::read(path.as_path())).await?;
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

async fn retry_io<T>(
    op: &'static str,
    path: &AbsolutePathBuf,
    not_found_err: bool,
    mut f: impl FnMut() -> io::Result<T>,
) -> Result<T, SessionStorageError> {
    #[cfg(windows)]
    let mut attempt = 0_usize;
    loop {
        match f() {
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

async fn write_json_atomic<T: Serialize>(
    dir: &AbsolutePathBuf,
    dest: &AbsolutePathBuf,
    kind: &'static str,
    value: &T,
    buf: &mut Vec<u8>,
) -> Result<(), SessionStorageError> {
    buf.clear();
    serde_json::to_writer(&mut *buf, value)
        .map_err(|source| SessionStorageError::Serialize { kind, source })?;
    let tmp = dir.join(format!(
        ".{kind}.{}.{}.tmp",
        process::id(),
        TMP_SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    let mut file = create_tmp(dir, &tmp)?;
    let write_res = file
        .write_all(buf)
        .map_err(|e| io_err("write_tmp", &tmp, e));
    drop(file);
    let res = match write_res {
        Ok(()) => {
            retry_io("rename", dest, false, || {
                fs::rename(tmp.as_path(), dest.as_path())
            })
            .await
        }
        Err(err) => Err(err),
    };
    if res.is_err()
        && let Err(e) = fs::remove_file(tmp.as_path())
        && e.kind() != ErrorKind::NotFound
    {
        tracing::warn!(path = %tmp.display(), error = %e, "failed to remove temporary session file");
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
