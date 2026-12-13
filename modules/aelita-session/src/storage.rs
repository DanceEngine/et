//! 会话文件直接读写活跃 Context。临时文件与目标同目录，写入成功才替换旧窗口。

use std::fs::{self, File};
use std::io::{self, BufReader, BufWriter, Write};
use std::path::Path;

use aelita_absolute_path::AbsolutePathBuf;
use aelita_types::context::Context;
use serde::Serialize;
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
    spawn_blocking(move || read(&path)).await?
}

pub(crate) fn read(path: &AbsolutePathBuf) -> Result<Context, StorageError> {
    let file = File::open(path.as_path()).map_err(|e| StorageError::Io(path.clone(), e))?;
    serde_json::from_reader(BufReader::new(file)).map_err(|e| StorageError::Json(path.clone(), e))
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum WriteMode {
    Create,
    Update,
}

/// 同一次运行的多轮提交共用编码空间。磁盘任务归还缓冲区后才允许继续写入。
pub(crate) async fn save(
    path: &AbsolutePathBuf,
    context: &impl Serialize,
    mode: WriteMode,
    buffer: Option<Vec<u8>>,
) -> Result<Vec<u8>, StorageError> {
    let bytes = match buffer {
        None => serde_json::to_vec(context),
        Some(mut bytes) => {
            bytes.clear();
            serde_json::to_writer(&mut bytes, context).map(|()| bytes)
        }
    }
    .map_err(|e| StorageError::Json(path.clone(), e))?;
    let target = path.clone();
    spawn_blocking(move || {
        write(&target, mode, |file| {
            file.write_all(&bytes)
                .map_err(|e| StorageError::Io(target.clone(), e))
        })?;
        Ok(bytes)
    })
    .await?
}

/// 忙时分支在阻塞线程内独占读出的窗口，可以直接流式写入临时文件。
pub(crate) fn create_branch(
    path: &AbsolutePathBuf,
    context: &impl Serialize,
) -> Result<(), StorageError> {
    write(path, WriteMode::Create, |file| {
        let mut writer = BufWriter::new(file);
        serde_json::to_writer(&mut writer, context)
            .map_err(|e| StorageError::Json(path.clone(), e))?;
        writer
            .flush()
            .map_err(|e| StorageError::Io(path.clone(), e))
    })
}

fn write(
    path: &AbsolutePathBuf,
    mode: WriteMode,
    fill: impl FnOnce(&mut File) -> Result<(), StorageError>,
) -> Result<(), StorageError> {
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
    fill(file.as_file_mut())?;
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
