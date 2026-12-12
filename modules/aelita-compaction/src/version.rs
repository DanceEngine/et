//! 压缩策略版本标识与元信息。

use std::fmt::{Display, Formatter, Result as FmtResult};

use serde::{Deserialize, Serialize};

use crate::types::CompactionKind;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct CustomVersion {
    pub major: u16,
    pub minor: u16,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CompactionVersion {
    V1,
    Custom(CustomVersion),
}

impl Display for CompactionVersion {
    fn fmt(&self, f: &mut Formatter<'_>) -> FmtResult {
        match *self {
            Self::V1 => f.write_str("v1"),
            Self::Custom(CustomVersion { major, minor }) => write!(f, "v{major}.{minor}"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct StrategyDescriptor {
    pub name: &'static str,
    pub version: CompactionVersion,
    pub supported_kinds: &'static [CompactionKind],
}
