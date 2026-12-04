//! 配置变更与系统通知 Hook 上下文和决策类型。

use std::sync::Arc;

use aelita_events::{ConfigChange, ConfigScope};
use aelita_tools::ServiceMap;
use aelita_types::id::{SessionId, TurnIndex};
use serde::{Deserialize, Serialize};

use crate::types::SubagentContext;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConfigSource {
    ManagedPolicy,
    FlagConfig,
    UserSettings,
    ProjectSettings,
    LocalSettings,
    RuntimeOverride,
}

#[derive(Debug, Clone, Copy)]
pub struct ConfigChangeContext<'a> {
    pub session_id: SessionId,
    pub scope: ConfigScope,
    pub source: ConfigSource,
    pub changes: &'a [ConfigChange],
    pub services: &'a ServiceMap,
}

#[derive(Debug, Default)]
pub enum ConfigChangeAction {
    #[default]
    Allow,
    /// `ConfigSource::ManagedPolicy` 变更时内核强制忽略此变体。
    Block { reason: Arc<str> },
}

#[derive(Debug, Default)]
pub struct ConfigChangeHookOutcome {
    pub action: ConfigChangeAction,
    pub system_message: Option<Arc<str>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum NotificationKind {
    PermissionPrompt,
    IdlePrompt,
    AgentError,
    AuthSuccess,
    Custom { name: Arc<str> },
}

#[derive(Debug, Clone, Copy)]
pub struct NotificationContext<'a> {
    pub session_id: SessionId,
    pub turn: Option<TurnIndex>,
    pub kind: &'a NotificationKind,
    pub title: Option<&'a str>,
    pub message: &'a str,
    pub subagent: Option<SubagentContext<'a>>,
    pub services: &'a ServiceMap,
}
