//! 会话条目角色、运行时来源分类、协作身份溯源与前序中断标记。

use serde::{Deserialize, Serialize};

use crate::id::{MessageId, SessionId};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ConversationRole {
    System,
    User,
    Assistant,
    Tool,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SyntheticReason {
    #[default]
    Human,
    Primary,
    CompactionMeta,
    SystemReminder,
    LengthContinue,
    ProjectInstructions,
    AutoContinue,
    AutoRecovery,
    Interjection,
    #[serde(alias = "parent_agent_message")]
    AgentMessage,
    TaskCompleted,
    SubagentCompleted,
    NotificationDrain,
    GoalSummary,
    GoalClassifierNudge,
    SchedulerFired,
    StopHookFeedback,
    WorkingDirectorySwitch,
    ParentHumanMessage,
    SessionPrefix,
    DirectBash,
    GoalSetup,
    #[serde(other)]
    Unknown,
}

impl SyntheticReason {
    #[must_use]
    pub const fn primary() -> Self {
        Self::Primary
    }
    #[must_use]
    pub fn is_human(&self) -> bool {
        *self == Self::Human
    }
    #[must_use]
    pub fn is_primary(&self) -> bool {
        *self == Self::Primary
    }

    #[must_use]
    pub const fn starts_prompt_turn(self) -> bool {
        match self {
            Self::Human
            | Self::AgentMessage
            | Self::ParentHumanMessage
            | Self::DirectBash
            | Self::GoalSetup
            | Self::Unknown
            | Self::TaskCompleted
            | Self::SubagentCompleted
            | Self::NotificationDrain
            | Self::GoalClassifierNudge
            | Self::SchedulerFired => true,
            Self::Primary
            | Self::SessionPrefix
            | Self::CompactionMeta
            | Self::SystemReminder
            | Self::LengthContinue
            | Self::ProjectInstructions
            | Self::AutoContinue
            | Self::AutoRecovery
            | Self::Interjection
            | Self::GoalSummary
            | Self::StopHookFeedback
            | Self::WorkingDirectorySwitch => false,
        }
    }

    /// 环境/元信息注入（不构成待模型续跑的历史条目，也不打断前序待续条目）。
    #[must_use]
    pub const fn is_context_ambient(self) -> bool {
        match self {
            Self::SystemReminder
            | Self::ProjectInstructions
            | Self::SessionPrefix
            | Self::CompactionMeta
            | Self::WorkingDirectorySwitch
            | Self::GoalSummary
            | Self::Primary => true,
            Self::Human
            | Self::LengthContinue
            | Self::AutoContinue
            | Self::AutoRecovery
            | Self::Interjection
            | Self::AgentMessage
            | Self::TaskCompleted
            | Self::SubagentCompleted
            | Self::NotificationDrain
            | Self::GoalClassifierNudge
            | Self::SchedulerFired
            | Self::StopHookFeedback
            | Self::ParentHumanMessage
            | Self::DirectBash
            | Self::GoalSetup
            | Self::Unknown => false,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum InputSource {
    #[default]
    Legacy,
    User,
    Engine,
    Tool,
    Compaction,
    Agent {
        message_id: MessageId,
        sender: SessionId,
        starts_task: bool,
    },
}

impl InputSource {
    #[must_use]
    pub fn is_legacy(&self) -> bool {
        matches!(self, Self::Legacy)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PriorTurnInterrupt {
    MidTurnAbort,
    PermissionRejected,
    PermissionCancelled,
    #[serde(other)]
    Unknown,
}
