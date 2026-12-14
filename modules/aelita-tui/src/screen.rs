//! 从终端底部向上分配状态栏、输入、选项、详情和计划，剩余区域留给历史。

use crate::Ui;
use crate::content::label;
use crate::protocol::{AnswerKind, StepState};
use crate::render::{
    agent_status::AgentStatusBar, context_bar::context_bar_line, line_utils::truncate_line,
};
use crate::render::{search::QueryKind, wrapping::word_wrap_lines};
use ratatui::buffer::Buffer;
use ratatui::layout::{Position, Rect};
use ratatui::style::Modifier;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Clear, StatefulWidget, Widget};

fn bottom(area: &mut Rect, wanted: u16) -> Rect {
    let rows = wanted.min(area.height);
    area.height -= rows;
    Rect::new(area.x, area.bottom(), area.width, rows)
}

fn row_count(len: usize) -> u16 {
    len.min(usize::from(u16::MAX)) as u16
}

impl Ui {
    fn status(&self) -> Line<'_> {
        let theme = &self.options.theme;
        if !self.requests.is_empty() {
            let mut line = Line::styled(
                format!(" 待答复 {}  ", self.requests.len()),
                theme.fg(theme.warning),
            );
            if self.detail_limit > 0 {
                line.push_span(format!(
                    "PgUp/PgDn 查看详情 {}/{}  ",
                    self.detail_offset + 1,
                    self.detail_limit + 1
                ));
            }
            line.push_span("Enter 确认  Esc 取消");
            return line;
        }
        match &self.search {
            None => self.session_status(),
            Some(search) => {
                let kind = match search.kind {
                    QueryKind::Substring => "文本",
                    QueryKind::Regex => "正则",
                };
                match &search.error {
                    Some(error) => Line::styled(label(error), theme.fg(theme.accent_error)),
                    None => Line::styled(
                        format!(" {kind}  Tab 切换  Enter 下一个  Shift+Enter 上一个  Esc 返回"),
                        theme.muted(),
                    ),
                }
            }
        }
    }

    fn session_status(&self) -> Line<'_> {
        let theme = &self.options.theme;
        let mut status = if self.tasks.focused {
            Line::styled(
                " ↑↓ select  ←→ collapse/expand  Enter open  x stop  Esc back",
                theme.muted(),
            )
        } else if self.shell_mode {
            Line::styled(
                " ! shell mode  ·  Enter run  ·  Ctrl+B send to background",
                theme.fg(theme.warning),
            )
        } else {
            Line::styled(
                " / commands   ! shell   Ctrl+G tasks   Ctrl+F search   Ctrl+Q quit",
                theme.dim(),
            )
        };
        if self.options.vim {
            status.push_span(Span::styled(
                format!("  {:?}", self.prompt.editor.vim_mode()),
                theme.fg(theme.warning),
            ));
        }
        status
    }

    fn draw_header(&mut self, remaining: &mut Rect, buf: &mut Buffer) {
        if remaining.height < 5 {
            self.context_rect = None;
            return;
        }
        let area = Rect::new(remaining.x, remaining.y, remaining.width, 1);
        remaining.y += 1;
        remaining.height -= 1;
        let theme = &self.options.theme;
        let mut bar = AgentStatusBar::new(theme);
        let hovered = self
            .context_rect
            .zip(self.pointer)
            .is_some_and(|(rect, pos)| rect.contains(pos));
        for usage in self.usage.iter() {
            let line = match context_bar_line(Some(usage.used), usage.capacity, hovered, theme) {
                Some(line) => line,
                None => Line::styled(format!("{} tokens", usage.used), theme.muted()),
            };
            bar.push("context", line);
        }
        let width = bar.room_for_front(area.width);
        self.context_rect = bar.render(buf, area).get("context").copied();
        let mut title = Line::raw(" ");
        for text in self.title.iter() {
            title.push_span(Span::styled(
                label(text),
                theme.primary().add_modifier(Modifier::BOLD),
            ));
        }
        for location in self.info.iter().filter_map(|info| info.location.as_deref()) {
            title.push_span(Span::styled(
                format!("  {}", label(location)),
                theme.muted(),
            ));
        }
        buf.set_line(
            area.x,
            area.y,
            &truncate_line(title, usize::from(width)),
            width,
        );
    }

    /// 输入区的标题、模型和模式沿圆角边框布置，编辑器只接收实际可写区域。
    fn prompt_box(&self, area: Rect, shell: bool, buf: &mut Buffer) -> Rect {
        if area.height < 3 || area.width < 7 {
            return area;
        }
        let theme = &self.options.theme;
        let style = if shell {
            theme.fg(theme.warning)
        } else if self.tasks.focused {
            theme.fg(theme.prompt_border)
        } else {
            theme.fg(theme.prompt_border_active)
        };
        let mut block = Block::bordered()
            .border_type(ratatui::widgets::BorderType::Rounded)
            .border_style(style);
        for title in self.title.iter() {
            let line = Line::styled(format!(" {} ", label(title)), theme.muted());
            block =
                block.title_top(truncate_line(line, usize::from(area.width - 4)).right_aligned());
        }
        for info in self.info.iter() {
            let mut line = Line::default();
            for mode in info.mode.iter() {
                line.push_span(Span::styled(
                    format!(" {} ", label(mode)),
                    theme.fg(theme.accent_plan),
                ));
            }
            for model in info.model.iter() {
                line.push_span(Span::styled(
                    format!(" {} ", label(model)),
                    theme.fg(theme.accent_model),
                ));
            }
            block = block
                .title_bottom(truncate_line(line, usize::from(area.width - 4)).right_aligned());
        }
        let inner = block.inner(area);
        block.render(area, buf);
        inner
    }

    fn draw_plan(&self, area: Rect, buf: &mut Buffer) {
        let theme = &self.options.theme;
        let active = self
            .plan
            .iter()
            .position(|step| step.state != StepState::Complete);
        let last = self.plan.len().saturating_sub(usize::from(area.height));
        let first = active.map_or(last, |index| index.saturating_sub(1).min(last));
        for (row, step) in (area.y..area.bottom()).zip(self.plan.iter().skip(first)) {
            let (symbol, color) = match step.state {
                StepState::Pending => ("○", theme.text_secondary),
                StepState::Running => ("●", theme.accent_plan),
                StepState::Complete => ("✓", theme.accent_success),
            };
            let line = Line::styled(format!(" {symbol} {}", label(&step.label)), theme.fg(color));
            buf.set_line(area.x, row, &line, area.width);
        }
    }

    fn draw_request(&mut self, remaining: &mut Rect, buf: &mut Buffer) {
        let Some(request) = self.requests.front() else {
            return;
        };
        let theme = &self.options.theme;
        let title = Line::styled(
            label(&request.title),
            theme.fg(theme.warning).add_modifier(Modifier::BOLD),
        );
        let detail = request
            .detail
            .iter()
            .flat_map(|text| text.lines())
            .map(|line| Line::styled(label(line), theme.primary()));
        let lines = word_wrap_lines(
            std::iter::once(title).chain(detail),
            usize::from(remaining.width),
        );
        let capacity = (remaining.height / 2).max(2);
        let area = bottom(remaining, row_count(lines.len()).min(capacity));
        self.detail_limit = lines.len().saturating_sub(usize::from(area.height));
        self.detail_offset = self.detail_offset.min(self.detail_limit);
        for (row, line) in (area.y..area.bottom()).zip(lines.iter().skip(self.detail_offset)) {
            buf.set_line(area.x, row, line, area.width);
        }
    }

    fn draw_list(&mut self, remaining: &mut Rect, buf: &mut Buffer) {
        let list = self.list();
        self.selection = list.selected;
        self.list_area = Rect::default();
        if list.len == 0 || remaining.is_empty() {
            return;
        }
        let available = remaining.height.saturating_sub(1).max(1);
        self.list_area = bottom(remaining, list.height(remaining.height).min(available));
        let theme = &self.options.theme;
        match self.requests.front().map(|r| &r.answer) {
            Some(AnswerKind::Select(choices)) => {
                list.render(buf, self.list_area, "选择答复", theme, |index, _| {
                    Line::styled(label(&choices[index].label).into_owned(), theme.primary())
                });
            }
            None => {
                let actions: Vec<_> = self.suggestions().collect();
                list.render(buf, self.list_area, "可用命令", theme, |index, _| {
                    let action = actions[index];
                    Line::from(vec![
                        Span::styled(
                            format!("/{}  ", label(&action.name)),
                            theme.fg(theme.command),
                        ),
                        Span::styled(label(&action.description).into_owned(), theme.muted()),
                    ])
                });
            }
            Some(AnswerKind::Text) => {
                // 文本答复直接使用编辑器，没有候选行。
            }
        }
    }

    /// 在调用方提供的画布中绘制完整一帧，返回终端光标的绝对位置。
    pub fn render(&mut self, area: Rect, buf: &mut Buffer) -> Option<Position> {
        let area = area.intersection(buf.area);
        if area.is_empty() {
            return None;
        }
        let theme = self.options.theme;
        Clear.render(area, buf);
        buf.set_style(area, theme.primary().bg(theme.bg_base));
        match self.tasks.viewer {
            Some(index) => {
                self.draw_viewer(index, area, buf);
                return None;
            }
            None => { /* 主会话显示输入框和任务区。 */ }
        }
        let mut remaining = area;
        self.draw_header(&mut remaining, buf);
        let status_rows = if self.requests.is_empty() { 2 } else { 3 };
        let status = bottom(&mut remaining, u16::from(area.height >= status_rows));
        let boxed = remaining.height >= 4 && remaining.width >= 7;
        let border = 2 * u16::from(boxed);
        let indent = if remaining.width >= 7 {
            3
        } else if remaining.width > 3 {
            2
        } else {
            0
        };
        let width = area.width - indent - border;
        let max_rows = self
            .options
            .prompt_rows
            .get()
            .min((remaining.height - border).div_ceil(2))
            .max(1);
        let rows = self.editor().map_or(0, |input| {
            input.editor.desired_height(width).clamp(1, max_rows)
        });
        let outer = bottom(&mut remaining, if rows > 0 { rows + border } else { 0 });
        let shell = self.requests.is_empty() && self.search.is_none() && self.shell_mode;
        let prompt = if boxed {
            self.prompt_box(outer, shell, buf)
        } else {
            outer
        };
        self.editor_area = Rect::new(prompt.x + indent, prompt.y, width, prompt.height);
        self.draw_list(&mut remaining, buf);
        self.draw_request(&mut remaining, buf);
        let turn_rows = u16::from(self.animate() && remaining.height > 0);
        let mut above = remaining;
        above.height -= turn_rows;
        above.y += turn_rows;
        if self.requests.is_empty() {
            self.draw_tasks(&mut above, buf);
        }
        let dock_height = remaining.height - turn_rows - above.height;
        if dock_height > 0 {
            // 任务区紧贴输入框，回合行在任务区上方。
            remaining.height -= dock_height;
        }
        let turn = bottom(&mut remaining, turn_rows);
        self.draw_turn(turn, buf);
        if self.requests.is_empty() && !self.plan.is_empty() {
            let count = row_count(self.plan.len()).min(remaining.height / 3);
            self.draw_plan(bottom(&mut remaining, count), buf);
        }
        self.transcript.draw(remaining, buf, &self.options);
        if !status.is_empty() {
            buf.set_line(status.x, status.y, &self.status(), status.width);
        }
        if prompt.is_empty() {
            return None;
        }
        if indent > 0 {
            let marker = match (self.requests.is_empty(), self.search.is_some(), shell) {
                (false, _, _) | (_, true, _) => "?",
                (_, _, true) => "!",
                _ => "❯",
            };
            buf.set_string(
                self.editor_area.x - 2,
                prompt.y,
                marker,
                theme.fg(if shell {
                    theme.warning
                } else {
                    theme.accent_user
                }),
            );
        }
        let input_area = self.editor_area;
        let focused = self.tasks.focused && self.requests.is_empty();
        let input = self.editor()?;
        StatefulWidget::render(&input.editor, input_area, buf, &mut input.state);
        if focused {
            return None;
        }
        input
            .editor
            .cursor_pos_with_state(input_area, input.state)
            .map(Position::from)
    }
}
