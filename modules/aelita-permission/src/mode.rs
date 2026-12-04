//! 权限模式、不可降级策略锁与单调收紧偏序运算。

use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::error::ToolPermissionError;

/// 内置 6 种通用权限模式。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PermissionMode {
    /// 常规模式：只读类（可配置）放行，非只读未命中 Allow 规则时 Ask。
    #[default]
    Default,
    /// 自动放行编辑/写入类工具（`ToolKind::Edit | ToolKind::Write`），其余同 Default。
    AcceptEdits,
    /// 只读规划模式：仅允许只读操作，其余一律 Deny。
    ReadOnly,
    /// 无头模式：不弹窗，未命中显式 Allow（或配置允许的只读操作）一律 Deny。
    DontAsk,
    /// 自动审批模式：未命中显式规则的非只读调用交由 `AutoReviewer` 判定，失败或熔断退回 Ask。
    Auto,
    /// 跳过人工审批默认放行；仍受 `Managed` 层 `Deny`、`HumanOnly` 与 `PolicyLock` 约束。
    Bypass,
}

impl PermissionMode {
    /// 模式严格度交集（单调收紧下界，满足 `AcceptEdits ⊄ Auto`）。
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

    /// 判断 `self` 是否不宽于上界 `bound`。
    #[must_use]
    pub const fn is_within_bound(self, bound: Self) -> bool {
        matches!(
            (self.meet(bound), self),
            (Self::ReadOnly, Self::ReadOnly)
                | (Self::DontAsk, Self::DontAsk)
                | (Self::Default, Self::Default)
                | (Self::AcceptEdits, Self::AcceptEdits)
                | (Self::Auto, Self::Auto)
                | (Self::Bypass, Self::Bypass)
        )
    }

    /// 写入稳定字节标签（用于策略指纹计算）。
    #[must_use]
    pub const fn tag_byte(self) -> u8 {
        match self {
            Self::Default => 0,
            Self::AcceptEdits => 1,
            Self::ReadOnly => 2,
            Self::DontAsk => 3,
            Self::Auto => 4,
            Self::Bypass => 5,
        }
    }
}

/// 不可降级策略锁（子 Agent 无条件继承，运行期不可放宽）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct PolicyLock {
    /// 禁止切换到 `Bypass` 模式。
    pub forbid_bypass: bool,
    /// 禁止切换到 `Auto` 模式。
    pub forbid_auto: bool,
    /// 允许切换的最宽松模式上界。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_mode: Option<PermissionMode>,
    /// 禁止通过 `AllowAlways` 写入外部持久化存储。
    pub forbid_persistence: bool,
}

impl PolicyLock {
    /// 校验目标模式是否满足当前策略锁；违反时返回 `PolicyLocked` 错误。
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

    /// 将候选模式按策略锁钳制到合法范围（单调收紧，用于初始化与子 Agent 派生）。
    #[must_use]
    pub const fn clamp_mode(&self, mode: PermissionMode) -> PermissionMode {
        let mut narrowed = mode;
        if self.forbid_bypass && matches!(narrowed, PermissionMode::Bypass) {
            narrowed = PermissionMode::Default;
        }
        if self.forbid_auto && matches!(narrowed, PermissionMode::Auto) {
            narrowed = PermissionMode::Default;
        }
        if let Some(bound) = self.max_mode {
            narrowed = narrowed.meet(bound);
        }
        narrowed
    }

    /// 合并两份策略锁（取更严交集，用于多层子 Agent 派生）。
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

/// 在父模式、目标模式与策略锁之间计算单调收紧后的最终模式。
#[must_use]
pub const fn narrow_mode(
    parent: PermissionMode,
    requested: PermissionMode,
    lock: &PolicyLock,
) -> PermissionMode {
    lock.clamp_mode(parent.meet(requested))
}
