//! 任务区使用上游 DockLayout 的实际可见行处理按键和鼠标。已结束的工作仍能在任务列表中打开。

use crate::render::{
    dock::{self, DockData, DockItem, DockLayout, MaxRows, Section, SectionSlots},
    turn_status::format_duration,
    wrapping::word_wrap_lines,
};
use crate::{
    Ui,
    content::label,
    protocol::Command,
    work::{WorkBody, command_line},
};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use ratatui::{
    buffer::Buffer,
    layout::{Position, Rect},
    text::Line,
};

pub(crate) struct Tasks {
    pub focused: bool,
    pub viewer: Option<usize>,
    area: Rect,
    items: Vec<DockItem>,
    agents: Vec<usize>,
    commands: Vec<usize>,
    cursor: usize,
    // 首次聚焦或显式滚动时按行定位，工作插入时按原标识保持选中项。
    selected: Option<usize>,
    offsets: SectionSlots<usize>,
    expanded: SectionSlots<bool>,
    stop: Option<dock::DockStopHit>,
    scroll_back: usize,
    page: usize,
    scroll_limit: usize,
}

impl Tasks {
    pub fn new() -> Self {
        let mut expanded = SectionSlots::default();
        expanded.set(Section::Subagents, true);
        expanded.set(Section::Tasks, true);
        Self {
            focused: false,
            viewer: None,
            area: Rect::default(),
            items: Vec::new(),
            agents: Vec::new(),
            commands: Vec::new(),
            cursor: 0,
            selected: None,
            offsets: SectionSlots::default(),
            expanded,
            stop: None,
            scroll_back: 0,
            page: 0,
            scroll_limit: 0,
        }
    }

    pub fn focus(&mut self) {
        self.focused = true;
        self.cursor = 1;
        self.selected = None;
        self.offsets = SectionSlots::default();
    }

    pub fn open(&mut self, index: usize) {
        self.viewer = Some(index);
        self.scroll_back = 0;
    }

    fn index(&self, item: DockItem) -> Option<usize> {
        let DockItem::Row(section, index) = item else {
            return None;
        };
        match section {
            Section::Tasks => self.commands.get(index).copied(),
            Section::Subagents => self.agents.get(index).copied(),
            _ => None,
        }
    }

    fn toggle(&mut self, item: DockItem) {
        match item {
            DockItem::Header(section) => self.expanded.set(section, !self.expanded.get(section)),
            DockItem::Row(..) => {
                let Some(index) = self.index(item) else {
                    return;
                };
                self.open(index);
            }
            DockItem::RevealRemaining(section) => {
                self.focused = true;
                let step = self
                    .items
                    .iter()
                    .filter(|item| match item {
                        DockItem::Row(group, _) => *group == section,
                        _ => false,
                    })
                    .count()
                    .max(1);
                let count = if section == Section::Tasks {
                    self.commands.len()
                } else {
                    self.agents.len()
                };
                let next = self.offsets.get(section) + step;
                self.offsets
                    .set(section, if next >= count { 0 } else { next });
            }
        }
    }

    fn navigate(&mut self, down: bool) {
        let Some(DockItem::Row(section, i)) = self.items.get(self.cursor).copied() else {
            self.move_cursor(down);
            return;
        };
        let adjacent = if down {
            self.cursor.checked_add(1)
        } else {
            self.cursor.checked_sub(1)
        };
        let next = adjacent.and_then(|pos| self.items.get(pos));
        let length = if section == Section::Tasks {
            self.commands.len()
        } else {
            self.agents.len()
        };
        let offset = self.offsets.get(section);
        if down && i + 1 < length && next == Some(&DockItem::RevealRemaining(section)) {
            self.offsets.set(section, offset + 1);
        } else if !down && i > 0 && next == Some(&DockItem::Header(section)) {
            self.offsets.set(section, offset.saturating_sub(1));
        } else {
            self.move_cursor(down);
        }
    }

    fn move_cursor(&mut self, down: bool) {
        let count = self.items.len().max(1);
        self.cursor = if down {
            (self.cursor + 1) % count
        } else {
            (self.cursor + count - 1) % count
        };
    }
}

