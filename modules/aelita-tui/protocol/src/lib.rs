//! 单个会话的界面契约。宿主向界面投递 Event，界面只向宿主返回 Command。
//! 标识由宿主分配。相同消息标识的完整内容在原位置覆盖，增量则追加到对应块。

use serde::{Deserialize, Serialize};

#[derive(Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct MessageId(pub String);

#[derive(Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct CallId(pub String);

#[derive(Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct RequestId(pub String);

/// 展示角色只决定位置、配色与排版。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    User,
    Assistant,
    Thought,
    System,
    Error,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MessageState {
    Streaming,
    Complete,
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Message {
    pub id: MessageId,
    pub role: Role,
    pub text: String,
    pub state: MessageState,
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MessageDelta {
    pub id: MessageId,
    pub text: String,
}

/// 宿主提供面向用户的工具标题和参数预览。界面不解析工具私有字段。
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolCall {
    pub id: CallId,
    pub title: String,
    pub input: Option<String>,
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolProgress {
    pub id: CallId,
    pub status: String,
    pub percent: Option<u8>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OutputStream {
    Stdout,
    Stderr,
    Combined,
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolOutput {
    pub id: CallId,
    pub stream: OutputStream,
    pub text: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolOutcome {
    Succeeded,
    Failed,
    Cancelled,
    Denied,
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolResult {
    pub id: CallId,
    pub outcome: ToolOutcome,
    /// Some 覆盖临时输出，None 保留已经展示的各段输出。
    pub output: Option<String>,
}

/// 修改前后的文本从同一个行号开始。路径只用于展示。
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileChange {
    pub id: CallId,
    pub path: String,
    pub start_line: usize,
    pub before: String,
    pub after: String,
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Choice {
    /// 在本次请求中唯一，由宿主映射到实际答复。
    pub id: String,
    pub label: String,
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "options", rename_all = "snake_case")]
pub enum AnswerKind {
    Select(Vec<Choice>),
    Text,
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Request {
    pub id: RequestId,
    pub title: String,
    pub detail: Option<String>,
    pub answer: AnswerKind,
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "value", rename_all = "snake_case")]
pub enum Answer {
    Selected(String),
    Text(String),
    Cancelled,
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Response {
    pub id: RequestId,
    pub answer: Answer,
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", content = "label", rename_all = "snake_case")]
pub enum Activity {
    Idle,
    Waiting,
    Thinking,
    Responding,
    Running(String),
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Usage {
    pub used: u64,
    pub capacity: Option<u64>,
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Action {
    /// 斜杠后的命令名，不含斜杠。
    pub name: String,
    pub description: String,
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Invocation {
    pub name: String,
    pub argument: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StepState {
    Pending,
    Running,
    Complete,
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Step {
    pub state: StepState,
    pub label: String,
}

/// 会话页眉及输入框边线上的可选信息，由宿主提供实际取值。
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionInfo {
    pub location: Option<String>,
    pub model: Option<String>,
    pub mode: Option<String>,
}

/// 工作标识在同一会话中唯一，转入后台时保持不变。
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct WorkId(pub String);

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Subagent {
    pub role: String,
    pub model: Option<String>,
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Execution {
    pub command: String,
    pub user_initiated: bool,
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "data", rename_all = "snake_case")]
pub enum WorkKind {
    Subagent(Subagent),
    Command(Execution),
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkStarted {
    pub id: WorkId,
    pub description: String,
    pub kind: WorkKind,
    pub background: bool,
    /// 恢复历史时已经运行的时间。后续时长由终端的单调时钟累加。
    pub elapsed_ms: u64,
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkActivity {
    pub id: WorkId,
    pub status: String,
}

/// 同一命令的各片段按到达顺序组成一条终端字节流，允许跨片段 ANSI 序列。
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommandOutput {
    pub id: WorkId,
    pub text: String,
}

/// 消息和工具标识以所在子会话为作用域，允许不同子会话复用标识。
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", content = "data", rename_all = "snake_case")]
pub enum ChildEvent {
    Message(Message),
    Append(MessageDelta),
    Finish(MessageId),
    ToolStarted(ToolCall),
    ToolProgress(ToolProgress),
    ToolOutput(ToolOutput),
    ToolFinished(ToolResult),
    FileChange(FileChange),
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubagentEvent {
    pub id: WorkId,
    pub event: ChildEvent,
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkFinished {
    pub id: WorkId,
    pub outcome: ToolOutcome,
    pub exit_code: Option<i32>,
    pub elapsed_ms: u64,
    pub summary: Option<String>,
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompactionStarted {
    pub before: u64,
    /// 自动压缩时记录触发比例。手动压缩没有触发阈值。
    pub percent: Option<u8>,
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", content = "data", rename_all = "snake_case")]
pub enum CompactionResult {
    Completed(u64),
    Failed(String),
    Cancelled,
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompactionFinished {
    pub result: CompactionResult,
    pub elapsed_ms: u64,
}

/// 宿主将历史和实时流投递到同一个界面实例。列表类事件整体替换现有列表。
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", content = "data", rename_all = "snake_case")]
pub enum Event {
    Title(String),
    SessionInfo(SessionInfo),
    /// 本回合的输出用量，与上下文已用容量分开计数。
    TurnTokens(u64),
    WorkStarted(WorkStarted),
    WorkActivity(WorkActivity),
    SubagentEvent(SubagentEvent),
    CommandOutput(CommandOutput),
    WorkBackgrounded(WorkId),
    WorkFinished(WorkFinished),
    CompactionStarted(CompactionStarted),
    CompactionFinished(CompactionFinished),
    Activity(Activity),
    Usage(Option<Usage>),
    Actions(Vec<Action>),
    Plan(Vec<Step>),
    Message(Message),
    Append(MessageDelta),
    Finish(MessageId),
    ToolStarted(ToolCall),
    ToolProgress(ToolProgress),
    ToolOutput(ToolOutput),
    ToolFinished(ToolResult),
    FileChange(FileChange),
    Request(Request),
    /// 撤回仍在排队或正在显示的请求。
    Withdraw(RequestId),
}

/// 提交只表示用户意图。宿主接纳后再通过 Message 回显，避免重复插入历史。
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", content = "data", rename_all = "snake_case")]
pub enum Command {
    Submit(String),
    /// 仅发送用户显式输入的命令正文，由宿主决定如何执行。
    Execute(String),
    Background(WorkId),
    Stop(WorkId),
    Invoke(Invocation),
    Respond(Response),
    Interrupt,
    Exit,
}
