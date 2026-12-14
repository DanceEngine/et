//! 一个 Ui 实例对应一个会话。宿主通过 Ui::apply 投递事实，通过 Ui::handle 读取用户命令。
//! run 提供全屏终端循环，已有事件循环的宿主可以直接调用 Ui::render。

mod content;
mod input;
mod screen;
mod tasks;
mod terminal;
mod transcript;
mod turn;
mod work;

pub use aelita_tui_inline as inline;
pub use aelita_tui_markdown as markdown;
pub use aelita_tui_protocol as protocol;
pub use aelita_tui_render as render;
pub use aelita_tui_text as text;
pub use aelita_tui_textarea as textarea;
pub use crossterm;
pub use ratatui;
pub use terminal::{RunError, run};

use input::{Editor, History, Search};
use markdown::{ColorLevel, Syntect};
use protocol::{Action, AnswerKind, CallId, Event, MessageId, Request, RequestId, Step, Usage};
use protocol::{ChildEvent, SessionInfo, WorkId};
use ratatui::layout::Rect;
use render::{Theme, layout::LayoutConfig};
use std::collections::{HashSet, VecDeque};
use std::num::NonZeroU16;
use std::time::Duration;
use tasks::Tasks;
use transcript::Transcript;
use turn::Turn;
use work::WorkBody;

/// 会话外观和输入配置。语法库由调用方创建，整个会话共用。
pub struct Options {
    pub theme: Theme,
    pub color_level: ColorLevel,
    pub syntax: Option<Syntect>,
    pub pretty: bool,
    pub layout: LayoutConfig,
    pub prompt_rows: NonZeroU16,
    pub wheel_rows: NonZeroU16,
    pub vim: bool,
}

const DEFAULT_PADDING: u16 = 2;
const DEFAULT_PROMPT_ROWS: NonZeroU16 = NonZeroU16::MIN.saturating_add(7);
const DEFAULT_WHEEL_ROWS: NonZeroU16 = NonZeroU16::MIN.saturating_add(2);

impl Default for Options {
    fn default() -> Self {
        Self {
            theme: Theme::tokyonight(),
            color_level: ColorLevel::TrueColor,
            syntax: None,
            pretty: true,
            layout: LayoutConfig {
                block_pad_left: DEFAULT_PADDING,
                block_pad_right: DEFAULT_PADDING,
            },
            prompt_rows: DEFAULT_PROMPT_ROWS,
            wheel_rows: DEFAULT_WHEEL_ROWS,
            vim: false,
        }
    }
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum EventError {
    #[error("消息尚未开始，{0:?}")]
    UnknownMessage(MessageId),
    #[error("消息已结束，{0:?}")]
    ClosedMessage(MessageId),
    #[error("工具调用尚未开始，{0:?}")]
    UnknownCall(CallId),
    #[error("工具调用标识重复，{0:?}")]
    DuplicateCall(CallId),
    #[error("工具调用已结束，{0:?}")]
    ClosedCall(CallId),
    #[error("交互请求标识重复，{0:?}")]
    DuplicateRequest(RequestId),
    #[error("选择请求缺少选项或选项标识重复，{0:?}")]
    InvalidChoices(RequestId),
    #[error("工作标识重复，{0:?}")]
    DuplicateWork(WorkId),
    #[error("工作尚未开始，{0:?}")]
    UnknownWork(WorkId),
    #[error("工作已结束，{0:?}")]
    ClosedWork(WorkId),
    #[error("事件与工作类型不符，{0:?}")]
    WrongWorkKind(WorkId),
    #[error("上下文压缩尚未开始")]
    NoCompaction,
    #[error("上下文压缩正在进行")]
    CompactionActive,
}

/// 对话编辑、临时答复和检索各有独立的输入缓冲，弹窗不会覆盖未发送的草稿。
pub struct Ui {
    options: Options,
    title: Option<String>,
    info: Option<SessionInfo>,
    now: Duration,
    turn: Turn,
    tasks: Tasks,
    context_rect: Option<Rect>,
    pointer: Option<ratatui::layout::Position>,
    usage: Option<Usage>,
    plan: Vec<Step>,
    actions: Vec<Action>,
    transcript: Transcript,
    prompt: Editor,
    shell_mode: bool,
    history: History,
    #[cfg(windows)]
    pressed_text: HashSet<char>,
    requests: VecDeque<Request>,
    answer: Editor,
    search: Option<Search>,
    selection: usize,
    list_area: Rect,
    detail_offset: usize,
    detail_limit: usize,
    editor_area: Rect,
}

impl Ui {
    pub fn new(options: Options) -> Self {
        Self {
            shell_mode: false,
            prompt: Editor::new(&options.theme, options.vim),
            answer: Editor::new(&options.theme, false),
            options,
            title: None,
            info: None,
            now: Duration::ZERO,
            turn: Turn::new(),
            tasks: Tasks::new(),
            context_rect: None,
            pointer: None,
            usage: None,
            plan: Vec::new(),
            actions: Vec::new(),
            transcript: Transcript::new(),
            history: History::default(),
            #[cfg(windows)]
            pressed_text: HashSet::new(),
            requests: VecDeque::new(),
            search: None,
            selection: 0,
            list_area: Rect::default(),
            detail_offset: 0,
            detail_limit: 0,
            editor_area: Rect::default(),
        }
    }

