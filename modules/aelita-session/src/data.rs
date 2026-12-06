//! 会话持久化纯事实数据模型（零配置、零 `mode`、零 `seq`、零运行依赖）。

use std::num::NonZeroUsize;
use std::sync::Arc;

use aelita_absolute_path::AbsolutePathBuf;
use aelita_agent_loop::DeferredSuspension;
use aelita_compaction::util::grouping::{
    ensure_valid_head, group_conversations, repair_tool_pairs,
};
use aelita_events::SessionOrigin;
use aelita_hooks::HookError;
use aelita_tools::DeferredToolOutcome;
use aelita_types::basic_types::ToolUse;
use aelita_types::context::{Context, ConversationItem, ToolResultItem};
use aelita_types::id::{SessionId, Timestamp, ToolCallId, ToolName, TurnIndex};
use aelita_types::protocol::Usage;
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::paths::SessionPaths;
use crate::storage::SessionStorageError;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionIdentity {
    pub id: SessionId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<Arc<str>>,
    pub cwd: AbsolutePathBuf,
    pub origin: SessionOrigin,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent: Option<SessionId>,
    #[serde(default)]
    pub depth: u32,
    pub created_at: Timestamp,
}

impl SessionIdentity {
    pub fn validate(&self, max_agent_depth: u32) -> Result<(), SessionError> {
        if self.name.as_deref().is_some_and(|n| n.trim().is_empty()) {
            return Err(SessionError::BlankName);
        }
        if self.parent.is_none() != (self.depth == 0) {
            return Err(SessionError::InvalidLineage {
                detail: Arc::from(format!(
                    "parent presence ({}) must match non-zero depth ({})",
                    self.parent.is_some(),
                    self.depth
                )),
            });
        }
        if self.depth > max_agent_depth {
            return Err(SessionError::DepthExceeded {
                depth: self.depth,
                max_agent_depth,
            });
        }
        if self.parent == Some(self.id)
            || matches!(self.origin, SessionOrigin::Forked { parent_session_id } if parent_session_id == self.id)
        {
            return Err(SessionError::InvalidLineage {
                detail: Arc::from("parent/forked session_id must not equal session id"),
            });
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DeferredRecord {
    pub turn: TurnIndex,
    pub ordinal: u32,
    pub tool_call: ToolUse,
    pub placeholder: ToolResultItem,
}

impl From<DeferredSuspension> for DeferredRecord {
    fn from(s: DeferredSuspension) -> Self {
        Self {
            turn: s.turn,
            ordinal: s.deferred_call.ordinal,
            tool_call: s.deferred_call.tool_call,
            placeholder: s.deferred_call.placeholder,
        }
    }
}

impl DeferredRecord {
    #[must_use]
    pub fn from_suspension(s: &DeferredSuspension) -> Self {
        Self {
            turn: s.turn,
            ordinal: s.deferred_call.ordinal,
            tool_call: s.deferred_call.tool_call.clone(),
            placeholder: s.deferred_call.placeholder.clone(),
        }
    }

    #[must_use]
    pub fn into_suspension(self) -> DeferredSuspension {
        DeferredSuspension {
            turn: self.turn,
            deferred_call: DeferredToolOutcome {
                ordinal: self.ordinal,
                tool_call: self.tool_call,
                placeholder: self.placeholder,
            },
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SessionMeta {
    pub identity: SessionIdentity,
    pub usage: Usage,
    pub next_turn: TurnIndex,
    #[serde(default)]
    pub discovered_tools: Vec<ToolName>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deferred_call: Option<DeferredRecord>,
}

impl SessionMeta {
    #[must_use]
    pub fn new(identity: SessionIdentity) -> Self {
        Self {
            identity,
            usage: Usage::default(),
            next_turn: TurnIndex::new(0),
            discovered_tools: Vec::new(),
            deferred_call: None,
        }
    }

    pub fn validate(&self, max_agent_depth: u32) -> Result<(), SessionError> {
        self.identity.validate(max_agent_depth)?;
        if let Some(d) = &self.deferred_call
            && d.tool_call.id != d.placeholder.tool_call_id
        {
            return Err(SessionError::InvalidDeferredRecord {
                tool_call_id: d.tool_call.id.clone(),
                placeholder_id: d.placeholder.tool_call_id.clone(),
            });
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ForkRange {
    #[default]
    Full,
    ContextLen(usize),
    LastTurns(NonZeroUsize),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForkRequest {
    pub new_id: SessionId,
    pub name: Option<Arc<str>>,
    pub target_paths: SessionPaths,
    pub range: ForkRange,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RepairSummary {
    pub deduplicated_results: usize,
    pub inserted_synthetic_results: usize,
    pub removed_orphan_results: usize,
    pub head_repaired: bool,
}

impl RepairSummary {
    #[must_use]
    pub const fn any_changed(self) -> bool {
        self.deduplicated_results > 0
            || self.inserted_synthetic_results > 0
            || self.removed_orphan_results > 0
            || self.head_repaired
    }
}

#[must_use]
pub fn repair_context_for_resume(context: Context, now: Timestamp) -> (Context, RepairSummary) {
    let mut items = context.into_conversations();
    let r = repair_tool_pairs(&mut items);
    let head_repaired = ensure_valid_head(&mut items, now);
    (
        Context::from_conversations(items),
        RepairSummary {
            deduplicated_results: r.deduplicated_results,
            inserted_synthetic_results: r.inserted_synthetic_results,
            removed_orphan_results: r.removed_orphan_results,
            head_repaired,
        },
    )
}

fn fork_bounds(
    convs: &[ConversationItem],
    range: ForkRange,
) -> Result<(usize, usize), SessionError> {
    match range {
        ForkRange::Full => Ok((0, convs.len())),
        ForkRange::ContextLen(len) if len <= convs.len() => Ok((0, len)),
        ForkRange::ContextLen(requested) => Err(SessionError::InvalidForkPoint {
            requested,
            available: convs.len(),
        }),
        ForkRange::LastTurns(keep) => {
            let groups = group_conversations(convs);
            let k = keep.get();
            let start = if groups.len() <= k {
                0
            } else {
                groups
                    .get(groups.len().saturating_sub(k))
                    .map_or(0, |g| g.range.start)
            };
            Ok((start, convs.len()))
        }
    }
}

fn finalize_fork(
    parent_session_id: SessionId,
    new_id: SessionId,
    name: Option<Arc<str>>,
    cwd: AbsolutePathBuf,
    discovered_tools: Vec<ToolName>,
    mut items: Vec<ConversationItem>,
    now: Timestamp,
) -> Result<(SessionMeta, Context), SessionError> {
    if new_id == parent_session_id {
        return Err(SessionError::InvalidLineage {
            detail: Arc::from("forked session id must differ from parent session id"),
        });
    }
    if name.as_deref().is_some_and(|n| n.trim().is_empty()) {
        return Err(SessionError::BlankName);
    }
    let _ = repair_tool_pairs(&mut items);
    let _ = ensure_valid_head(&mut items, now);
    let meta = SessionMeta {
        identity: SessionIdentity {
            id: new_id,
            name,
            cwd,
            origin: SessionOrigin::Forked { parent_session_id },
            parent: None,
            depth: 0,
            created_at: now,
        },
        usage: Usage::default(),
        next_turn: TurnIndex::new(0),
        discovered_tools,
        deferred_call: None,
    };
    Ok((meta, Context::from_conversations(items)))
}

pub fn build_forked_data(
    src_meta: &SessionMeta,
    src_ctx: &Context,
    req: &ForkRequest,
    now: Timestamp,
) -> Result<(SessionMeta, Context), SessionError> {
    let convs = src_ctx.conversations();
    let (start, end) = fork_bounds(convs, req.range)?;
    let items = convs
        .get(start..end)
        .ok_or(SessionError::InvalidForkPoint {
            requested: end,
            available: convs.len(),
        })?
        .to_vec();
    finalize_fork(
        src_meta.identity.id,
        req.new_id,
        req.name.clone(),
        src_meta.identity.cwd.clone(),
        src_meta.discovered_tools.clone(),
        items,
        now,
    )
}

pub fn build_forked_data_owned(
    src_meta: SessionMeta,
    src_ctx: Context,
    req: ForkRequest,
    now: Timestamp,
) -> Result<(SessionMeta, Context), SessionError> {
    let mut items = src_ctx.into_conversations();
    let (start, end) = fork_bounds(&items, req.range)?;
    items.truncate(end);
    if start > 0 {
        items.drain(..start);
    }
    finalize_fork(
        src_meta.identity.id,
        req.new_id,
        req.name,
        src_meta.identity.cwd,
        src_meta.discovered_tools,
        items,
        now,
    )
}

#[derive(Debug, Error)]
pub enum SessionError {
    #[error("session name must not be blank")]
    BlankName,
    #[error("invalid session lineage: {detail}")]
    InvalidLineage { detail: Arc<str> },
    #[error("session depth {depth} exceeds max_agent_depth {max_agent_depth}")]
    DepthExceeded { depth: u32, max_agent_depth: u32 },
    #[error("deferred_call tool_call `{tool_call_id}` does not match placeholder `{placeholder_id}`")]
    InvalidDeferredRecord {
        tool_call_id: ToolCallId,
        placeholder_id: ToolCallId,
    },
    #[error("Session::create requires origin == Created, got Forked")]
    CreateRequiresCreatedOrigin,
    #[error("invalid fork context length {requested} (available: {available})")]
    InvalidForkPoint { requested: usize, available: usize },
    #[error("invalid session configuration: {0}")]
    InvalidConfig(#[source] Box<aelita_agent_loop::LoopError>),
    #[error("session start aborted by hook: {reason}")]
    StartAborted { reason: Arc<str> },
    #[error("fatal session start hook error: {0}")]
    StartHookFatal(#[from] HookError),
    #[error("session storage error: {0}")]
    Storage(#[from] SessionStorageError),
}
