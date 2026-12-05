//! 核心 Hook 扩展点、执行策略、健康度与跨事件共享载荷类型。

use crate::constants::{
    DEFAULT_HOOK_TIMEOUT_MS as DEF, DEFAULT_INTERACTIVE_GATE_TIMEOUT_MS as GATE,
    DEFAULT_SHORT_LIFECYCLE_TIMEOUT_MS as SHORT, MAX_SHORT_LIFECYCLE_TIMEOUT_MS,
};
use aelita_events::{HookFailureKind, HookPoint, LoopOutcome};
use aelita_types::context::SyntheticReason;
use aelita_types::id::{DurationMs, HookName, InjectionTag, SessionId, TurnIndex};
use aelita_types::prompt::PromptContent;
use aelita_types::protocol::{StopReason, Usage};
use serde::{Deserialize, Serialize};
use smallvec::SmallVec;
use std::sync::Arc;

#[derive(Clone, Copy)]
struct PointMeta {
    scope: HookScope,
    blockable: bool,
    timeout_ms: u64,
    max_timeout_ms: Option<u64>,
    event_point: Option<HookPoint>,
}
const SHORT_MAX: Option<u64> = Some(MAX_SHORT_LIFECYCLE_TIMEOUT_MS);

macro_rules! define_core_points {
    ($( $var:ident => ($scope:ident, $blk:expr, $to:expr, $max:expr, $ev:expr) ),* $(,)?) => {
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
        #[serde(rename_all = "snake_case")]
        pub enum CoreHookPoint { $($var,)* }
        const POINT_META: [PointMeta; 26] = [$(PointMeta { scope: HookScope::$scope, blockable: $blk, timeout_ms: $to, max_timeout_ms: $max, event_point: $ev },)*];
        impl CoreHookPoint { pub const ALL: [Self; 26] = [$(Self::$var,)*]; }
    };
}

define_core_points! {
    SessionStart       => (Session, true,  DEF,   None,      Some(HookPoint::SessionStart)),
    SessionEnd         => (Session, false, SHORT, SHORT_MAX, Some(HookPoint::SessionEnd)),
    UserPromptSubmit   => (Turn,    true,  GATE,  None,      Some(HookPoint::UserPromptSubmit)),
    LoopStart          => (Loop,    false, DEF,   None,      Some(HookPoint::LoopStart)),
    LoopEnd            => (Loop,    false, DEF,   None,      Some(HookPoint::LoopEnd)),
    TurnStart          => (Turn,    true,  DEF,   None,      Some(HookPoint::TurnStart)),
    TurnEnd            => (Turn,    false, DEF,   None,      Some(HookPoint::TurnEnd)),
    TurnInterrupt      => (Turn,    false, SHORT, SHORT_MAX, Some(HookPoint::TurnInterrupt)),
    TurnError          => (Turn,    false, DEF,   None,      Some(HookPoint::TurnError)),
    BeforeCompact      => (Turn,    true,  DEF,   None,      Some(HookPoint::BeforeCompact)),
    AfterCompact       => (Turn,    true,  DEF,   None,      Some(HookPoint::AfterCompact)),
    BeforeRequest      => (Turn,    true,  DEF,   None,      Some(HookPoint::BeforeRequest)),
    AfterRequest       => (Turn,    false, DEF,   None,      Some(HookPoint::AfterRequest)),
    StreamEvent        => (Turn,    false, DEF,   None,      Some(HookPoint::StreamEvent)),
    PreToolUse         => (Tool,    true,  GATE,  None,      Some(HookPoint::PreToolUse)),
    PermissionRequest  => (Tool,    true,  GATE,  None,      Some(HookPoint::PermissionRequest)),
    PostToolUse        => (Tool,    true,  DEF,   None,      Some(HookPoint::PostToolUse)),
    PostToolUseFailure => (Tool,    false, DEF,   None,      Some(HookPoint::PostToolUseFailure)),
    ToolCallDeny       => (Tool,    false, DEF,   None,      Some(HookPoint::ToolCallDeny)),
    PostToolBatch      => (Tool,    true,  DEF,   None,      Some(HookPoint::PostToolBatch)),
    BeforeStop         => (Turn,    false, DEF,   None,      Some(HookPoint::BeforeStop)),
    SubagentStart      => (Loop,    true,  DEF,   None,      None),
    SubagentStop       => (Loop,    false, DEF,   None,      None),
    ToolsUpdate        => (Session, true,  DEF,   None,      Some(HookPoint::ToolsUpdate)),
    ConfigChange       => (Session, true,  DEF,   None,      Some(HookPoint::ConfigChange)),
    Notification       => (Session, false, DEF,   None,      None),
}

impl CoreHookPoint {
    const fn meta(self) -> PointMeta {
        const FALLBACK: PointMeta = PointMeta {
            scope: HookScope::Session,
            blockable: false,
            timeout_ms: DEF,
            max_timeout_ms: None,
            event_point: None,
        };
        match POINT_META.split_at_checked(self as usize) {
            Some((_, rest)) => match rest.first() {
                Some(&m) => m,
                None => FALLBACK,
            },
            None => FALLBACK,
        }
    }
    #[must_use]
    pub const fn scope(self) -> HookScope {
        self.meta().scope
    }
    #[must_use]
    pub const fn supports_failure_block(self) -> bool {
        self.meta().blockable
    }
    #[must_use]
    pub const fn default_timeout_ms(self) -> u64 {
        self.meta().timeout_ms
    }
    #[must_use]
    pub const fn max_timeout_ms(self) -> Option<u64> {
        self.meta().max_timeout_ms
    }
    #[must_use]
    pub const fn to_event_hook_point(self) -> Option<HookPoint> {
        self.meta().event_point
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
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HookHealth {
    Healthy,
    Broken,
}
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub struct HookPointSet(u32);

impl HookPointSet {
    pub const EMPTY: Self = Self(0);
    pub const ALL: Self = Self((1u32 << 26) - 1);
    const BLOCKABLE_MASK: u32 = {
        let (mut mask, mut i) = (0u32, 0usize);
        while i < 26 {
            if let Some((_, rest)) = POINT_META.split_at_checked(i)
                && let Some(m) = rest.first()
                && m.blockable
            {
                mask |= 1u32 << i;
            }
            i += 1;
        }
        mask
    };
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
    #[must_use]
    pub fn first_non_blockable(self) -> Option<CoreHookPoint> {
        let bad = self.0 & !Self::BLOCKABLE_MASK;
        if bad == 0 {
            None
        } else {
            CoreHookPoint::ALL
                .get(bad.trailing_zeros() as usize)
                .copied()
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct HookEntryConfig {
    pub failure_policy: HookFailurePolicy,
    pub deny_only: bool,
    pub once: bool,
    pub points: Option<HookPointSet>,
}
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
#[derive(Debug, Default)]
pub struct ObserveHookOutcome {
    pub system_message: Option<Arc<str>>,
}
#[derive(Debug, Default)]
pub struct ContextHookOutcome {
    pub additional_context: SmallVec<[HookContextInjection; 1]>,
    pub system_message: Option<Arc<str>>,
}