impl Ui {
    /// 主界面只列出活动项。聚焦任务区时同时列出历史，每组按最近开始的顺序排列。
    pub(crate) fn draw_tasks(&mut self, remaining: &mut Rect, buf: &mut Buffer) {
        let tick = self.tick();
        let tasks = &mut self.tasks;
        let cap = remaining.height.saturating_sub(1);
        let mut data = DockData {
            subagents_expanded: tasks.expanded.get(Section::Subagents),
            tasks_expanded: tasks.expanded.get(Section::Tasks),
            subagents_show_all: tasks.focused,
            tasks_show_all: tasks.focused,
            focused: tasks.focused,
            spinner_tick: tick,
            offsets: tasks.offsets,
            max_rows: MaxRows::new(if tasks.focused {
                cap
            } else {
                dock::MAX_DOCK_ROWS
            }),
            ..DockData::default()
        };
        let previous_len = tasks.agents.len() + tasks.commands.len();
        tasks.agents.clear();
        tasks.commands.clear();
        for (index, work) in self.transcript.work.iter().enumerate().rev() {
            if !tasks.focused && (work.result.is_some() || work.foreground()) {
                continue;
            }
            match work.section() {
                Section::Subagents => {
                    tasks.agents.push(index);
                    data.subagents.push(work.dock_row(self.now));
                }
                Section::Tasks => {
                    tasks.commands.push(index);
                    data.tasks.push(work.dock_row(self.now));
                }
                _ => unreachable!("工作类型在 Work::section 中映射到两个分组"),
            }
        }
        let layout = DockLayout::with_cap(&data.counts(), usize::from(cap));
        let rows = layout.rows();
        let height = rows.len() as u16;
        remaining.height -= height;
        tasks.area = Rect::new(remaining.x, remaining.bottom(), remaining.width, height);
        tasks.items.clear();
        tasks.items.extend_from_slice(rows);
        if tasks.focused && previous_len != tasks.agents.len() + tasks.commands.len() {
            for selected in tasks.selected.iter() {
                let position = rows
                    .iter()
                    .position(|item| tasks.index(*item) == Some(*selected));
                tasks.cursor = position.unwrap_or(tasks.cursor);
            }
        }
        tasks.cursor = tasks.cursor.min(rows.len().saturating_sub(1));
        tasks.selected = rows.get(tasks.cursor).and_then(|row| tasks.index(*row));
        data.cursor = tasks.cursor;
        data.hovered = self
            .pointer
            .filter(|p| tasks.area.contains(*p))
            .and_then(|p| layout.item_at(p.y - tasks.area.y));
        tasks.stop = dock::hovered_stop_button_rect(tasks.area, &data);
        data.stop_hovered = tasks
            .stop
            .as_ref()
            .zip(self.pointer)
            .is_some_and(|(hit, p)| hit.rect.contains(p));
        dock::render(buf, tasks.area, &self.options.theme, &data);
    }

    fn stop_work(&self, index: usize) -> Option<Command> {
        let work = self.transcript.work.get(index)?;
        work.result
            .is_none()
            .then(|| Command::Stop(work.id.clone()))
    }

    pub(crate) fn task_key(&mut self, key: KeyEvent) -> Option<Command> {
        let tasks = &mut self.tasks;
        let selected = tasks.items.get(tasks.cursor).copied();
        match key.code {
            KeyCode::Esc | KeyCode::Tab | KeyCode::BackTab => tasks.focused = false,
            KeyCode::Up | KeyCode::Char('k') => tasks.navigate(false),
            KeyCode::Down | KeyCode::Char('j') => tasks.navigate(true),
            KeyCode::Left | KeyCode::Right => {
                let section = match selected? {
                    DockItem::Row(section, _)
                    | DockItem::Header(section)
                    | DockItem::RevealRemaining(section) => section,
                };
                tasks.expanded.set(section, key.code == KeyCode::Right);
                tasks.cursor = tasks
                    .items
                    .iter()
                    .position(|i| *i == DockItem::Header(section))?;
            }
            KeyCode::Enter | KeyCode::Char(' ') => tasks.toggle(selected?),
            KeyCode::Char('x') => {
                let index = tasks.index(selected?)?;
                return self.stop_work(index);
            }
            _ => return None,
        }
        None
    }

    pub(crate) fn task_mouse(&mut self, mouse: MouseEvent, pos: Position) -> Option<Command> {
        if self.tasks.viewer.is_some() {
            let step = self.options.wheel_rows.get() as isize;
            match mouse.kind {
                MouseEventKind::ScrollDown => self.scroll_viewer(step),
                MouseEventKind::ScrollUp => self.scroll_viewer(-step),
                MouseEventKind::Down(MouseButton::Left) if pos.y == self.tasks.area.y => {
                    self.tasks.viewer = None
                }
                _ => return None,
            }
            return None;
        }
        if mouse.kind != MouseEventKind::Down(MouseButton::Left) {
            return None;
        }
        let hits = &self.turn.hits;
        if hits.bg_button.is_some_and(|r| r.contains(pos)) {
            return Some(Command::Background(self.foreground()?.id.clone()));
        }
        if hits.cancel_button.is_some_and(|r| r.contains(pos)) {
            return Some(self.stop_foreground());
        }
        if hits.watching_cue.is_some_and(|r| r.contains(pos)) {
            self.tasks.focus();
            return None;
        }
        if !self.requests.is_empty() {
            // 请求面板会暂时占用任务区，上一帧的按钮不再可点击。
            return None;
        }
        if self.tasks.area.contains(pos) {
            let row = usize::from(pos.y - self.tasks.area.y);
            let item = *self.tasks.items.get(row)?;
            if self
                .tasks
                .stop
                .as_ref()
                .is_some_and(|hit| hit.item == item && hit.rect.contains(pos))
            {
                return self.stop_work(self.tasks.index(item)?);
            }
            self.tasks.cursor = row;
            self.tasks.toggle(item);
        } else {
            self.tasks.focused = false;
            match self.transcript.work_at(pos) {
                Some(index) => self.tasks.open(index),
                None => self.transcript.click(pos, false),
            }
        }
        None
    }

