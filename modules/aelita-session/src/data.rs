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
use aelita_types::id::{SessionId, Timestamp, ToolName, TurnIndex};
use aelita_types::protocol::Usage;
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::paths::SessionPaths;
use crate::storage::SessionStorageError;

/// 会话稳定身份与血缘关系（写入 `meta.json`）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionIdentity {
    pub id: SessionId,
    /// 可选名称；存在时不得为空白字符串。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<Arc<str>>,
    /// 关联工作目录（反序列化边界自动校验绝对路径）。
    pub cwd: AbsolutePathBuf,
    /// 历史来源：新建（`Created`）或历史分叉（`Forked { parent_session_id }`）。
    pub origin: SessionOrigin,
    /// 协作树直接父会话（仅子会话为 `Some`；独立分叉为 `None`）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent: Option<SessionId>,
    /// 协作树深度：根会话为 0；子会话为 `parent.depth + 1`。
    #[serde(default)]
    pub depth: u32,
    pub created_at: Timestamp,
}

impl SessionIdentity {
    /// 校验会话身份与血缘关系不变量。
    pub fn validate(&self, max_agent_depth: u32) -> Result<(), SessionError> {
        if let Some(name) = &self.name
            && name.trim().is_empty()
        {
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
        if let Some(parent_id) = self.parent
            && parent_id == self.id
        {
            return Err(SessionError::InvalidLineage {
                detail: Arc::from("parent session_id must not equal session id"),
            });
        }
        if let SessionOrigin::Forked { parent_session_id } = self.origin
            && parent_session_id == self.id
        {
            return Err(SessionError::InvalidLineage {
                detail: Arc::from("forked parent_session_id must not equal session id"),
            });
        }
        Ok(())
    }
}

/// 外部工具接管挂起单的可序列化事实记录（与 L1 `DeferredSuspension` 双向无损转换）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DeferredRecord {
    pub turn: TurnIndex,
    pub ordinal: u32,
    pub tool_call: ToolUse,
    pub placeholder: ToolResultItem,
}

impl From<DeferredSuspension> for DeferredRecord {
    fn from(suspension: DeferredSuspension) -> Self {
        Self {
            turn: suspension.turn,
            ordinal: suspension.deferred_call.ordinal,
            tool_call: suspension.deferred_call.tool_call,
            placeholder: suspension.deferred_call.placeholder,
        }
    }
}

impl DeferredRecord {
    #[must_use]
    pub fn from_suspension(suspension: &DeferredSuspension) -> Self {
        Self {
            turn: suspension.turn,
            ordinal: suspension.deferred_call.ordinal,
            tool_call: suspension.deferred_call.tool_call.clone(),
            placeholder: suspension.deferred_call.placeholder.clone(),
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

/// `meta.json` 持久化事实模型（纯事实：零配置、零 `mode`、零 `seq`）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SessionMeta {
    pub identity: SessionIdentity,
    pub usage: Usage,
    pub next_turn: TurnIndex,
    /// 本会话已激活的动态工具名；冷恢复时按当前 `ToolRegistry` 重绑。
    #[serde(default)]
    pub discovered_tools: Vec<ToolName>,
    /// 未决的外部工具接管挂起单。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deferred_call: Option<DeferredRecord>,
}

impl SessionMeta {
    /// 创建新会话的初始持久化事实。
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

    /// 校验会话持久化事实合法性。
    pub fn validate(&self, max_agent_depth: u32) -> Result<(), SessionError> {
        self.identity.validate(max_agent_depth)
    }
}

/// Fork 上下文裁剪范围（仅支持完整复制与可选截断 + 1:1 配对修复）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ForkRange {
    /// 完整复制全部上下文条目。
    #[default]
    Full,
    /// 保留前 `len` 条上下文条目（越界返回 `InvalidForkPoint`）。
    ContextLen(usize),
    /// 按 `group_conversations` 轮次边界保留最近 `n` 轮。
    LastTurns(NonZeroUsize),
}

/// 发送给在线 `session_loop` 的 Fork 控制请求。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForkRequest {
    pub new_id: SessionId,
    pub name: Option<Arc<str>>,
    pub target_paths: SessionPaths,
    pub range: ForkRange,
}

/// 冷恢复与截断分叉时的上下文 1:1 配对与头部合法化修复摘要。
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

/// 修复冷恢复上下文：补齐/剔除孤儿工具配对并确保首条消息合法。
#[must_use]
pub fn repair_context_for_resume(context: Context, now: Timestamp) -> (Context, RepairSummary) {
    let mut items = context.into_conversations();
    let report = repair_tool_pairs(&mut items);
    let head_repaired = ensure_valid_head(&mut items, now);
    (
        Context::from_conversations(items),
        RepairSummary {
            deduplicated_results: report.deduplicated_results,
            inserted_synthetic_results: report.inserted_synthetic_results,
            removed_orphan_results: report.removed_orphan_results,
            head_repaired,
        },
    )
}

