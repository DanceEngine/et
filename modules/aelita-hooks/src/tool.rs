//! 工具全生命周期与权限请求 Hook 上下文和决策类型。

use std::sync::Arc;

use aelita_tools::{ServiceMap, ToolDescriptor, ToolResultStatus};
use aelita_types::basic_types::{ToolDenialSource, ToolExecOutput, ToolInput};
use aelita_types::context::{Context, UserItem};
use aelita_types::id::{DurationMs, SessionId, ToolCallId, ToolName, TurnIndex};
use smallvec::SmallVec;

use crate::types::{HookContextInjection, SubagentContext};

macro_rules! tool_ctx {
    ($( $name:ident < $lt:lifetime > { $( $f:ident : $ty:ty ),* $(,)? } );* $(;)?) => {
        $(
            #[derive(Debug, Clone, Copy)]
            pub struct $name<$lt> {
                pub session_id: SessionId, pub turn: TurnIndex, pub tool_call_id: &$lt ToolCallId,
                pub tool_name: &$lt ToolName, pub ordinal: u32, pub descriptor: &$lt ToolDescriptor,
                pub input: &$lt ToolInput, pub subagent: Option<SubagentContext<$lt>>, pub services: &$lt ServiceMap,
                $( pub $f: $ty, )*
            }
        )*
    };
}

tool_ctx! {
    PreToolUseContext<'a> { raw_arguments: Option<&'a str>, context: &'a Context };
    PermissionRequestHookContext<'a> { context: &'a Context, hook_allow_forbidden: bool };
    PostToolUseContext<'a> { status: ToolResultStatus, output: &'a [ToolExecOutput], duration_ms: DurationMs };
    PostToolUseFailureContext<'a> { status: ToolResultStatus, error_message: &'a str, is_interrupt: bool, duration_ms: DurationMs };
    ToolCallDenyContext<'a> { source: ToolDenialSource, reason: &'a str };
}

#[derive(Debug, Default)]
pub enum PreToolUseAction {
    #[default]
    Proceed,
    Rewrite(ToolInput),
    Ask {
        reason: Arc<str>,
        rewritten_input: Option<ToolInput>,
    },
    Deny {
        reason: Arc<str>,
        ends_turn: bool,
    },
    Defer {
        reason: Option<Arc<str>>,
    },
}
#[derive(Debug, Default)]
pub struct PreToolUseHookOutcome {
    pub action: PreToolUseAction,
    pub additional_context: SmallVec<[HookContextInjection; 1]>,
    pub system_message: Option<Arc<str>>,
}

#[derive(Debug, Default)]
pub enum PermissionRequestDecision {
    #[default]
    NoDecision,
    Allow,
    Deny {
        reason: Arc<str>,
        ends_turn: bool,
    },
}
#[derive(Debug, Default)]
pub struct PermissionRequestHookOutcome {
    pub decision: PermissionRequestDecision,
    pub system_message: Option<Arc<str>>,
}

#[derive(Debug, Default)]
pub enum PostToolUseDecision {
    #[default]
    Proceed,
    Block {
        reason: Arc<str>,
    },
    AbortTurn {
        reason: Arc<str>,
    },
}
#[derive(Debug, Default)]
pub struct PostToolUseHookOutcome {
    pub decision: PostToolUseDecision,
    pub replacement: Option<SmallVec<[ToolExecOutput; 2]>>,
    pub additional_context: SmallVec<[HookContextInjection; 1]>,
    pub followup_items: SmallVec<[UserItem; 1]>,
    pub system_message: Option<Arc<str>>,
}

#[derive(Debug, Default)]
pub struct ToolCallDenyHookOutcome {
    pub suggest_retry: bool,
    pub additional_context: SmallVec<[HookContextInjection; 1]>,
    pub system_message: Option<Arc<str>>,
}

#[derive(Debug, Clone, Copy)]
pub struct BatchToolSummary<'a> {
    pub tool_call_id: &'a ToolCallId,
    pub tool_name: &'a ToolName,
    pub ordinal: u32,
    pub status: ToolResultStatus,
    pub is_error: bool,
}
#[derive(Debug, Clone, Copy)]
pub struct PostToolBatchContext<'a> {
    pub session_id: SessionId,
    pub turn: TurnIndex,
    pub tools: &'a [BatchToolSummary<'a>],
    pub context: &'a Context,
    pub subagent: Option<SubagentContext<'a>>,
    pub services: &'a ServiceMap,
}
#[derive(Debug, Default)]
pub enum PostToolBatchAction {
    #[default]
    Proceed,
    AbortTurn {
        reason: Arc<str>,
    },
}
#[derive(Debug, Default)]
pub struct PostToolBatchHookOutcome {
    pub action: PostToolBatchAction,
    pub additional_context: SmallVec<[HookContextInjection; 1]>,
    pub system_message: Option<Arc<str>>,
}

#[derive(Debug, Clone, Copy)]
pub struct ToolsUpdateContext<'a> {
    pub session_id: SessionId,
    pub turn: Option<TurnIndex>,
    pub revision: u64,
    pub activated: &'a [ToolName],
    pub deactivated: &'a [ToolName],
    pub services: &'a ServiceMap,
}
#[derive(Debug, Default)]
pub enum ToolsUpdateAction {
    #[default]
    Allow,
    Reject {
        reason: Arc<str>,
    },
}
#[derive(Debug, Default)]
pub struct ToolsUpdateHookOutcome {
    pub action: ToolsUpdateAction,
    pub system_message: Option<Arc<str>>,
}
