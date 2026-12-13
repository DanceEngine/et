//! 会话文件直接读写活跃 Context。临时文件与目标同目录，写入成功才替换旧窗口。

use std::fs::{self, File};
use std::io::{self, BufReader, Write};
use std::path::Path;

use aelita_absolute_path::AbsolutePathBuf;
use aelita_types::context::Context;
use tempfile::NamedTempFile;
use thiserror::Error;
use tokio::task::{JoinError, spawn_blocking};

#[derive(Debug, Error)]
pub enum StorageError {
    #[error("上下文文件已存在，{}", .0.display())]
    AlreadyExists(AbsolutePathBuf),
    #[error("读写上下文文件 {path} 失败，{1}", path = .0.display())]
    Io(AbsolutePathBuf, #[source] io::Error),
    #[error("上下文文件 {path} 的 JSON 处理失败，{1}", path = .0.display())]
    Json(AbsolutePathBuf, #[source] serde_json::Error),

    #[error("上下文文件任务失败，{0}")]
    Task(#[from] JoinError),
}

pub(crate) async fn load(path: AbsolutePathBuf) -> Result<Context, StorageError> {
    spawn_blocking(move || {
        let file = File::open(path.as_path()).map_err(|e| StorageError::Io(path.clone(), e))?;
        serde_json::from_reader(BufReader::new(file)).map_err(|e| StorageError::Json(path, e))
    })
    .await?
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum WriteMode {
    Create,
    Update,
}

/// Hook 只借用当前窗口。编码后将字节交给阻塞线程，等待本次提交完成。
pub(crate) async fn save(
    path: &AbsolutePathBuf,
    context: &Context,
    mode: WriteMode,
) -> Result<(), StorageError> {
    let bytes = serde_json::to_vec(context).map_err(|e| StorageError::Json(path.clone(), e))?;
    let target = path.clone();
    spawn_blocking(move || write(&target, &bytes, mode)).await?
}

fn write(path: &AbsolutePathBuf, bytes: &[u8], mode: WriteMode) -> Result<(), StorageError> {
    let io_error = |source| StorageError::Io(path.clone(), source);
    let destination = path.as_path();
    let directory = Path::parent(destination).ok_or_else(|| {
        io_error(io::Error::new(
            io::ErrorKind::InvalidInput,
            "上下文路径需要文件名",
        ))
    })?;
    if mode == WriteMode::Create {
        fs::create_dir_all(directory).map_err(io_error)?;
    }
    let mut file = NamedTempFile::new_in(directory).map_err(io_error)?;
    file.write_all(bytes).map_err(io_error)?;
    file.as_file().sync_data().map_err(io_error)?;
    let committed = match mode {
        WriteMode::Create => file.persist_noclobber(destination),
        WriteMode::Update => file.persist(destination),
    };
    match committed {
        Ok(_) => Ok(()),
        Err(error) if error.error.kind() == io::ErrorKind::AlreadyExists => {
            Err(StorageError::AlreadyExists(path.clone()))
        }
        Err(error) => Err(io_error(error.error)),
    }
}