fn validate_fork_request(
    source_id: SessionId,
    new_id: SessionId,
    name: Option<&Arc<str>>,
) -> Result<(), SessionError> {
    if new_id == source_id {
        return Err(SessionError::InvalidLineage {
            detail: Arc::from("forked session id must differ from parent session id"),
        });
    }
    if let Some(name) = name
        && name.trim().is_empty()
    {
        return Err(SessionError::BlankName);
    }
    Ok(())
}

fn last_turns_start_offset(convs: &[ConversationItem], keep_turns: NonZeroUsize) -> usize {
    let groups = group_conversations(convs);
    let keep = keep_turns.get();
    if groups.len() <= keep {
        return 0;
    }
    groups
        .get(groups.len().saturating_sub(keep))
        .map_or(0, |group| group.range.start)
}

fn finalize_forked_data(
    parent_session_id: SessionId,
    new_id: SessionId,
    name: Option<Arc<str>>,
    cwd: AbsolutePathBuf,
    discovered_tools: Vec<ToolName>,
    mut items: Vec<ConversationItem>,
    now: Timestamp,
) -> (SessionMeta, Context) {
    let _report = repair_tool_pairs(&mut items);
    let _head = ensure_valid_head(&mut items, now);

    let identity = SessionIdentity {
        id: new_id,
        name,
        cwd,
        origin: SessionOrigin::Forked { parent_session_id },
        parent: None,
        depth: 0,
        created_at: now,
    };

    let meta = SessionMeta {
        identity,
        usage: Usage::default(),
        next_turn: TurnIndex::new(0),
        discovered_tools,
        deferred_call: None,
    };

    (meta, Context::from_conversations(items))
}

/// 根据借用的源会话事实与上下文构造分叉后的 `(SessionMeta, Context)`（Idle 在线会话仅拷贝保留切片）。
pub fn build_forked_data(
    source_meta: &SessionMeta,
    source_context: &Context,
    req: &ForkRequest,
    now: Timestamp,
) -> Result<(SessionMeta, Context), SessionError> {
    validate_fork_request(source_meta.identity.id, req.new_id, req.name.as_ref())?;

    let items = match req.range {
        ForkRange::Full => source_context.fork().into_conversations(),
        ForkRange::ContextLen(len) => {
            let slice =
                source_context
                    .conversations()
                    .get(..len)
                    .ok_or(SessionError::InvalidForkPoint {
                        requested: len,
                        available: source_context.len(),
                    })?;
            slice.to_vec()
        }
        ForkRange::LastTurns(keep_turns) => {
            let convs = source_context.conversations();
            let start = last_turns_start_offset(convs, keep_turns);
            convs
                .get(start..)
                .ok_or(SessionError::InvalidForkPoint {
                    requested: start,
                    available: convs.len(),
                })?
                .to_vec()
        }
    };

    Ok(finalize_forked_data(
        source_meta.identity.id,
        req.new_id,
        req.name.clone(),
        source_meta.identity.cwd.clone(),
        source_meta.discovered_tools.clone(),
        items,
        now,
    ))
}

/// 消费独占的源会话事实与上下文构造分叉副本（零 `ConversationItem` / `PathBuf` / `Vec` 拷贝，供 Busy 读盘分叉使用）。
pub fn build_forked_data_owned(
    source_meta: SessionMeta,
    source_context: Context,
    req: ForkRequest,
    now: Timestamp,
) -> Result<(SessionMeta, Context), SessionError> {
    validate_fork_request(source_meta.identity.id, req.new_id, req.name.as_ref())?;

    let mut items = source_context.into_conversations();
    match req.range {
        ForkRange::Full => {}
        ForkRange::ContextLen(len) => {
            if len > items.len() {
                return Err(SessionError::InvalidForkPoint {
                    requested: len,
                    available: items.len(),
                });
            }
            items.truncate(len);
        }
        ForkRange::LastTurns(keep_turns) => {
            let start = last_turns_start_offset(&items, keep_turns);
            if start > 0 {
                items.drain(..start);
            }
        }
    }

    Ok(finalize_forked_data(
        source_meta.identity.id,
        req.new_id,
        req.name,
        source_meta.identity.cwd,
        source_meta.discovered_tools,
        items,
        now,
    ))
}

/// `Session` 创建、恢复与纯数据域错误（C5：`thiserror::Error`）。
#[derive(Debug, Error)]
pub enum SessionError {
    #[error("session name must not be blank")]
    BlankName,
    #[error("invalid session lineage: {detail}")]
    InvalidLineage { detail: Arc<str> },
    #[error("session depth {depth} exceeds max_agent_depth {max_agent_depth}")]
    DepthExceeded { depth: u32, max_agent_depth: u32 },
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
