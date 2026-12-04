//! 压缩策略版本标识与元信息。

use std::fmt::{Display, Formatter, Result as FmtResult};

use aelita_events::CompactionKind;
use serde::{Deserialize, Serialize};

/// 上下文压缩策略版本标识。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CompactionVersion {
    /// 第 1 代压缩策略体系。
    V1,
    /// 外部或实验性自定义版本。
    Custom { major: u16, minor: u16 },
}

impl Display for CompactionVersion {
    fn fmt(&self, f: &mut Formatter<'_>) -> FmtResult {
        match *self {
            Self::V1 => f.write_str("v1"),
            Self::Custom { major, minor } => write!(f, "v{major}.{minor}"),
        }
    }
}

/// 压缩策略静态描述符，用于版本路由、观测记录与运行时替换校验。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct StrategyDescriptor {
    /// 策略稳定名称（如 `"aelita-v1-default"`）。
    pub name: &'static str,
    /// 策略所属版本。
    pub version: CompactionVersion,
    /// 该策略支持的压缩执行形态列表。
    pub supported_kinds: &'static [CompactionKind],
}
