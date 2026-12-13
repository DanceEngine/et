//! 同一次提交保存工作上下文和对应的轮次、账本、压缩进度与注入记录。

use std::collections::HashSet;
use std::fs::{self, File};
use std::io::{self, BufReader, BufWriter, Write};
use std::path::Path;

use aelita_absolute_path::AbsolutePathBuf;
use aelita_agent_loop::{LoopState, PromptQueue};
use aelita_compaction::CompactionState;
use aelita_compaction::util::grouping::{ensure_valid_head, repair_tool_pairs};
use aelita_types::context::Context;
use aelita_types::id::{SessionId, Timestamp, TurnIndex};
use aelita_types::protocol::Usage;
use serde::{Deserialize, Serialize};
use tempfile::NamedTempFile;
use thiserror::Error;
use tokio::task::{JoinError, spawn_blocking};

use crate::{Session, SessionError};

/// 直接借用 LoopState 序列化。尚未领取的邮箱输入仅在本次在线期间有效。
#[derive(Serialize, Deserialize)]
#[serde(remote = "LoopState")]
pub(crate) struct StoredLoop {
    next_turn: TurnIndex,
    total_usage: Usage,
    context: Context,
    compaction: CompactionState,
    injection_keys: HashSet<String>,
    #[serde(skip)]
    prompts: PromptQueue,
}

#[derive(Debug, Error)]
pub enum StorageError {
    #[error("上下文文件已存在，{}", .0.display())]
    AlreadyExists(AbsolutePathBuf),
    #[error("读写上下文文件 {path} 失败，{1}", path = .0.display())]
    Io(AbsolutePathBuf, #[source] io::Error),
    #[error("上下文文件 {path} 的 JSON 处理失败，{1}", path = .0.display())]
    Json(AbsolutePathBuf, #[source] serde_json::Error),
}

pub(crate) fn read(path: &AbsolutePathBuf) -> Result<Box<Session>, StorageError> {
    let file = File::open(path.as_path()).map_err(|e| StorageError::Io(path.clone(), e))?;
    serde_json::from_reader(BufReader::new(file)).map_err(|e| StorageError::Json(path.clone(), e))
}

pub(crate) async fn load(
    path: AbsolutePathBuf,
    now: Timestamp,
) -> Result<(Box<Session>, bool), SessionError> {
    spawn_blocking(move || {
        let mut session = read(&path)?;
        let mut items = session.state.context.into_conversations();
        let pairs = repair_tool_pairs(&mut items);
        let head = ensure_valid_head(&mut items, now);
        let repaired = head || pairs.total_changes() != 0;
        if repaired {
            session.state.compaction.on_context_rewound(items.len());
        }
        session.state.context = Context::from_conversations(items);
        Ok((session, repaired))
    })
    .await?
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum WriteMode {
    Create,
    Update,
}

/// 在阻塞线程中直接把活窗口写到同目录临时文件，写完再一次提交。
pub(crate) async fn save(
    path: AbsolutePathBuf,
    session: Box<Session>,
    mode: WriteMode,
) -> Result<(Box<Session>, Result<(), StorageError>), JoinError> {
    spawn_blocking(move || {
        let result = write(&path, &session, mode);
        (session, result)
    })
    .await
}

/// 仅在写分支时转交工作窗口，原会话的身份、轮次和用量保持不变。
pub(crate) fn fork(
    mut parent: Box<Session>,
    child_id: SessionId,
    path: &AbsolutePathBuf,
) -> (Box<Session>, Result<(), StorageError>) {
    let branch = Session {
        id: child_id,
        forked_from: Some(parent.id),
        state: LoopState {
            next_turn: TurnIndex::new(0),
            total_usage: Usage::default(),
            ..parent.state
        },
    };
    let result = write(path, &branch, WriteMode::Create);
    parent.state = LoopState {
        next_turn: parent.state.next_turn,
        total_usage: parent.state.total_usage,
        ..branch.state
    };
    (parent, result)
}

fn write(path: &AbsolutePathBuf, session: &Session, mode: WriteMode) -> Result<(), StorageError> {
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
    {
        let mut writer = BufWriter::new(file.as_file_mut());
        serde_json::to_writer(&mut writer, session)
            .map_err(|e| StorageError::Json(path.clone(), e))?;
        writer.flush().map_err(io_error)?;
    }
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
