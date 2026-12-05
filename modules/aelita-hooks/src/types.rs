//! 核心 Hook 扩展点、执行策略、健康度与跨事件共享载荷类型。

use std::sync::Arc;

use aelita_events::{HookFailureKind, HookPoint, LoopOutcome};
use aelita_types::context::SyntheticReason;
use aelita_types::id::{DurationMs, HookName, InjectionTag, SessionId, TurnIndex};
use aelita_types::prompt::PromptContent;
use aelita_types::protocol::{StopReason, Usage};
use serde::{Deserialize, Serialize};
use smallvec::SmallVec;

use crate::constants::{
    DEFAULT_HOOK_TIMEOUT_MS, DEFAULT_INTERACTIVE_GATE_TIMEOUT_MS,
    DEFAULT_SHORT_LIFECYCLE_TIMEOUT_MS, MAX_SHORT_LIFECYCLE_TIMEOUT_MS,
};

/// Aelita Core 全生命周期 26 个核心 Hook 扩展点。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CoreHookPoint {
    SessionStart,
    SessionEnd,
    UserPromptSubmit,
    LoopStart,
    LoopEnd,
    TurnStart,
    TurnEnd,
    TurnInterrupt,
    TurnError,
    BeforeCompact,
    AfterCompact,
    BeforeRequest,
    AfterRequest,
    StreamEvent,
    PreToolUse,
    PermissionRequest,
    PostToolUse,
    PostToolUseFailure,
    ToolCallDeny,
    PostToolBatch,
    BeforeStop,
    SubagentStart,
    SubagentStop,
    ToolsUpdate,
    ConfigChange,
    Notification,
}

impl CoreHookPoint {
    /// 全量 26 个核心扩展点常量表（与枚举声明顺序一致）。
    pub const ALL: [Self; 26] = [
        Self::SessionStart,
        Self::SessionEnd,
        Self::UserPromptSubmit,
        Self::LoopStart,
        Self::LoopEnd,
        Self::TurnStart,
        Self::TurnEnd,
        Self::TurnInterrupt,
        Self::TurnError,
        Self::BeforeCompact,
        Self::AfterCompact,
        Self::BeforeRequest,
        Self::AfterRequest,
        Self::StreamEvent,
        Self::PreToolUse,
        Self::PermissionRequest,
        Self::PostToolUse,
        Self::PostToolUseFailure,
        Self::ToolCallDeny,
        Self::PostToolBatch,
        Self::BeforeStop,
        Self::SubagentStart,
        Self::SubagentStop,
        Self::ToolsUpdate,
        Self::ConfigChange,
        Self::Notification,
    ];

    #[must_use]
    pub const fn scope(self) -> HookScope {
        match self {
            Self::SessionStart
            | Self::SessionEnd
            | Self::ToolsUpdate
            | Self::ConfigChange
            | Self::Notification => HookScope::Session,
            Self::LoopStart | Self::LoopEnd | Self::SubagentStart | Self::SubagentStop => {
                HookScope::Loop
            }
            Self::UserPromptSubmit
            | Self::TurnStart
            | Self::TurnEnd
            | Self::TurnInterrupt
            | Self::TurnError
            | Self::BeforeCompact
            | Self::AfterCompact
            | Self::BeforeRequest
            | Self::AfterRequest
            | Self::StreamEvent
            | Self::BeforeStop => HookScope::Turn,
            Self::PreToolUse
            | Self::PermissionRequest
            | Self::PostToolUse
            | Self::PostToolUseFailure
            | Self::ToolCallDeny
            | Self::PostToolBatch => HookScope::Tool,
        }
    }

    /// 排除短终态、流式观测及 `Stop` 续跑点（防故障诱发死循环）。
    #[must_use]
    pub const fn supports_failure_block(self) -> bool {
        matches!(
            self,
            Self::SessionStart
                | Self::UserPromptSubmit
                | Self::TurnStart
                | Self::BeforeCompact
                | Self::AfterCompact
                | Self::BeforeRequest
                | Self::PreToolUse
                | Self::PermissionRequest
                | Self::PostToolUse
                | Self::PostToolBatch
                | Self::SubagentStart
                | Self::ToolsUpdate
                | Self::ConfigChange
        )
    }

    #[must_use]
    pub const fn default_timeout_ms(self) -> u64 {
        match self {
            Self::SessionEnd | Self::TurnInterrupt => DEFAULT_SHORT_LIFECYCLE_TIMEOUT_MS,
            Self::UserPromptSubmit | Self::PreToolUse | Self::PermissionRequest => {
                DEFAULT_INTERACTIVE_GATE_TIMEOUT_MS
            }
            _ => DEFAULT_HOOK_TIMEOUT_MS,
        }
    }

    #[must_use]
    pub const fn max_timeout_ms(self) -> Option<u64> {
        match self {
            Self::SessionEnd | Self::TurnInterrupt => Some(MAX_SHORT_LIFECYCLE_TIMEOUT_MS),
            _ => None,
        }
    }

