//! 单会话存储路径结构：基于 `dir` 自动派生规范化绝对路径。

use std::path::Path;

use aelita_absolute_path::AbsolutePathBuf;
use serde::{Deserialize, Serialize};

use crate::storage::SessionStorageError;

pub const SESSION_META_FILE_NAME: &str = "meta.json";
pub const SESSION_CONTEXT_FILE_NAME: &str = "context.json";

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct SessionPaths {
    pub dir: AbsolutePathBuf,
    pub meta: AbsolutePathBuf,
    pub context: AbsolutePathBuf,
}

impl SessionPaths {
    #[must_use]
    pub fn from_dir(dir: AbsolutePathBuf) -> Self {
        let meta = dir.join(SESSION_META_FILE_NAME);
        let context = dir.join(SESSION_CONTEXT_FILE_NAME);
        Self { dir, meta, context }
    }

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