    /// 宿主可为主输入框设置剪贴板、预填文本或粘贴元素。
    pub fn prompt_mut(&mut self) -> &mut textarea::TextArea {
        &mut self.prompt.editor
    }

    /// 只应用宿主给出的状态。流式片段与工具进度必须引用已打开的块。
    pub fn apply(&mut self, event: Event) -> Result<(), EventError> {
        match event {
            Event::Title(title) => self.title = Some(title),
            Event::Activity(activity) => self.set_phase(activity),
            Event::TurnTokens(tokens) => self.turn.tokens = Some(tokens),
            Event::SessionInfo(info) => self.info = Some(info),
            Event::CompactionStarted(start) => self.begin_compaction(start)?,
            Event::CompactionFinished(end) => self.end_compaction(end)?,
            Event::WorkStarted(start) => self.transcript.start_work(start, self.now)?,
            Event::WorkActivity(update) => {
                self.transcript.active_work(&update.id)?.activity = Some(update.status)
            }
            Event::WorkBackgrounded(id) => self.transcript.active_work(&id)?.background = true,
            Event::WorkFinished(result) => {
                let work = self.transcript.active_work(&result.id)?;
                work.result = Some(result);
            }
            Event::SubagentEvent(update) => {
                let work = self.transcript.active_work(&update.id)?;
                let WorkBody::Agent(_, transcript) = &mut work.body else {
                    return Err(EventError::WrongWorkKind(update.id));
                };
                transcript.record(update.event, &self.options)?;
            }
            Event::CommandOutput(output) => {
                let work = self.transcript.active_work(&output.id)?;
                let WorkBody::Shell(shell) = &mut work.body else {
                    return Err(EventError::WrongWorkKind(output.id));
                };
                shell.raw.push_str(&output.text);
                shell.dirty = true;
            }
            Event::Usage(usage) => self.usage = usage,
            Event::Plan(plan) => self.plan = plan,
            Event::Actions(actions) => {
                self.actions = actions;
                if self.requests.is_empty() {
                    self.selection = 0;
                }
            }
            Event::Message(data) => self
                .transcript
                .record(ChildEvent::Message(data), &self.options)?,
            Event::Append(data) => self
                .transcript
                .record(ChildEvent::Append(data), &self.options)?,
            Event::Finish(data) => self
                .transcript
                .record(ChildEvent::Finish(data), &self.options)?,
            Event::ToolStarted(data) => self
                .transcript
                .record(ChildEvent::ToolStarted(data), &self.options)?,
            Event::ToolProgress(data) => self
                .transcript
                .record(ChildEvent::ToolProgress(data), &self.options)?,
            Event::ToolOutput(data) => self
                .transcript
                .record(ChildEvent::ToolOutput(data), &self.options)?,
            Event::ToolFinished(data) => self
                .transcript
                .record(ChildEvent::ToolFinished(data), &self.options)?,
            Event::FileChange(data) => self
                .transcript
                .record(ChildEvent::FileChange(data), &self.options)?,
            Event::Request(request) => self.enqueue(request)?,
            Event::Withdraw(id) => {
                // 答复与撤回可能交错，已答复的请求不再占据队列。
                let Some(index) = self.requests.iter().position(|item| item.id == id) else {
                    return Ok(());
                };
                self.requests.remove(index);
                if index == 0 {
                    self.reset_answer();
                }
            }
        }
        Ok(())
    }

    fn enqueue(&mut self, request: Request) -> Result<(), EventError> {
        if self.requests.iter().any(|item| item.id == request.id) {
            return Err(EventError::DuplicateRequest(request.id));
        }
        let valid = match &request.answer {
            AnswerKind::Text => true,
            AnswerKind::Select(choices) => {
                let mut ids = HashSet::with_capacity(choices.len());
                !choices.is_empty() && choices.iter().all(|item| ids.insert(&item.id))
            }
        };
        if !valid {
            return Err(EventError::InvalidChoices(request.id));
        }
        if self.requests.is_empty() {
            self.reset_answer();
        }
        self.requests.push_back(request);
        Ok(())
    }

    fn reset_answer(&mut self) {
        self.turn.request_since = self.now;
        self.selection = 0;
        self.detail_offset = 0;
        self.detail_limit = 0;
        self.list_area = Rect::default();
        self.answer = Editor::new(&self.options.theme, false);
    }
}