    fn scroll_viewer(&mut self, lines: isize) {
        let Some(index) = self.tasks.viewer else {
            return;
        };
        match &mut self.transcript.work[index].body {
            WorkBody::Agent(_, session) => session.scroll(lines),
            WorkBody::Shell(_) => {
                self.tasks.scroll_back = self
                    .tasks
                    .scroll_back
                    .saturating_add_signed(-lines)
                    .min(self.tasks.scroll_limit);
            }
        }
    }

    pub(crate) fn viewer_key(&mut self, key: KeyEvent) -> Option<Command> {
        let index = self.tasks.viewer?;
        let page = self.tasks.page.max(1) as isize;
        match key.code {
            KeyCode::Esc | KeyCode::Tab => self.tasks.viewer = None,
            KeyCode::Char('x') => return self.stop_work(index),
            KeyCode::PageUp => self.scroll_viewer(-page),
            KeyCode::PageDown => self.scroll_viewer(page),
            KeyCode::Home => self.scroll_viewer(-isize::MAX),
            KeyCode::End => self.scroll_viewer(isize::MAX),
            KeyCode::Down | KeyCode::Char('j') => self.scroll_viewer(1),
            KeyCode::Up | KeyCode::Char('k') => self.scroll_viewer(-1),
            KeyCode::Char('b')
                if key.modifiers == KeyModifiers::CONTROL
                    && self.transcript.work[index].foreground() =>
            {
                return Some(Command::Background(self.transcript.work[index].id.clone()));
            }
            _ => return None,
        }
        None
    }

    /// 独立详情页按工作标识跟随更新。子会话沿用主会话的滚动和正文排版。
    pub(crate) fn draw_viewer(&mut self, index: usize, area: Rect, buf: &mut Buffer) {
        let work = &mut self.transcript.work[index];
        let theme = &self.options.theme;
        let kind = match &work.body {
            WorkBody::Agent(spec, _) => format!("Subagent · {}", label(&spec.role)),
            WorkBody::Shell(_) => "Task · Run".to_owned(),
        };
        let mut status = format!(
            "{} · {}",
            work.outcome(),
            format_duration(work.elapsed(self.now))
        );
        for code in work.result.iter().filter_map(|r| r.exit_code) {
            status.push_str(&format!(" · exit {code}"));
        }
        let header = Line::styled(
            format!(" ‹ Esc  {kind}  ·  {}", label(&work.description)),
            theme.fg(theme.accent_model).bg(theme.bg_light),
        );
        self.tasks.area = Rect::new(area.x, area.y, area.width, 1);
        buf.set_line(area.x, area.y, &header, area.width);
        if area.height < 2 {
            return;
        }
        let mut inner = Rect::new(area.x, area.y + 1, area.width, area.height - 2);
        let mut footer = format!(" {status}   ↑↓ PgUp/PgDn");
        if work.result.is_none() {
            footer.push_str("   x stop");
        }
        footer.push_str("   Esc back");
        buf.set_line(
            area.x,
            area.bottom() - 1,
            &Line::styled(footer, theme.muted()),
            area.width,
        );
        let summary = match &work.result {
            Some(result) => result.summary.as_deref(),
            None => work.activity.as_deref(),
        };
        for text in summary.iter() {
            if inner.height <= 1 {
                break;
            }
            inner.height -= 1;
            buf.set_line(
                inner.x,
                inner.bottom(),
                &Line::styled(format!(" {}", label(text)), theme.fg(theme.accent_system)),
                inner.width,
            );
        }
        self.tasks.page = usize::from(inner.height);
        match &mut work.body {
            WorkBody::Agent(_, session) => session.draw(inner, buf, &self.options),
            WorkBody::Shell(shell) => {
                let width = usize::from(inner.width);
                let mut rows = word_wrap_lines(
                    shell.spec.command.lines().enumerate().map(|(i, line)| {
                        let prefix = if i == 0 { "$ " } else { "  " };
                        command_line(line, prefix, &self.options)
                    }),
                    width,
                );
                rows.extend(word_wrap_lines(shell.lines(&self.options), width));
                self.tasks.scroll_limit = rows.len().saturating_sub(self.tasks.page);
                self.tasks.scroll_back = self.tasks.scroll_back.min(self.tasks.scroll_limit);
                let first = self.tasks.scroll_limit - self.tasks.scroll_back;
                buf.set_style(inner, theme.primary().bg(theme.bg_terminal));
                for (y, row) in (inner.y..inner.bottom()).zip(rows.iter().skip(first)) {
                    buf.set_line(inner.x, y, row, inner.width);
                }
            }
        }
    }
}