    /// 映射至 `aelita-events::HookPoint`；循环外扩展点未在事件枚举中定义时返回 `None`。
    #[must_use]
    pub const fn to_event_hook_point(self) -> Option<HookPoint> {
        match self {
            Self::SessionStart => Some(HookPoint::SessionStart),
            Self::SessionEnd => Some(HookPoint::SessionEnd),
            Self::UserPromptSubmit => Some(HookPoint::UserPromptSubmit),
            Self::LoopStart => Some(HookPoint::LoopStart),
            Self::LoopEnd => Some(HookPoint::LoopEnd),
            Self::TurnStart => Some(HookPoint::TurnStart),
            Self::TurnEnd => Some(HookPoint::TurnEnd),
            Self::TurnInterrupt => Some(HookPoint::TurnInterrupt),
            Self::TurnError => Some(HookPoint::TurnError),
            Self::BeforeRequest => Some(HookPoint::BeforeRequest),
            Self::AfterRequest => Some(HookPoint::AfterRequest),
            Self::BeforeCompact => Some(HookPoint::BeforeCompact),
            Self::AfterCompact => Some(HookPoint::AfterCompact),
            Self::PreToolUse => Some(HookPoint::PreToolUse),
            Self::PermissionRequest => Some(HookPoint::PermissionRequest),
            Self::PostToolUse => Some(HookPoint::PostToolUse),
            Self::PostToolUseFailure => Some(HookPoint::PostToolUseFailure),
            Self::ToolCallDeny => Some(HookPoint::ToolCallDeny),
            Self::PostToolBatch => Some(HookPoint::PostToolBatch),
            Self::BeforeStop => Some(HookPoint::BeforeStop),
            Self::StreamEvent => Some(HookPoint::StreamEvent),
            Self::ToolsUpdate => Some(HookPoint::ToolsUpdate),
            Self::ConfigChange => Some(HookPoint::ConfigChange),
            Self::SubagentStart | Self::SubagentStop | Self::Notification => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HookScope {
    Session,
    Loop,
    Turn,
    Tool,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HookFailurePolicy {
    #[default]
    Continue,
    Block,
}

/// 单次 Hook 运行健康二态机（`Broken` 单向剥离改写与上下文，仅保留拒绝/阻断）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HookHealth {
    Healthy,
    Broken,
}

/// 26 个核心 Hook 扩展点的零分配位集合。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub struct HookPointSet(u32);

impl HookPointSet {
    pub const EMPTY: Self = Self(0);
    pub const ALL: Self = Self((1u32 << 26) - 1);

    #[must_use]
    pub const fn of(point: CoreHookPoint) -> Self {
        Self(1u32 << (point as u8))
    }

    #[must_use]
    pub const fn with(self, point: CoreHookPoint) -> Self {
        Self(self.0 | (1u32 << (point as u8)))
    }

    #[must_use]
    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    #[must_use]
    pub const fn contains(self, point: CoreHookPoint) -> bool {
        (self.0 & (1u32 << (point as u8))) != 0
    }

    #[must_use]
    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }

    /// 返回集合中首个不允许配置 `HookFailurePolicy::Block` 的扩展点。
    #[must_use]
    pub fn first_non_blockable(self) -> Option<CoreHookPoint> {
        CoreHookPoint::ALL
            .into_iter()
            .find(|&point| self.contains(point) && !point.supports_failure_block())
    }
}

/// 单条注册 Hook 的核心运行期治理属性（与上层配置/MDM 业务概念解耦）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct HookEntryConfig {
    pub failure_policy: HookFailurePolicy,
    /// `true` 时仅允许收紧决策（在 `PermissionRequest` 中剥离 `Allow`）。
    pub deny_only: bool,
    /// `true` 时在首次成功执行后自动从 `HookChain` 移除；失败/取消不消费。
    pub once: bool,
    /// 仅在指定扩展点触发；`None` 表示监听全部 26 个扩展点。
    pub points: Option<HookPointSet>,
}

/// 结构化 Hook 故障审计记录（供观测与测试留痕，杜绝吞错）。
#[derive(Debug, PartialEq, Eq)]
pub struct HookFailureRecord {
    pub hook_name: HookName,
    pub point: CoreHookPoint,
    pub turn: Option<TurnIndex>,
    pub kind: HookFailureKind,
    pub message: Arc<str>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SubagentContext<'a> {
    pub agent_session_id: SessionId,
    pub parent_session_id: Option<SessionId>,
    pub agent_type: &'a str,
}

/// 写入 `Context` 尾部的持久化注入（保 KV-Cache 前缀稳定）。
#[derive(Debug, PartialEq, Eq)]
pub struct HookContextInjection {
    pub content: Vec<PromptContent>,
    pub reason: SyntheticReason,
    pub tag: Option<InjectionTag>,
    pub dedup_key: Option<Arc<str>>,
}

#[derive(Debug, Clone, Copy)]
pub struct TurnStateSnapshot<'a> {
    pub turn: TurnIndex,
    pub usage: &'a Usage,
    pub has_tool_use: bool,
    pub context_compacted: bool,
    pub stop_reason: Option<StopReason>,
    pub duration_ms: DurationMs,
}

#[derive(Debug, Clone, Copy)]
pub struct LoopStateSnapshot<'a> {
    pub total_usage: &'a Usage,
    pub turn_count: u32,
    pub context_compacted: bool,
    pub outcome: Option<LoopOutcome>,
    pub duration_ms: DurationMs,
}

/// 纯观测型 Hook 返回结果。
#[derive(Debug, Default)]
pub struct ObserveHookOutcome {
    pub system_message: Option<Arc<str>>,
}

/// 仅追加上下文与可选系统提示的通用返回结果（用于 `LoopStart` / `AfterCompact` / `PostToolUseFailure`）。
#[derive(Debug, Default)]
pub struct ContextHookOutcome {
    pub additional_context: SmallVec<[HookContextInjection; 1]>,
    pub system_message: Option<Arc<str>>,
}
