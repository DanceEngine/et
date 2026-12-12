//! 会话按独立通道投递。宿主合并多个会话时，在外层附上会话标识。

pub use aelita_hooks::{ConfigChangeSource, SessionCloseReason, SessionStartSource};
pub use aelita_permission::PermissionMode;
use aelita_types::context::UserItem;
use aelita_types::id::{InjectionTag, ModeName, ModelId, PromptId, SessionId, TurnIndex};
use aelita_types::protocol::{ApiProtocol, Usage};

use crate::tool::DeferredCall;

/// 新建和冷恢复共用的当前配置。恢复分支还需要还原轮次、用量和等待处理的调用。
#[derive(Debug)]
pub struct SessionStarted {
    pub session_id: SessionId,
    pub mode: ModeName,
    pub permission_mode: PermissionMode,
    pub model_id: ModelId,
    pub protocol: ApiProtocol,
}

#[derive(Debug)]
pub struct SessionResumed {
    pub session: SessionStarted,
    pub origin: SessionOrigin,
    pub next_turn: TurnIndex,
    pub total_usage: Usage,
    pub history_repaired: bool,
    pub deferred: Option<Box<DeferredCall>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionOrigin {
    Created,
    Forked(SessionId),
}

/// 启动失败时尚无可关闭的在线会话。
#[derive(Debug)]
pub struct SessionStartFailed {
    pub source: SessionStartSource,
    pub message: String,
}

#[derive(Debug)]
pub struct SessionForkFailed {
    pub child_id: SessionId,
    pub message: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionEvictReason {
    IdleTimeout,
    MemoryPressure,
    Manual,
}

#[derive(Debug)]
pub struct SessionClosed {
    pub reason: SessionCloseReason,
    pub message: Option<String>,
    pub total_usage: Usage,
}

#[derive(Debug)]
pub struct ModeChanged {
    pub previous_mode: Option<ModeName>,
    pub current_mode: ModeName,
    pub reason: Option<String>,
}

/// 切换模型时协议也可能改变，界面需要同步更新当前选择。
#[derive(Debug)]
pub struct ModelChanged {
    pub turn: Option<TurnIndex>,
    pub model_id: ModelId,
    pub protocol: ApiProtocol,
    pub source: ConfigChangeSource,
}

/// 推理和循环配置只传变更项的显示值，清除设置用 None 表达。
#[derive(Debug)]
pub struct ConfigChange {
    pub key: String,
    pub previous: Option<String>,
    pub current: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfigScope {
    Persisted,
    Runtime,
}

#[derive(Debug)]
pub struct SessionConfigChanged {
    pub turn: Option<TurnIndex>,
    pub source: ConfigChangeSource,
    pub scope: ConfigScope,
    pub changes: Vec<ConfigChange>,
}

/// 被门禁拒绝的操作不会产生配置已生效事件。
#[derive(Debug)]
pub struct ChangeRejected {
    pub change: ChangeTarget,
    pub reason: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChangeTarget {
    Configuration,
    Model,
    PermissionMode,
    Mode,
    Tools,
}

/// 界面按提示标识维护队列。实际写入上下文后，再从 PromptAdded 展示最终内容。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PromptAction {
    Push,
    Replace,
    Remove,
    Hold,
    Unhold,
    Preempt,
}

#[derive(Debug)]
pub struct PromptQueueChange {
    pub prompt_id: PromptId,
    pub action: PromptAction,
}

#[derive(Debug)]
pub struct PromptRejected {
    pub prompt_id: PromptId,
    pub reason: PromptRejection,
}

#[derive(Debug)]
pub enum PromptRejection {
    /// 归约时丢弃的操作与原因，原队列项可能仍然有效。
    Queue(RejectedQueueChange),
    EmptyContent,
    Blocked(String),
    Aborted(String),
}

#[derive(Debug)]
pub struct RejectedQueueChange {
    pub action: PromptAction,
    pub reason: String,
}

/// 用户输入、系统注入和代理来信都沿用 UserItem 的来源、内容和中断信息。
#[derive(Debug)]
pub struct PromptAdded {
    pub turn: Option<TurnIndex>,
    pub item: UserItem,
    pub tag: Option<InjectionTag>,
}
