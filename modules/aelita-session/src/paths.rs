//! 单会话存储路径结构：所有文件路径均基于 `base` 目录自动派生为规范化绝对路径。

use std::path::Path;

use aelita_absolute_path::AbsolutePathBuf;
use serde::{Deserialize, Serialize};

use crate::storage::SessionStorageError;

/// 会话持久事实元文件名。
pub const SESSION_META_FILE_NAME: &str = "meta.json";

/// 会话当前工作上下文文件名。
pub const SESSION_CONTEXT_FILE_NAME: &str = "context.json";

/// 单会话存储路径布局（全部字段均为基于 `dir` 自动派生的规范化绝对路径）。
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct SessionPaths {
    pub dir: AbsolutePathBuf,
    pub meta: AbsolutePathBuf,
    pub context: AbsolutePathBuf,
}

impl SessionPaths {
    /// 基于已校验的会话存储目录派生全部文件路径。
    #[must_use]
    pub fn from_dir(dir: AbsolutePathBuf) -> Self {
        let meta = dir.join(SESSION_META_FILE_NAME);
        let context = dir.join(SESSION_CONTEXT_FILE_NAME);
        Self { dir, meta, context }
    }

    /// 校验并接受绝对目录路径，自动派生全部会话文件路径；传入相对路径直接拒绝。
    pub fn try_from_dir(dir: impl AsRef<Path>) -> Result<Self, SessionStorageError> {
        let dir = AbsolutePathBuf::from_absolute_path_checked(dir.as_ref()).map_err(|source| {
            SessionStorageError::InvalidPath {
                path: dir.as_ref().to_path_buf(),
                source,
            }
        })?;
        Ok(Self::from_dir(dir))
    }
}
