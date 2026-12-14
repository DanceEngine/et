//! 输入焦点顺序为宿主交互、历史检索、主输入框。按键只产生用户意图。

use crate::Ui;
use crate::protocol::{Action, Answer, AnswerKind, Command, Invocation, Response};
use crate::render::{
    Theme,
    line_utils::normalize_line_endings,
    overlay::ListOverlay,
    search::{QueryKind, TextMatcher},
};
use crate::textarea::{TextArea, TextAreaState, key::RowWalk};
use crossterm::event::{
    Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use ratatui::layout::Position;

pub(crate) struct Editor {
    pub editor: TextArea,
    pub state: TextAreaState,
}

impl Editor {
    pub fn new(theme: &Theme, vim: bool) -> Self {
        let mut editor = TextArea::new();
        editor.selection_style = theme.selection_overlay();
        editor.set_vim_enabled(vim);
        Self {
            editor,
            state: TextAreaState { scroll: 0 },
        }
    }

    fn replace(&mut self, text: &str) {
        self.editor.set_text(text);
        self.editor.set_cursor(self.editor.text().len());
        self.state.scroll = 0;
    }
}

#[derive(Default)]
struct Entry {
    text: String,
    shell: bool,
}

#[derive(Default)]
pub(crate) struct History {
    entries: Vec<Entry>,
    cursor: Option<usize>,
    draft: Entry,
}

impl History {
    /// 第一次向上翻阅时保留当前草稿，向下越过最后一项后恢复。
    fn recall(&mut self, prompt: &mut Editor, shell: &mut bool, previous: bool) {
        if self.entries.is_empty() {
            return;
        }
        let next = match (self.cursor, previous) {
            (None, true) => {
                self.draft = Entry {
                    text: prompt.editor.text().to_owned(),
                    shell: *shell,
                };
                self.entries.len().checked_sub(1)
            }
            (None, false) => return,
            (Some(index), true) => Some(index.saturating_sub(1)),
            (Some(index), false) => (index + 1 < self.entries.len()).then_some(index + 1),
        };
        let text = match next {
            Some(index) => &self.entries[index],
            None => &self.draft,
        };
        prompt.replace(&text.text);
        *shell = text.shell;
        self.cursor = next;
    }
}

pub(crate) struct Search {
    pub input: Editor,
    pub kind: QueryKind,
    pub error: Option<String>,
}

fn direction(key: &KeyEvent) -> Option<RowWalk> {
    match key.code {
        KeyCode::Up => Some(RowWalk::Backward),
        KeyCode::Down => Some(RowWalk::Forward),
        _ => RowWalk::from_key(key),
    }
}

impl Ui {
    pub(crate) fn editor(&mut self) -> Option<&mut Editor> {
        match self.requests.front().map(|request| &request.answer) {
            Some(AnswerKind::Select(_)) => None,
            Some(AnswerKind::Text) => Some(&mut self.answer),
            None => match &mut self.search {
                Some(search) => Some(&mut search.input),
                None => Some(&mut self.prompt),
            },
        }
    }

    pub(crate) fn suggestions(&self) -> impl Iterator<Item = &Action> {
        let prefix = self
            .prompt
            .editor
            .text()
            .strip_prefix('/')
            .filter(|value| !self.shell_mode && !value.contains(char::is_whitespace));
        self.actions
            .iter()
            .filter(move |action| prefix.is_some_and(|value| action.name.starts_with(value)))
    }

    fn complete(&mut self) {
        let completion = self
            .suggestions()
            .nth(self.selection)
            .map(|action| format!("/{} ", action.name));
        let Some(text) = completion else { return };
        self.prompt.replace(&text);
        self.history.cursor = None;
        self.selection = 0;
    }

    fn submit(&mut self) -> Option<Command> {
        let text = self.prompt.editor.text();
        if text.trim().is_empty() {
            return None;
        }
        let invocation = text.strip_prefix('/').and_then(|input| {
            let (name, argument) = match input.split_once(char::is_whitespace) {
                Some((name, arg)) => (name, (!arg.is_empty()).then(|| arg.to_owned())),
                None => (input, None),
            };
            self.actions
                .iter()
                .find(|a| a.name == name)
                .map(|_| Invocation {
                    name: name.to_owned(),
                    argument,
                })
        });
        if self
            .history
            .entries
            .last()
            .is_none_or(|last| last.text != text || last.shell != self.shell_mode)
        {
            self.history.entries.push(Entry {
                text: text.to_owned(),
                shell: self.shell_mode,
            });
        }
        let command = match (self.shell_mode, invocation) {
            (true, _) => Command::Execute(text.to_owned()),
            (false, Some(action)) => Command::Invoke(action),
            (false, None) => Command::Submit(text.to_owned()),
        };
        self.shell_mode = false;
        self.history.cursor = None;
        self.history.draft.text.clear();
        self.prompt.replace("");
        self.prompt.editor.clear_history();
        self.selection = 0;
        self.transcript.latest();
        match &command {
            Command::Submit(_) => self.submit_turn(),
            Command::Invoke(action) if action.name == "tasks" && action.argument.is_none() => {
                self.tasks.focus();
                return None;
            }
            _ => { /* 其他操作的运行阶段由宿主事件给出。 */ }
        }
        Some(command)
    }

    fn respond(&mut self, cancel: bool) -> Option<Command> {
        let request = self.requests.front()?;
        let answer = if cancel {
            Answer::Cancelled
        } else {
            match &request.answer {
                AnswerKind::Select(choices) => {
                    Answer::Selected(choices.get(self.selection)?.id.clone())
                }
                AnswerKind::Text => Answer::Text(self.answer.editor.text().to_owned()),
            }
        };
        let request = self.requests.pop_front()?;
        self.reset_answer();
        Some(Command::Respond(Response {
            id: request.id,
            answer,
        }))
    }

    fn request_key(&mut self, key: KeyEvent) -> Option<Command> {
        // 长按确认或取消只能处理当前请求，后续请求需重新按键。
        match (key.code, key.modifiers) {
            (KeyCode::Esc, _) | (KeyCode::Enter, KeyModifiers::NONE) => {
                if key.kind == KeyEventKind::Press {
                    return self.respond(key.code == KeyCode::Esc);
                }
                return None;
            }
            (KeyCode::PageUp, _) => self.detail_offset = self.detail_offset.saturating_sub(1),
            (KeyCode::PageDown, _) => {
                self.detail_offset = (self.detail_offset + 1).min(self.detail_limit)
            }
            _ => match &self.requests.front()?.answer {
                AnswerKind::Select(choices) => {
                    let walk = direction(&key)?;
                    self.selection = walk.step(self.selection, choices.len());
                }
                AnswerKind::Text => self.answer.editor.input(key),
            },
        }
        None
    }

    fn search_key(&mut self, key: KeyEvent) {
        let Some(search) = &mut self.search else {
            return;
        };
        match key.code {
            KeyCode::Esc => {
                self.transcript.highlight = None;
                self.search = None;
            }
            KeyCode::Tab => {
                search.kind = match search.kind {
                    QueryKind::Substring => QueryKind::Regex,
                    QueryKind::Regex => QueryKind::Substring,
                };
                search.error = None;
                self.transcript.highlight = None;
            }
            KeyCode::Enter => {
                let query = search.input.editor.text();
                if query.is_empty() {
                    return;
                }
                let reverse = key.modifiers.contains(KeyModifiers::SHIFT);
                search.error = match TextMatcher::new(query.to_owned(), search.kind) {
                    Err(error) => Some(error.to_string()),
                    Ok(matcher) if !self.transcript.find(&matcher, reverse) => {
                        Some("没有匹配行".to_owned())
                    }
                    Ok(_) => None,
                };
            }
            _ => {
                search.input.editor.input(key);
                search.error = None;
                self.transcript.highlight = None;
            }
        }
    }

    fn key(&mut self, key: KeyEvent) -> Option<Command> {
        if key.kind == KeyEventKind::Release {
            return None;
        }
        let ctrl = key.modifiers == KeyModifiers::CONTROL;
        if ctrl && key.code == KeyCode::Char('q') {
            return Some(Command::Exit);
        }
        if self.tasks.viewer.is_some() {
            return self.viewer_key(key);
        }
        if !self.requests.is_empty() {
            return self.request_key(key);
        }
        if self.search.is_some() {
            self.search_key(key);
            return None;
        }
        if ctrl && key.code == KeyCode::Char('g') {
            if self.tasks.focused {
                self.tasks.focused = false;
            } else if !self.transcript.work.is_empty() {
                self.tasks.focus();
            }
            return None;
        }
        if ctrl && key.code == KeyCode::Char('b') {
            return Some(Command::Background(self.foreground()?.id.clone()));
        }
        if self.tasks.focused {
            return self.task_key(key);
        }
        let editor = &self.prompt.editor;
        let suggestions = self.suggestions().count();
        match key.code {
            // 只有空输入框的显式按键进入命令模式。粘贴的 Markdown 可以直接以 ! 开头。
            KeyCode::Char('!')
                if editor.text().is_empty()
                    && !self.shell_mode
                    && !key
                        .modifiers
                        .intersects(KeyModifiers::ALT | KeyModifiers::CONTROL) =>
            {
                self.shell_mode = true;
                self.history.cursor = None;
            }
            KeyCode::Backspace if self.shell_mode && editor.text().is_empty() => {
                self.shell_mode = false;
            }
            KeyCode::Esc if self.shell_mode => {
                self.shell_mode = false;
            }
            KeyCode::PageUp => self.transcript.page(-1),
            KeyCode::PageDown => self.transcript.page(1),
            KeyCode::Home if ctrl => self.transcript.first(),
            KeyCode::End if ctrl => self.transcript.latest(),
            KeyCode::Char('o') if ctrl => self.transcript.toggle_last(),
            KeyCode::Char('f') if ctrl => {
                self.search = Some(Search {
                    input: Editor::new(&self.options.theme, false),
                    kind: QueryKind::Substring,
                    error: None,
                });
            }
            KeyCode::Char('d') if ctrl && editor.text().is_empty() => return Some(Command::Exit),
            KeyCode::Char('c') if ctrl && editor.selection_range().is_none() => {
                if self.shell_mode {
                    self.shell_mode = false;
                    self.prompt.replace("");
                    self.history.cursor = None;
                    return None;
                }
                if self.interruptible() {
                    return Some(self.stop_foreground());
                }
                if editor.text().is_empty() {
                    return Some(Command::Exit);
                }
                self.prompt.replace("");
                self.history.cursor = None;
            }
            KeyCode::Esc if !editor.vim_consumes_escape() && self.interruptible() => {
                return Some(self.stop_foreground());
            }
            KeyCode::Enter if key.modifiers.is_empty() => return self.submit(),
            KeyCode::Enter
                if key
                    .modifiers
                    .intersects(KeyModifiers::SHIFT | KeyModifiers::ALT) =>
            {
                self.prompt.editor.insert_str_replacing_selection("\n");
                self.history.cursor = None;
                self.selection = 0;
            }
            KeyCode::Tab if suggestions > 0 && key.modifiers.is_empty() => self.complete(),
            KeyCode::Up | KeyCode::Down | KeyCode::BackTab if suggestions > 0 => {
                self.selection = direction(&key)?.step(self.selection, suggestions);
            }
            KeyCode::Up | KeyCode::Down
                if key.modifiers.is_empty()
                    && !editor.is_vim_enabled()
                    && editor.selection_range().is_none()
                    && (self.history.cursor.is_some()
                        || (self.editor_area.width > 0
                            && !editor.text().contains('\n')
                            && editor.desired_height(self.editor_area.width) <= 1)) =>
            {
                self.history.recall(
                    &mut self.prompt,
                    &mut self.shell_mode,
                    key.code == KeyCode::Up,
                );
                self.selection = 0;
            }
            _ => {
                self.prompt.editor.input(key);
                // 编辑后脱离历史浏览，方向键恢复为多行光标移动。
                self.history.cursor = None;
                self.selection = 0;
            }
        }
        None
    }

    fn mouse(&mut self, mouse: MouseEvent) -> Option<Command> {
        let pos = Position::new(mouse.column, mouse.row);
        self.pointer = Some(pos);
        if self.tasks.viewer.is_some() {
            return self.task_mouse(mouse, pos);
        }
        let area = self.editor_area;
        // 拖动过程中可能插入宿主请求。松开时仍由最先按下的编辑器收尾。
        if mouse.kind == MouseEventKind::Up(MouseButton::Left) {
            let search = self.search.iter_mut().map(|search| &mut search.input);
            for input in [&mut self.prompt, &mut self.answer]
                .into_iter()
                .chain(search)
            {
                if input.editor.is_pointer_down() {
                    input.editor.handle_mouse(mouse, area, input.state);
                }
            }
            return None;
        }
        // 离开输入框后仍要向编辑器发送拖动，才能扩展选区和滚动多行草稿。
        let dragging = mouse.kind == MouseEventKind::Drag(MouseButton::Left)
            && self
                .editor()
                .is_some_and(|input| input.editor.is_pointer_down());
        if area.contains(pos) || dragging {
            if mouse.kind == MouseEventKind::Down(MouseButton::Left) {
                self.tasks.focused = false;
            }
            let editor = self.editor()?;
            editor.editor.handle_mouse(mouse, area, editor.state);
            return None;
        }
        let list = self.list();
        if self.list_area.contains(pos) {
            match mouse.kind {
                MouseEventKind::Down(MouseButton::Left) => {
                    self.selection = list.row_at(self.list_area, pos.x, pos.y)?;
                    if !self.requests.is_empty() {
                        return self.respond(false);
                    }
                    self.complete();
                }
                MouseEventKind::ScrollUp => self.selection = self.selection.saturating_sub(1),
                MouseEventKind::ScrollDown => {
                    self.selection = (self.selection + 1).min(list.len.saturating_sub(1))
                }
                _ => return None,
            }
            return None;
        }
        let step = self.options.wheel_rows.get() as isize;
        match mouse.kind {
            MouseEventKind::ScrollUp => self.transcript.scroll(-step),
            MouseEventKind::ScrollDown => self.transcript.scroll(step),
            MouseEventKind::Down(MouseButton::Left) => return self.task_mouse(mouse, pos),
            MouseEventKind::Drag(MouseButton::Left) => self.transcript.click(pos, true),
            _ => return None,
        }
        None
    }

    pub(crate) fn list(&self) -> ListOverlay {
        let len = match self.requests.front().map(|r| &r.answer) {
            Some(AnswerKind::Select(choices)) => choices.len(),
            Some(AnswerKind::Text) => 0,
            None if self.search.is_some() => 0,
            None => self.suggestions().count(),
        };
        ListOverlay {
            len,
            selected: self.selection.min(len.saturating_sub(1)),
        }
    }

    /// Windows 控制台的 Alt 数字输入可能只在松开 Alt 时交付一个 Unicode 字符。
    /// 记录按下过的字符以滤掉成对的松键，普通快捷键和控制键仍只响应按下事件。
    #[cfg(windows)]
    fn windows_text_key(&mut self, mut key: KeyEvent) -> KeyEvent {
        let KeyCode::Char(ch) = key.code else {
            return key;
        };
        if ch.is_ascii() || ch.is_control() {
            return key;
        }
        match key.kind {
            KeyEventKind::Press | KeyEventKind::Repeat => {
                self.pressed_text.insert(ch);
            }
            KeyEventKind::Release => {
                if !self.pressed_text.remove(&ch) && key.modifiers.is_empty() {
                    key.kind = KeyEventKind::Press;
                }
            }
        }
        key
    }

    /// 接收 Crossterm 原生事件。粘贴始终作为整段文本，内容中的换行不会触发提交。
    pub fn handle(&mut self, event: Event) -> Option<Command> {
        match event {
            Event::Key(key) => {
                #[cfg(windows)]
                let key = self.windows_text_key(key);
                self.key(key)
            }
            #[cfg(windows)]
            Event::FocusLost => {
                self.pressed_text.clear();
                None
            }
            Event::Mouse(mouse) => self.mouse(mouse),
            Event::Paste(_) if self.tasks.viewer.is_some() => None,
            Event::Paste(text) => {
                self.tasks.focused = false;
                if self.requests.is_empty() && self.search.is_none() {
                    self.history.cursor = None;
                }
                let editor = self.editor()?;
                editor
                    .editor
                    .insert_str_replacing_selection(&normalize_line_endings(&text));
                self.selection = 0;
                None
            }
            #[cfg(not(windows))]
            Event::FocusLost => None,
            Event::Resize(..) | Event::FocusGained => None,
        }
    }
}
