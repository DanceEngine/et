//! Hook 治理元数据、扩展点枚举与跨事件共享载荷类型。

use std::sync::Arc;

use aelita_events::LoopOutcome;
use aelita_types::context::SyntheticReason;
use aelita_types::id::{DurationMs, InjectionTag, SessionId, TurnIndex};
use aelita_types::prompt::PromptContent;
use aelita_types::protocol::{StopReason, Usage};
use serde::{Deserialize, Serialize};
use smallvec::SmallVec;

use crate::constants::{
    DEFAULT_HOOK_TIMEOUT_MS, DEFAULT_INTERACTIVE_GATE_TIMEOUT_MS,
    DEFAULT_SHORT_LIFECYCLE_TIMEOUT_MS, MAX_SHORT_LIFECYCLE_TIMEOUT_MS,
};

/// Aelita Core 全生命周期 26 个 Hook 扩展点。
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

    #[must_use]
    pub const fn supports_matcher(self) -> bool {
        matches!(
            self,
            Self::SessionStart
                | Self::SessionEnd
                | Self::BeforeCompact
                | Self::AfterCompact
                | Self::PreToolUse
                | Self::PermissionRequest
                | Self::PostToolUse
                | Self::PostToolUseFailure
                | Self::ToolCallDeny
                | Self::PostToolBatch
                | Self::SubagentStart
                | Self::SubagentStop
                | Self::ConfigChange
                | Self::Notification
        )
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
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HookScope {
    Session,
    Loop,
    Turn,
    Tool,
}

/// Hook 来源与 12 级权威序（跨源去重保留最高 `authority_rank`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HookProvenance {
    SignedRequirements,
    Requirements,
    SystemManaged,
    FlagConfig,
    UserManaged,
    User,
    Project,
    Plugin,
    InlineExtension,
    Environment,
    ClientRpc,
    Builtin,
}

impl HookProvenance {
    #[must_use]
    pub const fn authority_rank(self) -> u8 {
        match self {
            Self::SignedRequirements => 11,
            Self::Requirements => 10,
            Self::SystemManaged => 9,
            Self::Builtin => 8,
            Self::Environment => 7,
            Self::FlagConfig => 6,
            Self::UserManaged => 5,
            Self::User => 4,
            Self::ClientRpc => 3,
            Self::Project => 2,
            Self::Plugin => 1,
            Self::InlineExtension => 0,
        }
    }

    #[must_use]
    pub const fn is_managed_policy(self) -> bool {
        matches!(
            self,
            Self::SignedRequirements | Self::Requirements | Self::SystemManaged
        )
    }

    #[must_use]
    pub const fn is_environment_restricted(self) -> bool {
        matches!(self, Self::Environment)
    }

    #[must_use]
    pub const fn requires_workspace_trust(self) -> bool {
        matches!(self, Self::Project | Self::Plugin | Self::InlineExtension)
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HookExecutionMode {
    #[default]
    Sync,
    Async,
    AsyncRewake,
}

impl HookExecutionMode {
    #[must_use]
    pub const fn can_apply_control_effects(self) -> bool {
        matches!(self, Self::Sync)
    }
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HookTrustStatus {
    Managed,
    Trusted,
    Untrusted,
    Changed,
}

#[derive(Debug, PartialEq, Eq)]
pub struct HookMetadata {
    pub provenance: HookProvenance,
    pub execution_mode: HookExecutionMode,
    pub failure_policy: HookFailurePolicy,
    pub timeout_ms: u64,
    pub once: bool,
    pub builtin: bool,
}

impl Default for HookMetadata {
    fn default() -> Self {
        Self {
            provenance: HookProvenance::Builtin,
            execution_mode: HookExecutionMode::Sync,
            failure_policy: HookFailurePolicy::Continue,
            timeout_ms: DEFAULT_HOOK_TIMEOUT_MS,
            once: false,
            builtin: false,
        }
    }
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

/// 仅附于当次请求尾部的瞬态注入（绝不写入 `Context`）。
#[derive(Debug, PartialEq, Eq)]
pub struct RequestEphemeralInjection {
    pub content: Vec<PromptContent>,
    pub tag: Option<InjectionTag>,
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
