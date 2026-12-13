//! 委托的外部契约。输入 ID 同时也是这次委托的查询凭据，归属由绑定校验。
use std::num::{NonZeroU32, NonZeroUsize};
use std::sync::Arc;
use std::time::Duration;

use aelita_absolute_path::AbsolutePathBuf;
use aelita_events::AssistantPosition;
use aelita_permission::ToolPermissionError;
use aelita_session::ForkRange;
use aelita_session_manager::ManagerError;
use aelita_tools::{DefinitionError, RegistryError};
use aelita_types::id::{ChannelCapacity, ModelId, PromptId, RequestId, SessionId};
use aelita_types::protocol::Usage;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize, Serializer};
use thiserror::Error;

use crate::{Authority, Catalog, History};

#[derive(Debug, Error)]
pub enum Error {
    #[error("子代理协调器已停止")]
    Stopped,
    #[error("配置错误，{0}")]
    Config(String),
    #[error("未获准的操作，{0}")]
    Denied(String),
    #[error("找不到属于当前调用者的代理或委托，结果可能已过期")]
    Unavailable,
    #[error("当前委托 {0} 尚未收尾")]
    Busy(PromptId),
    #[error("当前状态不支持此操作，{0}")]
    Conflict(String),
    #[error("超过限制，{0}")]
    Limit(&'static str),
    #[error(transparent)]
    Permission(#[from] ToolPermissionError),
    #[error(transparent)]
    Tool(#[from] DefinitionError),
    #[error(transparent)]
    Registry(#[from] RegistryError),
    #[error(transparent)]
    Manager(#[from] ManagerError),
    #[error(transparent)]
    Control(#[from] aelita_session::MailError),
}

#[derive(Debug, Copy, Clone)]
pub struct Limits {
    pub commands: ChannelCapacity,
    pub operations: NonZeroUsize,
    pub waiters: NonZeroUsize,
    pub wait_items: NonZeroUsize,
    pub max_wait: Duration,
}

#[derive(Debug, Copy, Clone)]
pub struct RootLimits {
    pub depth: usize,
    pub active: usize,
    pub sessions: usize,
    pub results: usize,
    pub answer_bytes: usize,
    pub idle_timeout: Option<Duration>,
    pub max_turns: Option<NonZeroU32>,
}

pub struct Root {
    pub directory: AbsolutePathBuf,
    pub limits: RootLimits,
    pub catalog: Arc<Catalog>,
    pub authority: Authority,
}

/// 工具入参保留空窗口和带参数的历史范围，实际拷贝只使用 Session 的 ForkRange。
#[derive(Debug, Clone, Copy, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Context {
    Empty,
    Full,
    BeforePrompt(#[schemars(with = "String")] PromptId),
    ThroughPrompt(#[schemars(with = "String")] PromptId),
    LastTurns(NonZeroUsize),
}

impl Context {
    pub(crate) fn range(self) -> (History, Option<ForkRange>) {
        match self {
            Self::Empty => (History::Empty, None),
            Self::Full => (History::Full, Some(ForkRange::Full)),
            Self::BeforePrompt(id) => (History::BeforePrompt, Some(ForkRange::BeforePrompt(id))),
            Self::ThroughPrompt(id) => (History::ThroughPrompt, Some(ForkRange::ThroughPrompt(id))),
            Self::LastTurns(n) => (History::LastTurns, Some(ForkRange::LastTurns(n))),
        }
    }
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Spawn {
    /// 从可选类型中原样复制完整的“来源/名称”键，保留斜杠和来源前缀。
    pub role: String,
    /// 交给子代理执行的任务正文，包含必要的输入与交付要求。
    pub task: String,
    /// empty 使用独立空窗口，其他范围从当前会话已提交的历史分支。
    pub context: Context,
    /// 省略时继承直接父会话当前生效的模型。
    pub model: Option<String>,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Followup {
    #[schemars(with = "String")]
    pub agent_id: SessionId,
    pub task: String,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Message {
    #[schemars(with = "String")]
    pub assignment_id: PromptId,
    pub message: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum WaitMode {
    Any,
    All,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Wait {
    /// 从派发回执逐字复制 assignment_id。agent_id 只标识会话，不能用于等待。
    #[schemars(with = "Vec<String>")]
    pub assignment_ids: Vec<PromptId>,
    pub mode: WaitMode,
    pub timeout_ms: u64,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Terminate {
    #[schemars(with = "String")]
    pub agent_id: SessionId,
    /// 空值只匹配没有在途委托的代理。
    #[schemars(with = "Option<String>")]
    pub expected_assignment_id: Option<PromptId>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelSource {
    Inherited,
    Explicit,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    Preparing,
    Queued,
    Running,
    Interrupted,
    Uncertain,
    Closing,
    Finished,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ResultKind {
    Answer,
    NoAnswer,
    Rejected,
    MaxTurnsReached,
    HookStopped,
    ToolStopped,
    ModelStopped,
    Failed,
    Terminated,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Stage {
    Prepare,
    Fork,
    Delivery,
    Input,
    Model,
    Loop,
    Extraction,
    Session,
    Observation,
    Control,
    Close,
}

#[derive(Debug, Clone, Serialize)]
pub struct Problem {
    pub stage: Stage,
    pub reason: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct Dispatch {
    pub assignment_id: PromptId,
    pub agent_id: SessionId,
    pub phase: Phase,
    pub role: Arc<str>,
    pub model_id: ModelId,
    pub model_source: ModelSource,
}

#[derive(Debug, Clone, Serialize)]
pub struct Conclusion {
    pub kind: ResultKind,
    pub answer: Option<Arc<str>>,
    #[serde(serialize_with = "serialize_position")]
    pub position: Option<AssistantPosition>,
    pub omitted: bool,
    pub problem: Option<Problem>,
}

fn serialize_position<S: Serializer>(
    position: &Option<AssistantPosition>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    #[derive(Serialize)]
    struct Position<'a> {
        request_id: &'a RequestId,
        message_index: usize,
    }
    position
        .as_ref()
        .map(|p| Position {
            request_id: &p.request_id,
            message_index: p.message_index,
        })
        .serialize(serializer)
}

#[derive(Debug, Clone, Serialize)]
pub struct RejectedInput {
    pub prompt_id: PromptId,
    pub reason: String,
}

/// wait_agent 查询一份委托时的状态。assignment_id 对应首信，同一会话复用后仍可查旧结论。
/// 回答正文共享归档中的文本，reusable 按查询时的会话占用和授权计算。
#[derive(Debug, Clone, Serialize)]
pub struct AssignmentStatus {
    #[serde(flatten)]
    pub dispatch: Dispatch,
    pub parent_assignment_id: Option<PromptId>,
    pub pending_message: Option<PromptId>,
    pub rejected: Vec<RejectedInput>,
    pub can_continue: bool,
    pub reusable: bool,
    pub issue: Option<Problem>,
    pub conclusion: Option<Conclusion>,
    pub usage: Usage,
    pub usage_complete: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum WaitReason {
    Ready,
    NeedsAction,
    Timeout,
    Shutdown,
}

#[derive(Debug, Serialize)]
pub struct WaitResult {
    pub reason: WaitReason,
    pub assignments: Vec<AssignmentStatus>,
}

#[derive(Debug, Serialize)]
pub struct Summary {
    pub agent_id: SessionId,
    pub role: Arc<str>,
    pub model_id: ModelId,
    pub model_source: ModelSource,
    pub current: Option<PromptId>,
    pub recent: Vec<PromptId>,
    pub phase: Option<Phase>,
    pub reusable: bool,
    pub closed: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DeliveryStatus {
    Queued,
    Rejected,
    Unknown,
}

#[derive(Debug, Serialize)]
pub struct Sent {
    pub prompt_id: PromptId,
    pub status: DeliveryStatus,
    pub reason: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct Controlled {
    pub assignment_id: PromptId,
    pub phase: Phase,
    /// 保留原始邮箱语义，控制回执不替代运行结论。
    #[serde(serialize_with = "serialize_receipt")]
    pub receipt: aelita_session::Receipt,
}

fn serialize_receipt<S: Serializer>(
    value: &aelita_session::Receipt,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    use aelita_session::Receipt;
    serializer.serialize_str(match value {
        Receipt::Queued => "queued",
        Receipt::Applied => "applied",
        Receipt::Idle => "idle",
    })
}

#[derive(Debug, Clone, Copy, Serialize)]
pub struct Completion {
    pub parent_id: SessionId,
    pub agent_id: SessionId,
    pub assignment_id: PromptId,
    pub kind: ResultKind,
}
