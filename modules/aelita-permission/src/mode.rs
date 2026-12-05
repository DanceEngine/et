//! 权限模式、策略锁与单调收紧偏序运算。

use crate::error::ToolPermissionError;
use serde::{Deserialize, Serialize};
use std::sync::Arc;

#[repr(u8)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PermissionMode {
    #[default]
    Default = 0,
    AcceptEdits = 1,
    ReadOnly = 2,
    DontAsk = 3,
    Auto = 4,
    Bypass = 5,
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
    pub const fn is_within_bound(self, bound: Self) -> bool {
        self.meet(bound) as u8 == self as u8
    }
    #[must_use]
    pub const fn tag_byte(self) -> u8 {
        self as u8
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct PolicyLock {
    pub forbid_bypass: bool,
    pub forbid_auto: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_mode: Option<PermissionMode>,
    pub forbid_persistence: bool,
}

impl PolicyLock {
    pub fn check_mode(&self, mode: PermissionMode) -> Result<(), ToolPermissionError> {
        if self.forbid_bypass && mode == PermissionMode::Bypass {
            return Err(ToolPermissionError::PolicyLocked {
                reason: Arc::from("bypass mode is forbidden by policy lock"),
            });
        }
        if self.forbid_auto && mode == PermissionMode::Auto {
            return Err(ToolPermissionError::PolicyLocked {
                reason: Arc::from("auto mode is forbidden by policy lock"),
            });
        }
        if let Some(bound) = self.max_mode
            && !mode.is_within_bound(bound)
        {
            return Err(ToolPermissionError::PolicyLocked {
                reason: Arc::from(format!(
                    "mode {mode:?} exceeds policy lock upper bound {bound:?}"
                )),
            });
        }
        Ok(())
    }

    #[must_use]
    pub const fn clamp_mode(&self, mut mode: PermissionMode) -> PermissionMode {
        if self.forbid_bypass && matches!(mode, PermissionMode::Bypass) {
            mode = PermissionMode::Default;
        }
        if self.forbid_auto && matches!(mode, PermissionMode::Auto) {
            mode = PermissionMode::Default;
        }
        match self.max_mode {
            Some(bound) => mode.meet(bound),
            None => mode,
        }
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

#[must_use]
pub const fn narrow_mode(
    parent: PermissionMode,
    requested: PermissionMode,
    lock: &PolicyLock,
) -> PermissionMode {
    lock.clamp_mode(parent.meet(requested))
}
