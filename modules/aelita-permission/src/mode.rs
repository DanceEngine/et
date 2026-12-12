//! 权限模式、策略锁与单调收紧偏序运算。

use crate::error::ToolPermissionError;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PermissionMode {
    #[default]
    Default,
    AcceptEdits,
    ReadOnly,
    DontAsk,
    Auto,
    Bypass,
}

impl PermissionMode {
    #[must_use]
    pub const fn meet(self, other: Self) -> Self {
        match (self, other) {
            (Self::ReadOnly, _) | (_, Self::ReadOnly) => Self::ReadOnly,
            (Self::DontAsk, _) | (_, Self::DontAsk) => Self::DontAsk,
            (Self::Default, _) | (_, Self::Default) => Self::Default,
            (Self::Bypass, rhs) => rhs,
            (lhs, Self::Bypass) => lhs,
            (Self::AcceptEdits, Self::AcceptEdits) => Self::AcceptEdits,
            (Self::Auto, Self::Auto) => Self::Auto,
            (Self::AcceptEdits, Self::Auto) | (Self::Auto, Self::AcceptEdits) => Self::Default,
        }
    }
    #[must_use]
    pub fn is_within_bound(self, bound: Self) -> bool {
        self.meet(bound) == self
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PolicyLock {
    pub forbid_bypass: bool,
    pub forbid_auto: bool,
    pub max_mode: Option<PermissionMode>,
    pub forbid_persistence: bool,
}

impl PolicyLock {
    pub fn check_mode(&self, mode: PermissionMode) -> Result<(), ToolPermissionError> {
        if self.forbid_bypass && mode == PermissionMode::Bypass {
            return Err(ToolPermissionError::PolicyLocked("禁止绕过模式"));
        }
        if self.forbid_auto && mode == PermissionMode::Auto {
            return Err(ToolPermissionError::PolicyLocked("禁止自动审批"));
        }
        if self
            .max_mode
            .is_some_and(|bound| !mode.is_within_bound(bound))
        {
            return Err(ToolPermissionError::PolicyLocked("超出允许的模式上限"));
        }
        Ok(())
    }

    /// 先取上限的交集，再检查结果，防止交集重新引入被禁止的 Auto。
    #[must_use]
    pub fn clamp_mode(&self, mode: PermissionMode) -> PermissionMode {
        let bounded = self.max_mode.map_or(mode, |bound| mode.meet(bound));
        if (self.forbid_auto && bounded == PermissionMode::Auto)
            || (self.forbid_bypass && bounded == PermissionMode::Bypass)
        {
            return bounded.meet(PermissionMode::Default);
        }
        bounded
    }

    #[must_use]
    pub const fn tighten(self, other: Self) -> Self {
        let max_mode = match (self.max_mode, other.max_mode) {
            (Some(a), Some(b)) => Some(a.meet(b)),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        };
        Self {
            forbid_bypass: self.forbid_bypass || other.forbid_bypass,
            forbid_auto: self.forbid_auto || other.forbid_auto,
            max_mode,
            forbid_persistence: self.forbid_persistence || other.forbid_persistence,
        }
    }
}
