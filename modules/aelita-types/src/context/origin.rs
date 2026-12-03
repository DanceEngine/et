//! 会话条目角色、运行时来源分类、协作身份溯源与前序中断标记。

use serde::{Deserialize, Serialize};

use crate::id::{MessageId, SessionId};

/// 跨协议会话角色。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ConversationRole {
    System,
    User,
    Assistant,
    Tool,
}

/// `UserItem` / `SystemItem` 的运行时来源标记，区分真实输入、主系统提示与各类合成注入。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SyntheticReason {
    /// 真实用户输入。
    #[default]
    Human,
    /// 对话起始主系统提示词。
    Primary,
    /// 压缩流水线注入的元数据。
    CompactionMeta,
    /// 运行时注入的 `<system-reminder>`。
    SystemReminder,
    /// `Length` 截断挽救后注入的续行提示。
    LengthContinue,
    /// 会话启动注入的项目级规则指令。
    ProjectInstructions,
    /// 压缩后自动继续提示。
    AutoContinue,
    /// 瞬时工具失败后自动恢复提示。
    AutoRecovery,
    /// 用户在轮次运行中途发出的插话。
    Interjection,
    /// 其他 Agent 发送的模型消息。
    #[serde(alias = "parent_agent_message")]
    AgentMessage,
    /// 后台任务完成自动唤醒。
    TaskCompleted,
    /// 后台子 Agent 完成自动唤醒。
    SubagentCompleted,
    /// 空闲通知批次唤醒。
    NotificationDrain,
    /// 目标编排总结轮次。
    GoalSummary,
    /// 目标达成校验提醒。
    GoalClassifierNudge,
    /// 定时任务触发唤醒。
    SchedulerFired,
    /// Stop Hook 阻断反馈。
    StopHookFeedback,
    /// 工作目录切换提醒。
    WorkingDirectorySwitch,
    /// 父会话中继的人类文本。
    ParentHumanMessage,
    /// 会话起始上下文前缀。
    SessionPrefix,
    /// 直接命令执行历史记录。
    DirectBash,
    /// 目标规则与目标设定前缀。
    GoalSetup,
    /// 前向兼容未识别来源。
    #[serde(other)]
    Unknown,
}

impl SyntheticReason {
    /// `SystemItem.synthetic_reason` 的 serde 默认值。
    #[must_use]
    pub const fn primary() -> Self {
        Self::Primary
    }

    /// 是否为真实用户输入。
    #[must_use]
    pub fn is_human(&self) -> bool {
        *self == Self::Human
    }

    /// 是否为主系统提示词。
    #[must_use]
    pub fn is_primary(&self) -> bool {
        *self == Self::Primary
    }

    /// 判断该来源是否开启新的 `prompt_index` 轮次边界。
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
}

/// 输入的协作身份溯源；旧记录缺失时保持 `Legacy`。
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

/// 紧邻当前真实用户消息之前的轮次因何被用户主动中断。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PriorTurnInterrupt {
    /// 上一轮次在流式输出或工具执行中被用户中止。
    MidTurnAbort,
    /// 用户拒绝权限审批请求，终止上一轮次。
    PermissionRejected,
    /// 用户取消权限审批提示，终止上一轮次。
    PermissionCancelled,
    /// 前向兼容未识别变体。
    #[serde(other)]
    Unknown,
}
